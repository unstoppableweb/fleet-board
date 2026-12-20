//! Real HTTP/1.1 transport tests over both listeners, with isolated databases.

#[path = "http/wiki_write.rs"]
mod wiki_write;

use std::{
    error::Error,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use board_blob::{BlobLock, LocalBlobStore};
use board_core::{
    ActorRef, Agent, AgentId, AgentKind, AgentLookup, AgentName, AgentState, PresenceState,
    Timestamp,
};
use board_daemon::{AttachmentLimits, Board, DaemonMeta};
use board_http::Listeners;
use board_protocol::{EventEnvelope, Welcome, sse::SseParser};
use board_store::{EventFilter, WriteCtx};
use board_store_sqlite::SqliteStore;
use futures::stream;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, UnixStream},
    task::JoinHandle,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Whether a test daemon serves `/mcp`, and with which body deadline (the
/// default 10 s when `None`); `Events` also serves MCP Events.
#[derive(Clone, Copy)]
enum McpMode {
    Off,
    On(Option<Duration>),
    Events,
    /// MCP Events with test settings (a short send deadline, a low cap).
    EventsTuned(board_http::test_support::McpTuning),
    /// No `/mcp`; a connection write deadline of this length.
    StallDeadline(Duration),
}

struct Harness {
    temp: tempfile::TempDir,
    socket: PathBuf,
    address: SocketAddr,
    /// The discovery URL, from the helper boardd publishes it with.
    http_url: String,
    token: String,
    bearer: String,
    board: Arc<Board>,
    /// The store behind `board`, for the store's test hooks.
    sqlite: Arc<SqliteStore>,
    server: JoinHandle<std::io::Result<()>>,
    /// A hold on the next upload after its admission, before its commit
    /// ([`Harness::hold_next_upload_admitted`]).
    upload_admitted: UploadHold,
}

/// Fires when the held upload is reached; it goes on when the test sends
/// (or drops) the other end.
type UploadHold = Arc<
    std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
>;

impl Harness {
    fn start() -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(None, None, "127.0.0.1:0", McpMode::Off))
    }

    /// A daemon that serves `/mcp` (`boardd --mcp-http`).
    fn start_with_mcp() -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            None,
            None,
            "127.0.0.1:0",
            McpMode::On(None),
        ))
    }

    /// A daemon that serves `/mcp` and MCP Events (`--mcp-events`).
    fn start_with_mcp_events() -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            None,
            None,
            "127.0.0.1:0",
            McpMode::Events,
        ))
    }

    /// A daemon that serves MCP Events, and holds every frame of its
    /// event streams on the server until `gate` opens.
    fn start_with_mcp_events_gated(
        gate: Arc<board_http::test_support::EgressGate>,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::Events,
            Some(gate),
            false,
        ))
    }

    /// A daemon that serves MCP Events with `tuning`, and holds every frame
    /// of its event streams on the server until `gate` opens.
    fn start_with_mcp_tuning_gated(
        tuning: board_http::test_support::McpTuning,
        gate: Arc<board_http::test_support::EgressGate>,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::EventsTuned(tuning),
            Some(gate),
            false,
        ))
    }

    /// A daemon that serves MCP Events with `tuning`.
    fn start_with_mcp_tuning(
        tuning: board_http::test_support::McpTuning,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            None,
            None,
            "127.0.0.1:0",
            McpMode::EventsTuned(tuning),
        ))
    }

    /// A daemon whose connections have this write deadline (not the 60 s
    /// default), so a test sees a stalled reader cut off at once.
    fn start_with_write_deadline(
        deadline: Duration,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            None,
            None,
            "127.0.0.1:0",
            McpMode::StallDeadline(deadline),
        ))
    }

    /// A daemon that serves `/mcp` with its own body deadline, so a test's
    /// checks never race the default 10 s.
    fn start_with_mcp_deadline(
        deadline: Duration,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            None,
            None,
            "127.0.0.1:0",
            McpMode::On(Some(deadline)),
        ))
    }

    fn start_with_attachments(
        max_bytes: u64,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            Some(max_bytes),
            None,
            "127.0.0.1:0",
            McpMode::Off,
        ))
    }

    fn start_with_presence_window(
        window: Duration,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_inner(
            None,
            Some(window),
            "127.0.0.1:0",
            McpMode::Off,
        ))
    }

    /// A daemon whose TCP listener binds `address` (`[::1]:0`).
    fn start_on(address: &str) -> impl std::future::Future<Output = TestResult<Self>> + Send + '_ {
        Box::pin(Self::start_inner(None, None, address, McpMode::Off))
    }

    /// A daemon whose SSE egress queues hold every chunk until the gate opens.
    fn start_with_egress_gate(
        gate: Arc<board_http::test_support::EgressGate>,
    ) -> impl std::future::Future<Output = TestResult<Self>> + Send {
        Box::pin(Self::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::Off,
            Some(gate),
            false,
        ))
    }

    async fn start_inner(
        attachment_max_bytes: Option<u64>,
        presence_window: Option<Duration>,
        bind: &str,
        mcp: McpMode,
    ) -> TestResult<Self> {
        Self::start_gated(
            attachment_max_bytes,
            presence_window,
            bind,
            mcp,
            None,
            false,
        )
        .await
    }

    async fn start_gated(
        attachment_max_bytes: Option<u64>,
        presence_window: Option<Duration>,
        bind: &str,
        mcp: McpMode,
        egress: Option<Arc<board_http::test_support::EgressGate>>,
        hosted_read_scope: bool,
    ) -> TestResult<Self> {
        Self::start_configured(
            attachment_max_bytes,
            presence_window,
            bind,
            mcp,
            egress,
            board_core::WikiLimits::default(),
            hosted_read_scope,
        )
        .await
    }

    async fn start_configured(
        attachment_max_bytes: Option<u64>,
        presence_window: Option<Duration>,
        bind: &str,
        mcp: McpMode,
        egress: Option<Arc<board_http::test_support::EgressGate>>,
        wiki_limits: board_core::WikiLimits,
        hosted_read_scope: bool,
    ) -> TestResult<Self> {
        let temp = tempfile::Builder::new()
            .prefix("fb-http-")
            .tempdir_in("/tmp")?;
        let path = temp.path().join("board.db");
        let store = tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??;
        let socket = temp.path().join("boardd.sock");
        let listeners = Listeners::bind(&socket, bind.parse()?).await?;
        let address = listeners.address();
        let http_url = listeners.http_url();
        let meta = DaemonMeta {
            version: "test".into(),
            build: "test".into(),
            pid: std::process::id(),
            started_at: Timestamp::now(),
            http_url: Some(http_url.clone()),
            fleet_bin: None,
        };
        let sqlite = Arc::new(store);
        let store: Arc<dyn board_store::Store> = sqlite.clone();
        let mut board = match presence_window {
            Some(window) => Board::with_presence_window(store, meta, window),
            None => Board::new(store, meta),
        };
        if hosted_read_scope {
            board = board.with_hosted_read_scope(true);
        }
        let upload_admitted = UploadHold::default();
        if let Some(max_bytes) = attachment_max_bytes {
            let blobs = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
            let slot = Arc::clone(&upload_admitted);
            board = board
                .with_attachments(
                    blobs,
                    BlobLock::default(),
                    AttachmentLimits::new(max_bytes, max_bytes.saturating_mul(4))?,
                )
                .with_upload_admitted_hook(Arc::new(move || {
                    let taken = slot.lock().ok().and_then(|mut slot| slot.take());
                    futures::FutureExt::boxed(async move {
                        if let Some((held, release)) = taken {
                            let _ = held.send(());
                            let _ = release.await;
                        }
                    })
                }));
        }
        let board = Arc::new(
            board
                .with_wiki_limits(wiki_limits)
                .with_mcp_http(matches!(
                    mcp,
                    McpMode::On(_) | McpMode::Events | McpMode::EventsTuned(_)
                ))
                .with_mcp_events(matches!(mcp, McpMode::Events | McpMode::EventsTuned(_))),
        );
        let registration = board
            .dispatch(
                serde_json::from_value(
                    json!({"method":"register_agent","params":{"name":"test-agent"}}),
                )?,
                &ActorRef::LocalAdmin,
            )
            .await?;
        let token = registration["token"]
            .as_str()
            .ok_or("missing agent token")?
            .to_owned();
        let bearer = format!("Bearer {token}");
        let server = match (mcp, egress) {
            (McpMode::Off | McpMode::Events, Some(gate)) => {
                tokio::spawn(board_http::test_support::serve_with_egress_gate(
                    Arc::clone(&board),
                    listeners,
                    board.shutdown_receiver(),
                    gate,
                ))
            }
            (McpMode::On(Some(deadline)), _) => {
                tokio::spawn(board_http::test_support::serve_with_mcp_body_timeout(
                    Arc::clone(&board),
                    listeners,
                    board.shutdown_receiver(),
                    deadline,
                ))
            }
            (McpMode::EventsTuned(tuning), Some(gate)) => {
                tokio::spawn(board_http::test_support::serve_with_mcp_tuning_gated(
                    Arc::clone(&board),
                    listeners,
                    board.shutdown_receiver(),
                    tuning,
                    gate,
                ))
            }
            (McpMode::EventsTuned(tuning), _) => {
                tokio::spawn(board_http::test_support::serve_with_mcp_tuning(
                    Arc::clone(&board),
                    listeners,
                    board.shutdown_receiver(),
                    tuning,
                ))
            }
            (McpMode::StallDeadline(deadline), _) => {
                tokio::spawn(board_http::test_support::serve_with_write_deadline(
                    Arc::clone(&board),
                    listeners,
                    board.shutdown_receiver(),
                    deadline,
                ))
            }
            (McpMode::Off | McpMode::On(None) | McpMode::Events, _) => tokio::spawn(
                board_http::serve(Arc::clone(&board), listeners, board.shutdown_receiver()),
            ),
        };
        Ok(Self {
            temp,
            socket,
            address,
            http_url,
            token,
            bearer,
            board,
            sqlite,
            server,
            upload_admitted,
        })
    }

    /// Holds the next upload after its body is staged and admitted, before
    /// its commit, once: the first end hears when it is held, and the second
    /// lets it go.
    fn hold_next_upload_admitted(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (held, held_receiver) = tokio::sync::oneshot::channel();
        let (release, release_receiver) = tokio::sync::oneshot::channel();
        if let Ok(mut slot) = self.upload_admitted.lock() {
            *slot = Some((held, release_receiver));
        }
        (held_receiver, release)
    }

    async fn uds(&self, mut request: Request<Full<Bytes>>) -> TestResult<Response<Incoming>> {
        if !request.headers().contains_key("Authorization") {
            request
                .headers_mut()
                .insert("Authorization", self.bearer.parse()?);
        }
        self.uds_raw(request).await
    }

    async fn uds_without_auth(
        &self,
        request: Request<Full<Bytes>>,
    ) -> TestResult<Response<Incoming>> {
        self.uds_raw(request).await
    }

    async fn uds_raw<B>(&self, request: Request<B>) -> TestResult<Response<Incoming>>
    where
        B: hyper::body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn Error + Send + Sync>>,
    {
        send(UnixStream::connect(&self.socket).await?, request).await
    }

    async fn tcp(&self, path: &str, headers: &[(&str, &str)]) -> TestResult<Response<Incoming>> {
        let mut request = Request::builder()
            .uri(path)
            .header("Host", self.address.to_string());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        send(
            TcpStream::connect(self.address).await?,
            request.body(Full::new(Bytes::new()))?,
        )
        .await
    }

    async fn rpc(&self, value: Value) -> TestResult<(StatusCode, Value)> {
        self.rpc_from(&[], value).await
    }

    /// An RPC on the socket with one `Board-Client` header per
    /// value in `clients`.
    async fn rpc_from(&self, clients: &[&str], value: Value) -> TestResult<(StatusCode, Value)> {
        self.rpc_with_headers(clients, &[], value).await
    }

    async fn rpc_with_sessions(
        &self,
        sessions: &[&str],
        value: Value,
    ) -> TestResult<(StatusCode, Value)> {
        self.rpc_with_headers(&["cli"], sessions, value).await
    }

    async fn rpc_with_headers(
        &self,
        clients: &[&str],
        sessions: &[&str],
        value: Value,
    ) -> TestResult<(StatusCode, Value)> {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/v1/rpc")
            .header("Host", "localhost")
            .header("Content-Type", "application/json");
        for client in clients {
            request = request.header("Board-Client", *client);
        }
        for session in sessions {
            request = request.header("Board-Session", *session);
        }
        let response = self
            .uds(request.body(Full::new(Bytes::from(serde_json::to_vec(&value)?)))?)
            .await?;
        let status = response.status();
        let value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        Ok((status, value))
    }

    async fn tcp_rpc(&self, value: Value) -> TestResult<(StatusCode, Value)> {
        let response = send(
            TcpStream::connect(self.address).await?,
            Request::builder()
                .method("POST")
                .uri("/api/v1/rpc")
                .header("Host", self.address.to_string())
                .header("Authorization", &self.bearer)
                .header("Content-Type", "application/json")
                .body(Full::new(Bytes::from(serde_json::to_vec(&value)?)))?,
        )
        .await?;
        let status = response.status();
        let value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        Ok((status, value))
    }

    async fn finish(self) -> TestResult {
        self.board.request_shutdown();
        tokio::time::timeout(Duration::from_secs(5), self.server).await???;
        Ok(())
    }
}

async fn send<T, B>(io: T, request: Request<B>) -> TestResult<Response<Incoming>>
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn Error + Send + Sync>>,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(sender.send_request(request).await?)
}

fn get(path: &str) -> TestResult<Request<Full<Bytes>>> {
    Ok(Request::builder()
        .uri(path)
        .header("Host", "localhost")
        .body(Full::new(Bytes::new()))?)
}

async fn create_item(harness: &Harness, slug: &str) -> TestResult<String> {
    let (status, _) = harness
        .rpc(json!({"method":"create_board","params":{"slug":slug}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let (status, item) = harness
        .rpc(json!({"method":"create_item","params":{"board":slug,"kind":"task","title":"Attachment target"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    Ok(item["result"]["item"]["id"]
        .as_str()
        .ok_or("item response omitted id")?
        .to_owned())
}

fn upload_request(
    item: &str,
    encoded_name: &str,
    content_type: &str,
    content_length: Option<u64>,
    body: Full<Bytes>,
) -> TestResult<Request<Full<Bytes>>> {
    let mut builder = Request::builder()
        .method("PUT")
        .uri("/api/v1/attachments")
        .header("Host", "localhost")
        .header("X-Board-Item", item)
        .header("X-Board-Attachment-Name", encoded_name)
        .header("Content-Type", content_type);
    if let Some(length) = content_length {
        builder = builder.header("Content-Length", length.to_string());
    }
    Ok(builder.body(body)?)
}

fn file_count(path: &Path) -> TestResult<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            count += file_count(&entry.path())?;
        } else {
            count += 1;
        }
    }
    Ok(count)
}

async fn next_message(
    body: &mut Incoming,
    parser: &mut SseParser,
) -> TestResult<board_protocol::sse::SseMessage> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = body.frame().await {
            if let Ok(bytes) = frame?.into_data()
                && let Some(message) = parser.feed(&bytes).into_iter().next()
            {
                return Ok(message);
            }
        }
        Err("SSE ended without a message".into())
    })
    .await?
}

/// An SSE body read frame by frame, keeping the messages of one chunk.
struct Frames {
    body: Incoming,
    parser: SseParser,
    queued: std::collections::VecDeque<Value>,
}

impl Frames {
    fn new(body: Incoming) -> Self {
        Self {
            body,
            parser: SseParser::new(),
            queued: std::collections::VecDeque::new(),
        }
    }

    /// Every frame up to and including the first one of `kind`.
    async fn read_through(&mut self, kind: &str) -> TestResult<Vec<Value>> {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut read = Vec::new();
            loop {
                while let Some(data) = self.queued.pop_front() {
                    let done = data["kind"] == kind;
                    read.push(data);
                    if done {
                        return Ok(read);
                    }
                }
                let Some(frame) = self.body.frame().await else {
                    return Err("SSE ended before the frame".into());
                };
                if let Ok(bytes) = frame?.into_data() {
                    for message in self.parser.feed(&bytes) {
                        if !message.data.is_empty() {
                            self.queued.push_back(serde_json::from_str(&message.data)?);
                        }
                    }
                }
            }
        })
        .await?
    }
}

/// The raw `presence_resync` blocks (each message's text up to its blank
/// line) in the order the server sent them, to assert on what one message
/// carried on the wire rather than on the parser's last event id.
#[derive(Default)]
struct WireResyncs {
    pending: Vec<u8>,
    blocks: std::collections::VecDeque<String>,
}

impl WireResyncs {
    fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        while let Some(end) = self.pending.windows(2).position(|pair| pair == b"\n\n") {
            let block: Vec<u8> = self.pending.drain(..end + 2).collect();
            let block = String::from_utf8_lossy(&block).into_owned();
            if block.lines().any(|line| line == "event: presence_resync") {
                self.blocks.push_back(block);
            }
        }
    }

    fn pop(&mut self) -> Option<String> {
        self.blocks.pop_front()
    }
}

/// Agents the presence lag case opens and closes a stream for: two frames
/// each, enough to overflow the feed and every buffer behind it.
const LAG_BURST_AGENTS: usize = 50_000;

/// Reads every message (a chunk can carry several, which `next_message` would
/// drop) until the presence frame for `post_lag_id`, and reports whether a
/// `presence_resync` came before it and whether it arrived at all.
async fn read_until_post_lag_frame(
    body: &mut Incoming,
    post_lag_id: &str,
) -> TestResult<(bool, bool)> {
    let mut parser = SseParser::new();
    let mut wire = WireResyncs::default();
    let mut resynced = false;
    tokio::time::timeout(Duration::from_secs(120), async {
        while let Some(frame) = body.frame().await {
            let Ok(bytes) = frame?.into_data() else {
                continue;
            };
            wire.feed(&bytes);
            for message in parser.feed(&bytes) {
                match message.event.as_deref() {
                    Some("presence_resync") => {
                        // `SseMessage::id` is the stream's last event id, as SSE
                        // requires, so it can name an earlier durable event (an
                        // `agent_updated` read after the disable frame). Check
                        // the resync block as it was sent instead.
                        let block = wire
                            .pop()
                            .ok_or("presence_resync parsed but not found on the wire")?;
                        assert!(
                            !block.lines().any(|line| line.starts_with("id:")),
                            "presence_resync carries an event id"
                        );
                        resynced = true;
                    }
                    Some("presence") => {
                        let data: Value = serde_json::from_str(&message.data)?;
                        if data["agent"]["id"] == post_lag_id {
                            return Ok((resynced, true));
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok((resynced, false))
    })
    .await?
}

#[tokio::test]
async fn activity_and_history_rpc_work_over_uds_and_loopback_tcp() -> TestResult {
    let harness = Harness::start().await?;
    let (status, _) = harness
        .rpc(json!({"method":"create_board","params":{"slug":"history-http"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let (status, project) = harness
        .rpc(json!({"method":"create_item","params":{"board":"history-http","kind":"project","title":"HTTP project"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let project_id = project["result"]["item"]["id"].clone();
    let (status, task) = harness
        .rpc(json!({"method":"create_item","params":{"board":"history-http","kind":"task","title":"HTTP task","description":"before","project":project_id}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let task_id = task["result"]["item"]["id"].clone();
    let created_cursor = task["result"]["cursor"].clone();
    let (status, _) = harness
        .rpc(json!({"method":"update_item","params":{"item":task_id,"title":"Updated over HTTP","description":"after"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "update_item failed");

    let (status, activity) = harness
        .tcp_rpc(json!({
            "method":"activity",
            "params":{
                "board":"history-http",
                "kinds":["edits"],
                "since":created_cursor,
                "limit":1
            }
        }))
        .await?;
    assert_eq!(status, StatusCode::OK, "activity failed");
    assert_eq!(
        activity["result"]["items"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(activity["result"]["items"][0]["kind"], "item_updated");
    assert!(activity["result"]["items"][0]["cursor"].is_string());

    let (status, history) = harness
        .rpc(json!({
            "method":"item_history",
            "params":{"item":task_id,"since":created_cursor}
        }))
        .await?;
    assert_eq!(status, StatusCode::OK, "item_history failed");
    assert_eq!(history["result"]["items"][0]["kind"], "item_updated");
    assert!(
        history["result"]["items"][0]["data"]["changes"]
            .as_array()
            .is_some_and(|changes| changes
                .iter()
                .any(|change| change["field"] == "description"))
    );

    let (status, revision) = harness
        .tcp_rpc(json!({
            "method":"get_description_revision",
            "params":{"item":task_id,"revision":2}
        }))
        .await?;
    assert_eq!(status, StatusCode::OK, "get_description_revision failed");
    assert_eq!(revision["result"]["text"], "after");

    let (status, invalid_scope) = harness
        .tcp_rpc(json!({
            "method":"activity",
            "params":{"board":"history-http","project":project["result"]["item"]["id"]}
        }))
        .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "activity was not refused");
    assert_eq!(invalid_scope["error"]["code"], "invalid_request");

    // The client surface: `Board-Client` names it; an unknown or
    // token-like value, none, or more than one header records `api`, and
    // never the value itself.
    let token_like = "bat_e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6e6";
    for (client, priority) in [
        (&["web"][..], "high"),
        (&["cli-extra"], "low"),
        (&[token_like], "medium"),
        (&[], "urgent"),
        (&["web", "cli"], "none"),
    ] {
        let (status, _) = harness
            .rpc_from(
                client,
                json!({"method":"update_item","params":{"item":task_id,"priority":priority}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "update_item failed");
    }
    let (status, history) = harness
        .rpc(json!({"method":"item_history","params":{"item":task_id}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "item_history failed");
    let surfaces: Vec<Value> = history["result"]["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|event| event["data"]["changes"][0]["field"] == "priority")
        .map(|event| event["surface"].clone())
        .collect();
    assert_eq!(
        surfaces,
        [
            json!("web"),
            json!("api"),
            json!("api"),
            json!("api"),
            json!("api")
        ]
    );
    assert!(!history.to_string().contains(token_like));

    // Caller session: `Board-Session` records one valid non-token identifier on
    // events and comments; malformed, overlong, token-like or duplicate headers
    // are dropped and never enter storage.
    let too_long = "s".repeat(257);
    for (sessions, body) in [
        (&["ses_valid_1.a-b"][..], "valid session"),
        (&["bad space"], "space session"),
        (&[too_long.as_str()], "long session"),
        (&[token_like], "token session"),
        (&["ses_one", "ses_two"], "duplicate session"),
        (&[], "no session"),
    ] {
        let (status, added) = harness
            .rpc_with_sessions(
                sessions,
                json!({"method":"add_comment","params":{"item":task_id,"body":body}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed for {body}");
        let expected = if body == "valid session" {
            json!("ses_valid_1.a-b")
        } else {
            Value::Null
        };
        assert_eq!(
            added["result"]["comment"]
                .get("client_session")
                .cloned()
                .unwrap_or(Value::Null),
            expected,
            "unexpected comment client_session for {body}"
        );
    }
    let (status, history) = harness
        .rpc(json!({"method":"item_history","params":{"item":task_id}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "item_history failed");
    let comment_sessions: Vec<Value> = history["result"]["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|event| event["kind"] == "comment_added")
        .map(|event| event.get("client_session").cloned().unwrap_or(Value::Null))
        .collect();
    assert_eq!(
        comment_sessions,
        [
            json!("ses_valid_1.a-b"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
        ]
    );
    assert!(!history.to_string().contains(token_like));

    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_mutations_conflicts_and_idempotent_results() -> TestResult {
    let h = Harness::start().await?;
    let response = h.uds(get("/api/v1/hello")?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let hello: Welcome = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(hello.protocol, 4);
    assert!(hello.manifest.has_method("claim_next_task"));
    assert!(hello.manifest.has_method("claim_next_owned_task"));
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"web"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let create = json!({"method":"create_item","params":{"kind":"task","board":"web","title":"Build server","key":"server"},"meta":{"actor":"agent:one","idempotency_key":"create-server"}});
    let (_, item) = h.rpc(create.clone()).await?;
    assert_eq!(item["ok"], true, "create_item failed");
    assert_eq!(item["result"]["item"]["version"], 1);
    let (_, replay) = h.rpc(create).await?;
    assert_eq!(replay["result"]["replayed"], true);
    assert_eq!(replay["result"]["cursor"], item["result"]["cursor"]);
    let (_, moved) = h.rpc(json!({"method":"move_item","params":{"item":"web/server","to":{"status":"Queued","position":"top"},"if_version":1}})).await?;
    assert_eq!(moved["result"]["item"]["version"], 2, "move_item failed");
    let (status, conflict) = h.rpc(json!({"method":"move_item","params":{"item":"web#1","to":{"status":"Done"},"if_version":1}})).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["details"]["reason"], "version_mismatch");
    let (_, claimed) = h.rpc(json!({"method":"claim_item","params":{"item":"web#1","steal":false,"owner":"test-agent"}})).await?;
    assert_eq!(
        claimed["result"]["item"]["owner"]["name"], "test-agent",
        "{claimed}"
    );
    // A reply guarded by `if_version`: a stale version
    // refuses the comment and writes nothing; the current version adds it.
    let version = claimed["result"]["item"]["version"]
        .as_u64()
        .ok_or("claimed version")?;
    let comment = |if_version: u64| json!({"method":"add_comment","params":{"item":"web#1","body":"Guarded reply","if_version":if_version}});
    let (status, stale) = h.rpc(comment(version - 1)).await?;
    assert_eq!(status, StatusCode::CONFLICT, "{stale}");
    assert_eq!(stale["error"]["details"]["reason"], "version_mismatch");
    assert_eq!(stale["error"]["details"]["current_version"], version);
    let (status, added) = h.rpc(comment(version)).await?;
    assert_eq!(status, StatusCode::OK, "{added}");
    let (_, comments) = h
        .rpc(json!({"method":"list_comments","params":{"item":"web#1"}}))
        .await?;
    assert_eq!(
        comments["result"]["items"].as_array().map(Vec::len),
        Some(1),
        "{comments}"
    );
    // Presence is response-only: an agent ref echoed with presence neither
    // changes a keyed request's fingerprint nor reaches the store.
    let owner_id = claimed["result"]["item"]["owner"]["id"].clone();
    let keyed_update = |state: &str| json!({"method":"update_item","params":{"item":"web#1","title":"Build the server","if_owner":{"id":owner_id,"name":"test-agent","presence":{"state":state}}},"meta":{"idempotency_key":"owner-guarded-title"}});
    let (status, updated) = h.rpc(keyed_update("active")).await?;
    assert_eq!(status, StatusCode::OK, "update_item failed");
    assert!(
        updated["result"]["item"]["owner"].get("presence").is_none(),
        "update_item failed"
    );
    let (status, retried) = h.rpc(keyed_update("inactive")).await?;
    assert_eq!(status, StatusCode::OK, "update_item retry failed");
    assert_eq!(
        retried["result"]["replayed"], true,
        "update_item retry failed"
    );
    h.rpc_as(
        false,
        None,
        json!({"method":"register_agent","params":{"name":"second"}}),
    )
    .await?;
    let (status, conflict) = h
        .rpc(
            json!({"method":"claim_item","params":{"item":"web#1","steal":false,"owner":"second"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["details"]["reason"], "already_owned");
    let (_, keyed) = h.rpc(json!({"method":"create_item","params":{"kind":"task","board":"web","title":"Build server","key":"server"}})).await?;
    assert_eq!(keyed["result"]["replayed"], true);
    assert_eq!(keyed["result"]["created"], false);
    assert_eq!(keyed["result"]["item"]["owner"]["name"], "test-agent");
    h.finish().await
}

struct V4Attachment {
    id: board_core::AttachmentId,
    name: String,
}

impl V4Attachment {
    fn decode(value: &Value) -> TestResult<Self> {
        let name: String = serde_json::from_value(value["name"].clone())?;
        if name.contains(['/', '\\'])
            || name.len() > 255
            || name.trim() != name
            || name.chars().all(|ch| ch == '.')
            || name.chars().any(|ch| {
                ch.is_control()
                    || matches!(ch, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
        {
            return Err("v4 requires a flat attachment name".into());
        }
        Ok(Self {
            id: serde_json::from_value(value["id"].clone())?,
            name,
        })
    }
}

#[tokio::test]
async fn v4_reads_folder_attachments_and_live_events() -> TestResult {
    let harness = Harness::start_with_attachments(1024).await?;
    let item = create_item(&harness, "flat-attachments").await?;
    let after = harness.board.store().head().await?;
    let mut stream = harness
        .uds(get(&format!("/api/v1/events?after={after}&protocol=4"))?)
        .await?
        .into_body();
    let response = harness
        .uds(upload_request(
            &item,
            "docs%2Freport.txt",
            "text/plain",
            Some(1),
            Full::new(Bytes::from_static(b"x")),
        )?)
        .await?;
    let upload: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    let uploaded = &upload["result"]["attachment"];
    let id = uploaded["id"].as_str().ok_or("missing attachment")?;
    let (_, list) = harness
        .rpc(json!({"method":"list_attachments","params":{"item":item}}))
        .await?;
    let (_, metadata) = harness
        .rpc(json!({"method":"get_attachment","params":{"attachment":id}}))
        .await?;
    let download = harness
        .uds(get(&format!("/api/v1/attachments/{id}/content"))?)
        .await?;
    assert_eq!(
        download.headers()["content-disposition"],
        "attachment; filename*=UTF-8''report.txt"
    );
    assert_eq!(
        download.into_body().collect().await?.to_bytes().as_ref(),
        b"x"
    );
    let mut parser = SseParser::new();
    let live: EventEnvelope =
        serde_json::from_str(&next_message(&mut stream, &mut parser).await?.data)?;
    assert_eq!(live.kind, "attachment_added");
    let copies = [
        &list["result"]["items"][0],
        &metadata["result"]["attachment"],
        &live.data["attachment"],
        uploaded,
    ];
    let decoded = copies.map(V4Attachment::decode);
    assert!(
        decoded.iter().all(Result::is_ok),
        "v4 list, get, live event and upload must decode flat names: {:?}",
        copies.map(|value| &value["name"])
    );
    for (old, wire) in decoded.into_iter().zip(copies) {
        let old = old?;
        assert_eq!(old.id.to_string(), id);
        assert_eq!(old.name, "report.txt");
        assert_eq!(wire["path"], "docs/report.txt");
    }
    harness
        .rpc(json!({"method":"delete_attachment","params":{"attachment":id}}))
        .await?;
    let removed: EventEnvelope =
        serde_json::from_str(&next_message(&mut stream, &mut parser).await?.data)?;
    assert_eq!(removed.kind, "attachment_removed");
    assert_eq!(removed.data["attachment"], *uploaded);
    drop(stream);
    harness.finish().await
}

#[tokio::test]
async fn legacy_attachment_downloads_use_portable_headers() -> TestResult {
    let harness = Harness::start_with_attachments(1024).await?;
    let item = create_item(&harness, "legacy-download").await?;
    let response = harness
        .uds(upload_request(
            &item,
            "legacy.txt",
            "text/plain",
            Some(1),
            Full::new(Bytes::from_static(b"x")),
        )?)
        .await?;
    let upload: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    let id = upload["result"]["attachment"]["id"]
        .as_str()
        .ok_or("missing attachment")?;
    for name in ["\u{034f}", "\u{0600}", "report／notes.txt", "C:notes.txt"] {
        let changed = board_store_sqlite::test_support::Connection::open(
            harness.temp.path().join("board.db"),
        )?
        .execute("UPDATE attachments SET name=? WHERE id=?", [name, id])?;
        assert_eq!(changed, 1);
        let download = harness
            .uds(get(&format!("/api/v1/attachments/{id}/content"))?)
            .await?;
        assert_eq!(download.status(), StatusCode::OK);
        assert_eq!(
            download.headers()["content-disposition"],
            "attachment; filename*=UTF-8''attachment",
            "portable download header for {name:?}"
        );
        assert_eq!(
            download.into_body().collect().await?.to_bytes().as_ref(),
            b"x"
        );
        let (_, metadata) = harness
            .rpc(json!({"method":"get_attachment","params":{"attachment":id}}))
            .await?;
        assert_eq!(metadata["result"]["attachment"]["name"], name);
    }
    harness.finish().await
}

#[tokio::test]
async fn attachment_upload_and_download_headers_are_safe() -> TestResult {
    let harness = Harness::start_with_attachments(1024).await?;
    let item = create_item(&harness, "http-attachments-safe").await?;
    let cases: &[(&str, &str, &[u8])] = &[
        ("page.html", "text/html", b"<html><script>x</script></html>"),
        (
            "docs%2Freport%27%3B%0A%C3%A9.svg",
            "image/svg+xml",
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
        ),
    ];
    for (name, declared_type, bytes) in cases {
        let response = harness
            .uds(upload_request(
                &item,
                name,
                declared_type,
                Some(u64::try_from(bytes.len())?),
                Full::new(Bytes::from(*bytes)),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let result: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(result["ok"], true);
        assert_eq!(
            result["result"]["attachment"]["content_type"],
            "application/octet-stream"
        );
        let id = result["result"]["attachment"]["id"]
            .as_str()
            .ok_or("upload omitted attachment id")?;
        let download = harness
            .uds(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/v1/attachments/{id}/content"))
                    .header("Host", "localhost")
                    .body(Full::new(Bytes::new()))?,
            )
            .await?;
        assert_eq!(download.status(), StatusCode::OK);
        assert_eq!(
            download.headers()["content-type"],
            "application/octet-stream"
        );
        assert_eq!(
            download.headers()["content-length"],
            bytes.len().to_string()
        );
        assert_eq!(download.headers()["x-content-type-options"], "nosniff");
        assert_eq!(
            download.headers()["content-security-policy"],
            "sandbox; default-src 'none'"
        );
        assert_eq!(download.headers()["cache-control"], "no-store");
        let disposition = download.headers()["content-disposition"]
            .to_str()
            .map_err(|error| format!("invalid disposition: {error}"))?;
        assert!(disposition.starts_with("attachment; filename*=UTF-8''"));
        assert!(!disposition.contains('"'));
        assert!(!disposition.contains('\n'));
        if name.contains("report") {
            assert_eq!(
                disposition, "attachment; filename*=UTF-8''report%27%3B%C3%A9.svg",
                "download header must encode only the final segment"
            );
            assert_eq!(
                result["result"]["attachment"]["name"], "report';é.svg",
                "v4 header metadata needs a flat name"
            );
            assert_eq!(result["result"]["attachment"]["path"], "docs/report';é.svg");
            assert!(disposition.contains("%27"));
            assert!(disposition.contains("%C3%A9.svg"));
            assert!(!disposition.contains("é"));
        }
        assert_eq!(
            download.into_body().collect().await?.to_bytes().as_ref(),
            *bytes
        );
    }

    // A local administrator may download over the UDS without an agent token.
    let (_, listed) = harness
        .rpc(json!({"method":"list_attachments","params":{"item":item}}))
        .await?;
    let id = listed["result"]["items"][0]["id"]
        .as_str()
        .ok_or("list omitted attachment id")?;
    let admin_download = harness
        .uds_without_auth(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/attachments/{id}/content"))
                .header("Host", "localhost")
                .body(Full::new(Bytes::new()))?,
        )
        .await?;
    assert_eq!(admin_download.status(), StatusCode::OK);
    harness.finish().await
}

#[tokio::test]
async fn attachment_authentication_and_size_limits_cover_both_transports() -> TestResult {
    let harness = Harness::start_with_attachments(1024).await?;
    let item = create_item(&harness, "http-attachments-limits").await?;
    let unauthorized_upload = harness
        .uds_without_auth(upload_request(
            &item,
            "small.bin",
            "application/octet-stream",
            Some(1),
            Full::new(Bytes::from_static(b"x")),
        )?)
        .await?;
    assert_eq!(unauthorized_upload.status(), StatusCode::UNAUTHORIZED);

    let tcp_upload = send(
        TcpStream::connect(harness.address).await?,
        Request::builder()
            .method("PUT")
            .uri("/api/v1/attachments")
            .header("Host", harness.address.to_string())
            .body(Full::new(Bytes::new()))?,
    )
    .await?;
    assert_eq!(tcp_upload.status(), StatusCode::UNAUTHORIZED);
    let tcp_download = send(
        TcpStream::connect(harness.address).await?,
        Request::builder()
            .method("GET")
            .uri("/api/v1/attachments/att_00000000000000000000000000/content")
            .header("Host", harness.address.to_string())
            .body(Full::new(Bytes::new()))?,
    )
    .await?;
    assert_eq!(tcp_download.status(), StatusCode::UNAUTHORIZED);

    let too_large = vec![b'x'; 1025];
    let with_length = harness
        .uds(upload_request(
            &item,
            "too-large-length.bin",
            "application/octet-stream",
            Some(u64::try_from(too_large.len())?),
            Full::new(Bytes::from(too_large.clone())),
        )?)
        .await?;
    assert_eq!(with_length.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let error: Value =
        serde_json::from_slice(&with_length.into_body().collect().await?.to_bytes())?;
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(error["error"]["details"]["reason"], "too_large");
    assert_eq!(error["error"]["details"]["limit"], 1024);

    let stream_body = StreamBody::new(stream::iter(vec![Ok::<_, std::convert::Infallible>(
        Frame::data(Bytes::from(too_large)),
    )]));
    let streamed_request = Request::builder()
        .method("PUT")
        .uri("/api/v1/attachments")
        .header("Host", "localhost")
        .header("Authorization", &harness.bearer)
        .header("X-Board-Item", item.as_str())
        .header("X-Board-Attachment-Name", "streamed.bin")
        .header("Content-Type", "application/octet-stream")
        .body(stream_body)?;
    let without_length = harness.uds_raw(streamed_request).await?;
    assert_eq!(without_length.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let attachments_root = harness.temp.path().join("attachments");
    assert_eq!(file_count(&attachments_root.join("staging"))?, 0);
    assert_eq!(file_count(&attachments_root.join("sha256"))?, 0);

    for sequence in 0..4_u8 {
        let response = harness
            .uds(upload_request(
                &item,
                &format!("quota-fill-{sequence}.bin"),
                "application/octet-stream",
                Some(1024),
                Full::new(Bytes::from(vec![b'a' + sequence; 1024])),
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = response.into_body().collect().await?;
    }

    let sha256 = attachments_root.join("sha256");
    let staging = attachments_root.join("staging");
    let published_before = file_count(&sha256)?;
    let staged_before = file_count(&staging)?;
    assert_eq!(staged_before, 0);
    let chunked_body = StreamBody::new(stream::iter(vec![Ok::<_, std::convert::Infallible>(
        Frame::data(Bytes::from_static(b"x")),
    )]));
    let chunked_request = Request::builder()
        .method("PUT")
        .uri("/api/v1/attachments")
        .header("Host", "localhost")
        .header("Authorization", &harness.bearer)
        .header("X-Board-Item", &item)
        .header("X-Board-Attachment-Name", "chunked-at-quota.bin")
        .header("Content-Type", "application/octet-stream")
        .body(chunked_body)?;
    let refused = harness.uds_raw(chunked_request).await?;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let refused: Value = serde_json::from_slice(&refused.into_body().collect().await?.to_bytes())?;
    assert_eq!(refused["error"]["details"]["reason"], "quota_exceeded");
    assert_eq!(file_count(&sha256)?, published_before);
    assert_eq!(file_count(&staging)?, staged_before);
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixed_report_shell() -> TestResult {
    const PATH: &str = "/attachment-viewer/v1";
    const SHELL: &[u8] = include_bytes!("../src/attachment-viewer.html");
    const POLICY: &str = "connection-allowlist";
    let harness = Harness::start().await?;
    let direct = harness.tcp(PATH, &[]).await?;
    assert_eq!(direct.status(), StatusCode::OK);
    let headers = direct.headers();
    assert_eq!(headers["content-length"], SHELL.len().to_string());
    assert!(!headers.contains_key(POLICY));
    assert_eq!(headers["x-frame-options"], "SAMEORIGIN");
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-store");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["referrer-policy"], "no-referrer");
    assert_eq!(headers["x-dns-prefetch-control"], "off");
    assert_eq!(
        headers["content-security-policy"],
        concat!(
            "default-src 'none'; sandbox allow-scripts; frame-ancestors 'self'; ",
            "script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; ",
            "connect-src 'none'; form-action 'none'; ",
            "frame-src 'none'; base-uri 'none'; worker-src 'none'; object-src 'none'"
        )
    );
    assert_eq!(
        headers["permissions-policy"],
        concat!(
            "camera=(), microphone=(), geolocation=(), clipboard-read=(), clipboard-write=(), ",
            "payment=(), usb=(), serial=(), hid=(), bluetooth=(), display-capture=(), ",
            "fullscreen=(), autoplay=(), accelerometer=(), gyroscope=(), magnetometer=(), ",
            "midi=(), picture-in-picture=(), publickey-credentials-get=(), screen-wake-lock=(), ",
            "web-share=(), xr-spatial-tracking=()"
        )
    );
    for method in ["GET", "HEAD", "POST"] {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PATH}?file=ignored"))
            .header("Host", harness.address.to_string())
            .header("Authorization", "invalid")
            .header("Cookie", "ignored=yes")
            .header("If-None-Match", "*")
            .body(Full::new(Bytes::new()))?;
        let reply = send(TcpStream::connect(harness.address).await?, request).await?;
        assert!(!reply.headers().contains_key(POLICY));
        for (name, value) in headers {
            if name != "date" && name != "content-length" {
                assert_eq!(&reply.headers()[name], value);
            }
        }
        for key in [
            "set-cookie",
            "access-control-allow-origin",
            "x-board-unread",
        ] {
            assert!(!reply.headers().contains_key(key));
        }
        if method == "POST" {
            assert_eq!(reply.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(reply.headers()["allow"], "GET, HEAD");
        } else {
            assert_eq!(reply.status(), StatusCode::OK);
            assert_eq!(reply.headers()["content-length"], headers["content-length"]);
            let body = reply.into_body().collect().await?.to_bytes();
            assert_eq!(body.as_ref(), if method == "HEAD" { &[] } else { SHELL });
        }
    }
    let bad = Request::builder()
        .uri(PATH)
        .header("Host", "invalid.example")
        .body(Full::new(Bytes::new()))?;
    let refused = send(TcpStream::connect(harness.address).await?, bad).await?;
    assert_eq!(refused.status(), StatusCode::MISDIRECTED_REQUEST);
    let near = harness.tcp("/attachment-viewer/v1/extra", &[]).await?;
    assert!(!near.headers().contains_key(POLICY));
    assert_eq!(near.headers()["x-frame-options"], "DENY");
    let body = direct.into_body().collect().await?.to_bytes();
    assert_eq!(body.as_ref(), SHELL);
    let shell = std::str::from_utf8(&body)?;
    assert!(shell.contains(r#"guest.setAttribute("sandbox", "");"#));
    assert!(shell.contains("\"complex\""));
    assert!(shell.contains("\"limit\""));
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_security_protocol_and_ui_headers() -> TestResult {
    let h = Harness::start().await?;
    assert_eq!(h.tcp("/api/v1/hello", &[]).await?.status(), StatusCode::OK);
    let token = [("Authorization", h.bearer.as_str())];
    assert_eq!(
        h.tcp("/api/v1/hello", &token).await?.status(),
        StatusCode::OK
    );
    assert_eq!(
        h.tcp("/api/v1/hello", &[("Authorization", "Bearer bad")])
            .await?
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        h.tcp(
            "/api/v1/hello",
            &[
                ("Authorization", h.bearer.as_str()),
                ("Origin", "http://evil.example")
            ]
        )
        .await?
        .status(),
        StatusCode::FORBIDDEN
    );
    let request = Request::builder()
        .uri("/api/v1/hello")
        .header("Host", "evil.example")
        .header("Authorization", h.bearer.as_str())
        .body(Full::new(Bytes::new()))?;
    assert_eq!(
        send(TcpStream::connect(h.address).await?, request)
            .await?
            .status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    let same_origin = format!("http://{}", h.address);
    assert_eq!(
        h.tcp(
            "/api/v1/hello",
            &[
                ("Authorization", h.bearer.as_str()),
                ("Origin", &same_origin)
            ]
        )
        .await?
        .status(),
        StatusCode::OK
    );
    let response = h.tcp("/", &[]).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    assert_eq!(response.headers()["cache-control"], "no-cache");
    assert_eq!(
        response.headers()["content-security-policy"],
        "default-src 'self'; connect-src 'self'; img-src 'self' blob:; frame-ancestors 'none'"
    );
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(response.headers()["x-frame-options"], "DENY");
    assert_eq!(response.headers()["referrer-policy"], "no-referrer");
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-origin")
    );
    let etag = response.headers()["etag"].to_str()?.to_owned();
    assert!(etag.starts_with('\"') && etag.ends_with('\"'));

    // A second Host header is refused, whichever comes first.
    let here = h.address.to_string();
    for (first, second) in [
        (here.clone(), "evil.example".to_owned()),
        ("evil.example".to_owned(), here.clone()),
        (here.clone(), format!("localhost:{}", h.address.port())),
    ] {
        let mut stream = TcpStream::connect(h.address).await?;
        let raw = format!(
            "GET / HTTP/1.1\r\nHost: {first}\r\nHost: {second}\r\nConnection: close\r\n\r\n"
        );
        tokio::io::AsyncWriteExt::write_all(&mut stream, raw.as_bytes()).await?;
        let mut reply = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut reply).await?;
        let reply = String::from_utf8_lossy(&reply);
        assert!(
            reply.starts_with("HTTP/1.1 421"),
            "{first} then {second}: no 421 reply"
        );
    }

    // The UI is served only on the listener's own host: a
    // loopback alias is another browser origin with empty storage, where a
    // `#token=` link would sign a human in without asking. Its UI paths go to
    // the same path on the listener's host (the fragment carries over); the
    // API still answers on every alias, for the CLI.
    let port = h.address.port();
    let canonical = h.address.to_string();
    for alias in [format!("localhost:{port}"), format!("[::1]:{port}")] {
        for path in ["/", "/assets/index.js?v=1", "/b/web"] {
            let request = Request::builder()
                .uri(path)
                .header("Host", alias.as_str())
                .body(Full::new(Bytes::new()))?;
            let moved = send(TcpStream::connect(h.address).await?, request).await?;
            assert_eq!(
                moved.status(),
                StatusCode::TEMPORARY_REDIRECT,
                "{alias}{path}"
            );
            assert_eq!(
                moved.headers()["location"],
                format!("http://{canonical}{path}").as_str()
            );
            assert_eq!(moved.headers()["cache-control"], "no-store");
            assert_eq!(moved.headers()["referrer-policy"], "no-referrer");
            assert!(
                !moved.headers().contains_key("content-security-policy"),
                "no UI document on an alias"
            );
        }
        // A path that looks like another authority stays on the listener's.
        let request = Request::builder()
            .uri("//evil.example/x")
            .header("Host", alias.as_str())
            .body(Full::new(Bytes::new()))?;
        let moved = send(TcpStream::connect(h.address).await?, request).await?;
        assert_eq!(
            moved.headers()["location"],
            format!("http://{canonical}//evil.example/x").as_str()
        );
        // Any other method on a UI path: refused, not redirected, not cached.
        let request = Request::builder()
            .method("POST")
            .uri("/")
            .header("Host", alias.as_str())
            .body(Full::new(Bytes::new()))?;
        let refused = send(TcpStream::connect(h.address).await?, request).await?;
        assert_eq!(refused.status(), StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(refused.headers()["cache-control"], "no-store");
        // The API keeps every loopback alias.
        let request = Request::builder()
            .uri("/api/v1/hello")
            .header("Host", alias.as_str())
            .header("Authorization", h.bearer.as_str())
            .body(Full::new(Bytes::new()))?;
        assert_eq!(
            send(TcpStream::connect(h.address).await?, request)
                .await?
                .status(),
            StatusCode::OK
        );
    }
    let index_body = response.into_body().collect().await?.to_bytes();

    let not_modified = h.tcp("/", &[("If-None-Match", etag.as_str())]).await?;
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(not_modified.headers()["etag"], etag.as_str());
    assert_eq!(not_modified.headers()["cache-control"], "no-cache");
    assert_eq!(not_modified.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        not_modified.headers()["content-security-policy"],
        "default-src 'self'; connect-src 'self'; img-src 'self' blob:; frame-ancestors 'none'"
    );
    assert_eq!(not_modified.headers()["x-frame-options"], "DENY");
    assert_eq!(not_modified.headers()["referrer-policy"], "no-referrer");
    assert!(
        not_modified
            .into_body()
            .collect()
            .await?
            .to_bytes()
            .is_empty()
    );

    let weak_list = format!("W/\"unrelated\", W/{etag}");
    assert_eq!(
        h.tcp("/", &[("If-None-Match", &weak_list)]).await?.status(),
        StatusCode::NOT_MODIFIED
    );
    assert_eq!(
        h.tcp("/", &[("If-None-Match", "*")]).await?.status(),
        StatusCode::NOT_MODIFIED
    );

    let unknown = h.tcp("/p/web", &[]).await?;
    assert_eq!(unknown.status(), StatusCode::OK);
    assert_eq!(unknown.headers()["cache-control"], "no-cache");
    assert_eq!(unknown.into_body().collect().await?.to_bytes(), index_body);

    let missing_asset = h.tcp("/assets/does-not-exist.js", &[]).await?;
    assert_eq!(missing_asset.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        missing_asset.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(missing_asset.headers()["cache-control"], "no-store");
    assert!(
        String::from_utf8_lossy(&missing_asset.into_body().collect().await?.to_bytes())
            .contains("Not Found")
    );

    let head_request = Request::builder()
        .method("HEAD")
        .uri("/")
        .header("Host", h.address.to_string())
        .body(Full::new(Bytes::new()))?;
    let head_response = send(TcpStream::connect(h.address).await?, head_request).await?;
    assert_eq!(head_response.status(), StatusCode::OK);
    assert_eq!(
        head_response.headers()["content-length"],
        index_body.len().to_string()
    );
    assert!(
        head_response
            .into_body()
            .collect()
            .await?
            .to_bytes()
            .is_empty()
    );

    let post_request = Request::builder()
        .method("POST")
        .uri("/")
        .header("Host", h.address.to_string())
        .body(Full::new(Bytes::new()))?;
    let post_response = send(TcpStream::connect(h.address).await?, post_request).await?;
    assert_eq!(post_response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post_response.headers()["allow"], "GET, HEAD");

    let api_missing = h
        .tcp("/api/nope", &[("Authorization", h.bearer.as_str())])
        .await?;
    assert_eq!(api_missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(api_missing.headers()["content-type"], "application/json");
    let api_error: Value =
        serde_json::from_slice(&api_missing.into_body().collect().await?.to_bytes())?;
    assert_eq!(api_error["error"]["code"], "not_found");
    assert_eq!(api_error["error"]["message"], "API route not found");

    if board_ui::is_built() {
        let (path, _) = board_ui::assets()
            .find(|(_, asset)| asset.immutable)
            .expect("built UI includes an immutable asset");
        let url = format!("/{path}");
        let asset = h.tcp(&url, &[]).await?;
        assert_eq!(asset.status(), StatusCode::OK);
        assert_eq!(
            asset.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
    }
    let request = Request::builder()
        .uri("/api/v1/hello")
        .header("Board-Protocol", "3")
        .body(Full::new(Bytes::new()))?;
    let response = h.uds(request).await?;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        h.uds(get("/api/v1/events?protocol=3")?).await?.status(),
        StatusCode::UPGRADE_REQUIRED
    );
    let request = Request::builder()
        .uri("/api/v1/events?protocol=1")
        .header("Board-Protocol", "4")
        .header("last-event-id", "bad")
        .body(Full::new(Bytes::new()))?;
    assert_eq!(h.uds(request).await?.status(), StatusCode::OK);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_rpc_media_type_and_unknown_method() -> TestResult {
    let h = Harness::start().await?;
    for (content_type, body, status) in [
        ("text/plain", "{}", 415),
        ("application/json", "{", 400),
        (
            "application/json",
            r#"{"method":"future_method","params":{}}"#,
            501,
        ),
        (
            "application/json",
            r#"{"method":"create_item","params":{"board":"web","title":""}}"#,
            400,
        ),
    ] {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/rpc")
            .header("Content-Type", content_type)
            .body(Full::new(Bytes::from(body)))?;
        let response = h.uds(request).await?;
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let value: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(value["ok"], false);
    }
    h.finish().await
}

/// What a rejected request's reply must carry: a fixed text, a stable code
/// and `details.reason`, and no part of the rejected input.
enum Refusal {
    /// An RPC, upload or event-stream error envelope, with `details.field`.
    Api(u16, Option<&'static str>),
    /// An unknown RPC method: `unsupported`, 501.
    Method,
    /// An MCP tool execution error, with `details.field`.
    Tool(Option<&'static str>),
    /// An MCP JSON-RPC `-32602` error, with `data.field`.
    JsonRpc(Option<&'static str>),
    /// An MCP JSON-RPC `-32601` error for an undecodable tool call.
    Protocol,
    /// A tokenless call on TCP: 401 before any decode.
    Unauthorized,
}

/// Every surface that decodes a request answers a rejected body, header,
/// query or argument with the fixed reply, which holds no part of the input.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decode_errors_hold_no_part_of_the_input() -> TestResult {
    // Attachments on, for the upload rows; MCP and MCP Events on.
    let h = Box::pin(Harness::start_inner(
        Some(1024),
        None,
        "127.0.0.1:0",
        McpMode::Events,
    ))
    .await?;
    let item = create_item(&h, "web").await?;
    // Built at run time: no reply may repeat any of it.
    let marker = format!("decode-marker-{}", std::process::id());
    let token = guard_token("plain");
    let rpc = |tcp: bool, body: String| -> TestResult<(bool, Request<Full<Bytes>>)> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/v1/rpc")
            .header("Content-Type", "application/json");
        builder = if tcp {
            builder.header("Host", h.address.to_string())
        } else {
            builder.header("Host", "localhost")
        };
        Ok((tcp, builder.body(Full::new(Bytes::from(body)))?))
    };
    let upload = |headers: &[(&str, &str)]| -> TestResult<(bool, Request<Full<Bytes>>)> {
        let mut builder = Request::builder()
            .method("PUT")
            .uri("/api/v1/attachments")
            .header("Host", "localhost")
            .header("Content-Length", "1");
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        for (name, value) in [
            ("X-Board-Attachment-Name", "note.txt"),
            ("Content-Type", "text/plain"),
        ] {
            if !headers.iter().any(|(given, _)| *given == name) {
                builder = builder.header(name, value);
            }
        }
        Ok((false, builder.body(Full::new(Bytes::from_static(b"x")))?))
    };
    // Params of the wrong type.
    let create = |params: &str| json!({"method":"create_item","params":params}).to_string();
    let bad_item = format!("{marker}#!");
    let bad_key = format!("{marker} !");
    let bad_owner = format!("{marker}!!");
    let bad_escape = format!("{marker}%zz");
    let bad_utf8 = format!("{marker}%FF");
    let mut non_ascii = marker.as_bytes().to_vec();
    non_ascii.push(0xff);
    let mut upload_non_ascii = upload(&[("X-Board-Item", &item)])?;
    upload_non_ascii.1.headers_mut().insert(
        "x-board-attachment-name",
        http::HeaderValue::from_bytes(&non_ascii)?,
    );
    let mut http_rows = vec![
        (
            "rpc syntax",
            rpc(
                false,
                format!(r#"{{"method":"create_board","params":{{"slug":"{marker}"#),
            )?,
            Refusal::Api(400, None),
        ),
        (
            "rpc value",
            rpc(false, create(&marker))?,
            Refusal::Api(400, None),
        ),
        (
            "rpc token",
            rpc(false, create(&token))?,
            Refusal::Api(400, None),
        ),
        (
            "rpc tokenless tcp",
            rpc(true, create(&marker))?,
            Refusal::Unauthorized,
        ),
        (
            "rpc method",
            rpc(false, json!({"method":marker,"params":{}}).to_string())?,
            Refusal::Method,
        ),
        (
            "upload missing item",
            upload(&[])?,
            Refusal::Api(400, Some("X-Board-Item")),
        ),
        (
            "upload duplicate item",
            upload(&[("X-Board-Item", &item), ("X-Board-Item", &marker)])?,
            Refusal::Api(400, Some("X-Board-Item")),
        ),
        (
            "upload non-ASCII name",
            upload_non_ascii,
            Refusal::Api(400, Some("X-Board-Attachment-Name")),
        ),
        (
            "upload item",
            upload(&[("X-Board-Item", &bad_item)])?,
            Refusal::Api(400, Some("X-Board-Item")),
        ),
        (
            "upload comment",
            upload(&[("X-Board-Item", &item), ("X-Board-Comment", &marker)])?,
            Refusal::Api(400, Some("X-Board-Comment")),
        ),
        (
            "upload key",
            upload(&[
                ("X-Board-Item", &item),
                ("X-Board-Idempotency-Key", &bad_key),
            ])?,
            Refusal::Api(400, Some("X-Board-Idempotency-Key")),
        ),
        (
            "upload owner",
            upload(&[("X-Board-Item", &item), ("X-Board-If-Owner", &bad_owner)])?,
            Refusal::Api(400, Some("X-Board-If-Owner")),
        ),
        (
            "upload type",
            upload(&[("X-Board-Item", &item), ("Content-Type", &marker)])?,
            Refusal::Api(400, Some("Content-Type")),
        ),
        (
            "upload duplicate type",
            upload(&[
                ("X-Board-Item", &item),
                ("Content-Type", "text/plain"),
                ("Content-Type", "text/html"),
            ])?,
            Refusal::Api(400, Some("Content-Type")),
        ),
        (
            "upload type without subtype",
            upload(&[("X-Board-Item", &item), ("Content-Type", &token)])?,
            Refusal::Api(400, Some("Content-Type")),
        ),
        (
            "upload name escape",
            upload(&[
                ("X-Board-Item", &item),
                ("X-Board-Attachment-Name", &bad_escape),
            ])?,
            Refusal::Api(400, Some("X-Board-Attachment-Name")),
        ),
        (
            "upload name utf8",
            upload(&[
                ("X-Board-Item", &item),
                ("X-Board-Attachment-Name", &bad_utf8),
            ])?,
            Refusal::Api(400, Some("X-Board-Attachment-Name")),
        ),
        (
            "inbox query",
            (
                false,
                get(&format!("/api/v1/inbox/events?after={bad_escape}"))?,
            ),
            Refusal::Api(400, None),
        ),
        (
            "events query escape",
            (false, get(&format!("/api/v1/events?after={bad_escape}"))?),
            Refusal::Api(400, None),
        ),
        (
            "events query utf8",
            (false, get(&format!("/api/v1/events?after={bad_utf8}"))?),
            Refusal::Api(400, None),
        ),
        (
            "events protocol query utf8",
            (
                false,
                get(&format!("/api/v1/events?protocol=%{:02X}", u8::MAX))?,
            ),
            Refusal::Api(400, None),
        ),
    ];
    for (param, value) in [
        ("board", format!("{marker}!")),
        ("item", format!("{marker}%23x")),
    ] {
        http_rows.push((
            if param == "board" {
                "events board"
            } else {
                "events item"
            },
            (
                false,
                get(&format!("/api/v1/events?{param}={value}&protocol=4"))?,
            ),
            Refusal::Api(400, Some(if param == "board" { "board" } else { "item" })),
        ));
    }
    for (label, id) in [("download id", &marker), ("download id utf8", &bad_utf8)] {
        http_rows.push((
            label,
            (false, get(&format!("/api/v1/attachments/{id}/content"))?),
            Refusal::Api(400, Some("id")),
        ));
    }
    let mut replies = Vec::new();
    for (label, (tcp, request), refusal) in http_rows {
        let response = if tcp {
            send(TcpStream::connect(h.address).await?, request).await?
        } else {
            h.uds(request).await?
        };
        let status = response.status().as_u16();
        let bytes = if response.headers().get(http::header::CONTENT_TYPE)
            == Some(&http::HeaderValue::from_static("text/event-stream"))
        {
            Bytes::new()
        } else {
            response.into_body().collect().await?.to_bytes()
        };
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        replies.push((label, status, bytes, body, refusal));
    }
    let mut stream = TcpStream::connect(h.address).await?;
    let raw = format!(
        "PUT /api/v1/attachments HTTP/1.1\r\nHost: {}\r\nAuthorization: {}\r\n\
         X-Board-Item: {item}\r\nX-Board-Attachment-Name: note.txt\r\n\
         Content-Type: text/plain\r\nContent-Length: {marker}\r\nConnection: close\r\n\r\n",
        h.address, h.bearer,
    );
    tokio::io::AsyncWriteExt::write_all(&mut stream, raw.as_bytes()).await?;
    let mut reply = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut reply).await?;
    let reply = String::from_utf8_lossy(&reply);
    let (headers, body) = reply
        .split_once("\r\n\r\n")
        .ok_or("HTTP/1 content length: complete headers: false")?;
    assert!(
        headers.starts_with("HTTP/1.1 400 "),
        "HTTP/1 content length: status 400: false"
    );
    assert!(
        !headers.to_ascii_lowercase().contains("application/json")
            && serde_json::from_str::<Value>(body).is_err(),
        "HTTP/1 content length: JSON envelope absent: false"
    );
    let mut stream = TcpStream::connect(h.address).await?;
    let raw = format!(
        "GET /api/v1/events?after={bad_escape} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        h.address,
    );
    tokio::io::AsyncWriteExt::write_all(&mut stream, raw.as_bytes()).await?;
    let mut reply = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut reply).await?;
    assert!(
        reply.starts_with(b"HTTP/1.1 401 "),
        "events query without a token: status 401: false"
    );
    let tool = |arguments: Value| mcp_call(1, "board_item_create", &arguments);
    let poll = |params: Value| mcp_events(1, "events/poll", &params);
    let malformed_call = |arguments: &str| {
        json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"board_item_create","arguments":arguments}})
    };
    for (label, message, refusal) in [
        (
            "mcp value",
            tool(json!({"board":"web","kind":"task","title":"t","fields":marker})),
            Refusal::Tool(Some("fields")),
        ),
        (
            "mcp token",
            tool(json!({"board":"web","kind":"task","title":"t","fields":token})),
            Refusal::Tool(Some("fields")),
        ),
        (
            "mcp unknown argument",
            tool(json!({"board":"web","kind":"task","title":"t",marker.as_str():1})),
            Refusal::Tool(None),
        ),
        (
            "mcp missing required argument",
            mcp_call(
                1,
                "board_item_query",
                &json!({"all_boards":true,marker.as_str():1}),
            ),
            Refusal::Tool(Some("filter")),
        ),
        (
            "mcp missing title",
            tool(json!({"board":"web","kind":"task"})),
            Refusal::Tool(Some("title")),
        ),
        (
            "mcp missing link target",
            tool(json!({"board":"web","kind":"task","title":"t","links":[{"kind":"url"}]})),
            Refusal::Tool(Some("links[0].target")),
        ),
        (
            "mcp map key",
            tool(json!({"board":"web","kind":"task","title":"t","fields":{marker.as_str():1}})),
            Refusal::Tool(Some("fields")),
        ),
        (
            "mcp idempotency key",
            tool(json!({"board":"web","kind":"task","title":"t","idempotency_key":bad_key})),
            Refusal::Tool(Some("idempotency_key")),
        ),
        (
            "mcp position variant type",
            mcp_call(
                1,
                "board_item_move",
                &json!({"item":item,"to":{"status":"Queued","position":{"before":[marker]}}}),
            ),
            Refusal::Tool(Some("to.position.before")),
        ),
        (
            "events arguments",
            poll(json!({"name":"fleet_board.board_event","arguments":{"boards":marker}})),
            Refusal::JsonRpc(Some("boards")),
        ),
        (
            "events params",
            poll(json!({"name":"fleet_board.board_event","maxEvents":marker})),
            Refusal::JsonRpc(Some("maxEvents")),
        ),
        (
            "mcp call params",
            malformed_call(&marker),
            Refusal::Protocol,
        ),
        ("mcp call token", malformed_call(&token), Refusal::Protocol),
    ] {
        let reply = h.mcp(true, Some(&h.token), &message).await?;
        replies.push((
            label,
            reply.status.as_u16(),
            reply.bytes,
            reply.body,
            refusal,
        ));
    }
    for (label, path, field) in [
        (
            "mcp duplicate toolsets",
            format!("/mcp?toolsets=core&toolsets={marker}"),
            Some("toolsets"),
        ),
        (
            "mcp encoded duplicate toolsets",
            format!("/mcp?toolsets=core&%74oolsets={marker}"),
            Some("toolsets"),
        ),
        (
            "mcp invalid toolsets",
            format!("/mcp?toolsets=core,{marker}"),
            Some("toolsets"),
        ),
        (
            "mcp toolsets query key utf8",
            format!("/mcp?{bad_utf8}=1"),
            None,
        ),
    ] {
        let reply = h
            .mcp_send(McpRequest {
                path: &path,
                token: Some(&h.token),
                message: Some(&mcp_list(1)),
                ..McpRequest::default()
            })
            .await?;
        replies.push((
            label,
            reply.status.as_u16(),
            reply.bytes,
            reply.body,
            Refusal::Api(400, field),
        ));
    }
    let fixed_message =
        "the request does not match the method's schema; compare it with the schema";
    let token_body = &GUARD_BODY.as_bytes()[..20];
    // Every row runs; a failure names each wrong row and check, never a body.
    let mut wrong = Vec::new();
    for (label, status, bytes, body, refusal) in replies {
        if label == "mcp encoded duplicate toolsets"
            && bytes.windows(b"core".len()).any(|part| part == b"core")
        {
            wrong.push(format!("{label}: holds the first value"));
        }
        if bytes
            .windows(marker.len())
            .any(|part| part == marker.as_bytes())
        {
            wrong.push(format!("{label}: holds the marker"));
        }
        if bytes
            .windows(token_body.len())
            .any(|part| part.eq_ignore_ascii_case(token_body))
        {
            wrong.push(format!("{label}: holds the token body"));
        }
        let (code, error, details, field) = match refusal {
            Refusal::Api(want, field) => {
                if status != want {
                    wrong.push(format!("{label}: status {status}"));
                }
                (
                    body["error"]["code"] == "invalid_request",
                    &body["error"],
                    &body["error"]["details"],
                    field,
                )
            }
            Refusal::Method => {
                if status != 501 || body["error"]["code"] != "unsupported" {
                    wrong.push(format!("{label}: status {status}"));
                }
                if body["error"]["message"] != "unsupported method" {
                    wrong.push(format!("{label}: message"));
                }
                continue;
            }
            Refusal::Protocol => {
                if status != 200 {
                    wrong.push(format!("{label}: status {status}"));
                }
                if body["jsonrpc"] != "2.0"
                    || body["id"] != 1
                    || body.get("result").is_some()
                    || body["error"]["code"] != -32601
                    || !body["error"]["message"].is_string()
                {
                    wrong.push(format!("{label}: JSON-RPC error"));
                }
                continue;
            }
            Refusal::Unauthorized => {
                if status != 401 || body["error"]["code"] != "unauthorized" {
                    wrong.push(format!("{label}: status {status}"));
                }
                continue;
            }
            Refusal::Tool(field) => {
                let error = &body["result"]["structuredContent"]["error"];
                (
                    body["result"]["isError"] == true && error["code"] == "invalid_request",
                    error,
                    &error["details"],
                    field,
                )
            }
            Refusal::JsonRpc(field) => (
                body["error"]["code"] == -32602,
                &body["error"],
                &body["error"]["data"],
                field,
            ),
        };
        if !code {
            wrong.push(format!("{label}: code"));
        }
        if error["message"] != fixed_message {
            wrong.push(format!("{label}: message"));
        }
        if details["reason"] != "malformed_request" {
            wrong.push(format!("{label}: reason"));
        }
        let field_matches = match field {
            Some(name) => details.get("field") == Some(&Value::from(name)),
            None => details.get("field").is_none(),
        };
        if !field_matches {
            wrong.push(format!("{label}: field"));
        }
    }
    assert!(wrong.is_empty(), "wrong rows: {wrong:?}");
    h.finish().await
}

/// A hosted token on the Unix socket must pass the hosted release check to
/// call `shutdown`. TCP is refused in all modes; a credential revoked at
/// the release guard is refused without triggering shutdown; local admin is
/// unaffected by hosted mode.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unix_shutdown_requires_valid_credential() -> TestResult {
    let shutdown_rpc = || json!({"method": "shutdown", "params": {}});
    // TCP is refused in hosted mode with a forbidden error body.
    {
        let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
        assert!(
            h.board.store().admin_grants_only(),
            "harness must be hosted"
        );
        let (status, body) = h.rpc_as(true, Some(&h.token), shutdown_rpc()).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "hosted TCP shutdown must be refused"
        );
        assert_eq!(body["error"]["code"], "forbidden");
        assert!(body.get("result").is_none());
        assert!(!*h.board.shutdown_receiver().borrow());
        h.finish().await?;
    }
    // A hosted credential revoked after authentication while held at the
    // release guard is refused with 401 and does not trigger shutdown.
    {
        let (gate, _queued) = board_http::test_support::EgressGate::new();
        gate.open();
        let h = Harness::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::Off,
            Some(Arc::clone(&gate)),
            true,
        )
        .await?;
        assert!(
            h.board.store().admin_grants_only(),
            "harness must be hosted"
        );
        let (held, release) = gate.hold_next_guard();
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(10), held).await??;
            h.fixture_admin(json!({"method": "disable_agent", "params": {"agent": "test-agent"}}))
                .await?;
            let _ = release.send(());
            TestResult::Ok(())
        };
        let (reply, revoked) =
            tokio::join!(h.rpc_as(false, Some(&h.token), shutdown_rpc()), revoke);
        revoked?;
        let (status, body) = reply?;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "release-time revoked hosted credential must be refused"
        );
        assert_eq!(body["error"]["code"], "unauthorized");
        assert!(body.get("result").is_none());
        assert!(
            !*h.board.shutdown_receiver().borrow(),
            "refused shutdown must not arm shutdown_receiver"
        );
        // Confirm the server stays up and serves subsequent requests.
        let (probe_status, probe_body) = h
            .rpc_as(
                false,
                None,
                json!({"method": "daemon_status", "params": {}}),
            )
            .await?;
        assert_eq!(probe_status, StatusCode::OK);
        assert_eq!(probe_body["ok"], true);
        h.finish().await?;
    }
    // A valid hosted credential on the Unix socket succeeds and triggers shutdown.
    {
        let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
        assert!(
            h.board.store().admin_grants_only(),
            "harness must be hosted"
        );
        let (status, ack) = h.rpc_as(false, Some(&h.token), shutdown_rpc()).await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "hosted Unix socket shutdown must succeed"
        );
        assert_eq!(ack, json!({"ok": true, "result": {}}));
        tokio::time::timeout(Duration::from_secs(5), h.server).await???;
    }
    // Local admin on the Unix socket is unaffected by hosted mode.
    {
        let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
        let (status, ack) = h.rpc_as(false, None, shutdown_rpc()).await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "local admin Unix socket shutdown must succeed"
        );
        assert_eq!(ack, json!({"ok": true, "result": {}}));
        tokio::time::timeout(Duration::from_secs(5), h.server).await???;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_replay_live_resume_reset_and_shutdown() -> TestResult {
    let h = Harness::start().await?;
    let (_, board) = h
        .rpc(json!({"method":"create_board","params":{"slug":"web"}}))
        .await?;
    let cursor = board["result"]["cursor"].as_str().ok_or("missing cursor")?;
    let (_, created) = h
        .rpc(json!({"method":"create_item","params":{"kind":"task","board":"web","title":"one"}}))
        .await?;
    let path = "/api/v1/events?after=invalid&board=web&board=web&item=web%231&protocol=4";
    let request = Request::builder()
        .uri(path)
        .header("Last-Event-ID", cursor)
        .body(Full::new(Bytes::new()))?;
    let response = h.uds(request).await?;
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = response.into_body();
    let mut parser = SseParser::new();
    let message = next_message(&mut body, &mut parser).await?;
    assert_eq!(message.event.as_deref(), Some("item_created"));
    assert_eq!(message.id.as_deref(), created["result"]["cursor"].as_str());
    let envelope: EventEnvelope = serde_json::from_str(&message.data)?;
    assert_eq!(envelope.kind, "item_created");
    let (_, moved) = h
        .rpc(json!({"method":"move_item","params":{"item":"web#1","to":{"status":"Queued"}}}))
        .await?;
    let message = next_message(&mut body, &mut parser).await?;
    assert_eq!(message.event.as_deref(), Some("item_moved"));
    assert_eq!(message.id.as_deref(), moved["result"]["cursor"].as_str());
    let moved_event: EventEnvelope = serde_json::from_str(&message.data)?;
    assert_eq!(moved_event.kind, "item_moved");
    let status_change = moved_event.data["changes"]
        .as_array()
        .and_then(|changes| changes.iter().find(|change| change["field"] == "status"))
        .ok_or("missing status snapshot change")?;
    assert_eq!(status_change["from"]["name"], "Backlog");
    assert_eq!(status_change["to"]["name"], "Queued");
    drop(body);
    for bad in [
        "bad-cursor".to_owned(),
        format!("{}.999999.00000000", envelope.cursor.store_id),
    ] {
        let mut body = h
            .uds(get(&format!("/api/v1/events?after={bad}"))?)
            .await?
            .into_body();
        let mut parser = SseParser::new();
        let message = next_message(&mut body, &mut parser).await?;
        assert_eq!(message.event.as_deref(), Some("reset"));
        let reset: Value = serde_json::from_str(&message.data)?;
        assert_eq!(reset["reason"], "snapshot_required");
        assert!(
            tokio::time::timeout(Duration::from_secs(2), body.collect())
                .await?
                .is_ok()
        );
    }
    // An idle stream must close during graceful shutdown so it cannot hold
    // the server's response drain open forever.
    let response = h.uds(get("/api/v1/events")?).await?;
    let idle = tokio::spawn(async move { response.into_body().collect().await });
    let (status, ack) = h.rpc(json!({"method":"shutdown","params":{}})).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ack, json!({"ok":true,"result":{}}));
    tokio::time::timeout(Duration::from_secs(5), idle).await???;
    h.finish().await
}

async fn event_test_boards(h: &Harness, slugs: &[&str]) -> TestResult<String> {
    let (status, registration) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"event-reader"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let token = registration["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    for &slug in slugs {
        h.create_fixture_board(slug).await?;
        if slug != "hidden" {
            let (status, _) = h
                .rpc_as(
                    false,
                    None,
                    json!({"method":"add_member","params":{"board":slug,"agent":"event-reader"}}),
                )
                .await?;
            assert_eq!(status, StatusCode::OK);
        }
    }
    Ok(token.to_owned())
}

async fn event_test_write(h: &Harness, slug: &str) -> TestResult<String> {
    let (status, result) = h.rpc(json!({"method":"create_item","params":{"kind":"task","board":slug,"title":"Event test item"}})).await?;
    assert_eq!(status, StatusCode::OK);
    Ok(result["result"]["cursor"]
        .as_str()
        .ok_or("missing cursor")?
        .to_owned())
}

async fn assert_event_reset(body: &mut Incoming) -> TestResult<board_core::Cursor> {
    let message = next_message(body, &mut SseParser::new()).await?;
    assert_eq!(message.event.as_deref(), Some("reset"));
    assert_eq!(message.id, None);
    let data: Value = serde_json::from_str(&message.data)?;
    let cursor: board_core::Cursor = serde_json::from_value(data["cursor"].clone())?;
    assert_eq!(data, json!({"reason":"snapshot_required","cursor":cursor}));
    assert!(
        tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await?
            .is_none()
    );
    Ok(cursor)
}

#[tokio::test]
async fn local_sse_selector_order_limits_and_item_deduplication() -> TestResult {
    use board_store_sqlite::test_support::{
        AuthAction, AuthContext, Authorization, on_every_reader,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    let h = Harness::start().await?;
    let first = create_item(&h, "select").await?;
    event_test_write(&h, "select").await?;
    let probe = Arc::new((AtomicBool::new(false), AtomicUsize::new(0)));
    let observer = probe.clone();
    on_every_reader(&h.sqlite, move |conn| {
        let observer = observer.clone();
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name,
                column_name,
            } = ctx.action
            {
                match (table_name, column_name) {
                    ("events", _) if observer.0.load(Relaxed) => return Authorization::Deny,
                    ("items", "id") => {
                        observer.1.fetch_add(1, Relaxed);
                    }
                    _ => {}
                }
            }
            Authorization::Allow
        }))
        .map_err(|error| board_store::StoreError::Internal(error.to_string()))
    })
    .await?;
    let path = format!(
        "/api/v1/events?item=select%231&item=select%232&item=SELECT%231&after={}.0.0",
        h.board.store().store_id()
    );
    let reply = h.uds(get(&path)?).await?;
    let message = next_message(&mut reply.into_body(), &mut SseParser::new()).await?;
    assert_eq!(serde_json::from_str::<Value>(&message.data)?["item"], first);
    assert_eq!(probe.1.load(Relaxed), 2);

    let malformed = h.uds(get("/api/v1/events?item=&board=missing")?).await?;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    let error: Value = serde_json::from_slice(&malformed.into_body().collect().await?.to_bytes())?;
    assert_eq!(error["error"]["code"], "invalid_request");
    assert_eq!(error["error"]["details"]["field"], "item");
    let missing = h
        .uds(get("/api/v1/events?item=select%23999&board=")?)
        .await?;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    let error: Value = serde_json::from_slice(&missing.into_body().collect().await?.to_bytes())?;
    assert_eq!(error["error"]["code"], "not_found");
    assert_eq!(error["error"]["message"], "item not found");

    probe.0.store(true, Relaxed);
    for selector in ["board=select&", "item=select%231&"] {
        let path = format!("/api/v1/events?{}", selector.repeat(201));
        let reply = h.uds(get(&path)?).await?;
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST, "{selector}");
        let body: Value = serde_json::from_slice(&reply.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["error"]["code"], "invalid_request");
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_authorize_boards_before_items() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let after = h.board.store().head().await?;
    let expected = json!({"code":"not_found","message":"board not found","retryable":false});
    for (boards, expected) in [
        (vec!["GRANTED", "granted"], StatusCode::OK),
        (vec!["missing"; 201], StatusCode::BAD_REQUEST),
    ] {
        let path = format!("/api/v1/events?board={}", boards.join("&board="));
        assert_eq!(h.tcp(&path, &auth).await?.status(), expected);
        let (status, reply) = h
            .rpc_as(
                true,
                Some(&token),
                json!({
                    "method":"events_after","params":{"after":after,"boards":boards}
                }),
            )
            .await?;
        assert_eq!(status, expected);
        if expected == StatusCode::BAD_REQUEST {
            assert_eq!(reply["error"]["code"], "invalid_request");
        }
    }
    for board in ["hidden", "missing"] {
        let malformed = h
            .tcp(&format!("/api/v1/events?board={board}&board="), &auth)
            .await?;
        assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
        let reply: Value =
            serde_json::from_slice(&malformed.into_body().collect().await?.to_bytes())?;
        assert_eq!(reply["error"]["details"]["field"], "board");
        let response = h
            .tcp(
                &format!("/api/v1/events?item=granted%23999&board=granted&board={board}"),
                &auth,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let reply: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(reply["error"], expected);
        let (status, reply) = h
            .rpc_as(
                true,
                Some(&token),
                json!({
                    "method":"events_after",
                    "params":{"after":after,"boards":["granted",board],"item":"granted#999"}
                }),
            )
            .await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(reply["error"], expected);
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_partial_move_resets_live_and_replay() -> TestResult {
    let (gate, mut queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::Off,
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    event_test_write(&h, "granted").await?;
    let snapshot = h
        .rpc(json!({"method":"get_item","params":{"item":"granted#1"}}))
        .await?
        .1;
    let item_id = snapshot["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?;
    let path = format!("/api/v1/events?board=granted&item={item_id}");
    for (round, destination) in ["hidden", "granted"].into_iter().enumerate() {
        let after = h.board.store().head().await?;
        let response = h.tcp(&path, &auth).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut live = response.into_body();
        let (status, moved) = h
            .rpc(json!({"method":"move_item_board","params":{"item":item_id,"to_board":destination}}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let moved: board_core::Cursor = serde_json::from_value(moved["result"]["cursor"].clone())?;
        if round == 0 {
            // The held egress decides the frame after a later withheld write.
            tokio::time::timeout(Duration::from_secs(5), queued.recv())
                .await?
                .ok_or("the move was not queued")?;
        }
        event_test_write(&h, "hidden").await?;
        let head = h.board.store().head().await?;
        gate.open();
        let reset = assert_event_reset(&mut live).await?;
        if round == 0 {
            assert_eq!(
                reset, head,
                "a live reset names the head, not the withheld event"
            );
        }
        assert!(reset.seq >= moved.seq);
        let mut replay = h
            .tcp(&format!("{path}&after={after}"), &auth)
            .await?
            .into_body();
        let reset = assert_event_reset(&mut replay).await?;
        assert_eq!(
            reset, head,
            "a replay reset names the head, not the withheld event"
        );
        assert_ne!(reset, moved);
        let (status, page) = h.rpc_as(true, Some(&token), json!({
            "method":"events_after", "params":{"after":after,"boards":["granted"],"item":item_id}
        })).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["result"]["snapshot_required"], true);
        assert_eq!(page["result"]["events"], json!([]));
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_activity_filters_validate_limits_before_resolution_and_work() -> TestResult {
    use board_store_sqlite::test_support::{move_watch_calls, set_query_probe};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let harness =
        Harness::start_gated(None, None, "127.0.0.1:0", McpMode::On(None), None, true).await?;
    let reader = event_test_boards(&harness, &["granted", "hidden"]).await?;
    let watch_before = move_watch_calls(&harness.sqlite);
    let queries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&queries);
    set_query_probe(
        &harness.sqlite,
        Some(Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
        })),
    );
    let over_boards: Vec<&str> = vec!["missing-board"; 201];
    let over_projects: Vec<&str> = vec!["missing-project#1"; 51];
    for params in [
        json!({"board":"missing-board","boards":over_boards}),
        json!({"item":"missing-item#1","projects":over_projects}),
        json!({"board":"missing-board","limit":501}),
    ] {
        let (status, reply) = harness
            .rpc_as(
                true,
                Some(&reader),
                json!({"method":"activity","params":params}),
            )
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "params={params}");
        assert_eq!(reply["error"]["code"], "invalid_request");
        assert_eq!(
            queries.load(Ordering::SeqCst),
            0,
            "over-limit activity request ran a query before validation"
        );
    }
    assert_eq!(
        move_watch_calls(&harness.sqlite),
        watch_before,
        "over-limit activity request registered a move watch before validation"
    );
    set_query_probe(&harness.sqlite, None);
    for params in [
        json!({"board":"granted","kind":"project","title":"Project"}),
        json!({"board":"granted","kind":"task","title":"Task","project":"granted#1"}),
        json!({"board":"hidden","kind":"task","title":"Hidden task"}),
    ] {
        harness
            .fixture_ok(None, json!({"method":"create_item","params":params}))
            .await?;
    }
    // Ungranted board in filter_boards returns 404 (not_found).
    let (status, reply) = harness
        .rpc_as(
            true,
            Some(&reader),
            json!({"method":"activity","params":{"all_boards":true,"boards":["hidden"]}}),
        )
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(reply["error"]["code"], "not_found");

    // Unknown source returns 200 with empty items and start cursor.
    let (status, reply) = harness
        .rpc_as(
            true,
            Some(&reader),
            json!({"method":"activity","params":{"all_boards":true,"source":"no-such-agent"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(reply["result"]["items"], json!([]));

    // All-boards and filtered hosted reads work over HTTP and MCP, and never
    // return events from the ungranted board.
    let granted_id = harness
        .rpc_as(
            true,
            Some(&reader),
            json!({"method":"get_board","params":{"board":"granted"}}),
        )
        .await?
        .1["result"]["board"]["id"]
        .as_str()
        .ok_or("granted board id")?
        .to_owned();
    for params in [
        json!({"all_boards":true}),
        json!({"all_boards":true,"boards":["granted"]}),
        json!({"all_boards":true,"projects":["granted#1"]}),
    ] {
        let (status, reply) = harness
            .rpc_as(
                true,
                Some(&reader),
                json!({"method":"activity","params":params}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "params={params}");
        let items = reply["result"]["items"].as_array().ok_or("items array")?;
        assert!(!items.is_empty(), "expected granted events for {params}");
        assert!(
            items.iter().all(|e| e["board"] == granted_id),
            "leaked non-granted event for {params}"
        );
        let tool = harness
            .mcp_send(McpRequest {
                path: "/mcp?toolsets=all",
                token: Some(&reader),
                message: Some(&mcp_call(1, "board_activity", &params)),
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(tool.status, StatusCode::OK, "MCP activity call failed");
        assert!(tool.body.get("error").is_none(), "MCP error: {}", tool.body);
    }
    // At-limit distinct board (200) and distinct project (50) counts
    // pass size validation and return 200.
    let mut at_boards: Vec<String> = vec!["granted".to_owned()];
    for idx in 1..200 {
        let slug = format!("cap-brd-{idx:03}");
        harness.create_fixture_board(&slug).await?;
        let (status, _) = harness
            .rpc_as(
                false,
                None,
                json!({"method":"add_member","params":{"board":slug,"agent":"event-reader"}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        at_boards.push(slug);
    }
    let mut at_projects: Vec<String> = vec!["granted#1".to_owned()];
    for idx in 1..50 {
        let (_, created) = harness
            .rpc(json!({"method":"create_item","params":{
                "board":"granted","kind":"project","title":format!("CapProj {idx}")
            }}))
            .await?;
        let num = created["result"]["item"]["number"]
            .as_u64()
            .ok_or("project number")?;
        at_projects.push(format!("granted#{num}"));
    }
    for (scope, params) in [
        ("boards", json!({"all_boards":true,"boards":at_boards})),
        (
            "projects",
            json!({"all_boards":true,"projects":at_projects}),
        ),
    ] {
        let (status, _) = harness
            .rpc_as(
                true,
                Some(&reader),
                json!({"method":"activity","params":params}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "at-limit {scope} must succeed");
    }
    for mut params in [
        json!({"board":"granted","since":0,"limit":1}),
        json!({"project":"granted#1","kinds":["edits"],"limit":1}),
        json!({"item":"granted#2","kinds":["edits"],"limit":1}),
    ] {
        let read = |params| {
            harness.rpc_as(
                true,
                Some(&reader),
                json!({"method":"activity","params":params}),
            )
        };
        let (status, reply) = read(params.clone()).await?;
        assert_eq!(status, StatusCode::OK);
        assert!(reply["result"]["items"].is_array());
        if params.get("board").is_some() {
            params["after"] = reply["result"]["next"]
                .as_str()
                .ok_or("activity next")?
                .into();
            assert_eq!(read(params).await?.0, StatusCode::OK);
        }
    }
    let announces = |host: &Harness| {
        host.board
            .manifest()
            .features
            .iter()
            .any(|feature| feature == "activity.filters")
    };
    assert!(announces(&harness));
    let local = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, false).await?;
    assert!(announces(&local));
    local.finish().await?;
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_history_pages_only_count_granted_events() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    event_test_write(&h, "hidden").await?;
    assert_eq!(
        h.rpc(
            json!({"method":"update_item","params":{"item":"hidden#1","title":"Private history"}})
        )
        .await?
        .0,
        StatusCode::OK
    );
    assert_eq!(
        h.rpc(
            json!({"method":"move_item_board","params":{"item":"hidden#1","to_board":"granted"}})
        )
        .await?
        .0,
        StatusCode::OK
    );
    for title in ["First visible update", "Second visible update"] {
        assert_eq!(
            h.rpc(json!({"method":"update_item","params":{"item":"granted#1","title":title}}))
                .await?
                .0,
            StatusCode::OK
        );
    }
    for (method, newest_first) in [
        ("item_history", false),
        ("item_history", true),
        ("activity", true),
    ] {
        let mut params = json!({"item":"granted#1","limit":1});
        if method == "item_history" {
            params["newest_first"] = json!(newest_first);
        }
        let (status, first) = h
            .rpc_as(true, Some(&token), json!({"method":method,"params":params}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let first = &first["result"];
        assert!(first["next"].is_string());
        let titles = if newest_first {
            ["Second visible update", "First visible update"]
        } else {
            ["First visible update", "Second visible update"]
        };
        assert_eq!(first["items"][0]["data"]["item"]["title"], titles[0]);
        params["after"] = first["next"].clone();
        let (status, last) = h
            .rpc_as(true, Some(&token), json!({"method":method,"params":params}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            last["result"]["items"][0]["data"]["item"]["title"],
            titles[1]
        );
        assert!(
            last["result"]["next"].is_null(),
            "a withheld row cannot extend the page walk"
        );
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_reset_for_hidden_links() -> TestResult {
    assert_hosted_board_event_reset(
        json!({"method":"mark_duplicate","params":{"item":"granted#1","of":"hidden#1"}}),
        "duplicate_of",
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_keep_updates_without_historical_dependency_counts() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    event_test_write(&h, "hidden").await?;
    event_test_write(&h, "granted").await?;
    assert_eq!(
        h.rpc(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["hidden#1"]
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let (_, snapshot) = h
        .rpc_as(
            true,
            Some(&token),
            json!({
                "method":"get_item","params":{"item":"granted#1"}
            }),
        )
        .await?;
    let version = &snapshot["result"]["item"]["version"];
    assert!(version.is_number());
    let after = h.board.store().head().await?;
    let path = "/api/v1/events?board=granted&item=granted%231";
    let mut live = h.tcp(path, &auth).await?.into_body();
    assert_eq!(
        h.rpc(json!({"method":"move_item","params":{"item":"hidden#1","to":{"status":"Done"}}}))
            .await?
            .0,
        StatusCode::OK
    );
    let (status, recount) = h
        .rpc_as(
            true,
            Some(&token),
            json!({
                "method":"events_after","params":{"after":after,"boards":["granted"],"limit":1}
            }),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(recount["result"]["cursor"], json!(after));
    assert_eq!(recount["result"]["has_more"], false);
    assert_eq!(recount["result"]["events"], json!([]));
    assert_eq!(
        h.rpc_as(
            true,
            Some(&token),
            json!({"method":"update_item","params":{
                "item":"granted#1","title":"Renamed","if_version":version
            }})
        )
        .await?
        .0,
        StatusCode::OK
    );
    let store = h.board.store();
    let raw = store
        .events_after(&after, &EventFilter::default(), 20)
        .await?;
    assert!(raw.iter().any(
        |event| EventEnvelope::from_event(store.store_id(), event).data["item"]["dep_count"] == 1
    ));
    assert!(raw.iter().any(|event| matches!(&event.body, board_core::EventBody::ItemUpdated { fields, .. } if fields == &["open_deps"])));
    let mut replay = h
        .tcp(&format!("{path}&after={after}"), &auth)
        .await?
        .into_body();
    let assert_update = |data: &Value| {
        assert_eq!(data["kind"], "item_updated");
        assert_eq!(data["data"]["item"]["title"], "Renamed");
        assert_eq!(data["data"]["dependency_counts_omitted"], true);
        assert!(data["data"]["item"].get("dep_count").is_none());
        assert!(data["data"]["item"].get("open_deps").is_none());
    };
    for body in [&mut live, &mut replay] {
        let message = next_message(body, &mut SseParser::new()).await?;
        assert_eq!(message.event.as_deref(), Some("item_updated"));
        assert_update(&serde_json::from_str(&message.data)?);
    }
    let (status, page) = h
        .rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{"after":after,"boards":["granted"]}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(page["result"]["snapshot_required"].is_null());
    assert_eq!(page["result"]["events"].as_array().map(Vec::len), Some(1));
    assert_update(&page["result"]["events"][0]);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_recount_reaches_a_single_board_subscription_with_both_grants() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "other"]).await?;
    event_test_write(&h, "other").await?;
    event_test_write(&h, "granted").await?;
    assert_eq!(
        h.rpc(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["other#1"]
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let after = h.board.store().head().await?;
    let bearer = format!("Bearer {token}");
    let path = "/api/v1/events?board=granted";
    let mut live = h
        .tcp(path, &[("Authorization", &bearer)])
        .await?
        .into_body();
    assert_eq!(
        h.rpc(json!({"method":"move_item","params":{
            "item":"other#1","to":{"status":"Done"}
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let (status, page) = h
        .rpc_as(
            true,
            Some(&token),
            json!({
                "method":"events_after","params":{"after":after,"boards":["granted"],"limit":1}
            }),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let event = &page["result"]["events"][0];
    assert_eq!(event["data"]["dependency_counts_omitted"], true);
    assert_eq!(event["data"]["fields"], json!([]));
    assert!(event["data"]["item"].get("open_deps").is_none());
    let mut replay = h
        .tcp(
            &format!("{path}&after={after}"),
            &[("Authorization", &bearer)],
        )
        .await?
        .into_body();
    for body in [&mut live, &mut replay] {
        let message = next_message(body, &mut SseParser::new()).await?;
        assert_eq!(serde_json::from_str::<Value>(&message.data)?, *event);
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_replay_and_live_recount_frames_carry_no_dependency_counts() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "other", "outside"]).await?;
    for board in ["other", "outside", "granted"] {
        event_test_write(&h, board).await?;
    }
    assert_eq!(
        h.rpc(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["other#1","outside#1"]
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let after = h.board.store().head().await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let path = "/api/v1/events?board=granted";
    let mut live = Frames::new(h.tcp(path, &auth).await?.into_body());
    // An event written after the subscription arrives on the open stream.
    event_test_write(&h, "granted").await?;
    let opened = live.read_through("item_created").await?;
    assert_eq!(opened.len(), 1, "{opened:?}");
    assert_eq!(
        h.rpc(json!({"method":"move_item","params":{
            "item":"other#1","to":{"status":"Done"}
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let mut replay = Frames::new(
        h.tcp(&format!("{path}&after={after}"), &auth)
            .await?
            .into_body(),
    );
    let store = h.board.store();
    let raw = store
        .events_after(&after, &EventFilter::default(), 20)
        .await?;
    let stored = raw
        .iter()
        .find(|event| event.body.is_dependency_recount())
        .ok_or("no recount event")?;
    assert_eq!(
        EventEnvelope::from_event(store.store_id(), stored).data["item"]["dep_count"],
        2
    );
    // The encoder output of the event as the store holds it, with no member read.
    let encoded = serde_json::to_value(EventEnvelope::from_hosted_event(store.store_id(), stored))?;
    assert!(encoded["data"]["item"].get("dep_count").is_none());
    assert!(encoded["data"]["item"].get("open_deps").is_none());
    assert_eq!(encoded["data"]["dependency_counts_omitted"], true);
    for (name, frames, expected) in [
        ("live", live.read_through("item_updated").await?, 1),
        ("replay", replay.read_through("item_updated").await?, 2),
    ] {
        assert_eq!(frames.len(), expected, "{name}: {frames:?}");
        for data in &frames {
            let card = data["data"]["item"].as_object().ok_or("missing card")?;
            assert!(
                !card.contains_key("dep_count") && !card.contains_key("open_deps"),
                "{name} frame with counts: {data}"
            );
        }
        assert_eq!(frames.last(), Some(&encoded), "{name}");
    }
    h.finish().await
}

async fn assert_hosted_board_event_reset(mutation: Value, raw_field: &str) -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    event_test_write(&h, "hidden").await?;
    event_test_write(&h, "granted").await?;
    let after = h.board.store().head().await?;
    let path = "/api/v1/events?board=granted&item=granted%231";
    let mut live = h.tcp(path, &auth).await?.into_body();
    assert_eq!(h.rpc(mutation).await?.0, StatusCode::OK);
    let store = h.board.store();
    let raw = store
        .events_after(&after, &EventFilter::default(), 20)
        .await?;
    assert!(raw.iter().any(|event| {
        !EventEnvelope::from_event(store.store_id(), event).data["item"][raw_field].is_null()
    }));
    assert_event_reset(&mut live).await?;
    let mut replay = h
        .tcp(&format!("{path}&after={after}"), &auth)
        .await?
        .into_body();
    assert_event_reset(&mut replay).await?;
    let poll = json!({"method":"events_after","params":{"after":after,"boards":["granted"],"item":"granted#1"}});
    let (status, hosted) = h.rpc_as(true, Some(&token), poll).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hosted["result"]["snapshot_required"], true);
    assert_eq!(hosted["result"]["events"], json!([]));
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_activity_continuations_bind_distinct_kinds() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    for board in ["granted", "hidden"] {
        event_test_write(&h, board).await?;
    }
    for title in ["First edit", "Second edit"] {
        assert_eq!(
            h.rpc(json!({"method":"update_item","params":{
                "item":"granted#1","title":title
            }}))
            .await?
            .0,
            StatusCode::OK
        );
    }
    assert_eq!(
        h.rpc(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["hidden#1"]
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    {
        let db =
            board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
             INSERT INTO events(tag,at,board_id,item_id,actor,actor_name,kind,data)
             SELECT tag,at,board_id,item_id,actor,actor_name,kind,data FROM events,n
             WHERE seq=(SELECT MAX(seq) FROM events WHERE kind='item_updated')",
            [],
        )?;
    }
    let read = |kinds: Vec<&'static str>, after: Value| {
        h.rpc_as(true, Some(&token), json!({
        "method":"activity","params":{"item":"granted#1","kinds":kinds,"limit":1,"after":after}
    }))
    };
    let mut kinds = vec!["edits"; 1024];
    kinds.push("deps");
    let (status, first) = read(kinds, Value::Null).await?;
    assert_eq!(status, StatusCode::OK);
    let next = first["result"]["next"].clone();
    assert!(next.is_string());
    let (status, _) = read(vec!["deps", "edits"], next.clone()).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "equivalent filters must accept the continuation"
    );
    let (status, _) = read(vec!["edits"], next).await?;
    assert_eq!(
        status,
        StatusCode::GONE,
        "a continuation must bind the event kinds"
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_poll_exhaustion_returns_its_last_delivered_cursor() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "other"]).await?;
    event_test_write(&h, "other").await?;
    event_test_write(&h, "granted").await?;
    let (status, added) = h
        .rpc(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["other#1"]
        }}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    let poll = |after: Value| {
        h.rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{
                "after":after,"boards":["granted"],"limit":1
            }}),
        )
    };
    let (status, edit) = h
        .rpc(json!({"method":"update_item","params":{
            "item":"granted#1","title":"First visible edit"
        }}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        h.rpc(json!({"method":"move_item","params":{
            "item":"other#1","to":{"status":"Done"}
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let (status, first) = poll(added["result"]["cursor"].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["result"]["has_more"], true);
    assert_eq!(
        first["result"]["events"][0]["cursor"],
        edit["result"]["cursor"]
    );
    assert_eq!(
        h.rpc(json!({"method":"remove_member","params":{
            "board":"other","agent":"event-reader"
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let (status, end) = poll(first["result"]["cursor"].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(end["result"]["events"], json!([]));
    assert_eq!(end["result"]["has_more"], false);
    assert_eq!(end["result"]["cursor"], edit["result"]["cursor"]);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_poll_exhaustion_preserves_delivered_position_across_a_gap() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "other", "hidden"]).await?;
    event_test_write(&h, "granted").await?;
    let after = h.board.store().head().await?;
    assert_eq!(
        h.rpc(json!({"method":"move_item_board","params":{
            "item":"granted#1","to_board":"hidden"
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    event_test_write(&h, "other").await?;
    let poll = |after: Value| {
        h.rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{
                "after":after,"limit":1
            }}),
        )
    };
    let (status, gap) = poll(json!(after)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(gap["result"]["snapshot_required"], true);
    assert_eq!(gap["result"]["events"], json!([]));
    assert_eq!(gap["result"]["has_more"], true);
    assert_eq!(
        h.rpc(json!({"method":"remove_member","params":{
            "board":"other","agent":"event-reader"
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let (status, end) = poll(gap["result"]["cursor"].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(end["result"]["events"], json!([]));
    assert_eq!(end["result"]["has_more"], false);
    assert_eq!(end["result"]["cursor"], json!(after));
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_event_page_retains_authorized_progress_at_deadline() -> TestResult {
    use board_store_sqlite::test_support::{Step, set_query_budget, set_query_probe};

    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let after = h.board.store().head().await?;
    let expected = event_test_write(&h, "granted").await?;
    set_query_budget(&h.sqlite, Duration::from_millis(100));
    set_query_probe(
        &h.sqlite,
        Some(Arc::new(|step, _| {
            if step == Step::End {
                std::thread::sleep(Duration::from_millis(110));
            }
        })),
    );
    let (status, page) = h
        .rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{
                "after":after,"boards":["granted"]
            }}),
        )
        .await?;
    set_query_probe(&h.sqlite, None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["result"]["cursor"], expected);
    assert_eq!(page["result"]["events"][0]["cursor"], expected);
    assert_eq!(page["result"]["has_more"], false);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_event_page_survives_eviction_of_its_continuation() -> TestResult {
    use board_store_sqlite::test_support::{
        Step, evict_scan_continuations, set_query_budget, set_query_probe,
    };
    use std::cell::Cell;
    thread_local! {
        static CHECKS: Cell<usize> = const { Cell::new(0) };
    }

    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let after = h.board.store().head().await?;
    let first = event_test_write(&h, "granted").await?;
    let second = event_test_write(&h, "granted").await?;
    // The cache drops the page's continuation after the scan issues it.
    let store = Arc::downgrade(&h.sqlite);
    set_query_probe(
        &h.sqlite,
        Some(Arc::new(move |step, _| {
            if step == Step::End
                && let Some(store) = store.upgrade()
            {
                evict_scan_continuations(&store);
            }
        })),
    );
    let poll = |after: Value| {
        h.rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{
                "after":after,"boards":["granted"],"limit":1
            }}),
        )
    };
    let (status, page) = poll(json!(after)).await?;
    set_query_probe(&h.sqlite, None);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["result"]["events"][0]["cursor"], first);
    assert_eq!(page["result"]["has_more"], true);
    assert_eq!(page["result"]["cursor"], first);
    let (status, next) = poll(page["result"]["cursor"].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(next["result"]["events"][0]["cursor"], second);

    // A page that stops at its deadline before any visible row, and whose
    // continuation the cache drops, asks for a snapshot.
    event_test_write(&h, "hidden").await?;
    let hidden = i64::try_from(h.board.store().head().await?.seq.0)?;
    let db = board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?;
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2048)
         INSERT INTO events(tag,at,board_id,item_id,actor,actor_name,kind,data)
         SELECT tag,at,board_id,item_id,actor,actor_name,kind,data FROM events,n WHERE seq=?",
        [hidden],
    )?;
    drop(db);
    set_query_budget(&h.sqlite, Duration::from_millis(100));
    let store = Arc::downgrade(&h.sqlite);
    set_query_probe(
        &h.sqlite,
        Some(Arc::new(move |step, _| match step {
            Step::EventScan => {
                if CHECKS.with(|checks| checks.replace(checks.get() + 1)) == 2 {
                    std::thread::sleep(Duration::from_millis(110));
                }
            }
            Step::End => {
                CHECKS.with(|checks| checks.set(0));
                if let Some(store) = store.upgrade() {
                    evict_scan_continuations(&store);
                }
            }
            _ => {}
        })),
    );
    let (status, empty) = h
        .rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{"after":second,"limit":1}}),
        )
        .await?;
    set_query_probe(&h.sqlite, None);
    assert_eq!(status, StatusCode::GONE, "{empty}");
    assert_eq!(empty["error"]["code"], "snapshot_required");

    // A page with a visible event, then a withheld move, whose continuation
    // the cache drops, asks for a snapshot.
    set_query_budget(&h.sqlite, Duration::from_secs(5));
    let mark = h.board.store().head().await?;
    let edit = |title: &'static str| {
        h.rpc(json!({"method":"update_item","params":{"item":"granted#2","title":title}}))
    };
    assert_eq!(edit("Before the move").await?.0, StatusCode::OK);
    let (status, _) = h
        .rpc(json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"hidden"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    for title in ["After the move", "Later edit"] {
        assert_eq!(edit(title).await?.0, StatusCode::OK);
    }
    let store = Arc::downgrade(&h.sqlite);
    set_query_probe(
        &h.sqlite,
        Some(Arc::new(move |step, _| {
            if step == Step::End
                && let Some(store) = store.upgrade()
            {
                evict_scan_continuations(&store);
            }
        })),
    );
    let (status, mixed) = h
        .rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{
                "after":mark,"boards":["granted"],"limit":2
            }}),
        )
        .await?;
    set_query_probe(&h.sqlite, None);
    assert_eq!(status, StatusCode::GONE, "{mixed}");
    assert_eq!(mixed["error"]["code"], "snapshot_required");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_event_scans_resume_after_their_deadline() -> TestResult {
    use board_store_sqlite::test_support::{
        Step, scan_continuations, set_query_budget, set_query_probe,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    for board in ["granted", "hidden"] {
        event_test_write(&h, board).await?;
    }
    let write = |params| async { h.rpc(params).await };
    let (status, _) = write(json!({"method":"update_item","params":{
        "item":"granted#1","add_dependencies":["hidden#1"]
    }}))
    .await?;
    assert_eq!(status, StatusCode::OK);
    let start = h.board.store().head().await?;
    let (status, first) = write(json!({"method":"update_item","params":{
        "item":"granted#1","title":"Visible before the withheld range"
    }}))
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = write(json!({"method":"move_item","params":{
        "item":"hidden#1","to":{"status":"Done"}
    }}))
    .await?;
    assert_eq!(status, StatusCode::OK);
    let recount = i64::try_from(h.board.store().head().await?.seq.0)?;
    let db = board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?;
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
         INSERT INTO events(tag,at,board_id,item_id,actor,actor_name,kind,data)
         SELECT tag,at,board_id,item_id,actor,actor_name,kind,data FROM events,n WHERE seq=?",
        [recount],
    )?;
    db.execute(
        "INSERT INTO event_scope_boards(seq, board_id)
         SELECT e.seq, esb.board_id
         FROM events e
         JOIN event_scope_boards esb ON esb.seq = ?
         WHERE e.seq > ?",
        [recount, recount],
    )?;
    drop(db);
    let (status, last) = write(json!({"method":"update_item","params":{
        "item":"granted#1","title":"Visible after the withheld range"
    }}))
    .await?;
    assert_eq!(status, StatusCode::OK);

    // The probe stops the next read at its chosen scan check.
    let checks = Arc::new(AtomicUsize::new(0));
    let stop_at = Arc::new(AtomicUsize::new(usize::MAX));
    set_query_budget(&h.sqlite, Duration::from_millis(200));
    set_query_probe(
        &h.sqlite,
        Some(Arc::new({
            let (checks, stop_at) = (Arc::clone(&checks), Arc::clone(&stop_at));
            move |step, _| {
                let stop = stop_at.load(Ordering::SeqCst);
                let scan =
                    step == Step::EventScan && checks.fetch_add(1, Ordering::SeqCst) + 1 == stop;
                if scan || (step == Step::End && stop == 0) {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        })),
    );
    let poll = |after: Value, stop: usize| {
        checks.store(0, Ordering::SeqCst);
        stop_at.store(stop, Ordering::SeqCst);
        h.rpc_as(
            true,
            Some(&token),
            json!({"method":"events_after","params":{
                "item":"granted#1","after":after,"limit":1
            }}),
        )
    };
    let drain = |mut cursor: Value| async move {
        for _ in 0..16 {
            let (status, page) = poll(cursor, usize::MAX).await?;
            assert_eq!(status, StatusCode::OK);
            if let Some(event) = page["result"]["events"].get(0) {
                return TestResult::<Value>::Ok(event["cursor"].clone());
            }
            assert_eq!(page["result"]["has_more"], true);
            cursor = page["result"]["cursor"].clone();
        }
        Err("the scan did not reach the next visible event".into())
    };

    // A deadline before the lookahead row keeps the page open.
    let (status, page) = poll(json!(start), 3).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        page["result"]["events"][0]["cursor"],
        first["result"]["cursor"]
    );
    assert_eq!(page["result"]["has_more"], true);
    assert_eq!(
        drain(page["result"]["cursor"].clone()).await?,
        last["result"]["cursor"]
    );

    // A deadline inside a withheld range returns a private position.
    let (status, page) = poll(first["result"]["cursor"].clone(), 3).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["result"]["events"], json!([]));
    assert_eq!(page["result"]["has_more"], true);
    assert_ne!(page["result"]["cursor"], first["result"]["cursor"]);
    assert_eq!(
        drain(page["result"]["cursor"].clone()).await?,
        last["result"]["cursor"]
    );

    // SSE replay resets when its scan stops inside a withheld range, and
    // takes no continuation slot.
    checks.store(0, Ordering::SeqCst);
    stop_at.store(3, Ordering::SeqCst);
    let issued = scan_continuations(&h.sqlite);
    let bearer = format!("Bearer {token}");
    let after = first["result"]["cursor"].as_str().ok_or("missing cursor")?;
    let path = format!("/api/v1/events?board=granted&item=granted%231&after={after}");
    let auth = [("Authorization", bearer.as_str())];
    assert_event_reset(&mut h.tcp(&path, &auth).await?.into_body()).await?;
    assert_eq!(scan_continuations(&h.sqlite), issued);

    // A scan that examined no row keeps its deadline: at the first check,
    // and at the check before a withheld window's edge.
    for (after, stop) in [(&last, 0), (&first, 2)] {
        let (status, reply) = poll(after["result"]["cursor"].clone(), stop).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "stop {stop}");
        assert_eq!(
            reply["error"]["details"]["reason"], "query_budget",
            "stop {stop}"
        );
    }

    // Activity and item history keep a continuation when the deadline stops
    // the scan inside the withheld range, and the continuation resumes.
    let page = |method: &str, params: &Value, stop: usize| {
        checks.store(0, Ordering::SeqCst);
        stop_at.store(stop, Ordering::SeqCst);
        h.rpc_as(true, Some(&token), json!({"method":method,"params":params}))
    };
    for (method, since, expected) in [
        ("item_history", first["result"]["cursor"].clone(), &last),
        ("activity", json!(start), &first),
    ] {
        let mut params = json!({"item":"granted#1","since":since,"limit":1});
        if method == "activity" {
            // Newest first: the token of the newest event is next to the range.
            let (status, newest) = page(method, &params, usize::MAX).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                newest["result"]["items"][0]["cursor"],
                last["result"]["cursor"]
            );
            params["after"] = newest["result"]["next"].clone();
        }
        let (status, stopped) = page(method, &params, 3).await?;
        assert_eq!(status, StatusCode::OK, "{method}");
        let mut found = stopped["result"]["items"]
            .get(0)
            .map(|item| item["cursor"].clone());
        // Both item_history and activity stall when all candidates in
        // the range are withheld; the page returns no items.
        assert_eq!(stopped["result"]["items"], json!([]), "{method}");
        let mut next = stopped["result"]["next"].clone();
        for _ in 0..16 {
            if found.is_some() || !next.is_string() {
                break;
            }
            params["after"] = next;
            let (status, more) = page(method, &params, usize::MAX).await?;
            assert_eq!(status, StatusCode::OK, "{method} continuation");
            found = more["result"]["items"]
                .get(0)
                .map(|item| item["cursor"].clone());
            next = more["result"]["next"].clone();
        }
        assert_eq!(
            found.as_ref(),
            Some(&expected["result"]["cursor"]),
            "{method}"
        );
    }
    // AllBoards scope: a deadline inside the withheld range yields a continuation.
    {
        let mut ab_params = json!({"all_boards": true, "since": json!(start), "limit": 1});
        let (status, newest_ab) = page("activity", &ab_params, usize::MAX).await?;
        assert_eq!(status, StatusCode::OK, "activity all_boards newest");
        assert_eq!(
            newest_ab["result"]["items"][0]["cursor"], last["result"]["cursor"],
            "activity all_boards newest must be last visible event"
        );
        ab_params["after"] = newest_ab["result"]["next"].clone();
        let (status, stopped_ab) = page("activity", &ab_params, 3).await?;
        assert_eq!(status, StatusCode::OK, "activity all_boards stopped");
        assert_eq!(
            stopped_ab["result"]["items"],
            json!([]),
            "activity all_boards: stopped scan yields no items"
        );
        let mut ab_next = stopped_ab["result"]["next"].clone();
        assert!(
            ab_next.is_string(),
            "activity all_boards: stopped scan must return a continuation"
        );
        let mut found_ab = None::<Value>;
        for _ in 0..16 {
            ab_params["after"] = ab_next.clone();
            let (status, more) = page("activity", &ab_params, usize::MAX).await?;
            assert_eq!(status, StatusCode::OK, "activity all_boards continuation");
            if let Some(ev) = more["result"]["items"].get(0) {
                found_ab = Some(ev["cursor"].clone());
                break;
            }
            ab_next = more["result"]["next"].clone();
            if !ab_next.is_string() {
                break;
            }
        }
        assert_eq!(
            found_ab.as_ref(),
            Some(&first["result"]["cursor"]),
            "activity all_boards resume must find first visible event"
        );
    }
    set_query_probe(&h.sqlite, None);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_event_scans_resume_before_an_unfinished_row() -> TestResult {
    use board_store_sqlite::test_support::{AuthAction, AuthContext, Authorization};
    use std::sync::atomic::{AtomicBool, Ordering};
    static STALL: AtomicBool = AtomicBool::new(false);

    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    let created = event_test_write(&h, "granted").await?;
    let comment = json!({"method":"add_comment","params":{"item":"granted#1","body":"Reply"}});
    let (_, comment) = h.rpc(comment).await?;
    // Hydration reads enough rows to reach the progress handler after a late prepare.
    board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<256)
         INSERT INTO attachments(id,board_id,item_id,comment_id,blob_key,name,size,content_type,
             sha256,uploader,uploader_name,created_at)
         SELECT 'att_'||printf('%025d',i)||'0',(SELECT board_id FROM items WHERE id=item_id),
             item_id,id,'blob','a.txt',0,'text/plain',?,author,author_name,0 FROM comments,n",
        ["0".repeat(64)],
    )?;
    board_store_sqlite::test_support::on_every_reader(&h.sqlite, |conn| {
        conn.authorizer(Some(|ctx: AuthContext<'_>| {
            let read = matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "attachments",
                    ..
                }
            );
            if read && STALL.swap(false, Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(250));
            }
            Authorization::Allow
        }))
        .map_err(|error| board_store::StoreError::Internal(error.to_string()))
    })
    .await?;
    board_store_sqlite::test_support::set_query_budget(&h.sqlite, Duration::from_millis(200));
    STALL.store(true, Ordering::SeqCst);
    let (mut params, mut delivered) = (json!({"item":"granted#1","limit":1}), Vec::new());
    for _ in 0..4 {
        let read = json!({"method":"item_history","params":params});
        let (status, page) = h.rpc_as(true, Some(&token), read).await?;
        if status == StatusCode::OK {
            let items = page["result"]["items"].as_array().ok_or("missing items")?;
            delivered.extend(items.iter().map(|event| event["cursor"].clone()));
            params["after"] = page["result"]["next"].clone();
            if params["after"].is_null() {
                break;
            }
        }
    }
    assert_eq!(
        delivered,
        [json!(created), comment["result"]["cursor"].clone()]
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_poll_ends_a_withheld_gap_at_the_log_end() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Events, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    event_test_write(&h, "granted").await?;
    let poll = |cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({"name":"fleet_board.board_event","cursor":cursor,"maxEvents":1}),
        )
    };
    let opened = h.mcp(true, Some(&token), &poll(Value::Null)).await?;
    let (status, _) = h
        .rpc(json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"hidden"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    let gap = h
        .mcp(true, Some(&token), &poll(opened.rpc_ok()["cursor"].clone()))
        .await?;
    let gap = gap.rpc_ok();
    assert_eq!(gap["events"], json!([]));
    assert_eq!(gap["truncated"], true);
    assert_eq!(gap["hasMore"], false);
    let after = h
        .mcp(true, Some(&token), &poll(gap["cursor"].clone()))
        .await?;
    let after = after.rpc_ok();
    assert_eq!(after["events"], json!([]));
    assert_eq!(after["truncated"], false, "the gap must not repeat");
    let next = event_test_write(&h, "granted").await?;
    let fresh = h
        .mcp(true, Some(&token), &poll(after["cursor"].clone()))
        .await?;
    assert_eq!(fresh.rpc_ok()["events"][0]["data"]["cursor"], next);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_stream_resumes_an_open_gap_cursor() -> TestResult {
    let tuning = board_http::test_support::McpTuning {
        stream_timing: board_mcp::StreamTiming {
            heartbeat: Duration::from_millis(200),
            ..board_mcp::StreamTiming::default()
        },
        ..board_http::test_support::McpTuning::default()
    };
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::EventsTuned(tuning),
        None,
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted", "other", "hidden"]).await?;
    event_test_write(&h, "granted").await?;
    let poll = |cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({"name":"fleet_board.board_event","cursor":cursor,"maxEvents":1}),
        )
    };
    let opened = h.mcp(true, Some(&token), &poll(Value::Null)).await?;
    let (status, _) = h
        .rpc(json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"hidden"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    event_test_write(&h, "other").await?;
    let gap = h
        .mcp(true, Some(&token), &poll(opened.rpc_ok()["cursor"].clone()))
        .await?;
    let gap = gap.rpc_ok();
    assert_eq!(gap["truncated"], true);
    assert_eq!(gap["hasMore"], true);
    let (status, _) = h
        .rpc(json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    // A stream that starts from the open-gap cursor reads its last page.
    let mut stream = h
        .open_stream(
            &token,
            &json!({"name":"fleet_board.board_event","cursor":gap["cursor"]}),
        )
        .await?;
    let active = stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    assert_eq!(active["params"]["truncated"], false);
    // Up to the first heartbeat the stream reports no second gap.
    let beat = stream
        .next_where(|message| {
            notification(message) == "notifications/events/heartbeat"
                || message["params"]["truncated"] == true
        })
        .await?;
    assert_eq!(
        notification(&beat),
        "notifications/events/heartbeat",
        "the gap must not repeat: {beat}"
    );
    drop(stream);
    let mut cursor = beat["params"]["cursor"].clone();
    for _ in 0..2 {
        let page = h.mcp(true, Some(&token), &poll(cursor)).await?;
        let page = page.rpc_ok();
        assert_eq!(page["events"], json!([]));
        assert_eq!(page["truncated"], false, "the gap must not repeat");
        cursor = page["cursor"].clone();
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_poll_gap_with_more_pages_does_not_repeat() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Events, None, true).await?;
    let token = event_test_boards(&h, &["granted", "other", "hidden"]).await?;
    event_test_write(&h, "granted").await?;
    let poll = |cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({"name":"fleet_board.board_event","cursor":cursor,"maxEvents":1}),
        )
    };
    let opened = h.mcp(true, Some(&token), &poll(Value::Null)).await?;
    let (status, _) = h
        .rpc(json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"hidden"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    // The lookahead row after the withheld event is on a board whose grant ends next.
    event_test_write(&h, "other").await?;
    let gap = h
        .mcp(true, Some(&token), &poll(opened.rpc_ok()["cursor"].clone()))
        .await?;
    let gap = gap.rpc_ok();
    assert_eq!(gap["events"], json!([]));
    assert_eq!(gap["truncated"], true);
    let (status, _) = h
        .rpc(json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    let mut cursor = gap["cursor"].clone();
    for _ in 0..2 {
        let page = h.mcp(true, Some(&token), &poll(cursor)).await?;
        let page = page.rpc_ok();
        assert_eq!(page["events"], json!([]));
        assert_eq!(page["truncated"], false, "the gap must not repeat");
        cursor = page["cursor"].clone();
    }
    let next = event_test_write(&h, "granted").await?;
    let fresh = h.mcp(true, Some(&token), &poll(cursor)).await?;
    assert_eq!(fresh.rpc_ok()["events"][0]["data"]["cursor"], next);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_event_pages_continue_after_filtered_scan_limits() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    for board in ["granted", "hidden"] {
        event_test_write(&h, board).await?;
    }
    let write = |params| async { h.rpc(params).await.map(|result| result.0) };
    assert_eq!(write(json!({"method":"update_item","params":{"item":"granted#1","add_dependencies":["hidden#1"]}})).await?, StatusCode::OK);
    let start = h.board.store().head().await?;
    assert_eq!(
        write(json!({"method":"move_item","params":{"item":"hidden#1","to":{"status":"Done"}}}))
            .await?,
        StatusCode::OK
    );
    let recount = i64::try_from(h.board.store().head().await?.seq.0)?;
    let duplicate = || -> TestResult {
        let db =
            board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?;
        db.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
             INSERT INTO events(tag,at,board_id,item_id,actor,actor_name,kind,data)
             SELECT tag,at,board_id,item_id,actor,actor_name,kind,
                    CASE WHEN i=1 THEN json_set(data,'$.item.version','invalid') ELSE data END
             FROM events,n WHERE seq=?",
            [recount],
        )?;
        Ok(())
    };
    duplicate()?;
    for method in ["events_after", "activity", "item_history"] {
        let params = if method == "events_after" {
            json!({"item":"granted#1","after":start,"limit":1})
        } else {
            json!({"item":"granted#1","since":start,"limit":1})
        };
        let (status, page) = h
            .rpc_as(true, Some(&token), json!({"method":method,"params":params}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        if method == "events_after" {
            assert_eq!(
                page["result"]["has_more"], false,
                "hidden rows must not extend a page"
            );
            assert_eq!(page["result"]["cursor"], json!(start));
        } else {
            assert!(
                page["result"]["next"].is_null(),
                "hidden rows must not extend {method}"
            );
        }
    }
    for title in ["First visible edit", "Second visible edit"] {
        assert_eq!(
            write(json!({"method":"update_item","params":{"item":"granted#1","title":title}}))
                .await?,
            StatusCode::OK
        );
        duplicate()?;
    }
    let mut invalid_positions = Vec::new();
    for (method, newest) in [
        ("events_after", false),
        ("activity", true),
        ("item_history", false),
        ("item_history", true),
    ] {
        let mut params = json!({"item":"granted#1","limit":1});
        let (items, next) = if method == "events_after" {
            params["after"] = json!(start);
            ("events", "cursor")
        } else {
            params["since"] = json!(start);
            if method == "item_history" {
                params["newest_first"] = json!(newest);
            }
            ("items", "next")
        };
        let (status, first) = h
            .rpc_as(true, Some(&token), json!({"method":method,"params":params}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{method}");
        assert_eq!(
            first["result"][items][0]["data"]["item"]["title"],
            if newest {
                "Second visible edit"
            } else {
                "First visible edit"
            }
        );
        let issued = first["result"][next]
            .as_str()
            .ok_or("missing continuation")?;
        let cursor: board_core::Cursor = if method == "events_after" {
            assert_eq!(first["result"]["has_more"], true);
            let (status, _) = h
                .rpc_as(
                    true,
                    Some(&token),
                    json!({
                        "method":method,"params":{"after":issued,"boards":["granted"]}
                    }),
                )
                .await?;
            assert_eq!(
                status,
                StatusCode::GONE,
                "a poll cursor must bind its selectors"
            );
            issued.parse()?
        } else {
            serde_json::from_str(issued)?
        };
        if i64::try_from(cursor.seq.0).is_ok() {
            invalid_positions.push(method);
        }
        params["after"] = first["result"][next].clone();
        let (status, second) = h
            .rpc_as(true, Some(&token), json!({"method":method,"params":params}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{method} continuation");
        assert_eq!(
            second["result"][items][0]["data"]["item"]["title"],
            if newest {
                "First visible edit"
            } else {
                "Second visible edit"
            }
        );
        if method == "events_after" {
            assert_eq!(second["result"]["has_more"], false);
        } else {
            assert!(second["result"]["next"].is_null());
        }
    }
    assert!(
        invalid_positions.is_empty(),
        "continuations must not reveal scan positions: {invalid_positions:?}"
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_loss_of_selected_board_resets_item_stream() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["removed", "deleted"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    for (board, mutation, writer_token) in [
        (
            "removed",
            json!({"method":"remove_member","params":{"board":"removed","agent":"event-reader"}}),
            None,
        ),
        (
            "deleted",
            json!({"method":"delete_board","params":{"board":"deleted"}}),
            Some(h.token.as_str()),
        ),
    ] {
        event_test_write(&h, board).await?;
        let path = format!("/api/v1/events?board={board}&item={board}%231");
        let response = h.tcp(&path, &auth).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        assert_eq!(
            h.rpc_as(false, writer_token, mutation).await?.0,
            StatusCode::OK
        );
        assert_event_reset(&mut body).await?;
        assert_eq!(h.tcp(&path, &auth).await?.status(), StatusCode::NOT_FOUND);
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_scope_replay_live_and_rpc() -> TestResult {
    for hosted in [true, false] {
        let h =
            Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Events, None, hosted).await?;
        let token = event_test_boards(&h, &["granted", "hidden", "also-granted"]).await?;
        let start = h.board.store().head().await?.to_string();
        let hidden = event_test_write(&h, "hidden").await?;
        let granted = event_test_write(&h, "granted").await?;
        let bearer = format!("Bearer {token}");
        let auth = [("Authorization", bearer.as_str())];
        let expected = if hosted {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::OK
        };
        let board_not_found =
            json!({"code":"not_found","message":"board not found","retryable":false});
        let item_not_found =
            json!({"code":"not_found","message":"item not found","retryable":false});
        for (method, selector, error) in [
            ("activity", "board", &board_not_found),
            ("item_history", "item", &item_not_found),
        ] {
            for board in ["hidden", "missing"] {
                if !hosted && board == "missing" {
                    continue;
                }
                let reference = if selector == "board" {
                    board.to_owned()
                } else {
                    format!("{board}#1")
                };
                let (status, result) = h
                    .rpc_as(
                        true,
                        Some(&token),
                        json!({"method":method,"params":{(selector):reference,"since":start}}),
                    )
                    .await?;
                assert_eq!(status, expected);
                if hosted {
                    assert_eq!(&result["error"], error);
                }
            }
        }
        for (query, boards) in [
            ("board=hidden", json!(["hidden"])),
            ("board=granted&board=hidden", json!(["granted", "hidden"])),
            ("board=granted&board=missing", json!(["granted", "missing"])),
        ] {
            let expected = if query.contains("missing") {
                StatusCode::NOT_FOUND
            } else {
                expected
            };
            let response = h.tcp(&format!("/api/v1/events?{query}"), &auth).await?;
            assert_eq!(response.status(), expected);
            if expected == StatusCode::NOT_FOUND {
                let result: Value =
                    serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
                assert_eq!(result["error"], board_not_found);
            }
            let (status, result) = h
                .rpc_as(
                    true,
                    Some(&token),
                    json!({"method":"events_after","params":{"after":start,"boards":boards}}),
                )
                .await?;
            assert_eq!(status, expected);
            if expected == StatusCode::NOT_FOUND {
                assert_eq!(result["error"], board_not_found);
            }
        }
        let (status, page) = h
            .rpc_as(
                true,
                Some(&token),
                json!({"method":"events_after","params":{"after":start,"limit":1}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            page["result"]["cursor"],
            if hosted { &granted } else { &hidden }.as_str()
        );
        assert_eq!(page["result"]["events"].as_array().map(Vec::len), Some(1));
        if !hosted {
            assert!(page["result"].get("has_more").is_none());
        }

        let mut all = h
            .tcp(&format!("/api/v1/events?after={start}"), &auth)
            .await?
            .into_body();
        let mut selected = h
            .tcp(
                &format!("/api/v1/events?after={start}&board=granted&board=also-granted"),
                &auth,
            )
            .await?
            .into_body();
        let mut parser = SseParser::new();
        let mut selected_parser = SseParser::new();
        if !hosted {
            assert_eq!(
                next_message(&mut all, &mut parser).await?.id.as_deref(),
                Some(hidden.as_str())
            );
        }
        assert_eq!(
            next_message(&mut all, &mut parser).await?.id.as_deref(),
            Some(granted.as_str())
        );
        assert_eq!(
            next_message(&mut selected, &mut selected_parser)
                .await?
                .id
                .as_deref(),
            Some(granted.as_str())
        );
        let hidden_live = event_test_write(&h, "hidden").await?;
        let granted_live = event_test_write(&h, "also-granted").await?;
        if !hosted {
            assert_eq!(
                next_message(&mut all, &mut parser).await?.id.as_deref(),
                Some(hidden_live.as_str())
            );
        }
        assert_eq!(
            next_message(&mut all, &mut parser).await?.id.as_deref(),
            Some(granted_live.as_str())
        );
        assert_eq!(
            next_message(&mut selected, &mut selected_parser)
                .await?
                .id
                .as_deref(),
            Some(granted_live.as_str())
        );
        drop(selected);

        let (status, page) = h
            .rpc_as(
                true,
                Some(&token),
                json!({"method":"events_after","params":{"after":hidden}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(page["result"]["events"][0]["cursor"], granted);
        assert_eq!(
            page["result"]["events"].as_array().map(Vec::len),
            Some(if hosted { 2 } else { 3 })
        );
        let wait = json!({"item":"granted#1","status":"Backlog","timeout_secs":1});
        let log = json!({"after":start,"boards":["hidden"]});
        for (tool, arguments) in [("board_task_wait", wait), ("board_events_after", log)] {
            let reply = h
                .mcp(true, Some(&token), &mcp_call(7, tool, &arguments))
                .await?;
            if hosted {
                assert_eq!(reply.tool_error_code(), "not_found", "{tool}");
            } else {
                reply.tool_ok();
            }
        }
        let mut inbox = h.tcp("/api/v1/inbox/events", &auth).await?;
        assert_eq!(inbox.status(), StatusCode::OK);
        let send = json!({"method":"send_message","params":{"recipients":["event-reader"],"body":"inbox stream"}});
        let (status, sent) = h.rpc(send).await?;
        assert_eq!(status, StatusCode::OK);
        let message = next_message(inbox.body_mut(), &mut SseParser::new()).await?;
        let event: Value = serde_json::from_str(&message.data)?;
        assert_eq!(event["data"]["message"]["id"], sent["result"]["ids"][0]);
        drop(inbox);
        if hosted {
            let poll = |cursor: Value| {
                mcp_events(
                    1,
                    "events/poll",
                    &json!({
                        "name":"fleet_board.board_event","cursor":cursor,"maxEvents":1
                    }),
                )
            };
            let start_poll = h.mcp(true, Some(&token), &poll(Value::Null)).await?;
            let (status, _) = h.rpc(json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"hidden"}})).await?;
            assert_eq!(status, StatusCode::OK);
            let next = event_test_write(&h, "granted").await?;
            let first_poll = h
                .mcp(
                    true,
                    Some(&token),
                    &poll(start_poll.rpc_ok()["cursor"].clone()),
                )
                .await?;
            let filtered = first_poll.rpc_ok();
            assert_eq!(filtered["events"], json!([]));
            assert_eq!(filtered["hasMore"], true);
            assert_eq!(filtered["truncated"], true);
            let second_poll = h
                .mcp(true, Some(&token), &poll(filtered["cursor"].clone()))
                .await?;
            assert_eq!(second_poll.rpc_ok()["events"][0]["data"]["cursor"], next);
            let read = |after: &str| json!({"method":"events_after","params":{"after":after,"limit":1,"budgeted":true}});
            let (status, filtered) = h.rpc_as(true, Some(&token), read(&granted_live)).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(filtered["result"]["events"], json!([]));
            assert_eq!(filtered["result"]["has_more"], true);
            assert_eq!(filtered["result"]["snapshot_required"], true);
            let gap = filtered["result"]["cursor"]
                .as_str()
                .ok_or("missing filtered cursor")?;
            assert_ne!(gap, granted_live);
            let (status, page) = h.rpc_as(true, Some(&token), read(gap)).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(page["result"]["events"][0]["cursor"], next);
            let (status, end) = h.rpc_as(true, Some(&token), read(&next)).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(end["result"]["has_more"], false);
        }
        drop(all);
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_event_handoff_fails_closed_after_membership_changes() -> TestResult {
    let (gate, _) = board_http::test_support::EgressGate::new();
    gate.open();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::Off,
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let mut body = h.tcp("/api/v1/events", &auth).await?.into_body();
    let (checked, release) = gate.hold_next_row();
    event_test_write(&h, "granted").await?;
    tokio::time::timeout(Duration::from_secs(5), checked).await??;
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"remove_member","params":{"board":"granted","agent":"event-reader"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    release
        .send(())
        .map_err(|()| "membership check ended before release")?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await?
            .is_none()
    );

    assert_eq!(
        h.rpc_as(
            false,
            None,
            json!({"method":"add_member","params":{"board":"granted","agent":"event-reader"}})
        )
        .await?
        .0,
        StatusCode::OK
    );
    let after = h.board.store().head().await?;
    event_test_write(&h, "granted").await?;
    let (checked, release) = gate.hold_next_guard();
    let read = h.rpc_as(
        true,
        Some(&token),
        json!({"method":"events_after","params":{"after":after,"boards":["granted"]}}),
    );
    let revoke = async {
        tokio::time::timeout(Duration::from_secs(5), checked).await??;
        let (status, _) = h.rpc_as(false, None, json!({"method":"remove_member","params":{"board":"granted","agent":"event-reader"}})).await?;
        assert_eq!(status, StatusCode::OK);
        release
            .send(())
            .map_err(|()| "RPC response ended before release")?;
        TestResult::Ok(())
    };
    let (reply, revoked) = tokio::join!(read, revoke);
    revoked?;
    let (status, reply) = reply?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply["error"]["code"], "unavailable");
    assert_eq!(reply["error"]["retryable"], true);
    assert!(reply.get("result").is_none());
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_drops_buffered_board_frames_after_membership_changes() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::Events,
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    let mut stream = h.open_stream(&token, &json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":null})).await?;
    held.until("notifications/events/active", 1, "stream did not start")
        .await?;
    event_test_write(&h, "granted").await?;
    held.until("notifications/events/event", 1, "no buffered board event")
        .await?;
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"remove_member","params":{"board":"granted","agent":"event-reader"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    gate.open();
    assert!(
        drain(&mut stream)
            .await?
            .iter()
            .all(|message| notification(message) != "notifications/events/event")
    );
    h.finish().await
}

/// A hosted event reply that meets a pending grant end at its last check
/// reads the credential and the redaction generation after the outcome: a
/// rollback during which the credential expired or a redaction began does
/// not let the reply go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_event_reply_checks_credential_and_redaction_after_a_pending_grant_end() -> TestResult
{
    for expire in [true, false] {
        let (gate, _queued) = board_http::test_support::EgressGate::new();
        gate.open();
        let h = Harness::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::Off,
            Some(Arc::clone(&gate)),
            true,
        )
        .await?;
        let token = event_test_boards(&h, &["granted", "other"]).await?;
        let start = h.board.store().head().await?.to_string();
        event_test_write(&h, "granted").await?;
        let expires_at = if expire {
            set_agent_expiry(&h, "event-reader", Some(1_500)).await?
        } else {
            0
        };
        let handoff = Duration::from_secs(10);
        let (held, release) = gate.hold_next_credential_read();
        board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
        let (at_hold, writer) =
            board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
        let read = json!({"method":"events_after","params":{"after":start}});
        let remove =
            json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}});
        let removal = async {
            tokio::time::timeout(handoff, held).await??;
            TestResult::Ok(h.rpc_as(false, None, remove).await?.0)
        };
        let steps = async {
            tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
            let _ = release.send(());
            tokio::time::sleep(Duration::from_millis(200)).await;
            if expire {
                until_past(expires_at).await;
            } else {
                board_store_sqlite::test_support::advance_redaction_generation(&h.sqlite);
            }
            writer.send(())?;
            TestResult::Ok(())
        };
        let (reply, removed, stepped) =
            tokio::join!(h.rpc_as(true, Some(&token), read), removal, steps);
        stepped?;
        assert_eq!(removed?, StatusCode::SERVICE_UNAVAILABLE);
        let (status, reply) = reply?;
        let expected = if expire {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(status, expected, "{reply}");
        h.finish().await?;
    }
    Ok(())
}

/// A hosted MCP event frame that meets a pending grant end at its last
/// check waits for the outcome without the credential decision, within one
/// budget. After one or two rollbacks the frame goes out and the stream is
/// open; after a commit, a redaction that began during the wait, or a new
/// decision that ends past the budget, the stream ends. The budget starts
/// before the frame registers its grant watch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_frame_waits_for_a_pending_grant_end() -> TestResult {
    let budget = Duration::from_secs(2);
    let tuning = board_http::test_support::McpTuning {
        credential_wait: budget,
        ..board_http::test_support::McpTuning::default()
    };
    let outcomes = [
        "rollback",
        "two rollbacks",
        "past the budget",
        "registration past the budget",
        "commit",
        "redaction",
    ];
    for outcome in outcomes {
        let (gate, queued) = board_http::test_support::EgressGate::new();
        let h = Harness::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::EventsTuned(tuning),
            Some(Arc::clone(&gate)),
            true,
        )
        .await?;
        let token = event_test_boards(&h, &["granted", "other"]).await?;
        let params = json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":null});
        let mut stream = h.open_stream(&token, &params).await?;
        if outcome == "registration past the budget" {
            registration_past_the_budget(&h, &gate, queued, &mut stream, budget).await?;
            drop(stream);
            h.finish().await?;
            continue;
        }
        gate.open();
        stream
            .next_where(|message| notification(message) == "notifications/events/active")
            .await?;
        let handoff = Duration::from_secs(10);
        let (checked, release) = gate.pause_next_decision();
        let cursor = event_test_write(&h, "granted").await?;
        tokio::time::timeout(handoff, checked).await??;
        if outcome != "commit" {
            board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
        }
        let (at_hold, writer) =
            board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
        let remove =
            json!({"method":"remove_member","params":{"board":"granted","agent":"event-reader"}});
        let steps = async {
            tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
            let again = (outcome == "two rollbacks" || outcome == "past the budget")
                .then(|| gate.pause_next_decision());
            let _ = release.send(());
            tokio::time::sleep(Duration::from_millis(200)).await;
            if outcome == "redaction" {
                board_store_sqlite::test_support::advance_redaction_generation(&h.sqlite);
            }
            writer.send(())?;
            if let Some((checked, release)) = again {
                tokio::time::timeout(handoff, checked).await??;
                if outcome == "past the budget" {
                    // The frame decides again after the rollback, and holds
                    // that decision past its budget: the frame ends.
                    tokio::time::sleep(budget).await;
                    let _ = release.send(());
                    return TestResult::Ok(());
                }
                // The frame decides again after the first rollback; a second
                // grant end is pending at that decision and rolls back too.
                board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
                let (at_hold, writer) =
                    board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
                let remove = json!({"method":"remove_member","params":{"board":"granted","agent":"event-reader"}});
                let second = async {
                    tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
                    let _ = release.send(());
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    writer.send(())?;
                    TestResult::Ok(())
                };
                let (removed, stepped) = tokio::join!(h.rpc_as(false, None, remove), second);
                stepped?;
                assert_eq!(removed?.0, StatusCode::SERVICE_UNAVAILABLE);
            }
            TestResult::Ok(())
        };
        let (removed, stepped) = tokio::join!(h.rpc_as(false, None, remove), steps);
        stepped?;
        let committed = outcome == "commit";
        let expected = if committed {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        assert_eq!(removed?.0, expected);
        if outcome.contains("rollback") {
            let event = stream
                .next_where(|message| notification(message) == "notifications/events/event")
                .await?;
            assert_eq!(event["params"]["data"]["cursor"], cursor);
            let cursor = event_test_write(&h, "granted").await?;
            let fresh = stream
                .next_where(|message| notification(message) == "notifications/events/event")
                .await?;
            assert_eq!(fresh["params"]["data"]["cursor"], cursor);
        } else {
            assert!(
                drain(&mut stream)
                    .await?
                    .iter()
                    .all(|message| notification(message) != "notifications/events/event"),
                "{outcome}"
            );
        }
        drop(stream);
        h.finish().await?;
    }
    Ok(())
}

/// A held frame registers its grant watch while a grant end of another
/// board waits after a failed commit, so the registration waits for most of
/// the budget; after the rollback the frame's decision is held for less
/// than a whole budget but past the end of the first one. The stream ends
/// with no event.
async fn registration_past_the_budget(
    h: &Harness,
    gate: &board_http::test_support::EgressGate,
    queued: tokio::sync::mpsc::UnboundedReceiver<Bytes>,
    stream: &mut SseStream,
    budget: Duration,
) -> TestResult {
    let handoff = Duration::from_secs(10);
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    held.until("notifications/events/active", 1, "stream did not start")
        .await?;
    event_test_write(h, "granted").await?;
    held.until("notifications/events/event", 1, "no held board event")
        .await?;
    board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
    let (at_hold, writer) = board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
    let (checked, release) = gate.pause_next_decision();
    let remove =
        json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}});
    let steps = async {
        tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
        gate.open();
        tokio::time::sleep(budget * 3 / 5).await;
        writer.send(())?;
        tokio::time::timeout(handoff, checked).await??;
        tokio::time::sleep(budget / 2).await;
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (removed, stepped) = tokio::join!(h.rpc_as(false, None, remove), steps);
    stepped?;
    assert_eq!(removed?.0, StatusCode::SERVICE_UNAVAILABLE);
    let left = drain(stream).await?;
    assert!(
        left.iter()
            .all(|message| notification(message) != "notifications/events/event"),
        "a frame went out past its budget"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_resume_refuses_revoked_board_before_activation() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Events, None, true).await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    let mut params =
        json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":null});
    let mut stream = h.open_stream(&token, &params).await?;
    let active = stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    drop(stream);
    params["cursor"] = active["params"]["cursor"].clone();
    h.fixture_membership("remove_member", "granted", "event-reader")
        .await?;
    let first = h
        .open_stream(&token, &params)
        .await?
        .next(Duration::from_secs(5))
        .await?
        .ok_or("missing access error")?;
    assert_eq!(first["error"]["code"], -32602);
    assert_eq!(first["error"]["data"]["reason"], "not_found");
    assert_eq!(first["error"]["message"], "board not found");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_idle_wake_skips_membership_queries_for_hidden_events() -> TestResult {
    for arguments in [json!({}), json!({"boards":["granted"]})] {
        assert_hosted_mcp_idle_wake(arguments).await?;
    }
    Ok(())
}

async fn assert_hosted_mcp_idle_wake(arguments: Value) -> TestResult {
    use board_store_sqlite::test_support::{
        AuthAction, AuthContext, Authorization, Step, on_every_reader, set_query_probe,
    };
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Events, None, true).await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    for board in ["granted", "hidden"] {
        event_test_write(&h, board).await?;
    }
    assert_eq!(
        h.rpc(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["hidden#1"]
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    let store = h.board.store();
    let hidden = store.resolve_board(&"hidden".parse()?).await?;
    let (finished, mut reads_finished) = tokio::sync::mpsc::unbounded_channel();
    set_query_probe(
        &h.sqlite,
        Some(Arc::new(move |step, _| {
            if step == Step::Commit {
                let _ = finished.send(());
            }
        })),
    );
    let reads = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&reads);
    on_every_reader(&h.sqlite, move |conn| {
        let observed = Arc::clone(&observed);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Read {
                    table_name: "board_members",
                    ..
                }
            ) {
                observed.fetch_add(1, Relaxed);
            }
            Authorization::Allow
        }))
        .map_err(|error| board_store::StoreError::Internal(error.to_string()))
    })
    .await?;
    let mut stream = h
        .open_stream(
            &token,
            &json!({
                "name":"fleet_board.board_event","arguments":arguments,"cursor":null
            }),
        )
        .await?;
    stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    // Wait for the initial page and the wake probe to finish their reads.
    for _ in 0..2 {
        tokio::time::timeout(Duration::from_secs(5), reads_finished.recv())
            .await?
            .ok_or("wake read did not finish")?;
    }
    let before = reads.load(Relaxed);
    store
        .update_board(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            hidden,
            board_core::input::BoardPatch {
                name: Some("Hidden board".into()),
                ..Default::default()
            },
        )
        .await?;
    assert!(stream.next(Duration::from_millis(200)).await.is_err());
    assert_eq!(
        reads.load(Relaxed),
        before,
        "hidden traffic must not query grants"
    );
    assert_eq!(
        h.rpc(json!({"method":"move_item","params":{
            "item":"hidden#1","to":{"status":"Done"}
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), reads_finished.recv())
            .await
            .is_err(),
        "a recount with an ungranted source must not wake the stream"
    );
    assert_eq!(
        h.rpc(json!({"method":"update_item","params":{
            "item":"granted#1","remove_dependencies":["hidden#1"]
        }}))
        .await?
        .0,
        StatusCode::OK
    );
    tokio::time::timeout(
        Duration::from_secs(3),
        stream.next_where(|message| {
            notification(message) == "notifications/events/active"
                && message["params"]["truncated"] == true
        }),
    )
    .await
    .map_err(|_| "ordinary partial-scope event did not wake MCP")??;
    if arguments.get("boards").is_some() {
        drop(stream);
        return h.finish().await;
    }
    assert_eq!(
        h.rpc_as(
            false,
            None,
            json!({"method":"add_member","params":{
                "board":"hidden","agent":"event-reader"
            }})
        )
        .await?
        .0,
        StatusCode::OK
    );
    let cursor = event_test_write(&h, "hidden").await?;
    stream
        .next_where(|message| message["params"]["data"]["cursor"] == cursor)
        .await?;
    drop(stream);
    h.finish().await
}

/// A query probe that makes each hosted event read stop at its deadline
/// after its first withheld window, with a query budget of 100 ms.
fn deadline_stop_probe() -> board_store_sqlite::test_support::Probe {
    use board_store_sqlite::test_support::Step;
    use std::cell::Cell;
    thread_local! {
        static CHECKS: Cell<usize> = const { Cell::new(0) };
    }
    Arc::new(|step, _| match step {
        Step::EventScan => {
            let count = CHECKS.with(|checks| {
                let current = checks.get();
                checks.set(current + 1);
                current
            });
            if count == 2 {
                CHECKS.with(|checks| checks.set(0));
                std::thread::sleep(Duration::from_millis(110));
            }
        }
        Step::End => CHECKS.with(|checks| checks.set(0)),
        _ => {}
    })
}

/// Copies the event at `seq` `copies` times to the end of the log.
fn copy_event(h: &Harness, seq: i64, copies: i64) -> TestResult {
    let db = board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?;
    db.execute(
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?)
         INSERT INTO events(tag,at,board_id,item_id,actor,actor_name,kind,data)
         SELECT tag,at,board_id,item_id,actor,actor_name,kind,data FROM events,n WHERE seq=?",
        [copies, seq],
    )?;
    Ok(())
}

type WakeReads = tokio::sync::mpsc::UnboundedReceiver<board_http::test_support::McpWakeRead>;

/// The next read of an `/mcp` wake scan.
async fn next_wake_read(
    reads: &mut WakeReads,
) -> TestResult<board_http::test_support::McpWakeRead> {
    Ok(tokio::time::timeout(Duration::from_secs(15), reads.recv())
        .await
        .map_err(|_| "no wake read")?
        .ok_or("the wake reads ended")?)
}

/// Reads the wake reads up to the first that reaches the end of the log
/// with no row for the caller: that read, and the number of reads before
/// it that stopped at their deadline. A wake read that finds a row is an
/// error.
async fn wake_scan_end(
    reads: &mut WakeReads,
) -> TestResult<(board_http::test_support::McpWakeRead, usize)> {
    use board_http::test_support::McpWakeOutcome;
    // One bound for the whole wait: a scan that keeps stopping at its
    // deadline and never reaches the end of the log fails the test.
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut stops = 0;
        loop {
            let read = reads.recv().await.ok_or("the wake reads ended")?;
            match read.outcome {
                McpWakeOutcome::Stopped => stops += 1,
                McpWakeOutcome::End => return TestResult::Ok((read, stops)),
                McpWakeOutcome::Found => return Err("a wake read found a withheld row".into()),
                McpWakeOutcome::Failed => {}
            }
        }
    })
    .await
    .map_err(|_| "the wake scan did not reach the end of the log")?
}

/// A one-shot pause of a wake scan: the first end hears when a scan waits
/// at the pause, and the second end lets it go on.
type WakePause = (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
);

/// `/mcp` settings whose stream heartbeat fires only on `beat`: no
/// heartbeat ends a wake scan while a test holds it at a pause.
fn manual_heartbeat_tuning(
    beat: board_mcp::ManualHeartbeat,
) -> board_http::test_support::McpTuning {
    board_http::test_support::McpTuning {
        stream_timing: board_mcp::StreamTiming {
            manual_heartbeat: Some(beat),
            ..board_mcp::StreamTiming::default()
        },
        ..board_http::test_support::McpTuning::default()
    }
}

/// Fires `beat`, when there is one, and waits until a wake scan waits at
/// `pause`, a point before its first read. Gives the end that lets the
/// scan go on. Each read so far is of an earlier scan, and this drops it.
/// The caller fires a beat only while the stream waits idle in a scan.
async fn wake_held(
    pause: WakePause,
    reads: &mut WakeReads,
    beat: Option<board_mcp::ManualHeartbeat>,
) -> TestResult<tokio::sync::oneshot::Sender<()>> {
    let (paused, release) = pause;
    if let Some(beat) = beat {
        beat.beat();
    }
    tokio::time::timeout(Duration::from_secs(15), paused)
        .await
        .map_err(|_| "the wake scan did not reach its pause")?
        .map_err(|_| "the wake scan pause was dropped")?;
    while reads.try_recv().is_ok() {}
    Ok(release)
}

/// Fires `beat`, when there is one, waits until a wake scan waits at
/// `pause`, a point before its first read, runs `during` while it waits,
/// and gives the first read of that scan.
async fn held_wake_read(
    pause: WakePause,
    reads: &mut WakeReads,
    beat: Option<board_mcp::ManualHeartbeat>,
    during: impl Future<Output = TestResult>,
) -> TestResult<board_http::test_support::McpWakeRead> {
    let release = wake_held(pause, reads, beat).await?;
    during.await?;
    release
        .send(())
        .map_err(|()| "the paused wake scan ended")?;
    next_wake_read(reads).await
}

/// Pauses the next wake scan inside the stream's log watch, after its
/// grant snapshot, fires `beat` to start that scan, runs `during` while it
/// waits, and gives the first read of that scan.
async fn paused_wake_read(
    gate: &board_http::test_support::EgressGate,
    reads: &mut WakeReads,
    beat: board_mcp::ManualHeartbeat,
    during: impl Future<Output = TestResult>,
) -> TestResult<board_http::test_support::McpWakeRead> {
    held_wake_read(gate.pause_next_wake_scan(), reads, Some(beat), during).await
}

/// Fires `beat` and waits until a wake scan waits at `pause`, armed with
/// `pause_next_wake_grants` (before its grant watch and its grant
/// snapshot), drops each earlier wake read, runs `change` while the scan
/// waits, and checks the first read of the held scan: it starts at the
/// stream's cursor and finds a row.
async fn found_after_grant_change(
    pause: WakePause,
    reads: &mut WakeReads,
    beat: board_mcp::ManualHeartbeat,
    change: impl Future<Output = TestResult>,
) -> TestResult {
    use board_http::test_support::McpWakeOutcome;
    let first = held_wake_read(pause, reads, Some(beat), change).await?;
    assert_eq!(
        (first.from, first.outcome),
        (first.after, McpWakeOutcome::Found),
        "the held wake scan did not find the row from the stream's cursor"
    );
    Ok(())
}

/// The next message of `stream` that `keep` accepts. One bound holds for
/// the whole wait: heartbeats and other messages count against it.
async fn next_within(
    stream: &mut SseStream,
    limit: Duration,
    keep: impl Fn(&Value) -> bool,
) -> TestResult<Value> {
    tokio::time::timeout(limit, stream.next_where(keep))
        .await
        .map_err(|_| "the stream did not send the message in time")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_idle_stream_settles_after_a_withheld_backlog() -> TestResult {
    // The default heartbeat, and one shorter than the wake's backlog scan.
    for heartbeat in [None, Some(Duration::from_millis(250))] {
        assert_idle_stream_settles(heartbeat).await?;
    }
    Ok(())
}

async fn assert_idle_stream_settles(heartbeat: Option<Duration>) -> TestResult {
    use board_store_sqlite::test_support::{set_query_budget, set_query_probe};

    let mode = heartbeat.map_or(McpMode::Events, |heartbeat| {
        McpMode::EventsTuned(board_http::test_support::McpTuning {
            stream_timing: board_mcp::StreamTiming {
                heartbeat,
                ..board_mcp::StreamTiming::default()
            },
            ..board_http::test_support::McpTuning::default()
        })
    });
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let mut reads = gate.watch_wake_reads();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        mode,
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    let opened = h
        .mcp(
            true,
            Some(&token),
            &mcp_events(
                1,
                "events/poll",
                &json!({"name":"fleet_board.board_event","arguments":{},"cursor":null}),
            ),
        )
        .await?;
    let cursor = opened.rpc_ok()["cursor"].clone();
    event_test_write(&h, "hidden").await?;
    let hidden = i64::try_from(h.board.store().head().await?.seq.0)?;
    copy_event(&h, hidden, 4096)?;
    set_query_budget(&h.sqlite, Duration::from_millis(100));
    set_query_probe(&h.sqlite, Some(deadline_stop_probe()));
    let mut stream = h
        .open_stream(
            &token,
            &json!({"name":"fleet_board.board_event","arguments":{},"cursor":cursor}),
        )
        .await?;
    stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    // The wake scan crosses the withheld backlog in deadline stops, across
    // heartbeats, and reaches the end of the log.
    let settled = wake_scan_end(&mut reads).await;
    set_query_probe(&h.sqlite, None);
    let (_, stops) = settled?;
    assert!(stops > 0, "the wake scan took {stops} deadline stops");
    let next = event_test_write(&h, "granted").await?;
    next_within(&mut stream, Duration::from_secs(15), |message| {
        message["params"]["data"]["cursor"] == next
    })
    .await?;
    drop(stream);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_wake_scan_restarts_after_a_grant() -> TestResult {
    use board_store_sqlite::test_support::{set_query_budget, set_query_probe};

    let beat = board_mcp::ManualHeartbeat::new();
    let tuning = manual_heartbeat_tuning(beat);
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let mut reads = gate.watch_wake_reads();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::EventsTuned(tuning),
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    h.create_fixture_board("sealed").await?;
    for board in ["granted", "hidden", "sealed"] {
        event_test_write(&h, board).await?;
    }
    let write = |params| async { h.rpc(params).await.map(|reply| reply.0) };
    assert_eq!(
        write(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["hidden#1","sealed#1"]
        }}))
        .await?,
        StatusCode::OK
    );
    let params = |cursor: Value| json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":cursor});
    let opened = h
        .mcp(
            true,
            Some(&token),
            &mcp_events(1, "events/poll", &params(Value::Null)),
        )
        .await?;
    let cursor = opened.rpc_ok()["cursor"].clone();
    // A recount from `hidden`, then a long range of recounts from `sealed`.
    for item in ["hidden#1", "sealed#1"] {
        assert_eq!(
            write(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
                .await?,
            StatusCode::OK
        );
    }
    let sealed = i64::try_from(h.board.store().head().await?.seq.0)?;
    copy_event(&h, sealed, 4096)?;
    set_query_budget(&h.sqlite, Duration::from_millis(100));
    set_query_probe(&h.sqlite, Some(deadline_stop_probe()));
    let mut stream = h.open_stream(&token, &params(cursor)).await?;
    stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    let settled = wake_scan_end(&mut reads).await;
    if settled.is_err() {
        set_query_probe(&h.sqlite, None);
    }
    settled?;
    // The grant commits while the next wake scan waits before its grant
    // snapshot. The grant makes the first recount readable: the scan
    // starts again at the stream's cursor and finds it at its first read.
    set_query_probe(&h.sqlite, None);
    set_query_budget(
        &h.sqlite,
        Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS),
    );
    found_after_grant_change(gate.pause_next_wake_grants(), &mut reads, beat, async {
        assert_eq!(
            h.rpc_as(
                false,
                None,
                json!({"method":"add_member","params":{"board":"hidden","agent":"event-reader"}}),
            )
            .await?
            .0,
            StatusCode::OK
        );
        Ok(())
    })
    .await?;
    let recount = next_within(&mut stream, Duration::from_secs(15), |message| {
        notification(message) == "notifications/events/event"
    })
    .await
    .map_err(|_| "the wake did not see the newly granted recount")?;
    assert_eq!(recount["params"]["data"]["kind"], "item_updated");
    drop(stream);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_wake_scan_restarts_after_a_revoke_and_regrant() -> TestResult {
    use board_store_sqlite::test_support::{set_query_budget, set_query_probe};

    let beat = board_mcp::ManualHeartbeat::new();
    let tuning = manual_heartbeat_tuning(beat);
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let mut reads = gate.watch_wake_reads();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::EventsTuned(tuning),
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    h.create_fixture_board("sealed").await?;
    for board in ["granted", "hidden", "sealed"] {
        event_test_write(&h, board).await?;
    }
    let member = |method: &str| {
        h.rpc_as(
            false,
            None,
            json!({"method":method,"params":{"board":"hidden","agent":"event-reader"}}),
        )
    };
    assert_eq!(member("add_member").await?.0, StatusCode::OK);
    let write = |params| async { h.rpc(params).await.map(|reply| reply.0) };
    assert_eq!(
        write(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["hidden#1","sealed#1"]
        }}))
        .await?,
        StatusCode::OK
    );
    let params = |cursor: Value| json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":cursor});
    let opened = h
        .mcp(
            true,
            Some(&token),
            &mcp_events(1, "events/poll", &params(Value::Null)),
        )
        .await?;
    let cursor = opened.rpc_ok()["cursor"].clone();
    assert_eq!(
        write(json!({"method":"move_item","params":{"item":"sealed#1","to":{"status":"Done"}}}))
            .await?,
        StatusCode::OK
    );
    let sealed = i64::try_from(h.board.store().head().await?.seq.0)?;
    copy_event(&h, sealed, 4096)?;
    set_query_budget(&h.sqlite, Duration::from_millis(100));
    set_query_probe(&h.sqlite, Some(deadline_stop_probe()));
    // The pause is armed before the stream opens: the stream's first wake
    // scan pauses after its grant snapshot. During the pause the grant
    // ends, the recount from `hidden` commits, and more withheld recounts
    // follow it.
    let pause = gate.pause_next_wake_scan();
    let mut stream = h.open_stream(&token, &params(cursor)).await?;
    stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    let first =
        held_wake_read(pause, &mut reads, None, async {
            assert_eq!(member("remove_member").await?.0, StatusCode::OK);
            assert_eq!(
            write(json!({"method":"move_item","params":{"item":"hidden#1","to":{"status":"Done"}}}))
                .await?,
            StatusCode::OK
        );
            copy_event(&h, sealed, 2048)
        })
        .await;
    let settled = match first {
        // The first read of the paused scan is a read of the stream's log
        // watch at the stream's cursor and must stop at the query deadline.
        Ok(first) if first.from == first.after => {
            use board_http::test_support::McpWakeOutcome;
            match first.outcome {
                McpWakeOutcome::Stopped => wake_scan_end(&mut reads).await.map(|_| ()),
                other => Err(format!(
                    "expected first wake read to stop at deadline, got: {other:?}"
                )
                .into()),
            }
        }
        Ok(first) => {
            Err(format!("the first wake read is not at the stream's cursor: {first:?}").into())
        }
        Err(error) => Err(error),
    };
    if settled.is_err() {
        set_query_probe(&h.sqlite, None);
    }
    settled?;
    // Regrant the board without sending a heartbeat: the stream wakes from
    // the MemberJoined feed event and reads the recount.
    assert_eq!(member("add_member").await?.0, StatusCode::OK);
    let recount = next_within(&mut stream, Duration::from_secs(20), |message| {
        notification(message) == "notifications/events/event"
    })
    .await;
    set_query_probe(&h.sqlite, None);
    let recount = recount.map_err(|_| "the wake did not see the regranted recount")?;
    assert_eq!(recount["params"]["data"]["kind"], "item_updated");
    drop(stream);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_wake_scan_keeps_the_head_after_the_end_of_the_log() -> TestResult {
    use board_http::test_support::McpWakeOutcome;
    use board_store_sqlite::test_support::{
        Step, evict_scan_continuations, scan_continuations, set_query_budget, set_query_probe,
    };
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let beat = board_mcp::ManualHeartbeat::new();
    let tuning = manual_heartbeat_tuning(beat);
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let mut reads = gate.watch_wake_reads();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::EventsTuned(tuning),
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["granted", "hidden"]).await?;
    h.create_fixture_board("sealed").await?;
    for board in ["granted", "hidden", "hidden", "sealed"] {
        event_test_write(&h, board).await?;
    }
    let member = |method: &str| {
        h.rpc_as(
            false,
            None,
            json!({"method":method,"params":{"board":"hidden","agent":"event-reader"}}),
        )
    };
    let write = |params| async { h.rpc(params).await.map(|reply| reply.0) };
    assert_eq!(
        write(json!({"method":"update_item","params":{
            "item":"granted#1","add_dependencies":["hidden#1","hidden#2","sealed#1"]
        }}))
        .await?,
        StatusCode::OK
    );
    let params = |cursor: Value| json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":cursor});
    let opened = h
        .mcp(
            true,
            Some(&token),
            &mcp_events(1, "events/poll", &params(Value::Null)),
        )
        .await?;
    let cursor = opened.rpc_ok()["cursor"].clone();
    // A recount from `hidden`, then a long withheld range of recounts from
    // `sealed`.
    for item in ["hidden#1", "sealed#1"] {
        assert_eq!(
            write(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
                .await?,
            StatusCode::OK
        );
    }
    let sealed = i64::try_from(h.board.store().head().await?.seq.0)?;
    copy_event(&h, sealed, 4096)?;
    set_query_budget(&h.sqlite, Duration::from_millis(100));
    set_query_probe(&h.sqlite, Some(deadline_stop_probe()));
    let mut stream = h.open_stream(&token, &params(cursor)).await?;
    stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    let examined = Arc::new(AtomicUsize::new(0));
    let counted: board_store_sqlite::test_support::Probe = Arc::new({
        let examined = Arc::clone(&examined);
        move |step, _| {
            if step == Step::EventScan {
                examined.fetch_add(1, SeqCst);
            }
        }
    });
    let checked = async {
        // The wake scan crosses the withheld range in deadline stops and
        // reaches the end of the log.
        let (end, stops) = wake_scan_end(&mut reads).await?;
        assert!(stops > 0, "the wake scan took {stops} deadline stops");
        let head = h.board.store().head().await?;
        // No scan runs until the next beat: the store's probe and budget
        // change before that scan.
        set_query_probe(&h.sqlite, Some(Arc::clone(&counted)));
        set_query_budget(
            &h.sqlite,
            Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS),
        );
        evict_scan_continuations(&h.sqlite);
        examined.store(0, SeqCst);
        // The beat starts the next wake scan. It starts at the head that the
        // last scan read before its first read, reads that head again, and
        // pauses before its first read. During the pause an event commits
        // on `hidden`. A visible event wakes the stream and moves its
        // cursor, so the event is on a board that the caller cannot read.
        let mut appended = None;
        let next = held_wake_read(
            gate.pause_next_wake_after_head(),
            &mut reads,
            Some(beat),
            async {
                event_test_write(&h, "hidden").await?;
                appended = Some(h.board.store().head().await?);
                Ok(())
            },
        )
        .await?;
        let appended = appended.ok_or("no head after the append")?;
        assert!(head.seq < appended.seq);
        assert_eq!((next.after, next.from, next.outcome), (end.after, head, McpWakeOutcome::End));
        let examined = examined.load(SeqCst);
        assert!(examined < 8, "the wake scan examined {examined} withheld rows again");
        assert_eq!(scan_continuations(&h.sqlite), 0);
        // The scan keeps the head that it read before the append: the next
        // scan starts there, before the appended event, and reads it.
        let mut grants_pause = None;
        let next = paused_wake_read(&gate, &mut reads, beat, async {
            grants_pause = Some(gate.pause_next_wake_grants());
            Ok(())
        })
        .await?;
        assert_eq!((next.after, next.from, next.outcome), (end.after, head, McpWakeOutcome::End));

        // A new grant commits while the next wake scan waits before its
        // grant snapshot: that scan starts at the stream's cursor and finds
        // the recount that the grant makes readable.
        let pause = grants_pause.take().ok_or("the grant pause is not armed")?;
        found_after_grant_change(pause, &mut reads, beat, async {
            assert_eq!(member("add_member").await?.0, StatusCode::OK);
            Ok(())
        })
        .await?;
        let recount = next_within(&mut stream, Duration::from_secs(15), |message| {
            notification(message) == "notifications/events/event"
        })
        .await?;
        assert_eq!(recount["params"]["data"]["kind"], "item_updated");
        let (end, _) = wake_scan_end(&mut reads).await?;
        let head = h.board.store().head().await?;

        // A revoke and a regrant: the next scan starts at the head that the
        // last scan kept, and pauses after its grant snapshot. During the
        // pause the grant ends and a recount from `hidden` commits, and the
        // pause of the next scan before its grant snapshot is armed. The
        // scan reaches the end of the log and keeps the head with the ended
        // grant's watch.
        let paused = paused_wake_read(&gate, &mut reads, beat, async {
            assert_eq!(member("remove_member").await?.0, StatusCode::OK);
            assert_eq!(
                write(json!({"method":"move_item","params":{"item":"hidden#2","to":{"status":"Done"}}}))
                    .await?,
                StatusCode::OK
            );
            grants_pause = Some(gate.pause_next_wake_grants());
            Ok(())
        })
        .await?;
        assert_eq!(
            (paused.after, paused.from, paused.outcome),
            (end.after, head, McpWakeOutcome::End)
        );
        // The regrant commits while the next scan waits before its grant
        // watch and its grant snapshot: no scan runs with the smaller grant
        // set, and the next grant snapshot is the same as the paused
        // scan's. Only the ended grant makes that scan start at the
        // stream's cursor.
        let pause = grants_pause.take().ok_or("the grant pause is not armed")?;
        found_after_grant_change(pause, &mut reads, beat, async {
            assert_eq!(member("add_member").await?.0, StatusCode::OK);
            Ok(())
        })
        .await?;
        let recount = next_within(&mut stream, Duration::from_secs(15), |message| {
            notification(message) == "notifications/events/event"
        })
        .await?;
        assert_eq!(recount["params"]["data"]["kind"], "item_updated");

        // A readable event that commits after a scan's head read: the scan
        // starts at the kept head, finds the event at its first read, and
        // the stream sends it.
        let (end, _) = wake_scan_end(&mut reads).await?;
        let head = h.board.store().head().await?;
        let mut written = None;
        let first = held_wake_read(
            gate.pause_next_wake_after_head(),
            &mut reads,
            Some(beat),
            async {
                written = Some(event_test_write(&h, "granted").await?);
                Ok(())
            },
        )
        .await?;
        assert_eq!(
            (first.after, first.from, first.outcome),
            (end.after, head, McpWakeOutcome::Found)
        );
        let written = written.ok_or("no cursor for the readable event")?;
        next_within(&mut stream, Duration::from_secs(15), |message| {
            message["params"]["data"]["cursor"] == written
        })
        .await?;
        TestResult::Ok(())
    }
    .await;
    set_query_probe(&h.sqlite, None);
    checked?;
    drop(stream);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_sse_limit_is_shared_and_released_on_disconnect() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let mut streams = Vec::new();
    for i in 0..16 {
        let path = if i % 2 == 0 {
            "/api/v1/events"
        } else {
            "/api/v1/inbox/events"
        };
        let stream = h.tcp(path, &auth).await?;
        assert_eq!(stream.status(), StatusCode::OK);
        streams.push(stream);
    }
    assert_eq!(
        h.tcp("/api/v1/events?board=missing", &auth).await?.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    drop(streams.pop());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = h.tcp("/api/v1/events?board=missing", &auth).await?.status();
            if status == StatusCode::NOT_FOUND {
                return Ok::<(), Box<dyn Error + Send + Sync>>(());
            }
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    assert_eq!(
        h.tcp("/api/v1/events", &auth).await?.status(),
        StatusCode::OK
    );
    drop(streams);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_rechecks_only_selected_and_referenced_boards() -> TestResult {
    for referenced in [false, true] {
        let (gate, queued) = board_http::test_support::EgressGate::new();
        let h = Harness::start_gated(
            None,
            None,
            "127.0.0.1:0",
            McpMode::Events,
            Some(Arc::clone(&gate)),
            true,
        )
        .await?;
        let token = event_test_boards(&h, &["granted", "other"]).await?;
        event_test_write(&h, "granted").await?;
        event_test_write(&h, "other").await?;
        if referenced {
            let (status, _) = h
                .rpc(
                    json!({"method":"mark_duplicate","params":{"item":"granted#1","of":"other#1"}}),
                )
                .await?;
            assert_eq!(status, StatusCode::OK);
        }
        let mut held = StreamHold {
            queued,
            buffer: String::new(),
            messages: Vec::new(),
        };
        let mut stream = h.open_stream(&token, &json!({"name":"fleet_board.board_event","arguments":{"boards":["granted"]},"cursor":null})).await?;
        gate.open();
        stream
            .next_where(|message| notification(message) == "notifications/events/active")
            .await?;
        let (checked, release) = gate.pause_next_decision();
        let (status, updated) = h
            .rpc(json!({"method":"update_item","params":{"item":"granted#1","title":"Buffered update"}}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let cursor = &updated["result"]["cursor"];
        held.until("notifications/events/event", 1, "no buffered board event")
            .await?;
        let buffered = held
            .messages
            .iter()
            .find(|message| notification(message) == "notifications/events/event")
            .ok_or("no buffered board event")?;
        let envelope = &buffered["params"]["data"];
        assert_eq!(&envelope["cursor"], cursor);
        assert_eq!(
            envelope["data"]["item"].get("duplicate_of").is_some(),
            referenced
        );
        tokio::time::timeout(Duration::from_secs(5), checked).await??;
        let (status, _) = h
            .rpc_as(
                false,
                None,
                json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        release.send(()).map_err(|()| "frame was not held")?;
        if referenced {
            assert!(stream.next(Duration::from_secs(5)).await?.is_none());
        } else {
            let buffered = stream
                .next_where(|message| notification(message) == "notifications/events/event")
                .await?;
            assert_eq!(&buffered["params"]["data"]["cursor"], cursor);
            let cursor = event_test_write(&h, "granted").await?;
            let fresh = stream
                .next_where(|message| notification(message) == "notifications/events/event")
                .await?;
            assert_eq!(fresh["params"]["data"]["cursor"], cursor);
        }
        drop(stream);
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_events_recheck_queued_events_and_revocation() -> TestResult {
    let (gate, mut queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_gated(
        None,
        None,
        "127.0.0.1:0",
        McpMode::Off,
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let token = event_test_boards(&h, &["removed", "retained"]).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let mut body = h.tcp("/api/v1/events", &auth).await?.into_body();
    let cursor = event_test_write(&h, "removed").await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = queued.recv().await {
            if String::from_utf8_lossy(&chunk).contains(&cursor) {
                return Ok(());
            }
        }
        Err("egress gate closed")
    })
    .await??;
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"remove_member","params":{"board":"removed","agent":"event-reader"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let ungranted = event_test_write(&h, "removed").await?;
    let retained = event_test_write(&h, "retained").await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = queued.recv().await {
            let text = String::from_utf8_lossy(&chunk);
            assert!(!text.contains(&ungranted));
            if text.contains(&retained) {
                return Ok(());
            }
        }
        Err("egress gate closed")
    })
    .await??;
    gate.open();
    assert_eq!(
        next_message(&mut body, &mut SseParser::new())
            .await?
            .id
            .as_deref(),
        Some(retained.as_str())
    );
    assert_eq!(
        h.tcp("/api/v1/events?board=removed", &auth).await?.status(),
        StatusCode::NOT_FOUND
    );
    h.fixture_membership("add_member", "removed", "event-reader")
        .await?;
    let granted = event_test_write(&h, "removed").await?;
    let mut parser = SseParser::new();
    assert_eq!(
        next_message(&mut body, &mut parser).await?.event.as_deref(),
        Some("member_joined")
    );
    assert_eq!(
        next_message(&mut body, &mut parser).await?.id.as_deref(),
        Some(granted.as_str())
    );

    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"disable_agent","params":{"agent":"event-reader"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    event_test_write(&h, "retained").await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await?
            .is_none()
    );
    assert_eq!(
        h.tcp("/api/v1/events", &auth).await?.status(),
        StatusCode::UNAUTHORIZED
    );
    h.finish().await
}

/// Both listeners: a client that stops reading an event stream is cut off
/// at the connection write deadline, and it never holds up a writer (#174
/// review run 1, R1-D04). The clients are real connections that stop
/// reading; nothing is signalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_that_stops_reading_is_closed_at_the_write_deadline() -> TestResult {
    let h = Harness::start_with_write_deadline(Duration::from_millis(300)).await?;
    let item = create_item(&h, "stall").await?;
    let before = board_http::test_support::stalled_closes();
    // The Unix socket (the local administrator) and TCP (an agent token, on
    // a socket with a small receive buffer).
    let uds = h.uds(get("/api/v1/events")?).await?;
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(4096)?;
    let io = socket.connect(h.address).await?;
    let request = Request::builder()
        .uri("/api/v1/events")
        .header("Host", h.address.to_string())
        .header("Authorization", h.bearer.as_str())
        .body(Full::new(Bytes::new()))?;
    let tcp = send(io, request).await?;
    assert_eq!(uds.status(), StatusCode::OK);
    assert_eq!(tcp.status(), StatusCode::OK);
    // Neither client reads from here. Each comment event is about 15 KB, far
    // more than the socket and server buffers hold; every write commits.
    let body = "x".repeat(15 * 1024);
    for _ in 0..150 {
        let (status, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":body}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
    }
    // Both connections are closed for a stalled write (a condition).
    let mut closed = false;
    for _ in 0..200 {
        if board_http::test_support::stalled_closes() >= before + 2 {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(closed, "a stalled event stream was not closed");
    // An open event stream never ends; a closed one ends once its buffered
    // bytes are read.
    for response in [uds, tcp] {
        let _ =
            tokio::time::timeout(Duration::from_secs(10), response.into_body().collect()).await?;
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn presence_frames_are_global_ephemeral_and_share_streams_across_listeners() -> TestResult {
    let h = Harness::start_with_presence_window(Duration::from_millis(200)).await?;
    let (_, registration) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"presence-trigger"}}),
        )
        .await?;
    let trigger_token = registration["result"]["token"]
        .as_str()
        .ok_or("missing presence-trigger token")?;
    let trigger_id = registration["result"]["agent"]["id"]
        .as_str()
        .ok_or("missing presence-trigger id")?;
    let bearer = format!("Bearer {}", h.token);

    let board_response = h.uds(get("/api/v1/events?presence=1")?).await?;
    assert_eq!(board_response.status(), StatusCode::OK);
    let inbox_response = h
        .tcp(
            "/api/v1/inbox/events?presence=1",
            &[("Authorization", &bearer)],
        )
        .await?;
    assert_eq!(inbox_response.status(), StatusCode::OK);
    let no_presence_response = h
        .tcp("/api/v1/events", &[("Authorization", &bearer)])
        .await?;
    assert_eq!(no_presence_response.status(), StatusCode::OK);
    let mut board_body = board_response.into_body();
    let mut inbox_body = inbox_response.into_body();
    let mut no_presence_body = no_presence_response.into_body();

    let head = h.board.store().head().await?;
    let (_, whoami) = h
        .rpc_as(
            true,
            Some(trigger_token),
            json!({"method":"whoami","params":{}}),
        )
        .await?;
    assert_eq!(whoami["result"]["agent"]["id"], trigger_id);

    let mut initial_revisions = Vec::new();
    for body in [&mut board_body, &mut inbox_body] {
        let frame = next_message(body, &mut SseParser::new()).await?;
        assert_eq!(frame.event.as_deref(), Some("presence"));
        assert!(frame.id.is_none());
        let data: Value = serde_json::from_str(&frame.data)?;
        assert_eq!(data["agent"]["id"], trigger_id);
        assert_eq!(data["presence"]["state"], "active");
        initial_revisions.push(
            data["presence_rev"]["counter"]
                .as_u64()
                .ok_or("missing presence revision")?,
        );
        assert!(data["agent"].get("presence").is_none());
    }
    assert_eq!(h.board.store().head().await?, head);
    assert!(
        h.board
            .store()
            .events_after(&head, &EventFilter::default(), 10)
            .await?
            .is_empty(),
        "presence transitions must not enter the durable event log"
    );

    let before_disable = h.board.store().head().await?;
    let (_, disabled) = h
        .rpc_as(
            false,
            None,
            json!({"method":"disable_agent","params":{"agent":"presence-trigger"}}),
        )
        .await?;
    assert_eq!(disabled["ok"], true, "disable_agent failed");
    for (body, previous_revision) in [
        (&mut board_body, initial_revisions[0]),
        (&mut inbox_body, initial_revisions[1]),
    ] {
        let mut parser = SseParser::new();
        // With the 200 ms window, a stall between the trigger's request and the
        // disable lets the window lapse first, so an `inactive` frame for the
        // trigger may come before `disabled`.
        let data = loop {
            let frame = next_message(body, &mut parser).await?;
            if frame.event.as_deref() == Some("agent_updated") {
                assert!(frame.id.is_some());
                continue;
            }
            assert_eq!(frame.event.as_deref(), Some("presence"));
            let data: Value = serde_json::from_str(&frame.data)?;
            assert_eq!(data["agent"]["id"], trigger_id);
            if data["presence"]["state"] != "inactive" {
                break data;
            }
        };
        assert_eq!(data["presence"]["state"], "disabled");
        assert!(
            data["presence_rev"]["counter"]
                .as_u64()
                .is_some_and(|revision| revision > previous_revision)
        );
    }
    let durable = next_message(&mut no_presence_body, &mut SseParser::new()).await?;
    assert_eq!(durable.event.as_deref(), Some("agent_updated"));
    assert!(durable.id.is_some());
    let durable_events = h
        .board
        .store()
        .events_after(&before_disable, &EventFilter::default(), 10)
        .await?;
    assert_eq!(durable_events.len(), 1);
    assert_eq!(durable_events[0].body.kind().as_str(), "agent_updated");

    // Keep both HTTP response bodies unread while sending a burst far larger
    // than everything that can absorb it: the 1,024-frame feed, each
    // handler's 256-chunk queue and the UDS and loopback TCP socket buffers
    // (at most about 10 MiB on Linux; each frame is about 200 bytes). Every
    // opted-in handler therefore lags and must send `presence_resync`, then
    // keep streaming.
    for index in 0..LAG_BURST_AGENTS {
        let agent = Agent {
            id: AgentId::new(),
            parent: None,
            expires_at: None,
            name: AgentName::parse(&format!("lag-{index}"))?,
            kind: AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            state: AgentState::Active,
            created_at: Timestamp::now(),
            last_seen_at: None,
            delivery_channels: Vec::new(),
            delivery: None,
            delivery_prefs: board_core::DeliveryPrefs::default(),
        };
        let (guard, _receiver) = h.board.presence_stream(&agent, Timestamp::now());
        drop(guard);
    }
    let post_lag_agent = Agent {
        id: AgentId::new(),
        parent: None,
        expires_at: None,
        name: AgentName::parse("post-lag")?,
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        state: AgentState::Active,
        created_at: Timestamp::now(),
        last_seen_at: None,
        delivery_channels: Vec::new(),
        delivery: None,
        delivery_prefs: board_core::DeliveryPrefs::default(),
    };
    let (post_lag_guard, _receiver) = h.board.presence_stream(&post_lag_agent, Timestamp::now());
    let post_lag_id = post_lag_agent.id.to_string();
    for body in [&mut board_body, &mut inbox_body] {
        let (resynced, received_post_lag_agent) =
            read_until_post_lag_frame(body, &post_lag_id).await?;
        assert!(resynced, "a lagged presence stream sends presence_resync");
        assert!(
            received_post_lag_agent,
            "the presence stream continues after its resync hint"
        );
    }
    drop(post_lag_guard);

    let stream_agent = h
        .board
        .store()
        .get_agent(&AgentLookup::Name(AgentName::parse("test-agent")?))
        .await?;
    let after_window = Timestamp::now();
    assert_eq!(
        h.board
            .presence_for(stream_agent.id, after_window)
            .map(|presence| presence.state),
        Some(PresenceState::Active)
    );
    drop(board_body);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        h.board
            .presence_for(stream_agent.id, after_window)
            .map(|presence| presence.state),
        Some(PresenceState::Active),
        "the TCP inbox and board streams must keep the shared agent active"
    );
    drop(inbox_body);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        h.board
            .presence_for(stream_agent.id, after_window)
            .map(|presence| presence.state),
        Some(PresenceState::Active),
        "the non-opted-in stream still holds one shared connection"
    );
    drop(no_presence_body);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if h.board
                .presence_for(stream_agent.id, after_window)
                .is_some_and(|presence| presence.state == PresenceState::Inactive)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    h.finish().await
}

#[tokio::test]
async fn refuses_non_loopback_binding() -> TestResult {
    let temp = tempfile::Builder::new()
        .prefix("fb-bind-")
        .tempdir_in("/tmp")?;
    for address in [
        "0.0.0.0:0",
        "127.0.0.2:0",
        "127.255.255.254:0",
        "192.0.2.1:0",
        "[::ffff:127.0.0.1]:0",
        "[::]:0",
    ] {
        let error = Listeners::bind(&temp.path().join("socket"), address.parse()?)
            .await
            .err()
            .ok_or("bound an unsupported address")?;
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "{address}: the bind error has the wrong kind"
        );
        assert!(
            error.to_string().contains("127.0.0.1"),
            "{address}: the bind error does not name 127.0.0.1"
        );
        assert!(
            error.to_string().contains("::1"),
            "{address}: the bind error does not name ::1"
        );
        assert!(!temp.path().join("socket").exists());
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remaining_dispatch_methods_preserve_wire_shapes() -> TestResult {
    let h = Harness::start().await?;
    let (_, created) = h
        .rpc(json!({"method":"create_board","params":{"slug":"ops","name":"Operations"}}))
        .await?;
    assert_eq!(created["ok"], true, "create_board failed");
    let start_cursor = created["result"]["cursor"].clone();
    for (method, params, field) in [
        ("daemon_status", json!({}), "subscribers"),
        ("list_boards", json!({"limit":1}), "items"),
        ("get_board", json!({"board":"ops"}), "task_statuses"),
        (
            "update_board",
            json!({"board":"ops","description":"Run book"}),
            "board",
        ),
        (
            "list_statuses",
            json!({"kind":"task","board":"ops"}),
            "statuses",
        ),
        (
            "get_board_view",
            json!({"kind":"task","board":"ops","per_status":1}),
            "columns",
        ),
    ] {
        let (status, value) = h.rpc(json!({"method":method,"params":params})).await?;
        assert_eq!(status, StatusCode::OK, "{method} failed");
        assert!(!value["result"][field].is_null(), "{method} failed");
        assert!(value["result"]["cursor"].is_string());
    }
    let (_, custom) = h.rpc(json!({"method":"create_status","params":{"kind":"task","board":"ops","name":"Extra","category":"blocked","after":"Backlog"}})).await?;
    assert_eq!(custom["ok"], true, "create_status failed");
    let (_, updated) = h.rpc(json!({"method":"update_status","params":{"kind":"task","board":"ops","status":"Extra","name":"Hold","color":"#ff0000"}})).await?;
    assert_eq!(updated["result"]["status"]["name"], "Hold");
    let (_, statuses) = h
        .rpc(json!({"method":"list_statuses","params":{"kind":"task","board":"ops"}}))
        .await?;
    let mut ids: Vec<Value> = statuses["result"]["statuses"]
        .as_array()
        .ok_or("missing statuses")?
        .iter()
        .map(|status| status["id"].clone())
        .collect();
    ids.reverse();
    let (status, _) = h
        .rpc(
            json!({"method":"reorder_statuses","params":{"kind":"task","board":"ops","order":ids}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "reorder_statuses failed");
    let (_, created_item) = h.rpc(json!({"method":"create_item","params":{"kind":"task","board":"ops","title":"first","status":"Queued"}})).await?;
    assert_eq!(created_item["ok"], true, "create_item failed");
    let (_, patched) = h.rpc(json!({"method":"update_item","params":{"item":"ops#1","title":"updated","add_labels":["server"],"create_missing":true}})).await?;
    assert_eq!(patched["result"]["item"]["title"], "updated");
    let (_, next) = h.rpc(json!({"method":"claim_next_task","params":{"board":"ops","labels":["server"]},"meta":{"actor":"agent:next"}})).await?;
    assert_eq!(
        next["result"]["task"]["owner"]["name"], "test-agent",
        "{next}"
    );
    let (_, released) = h
        .rpc(json!({"method":"release_item","params":{"item":"ops#1","to_status":"Queued"}}))
        .await?;
    assert!(released["result"]["item"]["owner"].is_null());
    let (_, comment) = h.rpc(json!({"method":"add_comment","params":{"item":"ops#1","body":"progress note","kind":"progress"}})).await?;
    assert_eq!(comment["result"]["comment_count"], 1, "add_comment failed");
    for (method, params, field) in [
        ("get_item", json!({"item":"ops#1"}), "item"),
        (
            "resolve_items",
            json!({"refs":["ops#1","ops#99","not a ref","ops#1"]}),
            "items",
        ),
        (
            "list_items",
            json!({"kind":"task","board":"ops","unowned":true,"limit":1}),
            "items",
        ),
        ("item_history", json!({"item":"ops#1","limit":1}), "items"),
        ("list_comments", json!({"item":"ops#1"}), "items"),
        (
            "events_after",
            json!({"after":start_cursor,"boards":["ops"],"item":"ops#1","limit":2}),
            "events",
        ),
    ] {
        let (status, value) = h.rpc(json!({"method":method,"params":params})).await?;
        assert_eq!(status, StatusCode::OK, "{method} failed");
        assert!(!value["result"][field].is_null(), "{method} failed");
        assert!(value["result"]["cursor"].is_string());
        if method == "item_history" {
            assert!(value["result"]["items"][0]["kind"].is_string());
        }
        if method == "resolve_items" {
            // Only the live item, once; the rest is left out with no reason.
            let items = value["result"]["items"].as_array().ok_or("items")?;
            assert_eq!(items.len(), 1, "{value}");
            assert_eq!(items[0]["ref"], "ops#1");
            assert_eq!(items[0]["item"]["board_slug"], "ops");
            assert_eq!(items[0]["item"]["title"], "updated");
        }
    }
    // `resolve_items` takes 1 to 100 refs.
    for refs in [Vec::new(), vec!["ops#1".to_owned(); 101]] {
        let (status, value) = h
            .rpc(json!({"method":"resolve_items","params":{"refs":refs}}))
            .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["error"]["code"], "invalid_request", "{value}");
    }
    // Over TCP, `resolve_items` needs a token, as every method does.
    let (status, value) = h
        .rpc_as(
            true,
            None,
            json!({"method":"resolve_items","params":{"refs":["ops#1"]}}),
        )
        .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{value}");
    assert_eq!(value["error"]["code"], "unauthorized", "{value}");
    for (method, params) in [
        (
            "delete_status",
            json!({"kind":"task","board":"ops","status":"Hold"}),
        ),
        ("delete_item", json!({"item":"ops#1","cascade":false})),
        ("delete_board", json!({"board":"ops"})),
    ] {
        let (status, value) = h.rpc(json!({"method":method,"params":params})).await?;
        assert_eq!(status, StatusCode::OK, "{method} failed");
        assert!(value["result"]["cursor"].is_string());
        assert_eq!(value["result"]["replayed"], false);
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_create_retries_survive_renamed_status_and_deleted_parent() -> TestResult {
    let h = Harness::start().await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"retry"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let (status, _) = h
        .rpc(json!({"method":"create_item","params":{"kind":"task","board":"retry","title":"Parent"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let create = json!({"method":"create_item","params":{"kind":"task","board":"retry","title":"Child","key":"child","status":"Queued","parent":"retry#1"}});
    let (status, first) = h.rpc(create.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let id = first["result"]["item"]["id"].clone();
    let (status, _) = h.rpc(json!({"method":"update_status","params":{"kind":"task","board":"retry","status":"Queued","name":"Ready"}})).await?;
    assert_eq!(status, StatusCode::OK, "update_status failed");
    let (status, replay) = h.rpc(create.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item replay failed");
    assert_eq!(replay["result"]["item"]["id"], id);
    assert_eq!(replay["result"]["created"], false);
    assert_eq!(replay["result"]["replayed"], true);
    let (status, detached) = h
        .rpc(json!({"method":"update_item","params":{"item":"retry/child","parent":null}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "update_item failed");
    let (status, _) = h
        .rpc(json!({"method":"delete_item","params":{"item":"retry#1","cascade":false}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_item failed");
    let (status, replay) = h.rpc(create.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item replay failed");
    assert_eq!(replay["result"]["item"]["id"], id);
    assert_eq!(replay["result"]["item"], detached["result"]["item"]);
    assert_eq!(replay["result"]["created"], false);
    assert_eq!(replay["result"]["replayed"], true);
    let mut changed = create;
    changed["params"]["title"] = json!("Different child");
    let (status, conflict) = h.rpc(changed).await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "create_item with a changed body was not refused"
    );
    assert_eq!(conflict["error"]["details"]["reason"], "key_exists");
    assert_eq!(conflict["error"]["details"]["item"], id);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn event_id_filters_replay_deletions_after_the_entities_are_gone() -> TestResult {
    let h = Harness::start().await?;
    let (_, board) = h
        .rpc(json!({"method":"create_board","params":{"slug":"watch"}}))
        .await?;
    let board_id = board["result"]["board"]["id"]
        .as_str()
        .ok_or("missing board id")?;
    let (_, created) = h
        .rpc(json!({"method":"create_item","params":{"kind":"task","board":"watch","title":"one","key":"one"}}))
        .await?;
    let item_id = created["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?;
    let after = created["result"]["cursor"]
        .as_str()
        .ok_or("missing creation cursor")?;
    let path = format!("/api/v1/events?board={board_id}&item={item_id}&after={after}");
    let response = h.uds(get(&path)?).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let (_, deleted) = h
        .rpc(json!({"method":"delete_item","params":{"item":item_id,"cascade":false}}))
        .await?;
    let deletion_cursor = deleted["result"]["cursor"]
        .as_str()
        .ok_or("missing deletion cursor")?;
    let message = next_message(&mut body, &mut SseParser::new()).await?;
    assert_eq!(message.event.as_deref(), Some("item_deleted"));
    assert_eq!(message.id.as_deref(), Some(deletion_cursor));
    drop(body);
    // A direct item id remains a valid historical filter after its row is gone.
    let request = Request::builder()
        .uri(&path)
        .header("Last-Event-ID", after)
        .body(Full::new(Bytes::new()))?;
    let response = h.uds(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let message = next_message(&mut response.into_body(), &mut SseParser::new()).await?;
    assert_eq!(message.event.as_deref(), Some("item_deleted"));
    assert_eq!(message.id.as_deref(), Some(deletion_cursor));
    let (_, deleted_board) = h
        .rpc(json!({"method":"delete_board","params":{"board":board_id}}))
        .await?;
    assert_eq!(deleted_board["ok"], true, "delete_board failed");
    // Both direct ids must still work after the board row is gone as well.
    let response = h
        .uds(
            Request::builder()
                .uri(&path)
                .header("Last-Event-ID", after)
                .body(Full::new(Bytes::new()))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let message = next_message(&mut response.into_body(), &mut SseParser::new()).await?;
    assert_eq!(message.event.as_deref(), Some("item_deleted"));
    let (status, events) = h.rpc(json!({"method":"events_after","params":{"after":after,"boards":[board_id],"item":item_id}})).await?;
    assert_eq!(status, StatusCode::OK, "events_after failed");
    assert_eq!(
        events["result"]["events"]
            .as_array()
            .ok_or("missing events")?
            .len(),
        1
    );
    assert_eq!(events["result"]["events"][0]["kind"], "item_deleted");
    for selector in [format!("&board={board_id}"), String::new()] {
        let path = format!("/api/v1/events?after={deletion_cursor}{selector}");
        let response = h.uds(get(&path)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let message = next_message(&mut response.into_body(), &mut SseParser::new()).await?;
        assert_eq!(message.event.as_deref(), Some("board_deleted"));
    }
    let (status, events) = h
        .rpc(
            json!({"method":"events_after","params":{"after":deletion_cursor,"boards":[board_id]}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "events_after failed");
    assert_eq!(events["result"]["events"][0]["kind"], "board_deleted");
    for named in ["board=watch", "item=watch%231", "item=watch%2Fone"] {
        assert_eq!(
            h.uds(get(&format!("/api/v1/events?{named}&after={after}"))?)
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
    }
    let (status, _) = h
        .rpc(json!({"method":"events_after","params":{"after":after,"boards":["watch"]}}))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = h
        .rpc(json!({"method":"events_after","params":{"after":after,"item":"watch/one"}}))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    h.finish().await
}

/// Unknown names in leaf enums are tolerated in output but refused in input:
/// storing `"queue"` as an `unknown` category would silently stop default
/// claims from that column.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_enum_values_in_requests_are_refused() -> TestResult {
    let h = Harness::start().await?;
    let (status, _) = h
        .rpc(json!({"method": "create_board", "params": {"slug": "web"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    for request in [
        json!({"method": "create_status", "params": {"kind":"task","board": "web", "name": "Q2", "category": "queue"}}),
        json!({"method": "update_status", "params": {"kind":"task","board": "web", "status": "Queued", "category": "queue"}}),
        json!({"method": "create_board", "params": {"slug": "api", "task_statuses": [{"name": "Only", "category": "nope"}]}}),
        json!({"method": "create_item", "params": {"kind":"task","board": "web", "title": "t", "priority": "p0"}}),
        json!({"method": "create_item", "params": {"kind":"task","board": "web", "title": "t", "links": [{"kind": "gist", "target": "x"}]}}),
        json!({"method": "claim_next_task", "params": {"board": "web", "min_priority": "p0"}}),
        json!({"method":"list_statuses","params":{"board":"web","kind":"future"}}),
        json!({"method":"create_status","params":{"board":"web","kind":"future","name":"X","category":"queued"}}),
        json!({"method":"update_status","params":{"board":"web","kind":"future","status":"Queued","name":"X"}}),
        json!({"method":"reorder_statuses","params":{"board":"web","kind":"future","order":["Queued"]}}),
        json!({"method":"delete_status","params":{"board":"web","kind":"future","status":"Queued"}}),
        json!({"method":"create_item","params":{"board":"web","kind":"future","title":"X"}}),
        json!({"method":"list_items","params":{"board":"web","kind":"future"}}),
        json!({"method":"get_board_view","params":{"board":"web","kind":"future"}}),
        // A malformed `today`.
        json!({"method":"query_items","params":{"boards":["web"],"kind":"task","filter":"due:soon","today":"2026-13-01"}}),
        json!({"method":"facet_counts","params":{"boards":["web"],"kind":"task","filter":"due:soon","property":"status","today":"2026-11-16T00:00Z"}}),
    ] {
        let (status, value) = h.rpc(request.clone()).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}: the request was not refused",
            request["method"]
        );
        assert_eq!(
            value["error"]["code"], "invalid_request",
            "{request}: {value}"
        );
    }
    for request in [
        json!({"method":"register_agent","params":{"name":"bad-kind","kind":"robot"}}),
        json!({"method":"register_agent","params":{"name":"bad-harness","harness":"imaginary"}}),
        json!({"method":"register_agent","params":{"name":"bad-display","display_name":""}}),
        json!({"method":"update_agent","params":{"agent":"test-agent","harness":"imaginary"}}),
        json!({"method":"update_agent","params":{"agent":"test-agent","display_name":"line\nline"}}),
    ] {
        let (status, result) = h.rpc_as(false, None, request).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "update_agent was not refused"
        );
        assert_eq!(result["error"]["code"], "invalid_request");
    }
    let (_, statuses) = h
        .rpc(json!({"method": "list_statuses", "params": {"kind":"task","board": "web"}}))
        .await?;
    assert!(
        statuses["result"]["statuses"]
            .as_array()
            .is_some_and(|s| s.iter().all(|s| s["category"] != "unknown")),
        "list_statuses failed"
    );
    h.finish().await
}

impl Harness {
    async fn fixture_ok(&self, token: Option<&str>, request: Value) -> TestResult<Value> {
        let (status, reply) = match token {
            Some(token) => self.rpc_as(true, Some(token), request).await?,
            None => self.rpc(request).await?,
        };
        assert_eq!(status, StatusCode::OK);
        Ok(reply)
    }

    async fn fixture_admin(&self, request: Value) -> TestResult<Value> {
        let (status, reply) = self.rpc_as(false, None, request).await?;
        assert_eq!(status, StatusCode::OK);
        Ok(reply)
    }

    async fn fixture_agent(&self, name: &str) -> TestResult<(String, String)> {
        let request = json!({"method":"register_agent","params":{"name":name}});
        let reply = self.fixture_admin(request).await?;
        let field = |value: &Value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or("missing agent field")
        };
        Ok((
            field(&reply["result"]["agent"]["id"])?,
            field(&reply["result"]["token"])?,
        ))
    }

    async fn fixture_membership(&self, method: &str, board: &str, agent: &str) -> TestResult {
        self.fixture_admin(json!({"method":method,"params":{"board":board,"agent":agent}}))
            .await?;
        Ok(())
    }

    async fn create_fixture_board(&self, slug: &str) -> TestResult<Value> {
        let mut request = json!({"method":"create_board","params":{"slug":slug}});
        if !self.board.store().admin_grants_only() {
            return self.fixture_ok(None, request).await;
        }
        let creator = self
            .board
            .store()
            .get_agent(&"test-agent".parse()?)
            .await?
            .id;
        request["meta"] = json!({"on_behalf_of":creator});
        self.fixture_admin(request).await
    }

    async fn fixture_upload(
        &self,
        token: &str,
        item: &str,
        name: &str,
    ) -> TestResult<Response<Incoming>> {
        let mut request = upload_request(
            item,
            name,
            "text/plain",
            Some(1),
            Full::new(Bytes::from_static(b"x")),
        )?;
        request
            .headers_mut()
            .insert("Host", self.address.to_string().parse()?);
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        send(TcpStream::connect(self.address).await?, request).await
    }

    async fn rpc_as(
        &self,
        tcp: bool,
        token: Option<&str>,
        value: Value,
    ) -> TestResult<(StatusCode, Value)> {
        let response = self.rpc_response(tcp, token, value).await?;
        let status = response.status();
        let value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        Ok((status, value))
    }

    async fn rpc_response(
        &self,
        tcp: bool,
        token: Option<&str>,
        value: Value,
    ) -> TestResult<Response<Incoming>> {
        let mut builder = Request::builder()
            .method("POST")
            .uri("/api/v1/rpc")
            .header(
                "Host",
                if tcp {
                    self.address.to_string()
                } else {
                    "localhost".into()
                },
            )
            .header("Content-Type", "application/json");
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Full::new(Bytes::from(serde_json::to_vec(&value)?)))?;
        if tcp {
            send(TcpStream::connect(self.address).await?, request).await
        } else {
            send(UnixStream::connect(&self.socket).await?, request).await
        }
    }

    async fn expect_rpc(
        &self,
        token: Option<&str>,
        expected: StatusCode,
        method: &str,
        params: Value,
    ) -> TestResult<Value> {
        let request = json!({"method":method,"params":params});
        let (status, reply) = self.rpc_as(token.is_some(), token, request).await?;
        assert_eq!(status, expected, "{method}");
        Ok(reply)
    }

    async fn fixture_rpc(&self, method: &str, params: Value) -> TestResult<Value> {
        let (status, reply) = self.rpc(json!({"method":method,"params":params})).await?;
        assert_eq!(status, StatusCode::OK, "{method}");
        Ok(reply)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_behalf_of_is_refused_for_tcp_and_token_authenticated_requests() -> TestResult {
    let h = Harness::start().await?;
    let request = json!({
        "method":"daemon_status",
        "params":{},
        "meta":{"on_behalf_of":"agt_00000000000000000000000001"}
    });
    for (tcp, token) in [
        (false, Some(h.token.as_str())),
        (true, Some(h.token.as_str())),
    ] {
        let (status, result) = h.rpc_as(tcp, token, request.clone()).await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "the request was not refused");
        assert_eq!(result["error"]["code"], "forbidden");
        assert!(
            result["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("local-administrator Unix socket")),
            "the request was not refused"
        );
    }
    h.finish().await
}

/// `delivery_report` is for the local administrator only.
/// An agent token is refused over TCP and on the socket; the socket without
/// a token (the local administrator) gets counts only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_report_is_local_administrator_only() -> TestResult {
    let h = Harness::start().await?;
    let request = json!({"method":"delivery_report","params":{}});
    for tcp in [true, false] {
        let (status, result) = h
            .rpc_as(tcp, Some(h.token.as_str()), request.clone())
            .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "tcp={tcp}: delivery_report was not refused"
        );
        assert_eq!(result["error"]["code"], "forbidden");
        assert!(
            result["error"]["message"].as_str().is_some_and(
                |message| message.contains("delivery_report requires the local administrator")
            ),
            "delivery_report was not refused"
        );
    }
    let (status, result) = h.rpc_as(false, None, request).await?;
    assert_eq!(status, StatusCode::OK, "delivery_report failed");
    assert_eq!(result["result"]["acted_window_secs"], 600);
    h.finish().await
}

fn fixture_id(reply: &Value, kind: &str) -> TestResult<String> {
    Ok(reply["result"][kind]["id"]
        .as_str()
        .ok_or("missing fixture id")?
        .to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_direct_agent_reads_and_comments_follow_membership() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let (agent, token) = h.fixture_agent("direct-reader").await?;
    let (agent, token) = (agent.as_str(), token.as_str());
    let run = |request| h.rpc_as(true, Some(token), request);
    let ok = |request| h.fixture_ok(Some(token), request);
    let membership = |method, board| h.fixture_membership(method, board, agent);

    let mut boards = Vec::new();
    for slug in ["a-ungranted", "z-granted"] {
        let board = h.create_fixture_board(slug).await?;
        let board_id = fixture_id(&board, "board")?;
        let item = h.fixture_ok(None, json!({"method":"create_item","params":{"kind":"task","board":slug,"title":"Test item"}})).await?;
        let item_id = fixture_id(&item, "item")?;
        boards.push((slug, board_id, item_id));
    }
    let granted_board = boards[1].1.as_str();
    membership("add_member", "z-granted").await?;

    for request in [
        json!({"method":"create_board","params":{"slug":"agent-created"}}),
        json!({"method":"leave_board","params":{"board":"z-granted"}}),
    ] {
        let (status, denied) = run(request).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(denied["error"]["code"], "forbidden");
    }
    assert!(matches!(
        h.board
            .store()
            .resolve_board(&"agent-created".parse()?)
            .await,
        Err(board_store::StoreError::NotFound { .. })
    ));

    for member in [Value::Null, json!(false), json!(true)] {
        let listed = ok(json!({
            "method":"list_boards","params":{"limit":1,"member":member}
        }))
        .await?;
        assert_eq!(listed["result"]["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(listed["result"]["items"][0]["id"], granted_board);
        assert!(listed["result"]["next"].is_null());
    }

    let write =
        |item: &str| json!({"method":"add_comment","params":{"item":item,"body":"Member comment"}});
    let mut spoofed = write("z-granted#1");
    spoofed["meta"] = json!({"on_behalf_of":agent});
    let (status, _) = run(spoofed).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let mut keyed_comment = write("z-granted#1");
    keyed_comment["meta"] = json!({"idempotency_key":"direct-comment"});
    let added = ok(keyed_comment.clone()).await?;
    assert_eq!(added["result"]["comment"]["author"]["id"], agent);
    let replay = ok(keyed_comment.clone()).await?;
    assert_eq!(replay["result"]["replayed"], true);
    let (_, hidden) = h.rpc(json!({"method":"add_comment","params":{"item":"a-ungranted#1","body":"A private thread"}})).await?;
    let hidden = &hidden["result"]["comment"]["id"];
    assert!(hidden.is_string());
    let absent = json!(board_core::CommentId::new());
    for (mut request, field) in [
        (
            json!({"method":"add_comment","params":{"item":"z-granted#1","body":"Reply"}}),
            "reply_to",
        ),
        (
            json!({"method":"resolve_thread","params":{"root":added["result"]["comment"]["id"]}}),
            "answer",
        ),
    ] {
        request["params"][field] = hidden.clone();
        let denied = run(request.clone()).await?;
        assert_eq!(denied.0, StatusCode::NOT_FOUND);
        request["params"][field] = absent.clone();
        assert_eq!(denied, run(request).await?);
    }

    let reads = |board: &str, item: &str| {
        [
            json!({"method":"get_board","params":{"board":board}}),
            json!({"method":"get_item","params":{"item":item}}),
            json!({"method":"list_comments","params":{"item":item}}),
            json!({"method":"list_comments","params":{"item":item,"newest_first":true}}),
        ]
    };
    for (index, request) in reads("z-granted", "z-granted#1").into_iter().enumerate() {
        let result = ok(request).await?;
        match index {
            0 => assert_eq!(result["result"]["board"]["id"], granted_board),
            1 => assert_eq!(result["result"]["item"]["title"], "Test item"),
            _ => {
                let comments = result["result"]["items"]
                    .as_array()
                    .ok_or("missing comments")?;
                assert_eq!(comments.len(), 1);
                assert_eq!(comments[0]["id"], added["result"]["comment"]["id"]);
                assert_eq!(comments[0]["author"]["id"], agent);
                assert_eq!(comments[0]["body"], "Member comment");
            }
        }
    }

    let mut missing = Vec::new();
    for (request, message) in reads("missing-board", "missing-board#1").into_iter().zip([
        "board not found",
        "item not found",
        "item not found",
        "item not found",
    ]) {
        let (status, response) = run(request).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            response["error"],
            json!({"code":"not_found","message":message,"retryable":false})
        );
        missing.push(response);
    }
    let mut invalid_page = None;
    for item in ["missing-board#1", "a-ungranted#1"] {
        let (status, response) =
            run(json!({"method":"list_comments","params":{"item":item,"limit":0}})).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        if let Some(expected) = &invalid_page {
            assert_eq!(&response, expected);
        } else {
            invalid_page = Some(response);
        }
    }
    for (slug, board_id, item_id) in &boards {
        let slug = *slug;
        if slug == "z-granted" {
            membership("remove_member", slug).await?;
            let (status, replay) = run(keyed_comment.clone()).await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(replay, missing[1]);
            let mut changed = keyed_comment.clone();
            changed["params"]["body"] = json!("Changed body");
            assert_eq!(
                run(changed).await?,
                (StatusCode::NOT_FOUND, missing[1].clone())
            );
            let page = h
                .fixture_ok(
                    None,
                    json!({"method":"list_comments","params":{"item":item_id}}),
                )
                .await?;
            assert_eq!(page["result"]["items"].as_array().map(Vec::len), Some(1));
        }
        let (status, denied) = run(json!({"method":"join_board","params":{"board":slug}})).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(denied["error"]["code"], "forbidden");
        let numbered_item = format!("{slug}#1");
        for requests in [
            reads(slug, &numbered_item),
            reads(board_id, item_id),
            reads(slug, &format!("{slug}#{}", u64::MAX)),
        ] {
            for (request, expected) in requests.into_iter().zip(&missing) {
                let (status, denied) = run(request).await?;
                assert_eq!(status, StatusCode::NOT_FOUND);
                assert_eq!(&denied, expected);
                assert!(!denied.to_string().contains(board_id.as_str()));
            }
        }
        let (status, denied) = run(write(&numbered_item)).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(denied, missing[1]);
    }
    let listed = ok(json!({"method":"list_boards","params":{}})).await?;
    assert_eq!(listed["result"]["items"], json!([]));

    h.fixture_ok(
        None,
        json!({"method":"delete_board","params":{"board":"z-granted"}}),
    )
    .await?;
    for board in ["z-granted", granted_board] {
        let (status, _) = run(json!({"method":"get_board","params":{"board":board}})).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    h.fixture_admin(json!({"method":"disable_agent","params":{"agent":agent}}))
        .await?;
    for request in reads("a-ungranted", "a-ungranted#1")
        .into_iter()
        .chain([write("a-ungranted#1")])
    {
        let (status, _) = run(request).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriber_membership_grants_require_admin_only_in_hosted_mode() -> TestResult {
    for hosted in [false, true] {
        let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, hosted).await?;
        h.create_fixture_board("subscribers").await?;
        h.fixture_ok(None, json!({"method":"create_item","params":{"kind":"task","board":"subscribers","title":"Task"}})).await?;
        let (target, token) = h.fixture_agent("prospective-subscriber").await?;
        let (target, token) = (target.as_str(), token.as_str());
        h.fixture_admin(json!({"method":"register_agent","params":{"name":"board-admin"}}))
            .await?;
        h.fixture_admin(json!({"method":"add_member","params":{"board":"subscribers","agent":"board-admin","role":"admin"}})).await?;
        h.fixture_admin(json!({"method":"add_member","params":{"board":"subscribers","agent":"test-agent","role":"member"}})).await?;
        let subscribe =
            json!({"method":"add_subscribers","params":{"item":"subscribers#1","agents":[target]}});
        let (status, result) = h.rpc_as(true, Some(&h.token), subscribe.clone()).await?;
        if hosted {
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(result["error"]["details"]["reason"], "admin_required");
            for request in [
                json!({"method":"set_owner","params":{"item":"subscribers#1","owner":target}}),
                json!({"method":"create_item","params":{"kind":"task","board":"subscribers","title":"New task","subscribers":[target]}}),
                json!({"method":"set_waiting","params":{"item":"subscribers#1","agent":target,"question":"Any update?"}}),
                json!({"method":"add_comment","params":{"item":"subscribers#1","body":format!("cc @{}", "prospective-subscriber")}}),
            ] {
                let method = request["method"].clone();
                let (status, result) = h.rpc_as(true, Some(&h.token), request).await?;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method}");
                assert_eq!(
                    result["error"]["details"]["reason"], "admin_required",
                    "{method}"
                );
            }
            let (status, _) = h
                .rpc_as(
                    true,
                    Some(token),
                    json!({"method":"get_board","params":{"board":"subscribers"}}),
                )
                .await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            h.fixture_membership("add_member", "subscribers", target)
                .await?;
            h.fixture_ok(Some(&h.token), subscribe).await?;
        } else {
            assert_eq!(status, StatusCode::OK);
            h.fixture_ok(Some(token), json!({"method":"add_comment","params":{"item":"subscribers#1","body":"Already enrolled"}})).await?;
        }
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_moved_item_aliases_require_membership_of_both_boards() -> TestResult {
    let h = Harness::start_gated(Some(1024), None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    for slug in ["move-source", "move-target"] {
        h.create_fixture_board(slug).await?;
    }
    let created = h.fixture_ok(None, json!({"method":"create_item","params":{"kind":"task","board":"move-source","title":"Moved item","key":"moved"}})).await?;
    let item = fixture_id(&created, "item")?;
    let item = item.as_str();
    h.fixture_ok(
        None,
        json!({"method":"move_item_board","params":{"item":item,"to_board":"move-target"}}),
    )
    .await?;

    let (agent, token) = h.fixture_agent("alias-reader").await?;
    let (agent, token) = (agent.as_str(), token.as_str());
    let run = |request| h.rpc_as(true, Some(token), request);
    let ok = |request| h.fixture_ok(Some(token), request);
    let grant = |board: &str| json!({"method":"add_member","params":{"board":board,"agent":agent}});
    h.fixture_admin(grant("move-target")).await?;

    let reads = |item: &str| {
        [
            json!({"method":"get_item","params":{"item":item}}),
            json!({"method":"list_comments","params":{"item":item}}),
            json!({"method":"list_comments","params":{"item":item,"newest_first":true}}),
            json!({"method":"list_items","params":{"board":"move-target","kind":"task","parent":item}}),
        ]
    };
    for request in reads(item) {
        ok(request).await?;
    }
    let comment =
        |item: &str| json!({"method":"add_comment","params":{"item":item,"body":"Denied comment"}});
    for alias in ["move-source#1", "move-source/moved"] {
        for (restricted, absent) in reads(alias).into_iter().chain([comment(alias)]).zip(
            reads("move-source/absent")
                .into_iter()
                .chain([comment("move-source/absent")]),
        ) {
            let denied = run(restricted).await?;
            let missing = run(absent).await?;
            assert_eq!(denied.0, StatusCode::NOT_FOUND);
            assert_eq!(denied, missing);
        }
        for reference in [alias, "move-source/absent"] {
            let filter = format!("parent:{reference}");
            for request in [
                json!({"method":"query_items","params":{"all_boards":true,"kind":"task","filter":filter}}),
                json!({"method":"facet_counts","params":{"all_boards":true,"kind":"task","filter":filter,"property":"board"}}),
            ] {
                let (status, reply) = h.rpc_as(true, Some(token), request).await?;
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert_eq!(
                    reply["error"]["details"],
                    json!({"field":"parent","value":reference})
                );
            }
        }
    }
    let page = ok(json!({"method":"list_comments","params":{"item":item}})).await?;
    assert_eq!(page["result"]["items"], json!([]));
    h.fixture_admin(grant("move-source")).await?;
    for alias in ["move-source#1", "move-source/moved"] {
        for request in reads(alias) {
            ok(request).await?;
        }
    }

    let revoke = |board: &str| {
        h.rpc_as(
            false,
            None,
            json!({"method":"remove_member","params":{"board":board,"agent":agent}}),
        )
    };
    let missing = run(reads("move-source/absent")[0].clone()).await?;
    assert_eq!(missing.0, StatusCode::NOT_FOUND);
    let (held, release) = h.hold_next_upload_admitted();
    let drive = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        assert_eq!(revoke("move-source").await?.0, StatusCode::OK);
        release
            .send(())
            .map_err(|()| "upload stopped before commit")?;
        Ok::<_, Box<dyn Error + Send + Sync>>(())
    };
    let (response, driven) =
        tokio::join!(h.fixture_upload(token, "move-source#1", "notes.txt"), drive);
    driven?;
    let response = response?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let reply: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(reply, missing.1);
    let (status, live) = run(reads(item)[0].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live["result"]["item"]["attachment_count"], 0);

    h.create_fixture_board("candidate").await?;
    for board in ["candidate", "move-source"] {
        h.fixture_admin(grant(board)).await?;
    }
    let candidate = ok(json!({"method":"create_item","params":{"board":"candidate","kind":"task","title":"Keyed candidate","key":"moved"}})).await?;
    let move_key = json!({"method":"move_item_board","params":{"item":"candidate#1","to_board":"move-source"}});
    let (status, conflict) = run(move_key.clone()).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["details"]["reason"], "key_exists");
    assert_eq!(conflict["error"]["details"]["item"], item);
    assert_eq!(revoke("move-target").await?.0, StatusCode::OK);
    assert_eq!(run(move_key).await?, missing);
    let (status, unchanged) = run(reads("candidate#1")[0].clone()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        unchanged["result"]["item"]["version"],
        candidate["result"]["item"]["version"]
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_item_detail_hides_relations_after_grant_removal() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    for (board, titles) in [
        ("visible", ["Visible task", "Visible duplicate"]),
        ("restricted", ["Private blocker", "Private dependent"]),
    ] {
        h.create_fixture_board(board).await?;
        for (index, title) in titles.into_iter().enumerate() {
            h.fixture_ok(None, json!({"method":"create_item","params":{"board":board,"kind":"task","title":title,"key":format!("task-{index}")}})).await?;
        }
    }
    for request in [
        json!({"method":"update_item","params":{"item":"visible#1","add_dependencies":["restricted#1"]}}),
        json!({"method":"update_item","params":{"item":"restricted#2","add_dependencies":["visible#1"]}}),
        json!({"method":"relate_items","params":{"a":"visible#1","b":"restricted#1"}}),
        json!({"method":"mark_duplicate","params":{"item":"restricted#2","of":"visible#1"}}),
        json!({"method":"mark_duplicate","params":{"item":"visible#2","of":"restricted#1"}}),
    ] {
        let method = request["method"].clone();
        assert_eq!(h.rpc(request).await?.0, StatusCode::OK, "{method}");
    }
    let (agent, token) = h.fixture_agent("relation-reader").await?;
    let (agent, token) = (agent.as_str(), token.as_str());
    let run = |request| h.rpc_as(true, Some(token), request);
    let ok = |request| h.fixture_ok(Some(token), request);
    let membership = |method, board| h.fixture_membership(method, board, agent);
    for board in ["visible", "restricted"] {
        membership("add_member", board).await?;
    }
    let get = |item| json!({"method":"get_item","params":{"item":item}});
    let (status, visible) = run(get("visible#1")).await?;
    assert_eq!(status, StatusCode::OK);
    for endpoint in ["Private blocker", "Private dependent"] {
        assert!(visible.to_string().contains(endpoint));
    }
    let item_id = &visible["result"]["item"]["id"];
    let update = json!({"method":"update_item","params":{"item":"visible#1","title":"Edited"},"meta":{"idempotency_key":"edit-visible"}});
    let before = ok(update.clone()).await?;
    assert_eq!(before["result"]["item"]["dep_count"], 1);
    membership("remove_member", "restricted").await?;
    let (status, filtered) = run(get("visible#1")).await?;
    assert_eq!(status, StatusCode::OK);
    let item = &filtered["result"]["item"];
    assert_eq!(&item["id"], item_id);
    for field in [
        "dep_count",
        "open_deps",
        "dependencies",
        "dependents",
        "relations",
    ] {
        assert!(
            item[field].is_null() || item[field] == json!([]) || item[field] == json!({}),
            "{field}"
        );
    }
    let (status, duplicate) = run(get("visible#2")).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(duplicate["result"]["item"]["duplicate_of"].is_null());
    assert!(!duplicate.to_string().contains("restricted"));
    assert!(!filtered.to_string().contains("restricted"));
    let replay = ok(update).await?;
    assert_eq!(replay["result"]["replayed"], true);
    assert!(replay["result"]["item"]["dep_count"].is_null());
    let retry = json!({"method":"create_item","params":{"board":"visible","kind":"task","title":"Visible duplicate","key":"task-1"}});
    let (status, replay) = run(retry).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay["result"]["replayed"], true);
    assert!(replay["result"]["item"]["duplicate_of"].is_null());
    let chain = json!({"method":"mark_duplicate","params":{"item":"visible#1","of":"visible#2"}});
    let (status, denied) = run(chain).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(denied["error"]["message"], "item not found");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_duplicate_replies_omit_ungranted_dependents() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let (agent, token) = h.fixture_agent("duplicate-reader").await?;
    let (agent, token) = (agent.as_str(), token.as_str());
    let ok = |request| h.fixture_ok(Some(token), request);
    let membership = |method, board| h.fixture_membership(method, board, agent);
    for board in ["shared", "hidden"] {
        h.create_fixture_board(board).await?;
        membership("add_member", board).await?;
    }
    for title in ["First duplicate", "Canonical", "Second duplicate"] {
        h.fixture_ok(
            None,
            json!({"method":"create_item","params":{"board":"shared","kind":"task","title":title}}),
        )
        .await?;
    }
    for (title, dependency) in [
        ("Private transferred", "shared#1"),
        ("Private retained", "shared#3"),
    ] {
        h.fixture_ok(None, json!({"method":"create_item","params":{"board":"hidden","kind":"task","title":title,"dependencies":[dependency]}})).await?;
    }
    let mark = |item| json!({"method":"mark_duplicate","params":{"item":item,"of":"shared#2","repoint_deps":true}});
    let mut first = mark("shared#1");
    first["meta"] = json!({"idempotency_key":"mark-first"});
    let before = ok(first.clone()).await?;
    let transferred = &before["result"]["repointed"][0];
    assert_eq!(transferred["title"], "Private transferred");
    membership("remove_member", "hidden").await?;

    for (request, replayed) in [(first, true), (mark("shared#3"), false)] {
        let reply = ok(request).await?;
        assert_eq!(reply["result"]["replayed"], replayed);
        assert_eq!(reply["result"]["canonical"]["title"], "Canonical");
        assert!(reply["result"]["repointed"].is_null());
        assert!(reply["result"]["not_repointed"].is_null());
    }
    let retained = h
        .fixture_ok(
            None,
            json!({"method":"get_item","params":{"item":"hidden#2"}}),
        )
        .await?;
    assert_eq!(
        retained["result"]["item"]["dependencies"][0]["title"],
        "Second duplicate"
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favorites_follow_the_session_and_private_stream() -> TestResult {
    let harness = Harness::start().await?;
    let task = create_item(&harness, "stars").await?;
    let (reader, token) = harness.fixture_agent("star-reader").await?;
    let (_, other_token) = harness.fixture_agent("other-reader").await?;
    let call = |request| harness.fixture_ok(Some(&token), request);
    let list = json!({"method":"list_favorites","params":{}});
    let add = json!({"method":"favorite","params":{"item":"stars#1"}});
    let remove = json!({"method":"unfavorite","params":{"item":task}});
    let (status, initial) = harness.rpc_as(true, Some(&token), list.clone()).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "list_favorites requires a registered reader, not membership"
    );
    assert_eq!(initial["result"]["items"], json!([]));
    let before = &initial["result"]["inbox_cursor"];
    let other = harness.fixture_ok(Some(&other_token), list.clone()).await?;
    for request in [&add, &remove, &list] {
        for tcp in [true, false] {
            let (status, _) = harness.rpc_as(tcp, None, request.clone()).await?;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let mut attributed = request.clone();
        attributed["meta"] = json!({"on_behalf_of":reader});
        let (status, _) = harness.rpc_as(false, None, attributed).await?;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    let added = call(add.clone()).await?;
    let cursor = &added["result"]["inbox_cursor"];
    assert!(cursor.is_string());
    assert_ne!(cursor, before);
    assert_eq!(added["result"]["replayed"], false);
    assert_eq!(
        harness.fixture_ok(Some(&other_token), list.clone()).await?,
        other
    );
    let noop = call(add).await?;
    assert!(noop["result"].get("inbox_cursor").is_none());
    assert_eq!(noop["result"]["cursor"], added["result"]["cursor"]);
    let exact = call(json!({"method":"list_favorites","params":{"item":task}})).await?;
    assert_eq!(
        exact["result"],
        json!({"items":[task],"inbox_cursor":cursor})
    );
    for params in [
        json!({"item":task,"limit":1}),
        json!({"item":task,"after":task}),
        json!({"limit":201}),
        json!({"limit":0}),
    ] {
        let request = json!({"method":"list_favorites","params":params});
        let (status, _) = harness.rpc_as(true, Some(&token), request).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    let mut stream = open_inbox_stream(&harness, &token, Some(before)).await?;
    let mut parser = SseParser::new();
    let replay = next_message(&mut stream, &mut parser).await?;
    assert_eq!(replay.id.as_deref(), cursor.as_str());
    let event: Value = serde_json::from_str(&replay.data)?;
    assert_eq!(event["kind"], "favorites_changed");
    assert_eq!(event["data"], json!({}));
    assert_eq!(&event["cursor"], cursor);
    let removed = call(remove).await?;
    assert_eq!(removed["result"]["cursor"], added["result"]["cursor"]);
    let live = next_message(&mut stream, &mut parser).await?;
    assert_eq!(
        live.id.as_deref(),
        removed["result"]["inbox_cursor"].as_str()
    );
    let event: Value = serde_json::from_str(&live.data)?;
    assert_eq!(event["kind"], "favorites_changed");
    assert_eq!(event["data"], json!({}));
    assert_eq!(event["cursor"], removed["result"]["inbox_cursor"]);
    drop(stream);
    assert_eq!(call(list.clone()).await?["result"]["items"], json!([]));
    assert_eq!(harness.fixture_ok(Some(&other_token), list).await?, other);
    let poll = json!({"method":"inbox_after","params":{"after":other["result"]["inbox_cursor"]}});
    let batch = harness.fixture_ok(Some(&other_token), poll).await?;
    assert_eq!(batch["result"]["events"], json!([]));
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favorites_recheck_hosted_grants_on_replay() -> TestResult {
    let harness = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let (reader, token) = harness.fixture_agent("project-reader").await?;
    harness.create_fixture_board("projects").await?;
    harness
        .fixture_membership("add_member", "projects", &reader)
        .await?;
    let created = harness
        .fixture_rpc(
            "create_item",
            json!({"board":"projects","kind":"project","title":"Release"}),
        )
        .await?;
    let project = &created["result"]["item"]["id"];
    let add = json!({"method":"favorite","params":{"item":project},"meta":{"idempotency_key":"project-star"}});
    let call = |request| harness.fixture_ok(Some(&token), request);
    let page = json!({"method":"list_favorites","params":{"limit":1}});
    let saved = call(add.clone()).await?;
    assert_eq!(
        call(page.clone()).await?["result"]["items"],
        json!([project])
    );
    harness
        .fixture_membership("remove_member", "projects", &reader)
        .await?;
    let (status, _) = harness.rpc_as(true, Some(&token), add.clone()).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let hidden = call(page).await?;
    assert_eq!(hidden["result"]["items"], json!([]));
    assert!(hidden["result"].get("next").is_none());
    let exact = call(json!({"method":"list_favorites","params":{"item":project}})).await?;
    assert_eq!(exact, hidden);
    harness
        .fixture_membership("add_member", "projects", &reader)
        .await?;
    let replay = call(add).await?;
    assert_eq!(replay["result"]["replayed"], true);
    for field in ["cursor", "inbox_cursor"] {
        assert_eq!(replay["result"][field], saved["result"][field]);
    }
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favorite_filters_use_the_session_on_every_page() -> TestResult {
    let harness = Harness::start().await?;
    let first = create_item(&harness, "saved").await?;
    let (reader, token) = harness.fixture_agent("saved-reader").await?;
    let call = |request| harness.fixture_ok(Some(&token), request);
    let create = |title| {
        harness.fixture_rpc(
            "create_item",
            json!({"board":"saved","kind":"task","title":title}),
        )
    };
    let middle = create("Between").await?;
    let middle_id = middle["result"]["item"]["id"].as_str().ok_or("item")?;
    harness
        .fixture_rpc("favorite", json!({"item":middle_id}))
        .await?;
    let last = create("Last").await?;
    let last = last["result"]["item"]["id"].as_str().ok_or("item")?;
    let add = |item: &str| json!({"method":"favorite","params":{"item":item}});
    call(add(last)).await?;
    call(add(&first)).await?;
    let mut expected = [first.as_str(), last];
    expected.sort_unstable();
    let page = call(json!({"method":"list_favorites","params":{"limit":1}})).await?;
    let head = &page["result"]["inbox_cursor"];
    assert_eq!(page["result"]["items"], json!([expected[0]]));
    let next = &page["result"]["next"];
    assert_eq!(next.as_str(), Some(expected[0]));
    let end = call(json!({"method":"list_favorites","params":{"after":next}})).await?;
    assert_eq!(
        end["result"],
        json!({"items":[expected[1]],"inbox_cursor":head})
    );

    let parsed = call(json!({"method":"parse_filter","params":{
        "all_boards":true,"text":"favorite:me"
    }}))
    .await?;
    assert_eq!(parsed["result"]["classes"], json!(["server"]));
    assert_eq!(
        parsed["result"]["resolved"]["all"][0]["values"]["values"],
        json!([reader])
    );
    let structure = &parsed["result"]["filter"];
    let query = json!({"method":"query_items","params":{
        "all_boards":true,"kind":"task","filter_expr":structure,
        "order":"title","group_by":"board","limit":1
    }});
    let grouped = call(query.clone()).await?;
    let group = &grouped["result"]["groups"][0];
    assert_eq!(group["total"], 2);
    assert_eq!(group["items"][0]["id"], first);
    let mut continuation = query.clone();
    continuation["params"]["group"].clone_from(&group["key"]);
    continuation["params"]["after"].clone_from(&group["next"]);
    let end = call(continuation).await?;
    assert_eq!(end["result"]["items"][0]["id"], last);
    assert!(end["result"].get("next").is_none());
    let facet = json!({"method":"facet_counts","params":{
        "all_boards":true,"kind":"task","property":"board","filter":"favorite:me"
    }});
    assert_eq!(call(facet.clone()).await?["result"]["total"], 2);
    let owner = harness.fixture_ok(Some(&harness.token), facet).await?;
    assert_eq!(owner["result"]["total"], 1);
    for name in [reader.as_str(), "@saved-reader", "@me"] {
        let mut invalid = query.clone();
        invalid["params"]["filter_expr"]["all"][0]["values"] = json!([name]);
        let text = json!({"method":"query_items","params":{
            "all_boards":true,"kind":"task","filter":format!("favorite:{name}")
        }});
        for request in [invalid, text] {
            let (status, _) = harness.rpc_as(true, Some(&token), request).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
    }
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_resolve_items_omits_ungranted_boards_and_aliases() -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let (setup_agent, setup_token) = h.fixture_agent("resolve-setup").await?;
    let (reader_agent, reader_token) = h.fixture_agent("resolve-reader").await?;
    for board in ["visible", "hidden"] {
        h.create_fixture_board(board).await?;
        h.fixture_membership("add_member", board, &setup_agent)
            .await?;
    }
    h.fixture_membership("add_member", "visible", &reader_agent)
        .await?;

    h.fixture_ok(
        Some(&setup_token),
        json!({"method":"create_item","params":{"board":"visible","kind":"task","title":"Visible task"}}),
    )
    .await?;
    let hidden = h
        .fixture_ok(
            Some(&setup_token),
            json!({"method":"create_item","params":{"board":"hidden","kind":"task","title":"Secret board task"}}),
        )
        .await?;
    let hidden_id = hidden["result"]["item"]["id"]
        .as_str()
        .ok_or("hidden item id")?
        .to_owned();
    let moving = h
        .fixture_ok(
            Some(&setup_token),
            json!({"method":"create_item","params":{"board":"visible","kind":"task","title":"Moved secret task"}}),
        )
        .await?;
    let moved_id = moving["result"]["item"]["id"]
        .as_str()
        .ok_or("moved item id")?
        .to_owned();
    let moved = h
        .fixture_ok(
            Some(&setup_token),
            json!({"method":"move_item_board","params":{"item":"visible#2","to_board":"hidden"}}),
        )
        .await?;
    let moved_current = format!(
        "hidden#{}",
        moved["result"]["item"]["number"]
            .as_u64()
            .ok_or("moved item number")?
    );

    let batch = json!({
        "method": "resolve_items",
        "params": {
            "refs": [
                "visible#1",
                "visible#2",
                "hidden#1",
                moved_current.clone(),
                hidden_id.clone(),
                moved_id.clone()
            ]
        }
    });

    // Reader granted only `visible` resolves `visible#1`; `hidden` and the
    // item moved from `visible#2` to `hidden` are omitted.
    let (status, reply) = h.rpc_as(true, Some(&reader_token), batch.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let items = reply["result"]["items"].as_array().ok_or("items")?;
    assert_eq!(items.len(), 1, "{reply}");
    assert_eq!(items[0]["ref"], "visible#1");
    assert_eq!(items[0]["item"]["title"], "Visible task");
    let raw = reply.to_string();
    assert!(!raw.contains("hidden"), "{raw}");
    assert!(!raw.contains("Secret"), "{raw}");
    assert!(!raw.contains(&hidden_id), "{raw}");
    assert!(!raw.contains(&moved_id), "{raw}");

    // Swap grants to `hidden` only: `hidden` items and `moved_id` resolve,
    // while `visible#1` and the former alias `visible#2` stay omitted.
    h.fixture_membership("add_member", "hidden", &reader_agent)
        .await?;
    h.fixture_membership("remove_member", "visible", &reader_agent)
        .await?;
    let (status, swapped) = h.rpc_as(true, Some(&reader_token), batch.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{swapped}");
    let swapped_items = swapped["result"]["items"].as_array().ok_or("items")?;
    let resolved_refs: Vec<&str> = swapped_items
        .iter()
        .filter_map(|entry| entry["ref"].as_str())
        .collect();
    assert_eq!(
        resolved_refs,
        vec![
            "hidden#1",
            moved_current.as_str(),
            hidden_id.as_str(),
            moved_id.as_str()
        ],
        "{swapped}"
    );
    assert!(!swapped.to_string().contains("visible"), "{swapped}");

    // Hosted TCP rejects unauthenticated calls.
    let (status, unauth) = h.rpc_as(true, None, batch.clone()).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{unauth}");
    assert_eq!(unauth["error"]["code"], "unauthorized", "{unauth}");

    // Hosted local administrator resolves items across all boards.
    let admin_reply = h.fixture_admin(batch).await?;
    let admin_items = admin_reply["result"]["items"].as_array().ok_or("items")?;
    let admin_refs: Vec<_> = admin_items
        .iter()
        .filter_map(|e| e["ref"].as_str())
        .collect();
    assert_eq!(
        admin_refs,
        vec![
            "visible#1",
            "visible#2",
            "hidden#1",
            moved_current.as_str(),
            hidden_id.as_str(),
            moved_id.as_str()
        ]
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_reference_is_omitted_from_the_batch() -> TestResult {
    let h = Harness::start().await?;
    let item_id = create_item(&h, "ops").await?;
    let overlong = format!("ops/{}", "k".repeat(253));
    let padded = format!("{}ops#1", " ".repeat(256));
    let refs = json!(["ops#1", "  ops#1  ", "not a ref", overlong, padded]);
    let (status, reply) = h
        .rpc(json!({"method":"resolve_items","params":{"refs":refs}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let items = reply["result"]["items"].as_array().ok_or("items")?;
    let got: Vec<_> = items.iter().filter_map(|e| e["ref"].as_str()).collect();
    assert_eq!(got, vec!["ops#1", "  ops#1  ", padded.as_str()]);
    assert!(items.iter().all(|entry| entry["item"]["id"] == item_id));
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_replays_require_current_grants_and_original_admin_role() -> TestResult {
    let h = Harness::start_gated(Some(1024), None, "127.0.0.1:0", McpMode::Off, None, true).await?;
    let (agent, token) = h.fixture_agent("replay-reader").await?;
    let (agent, token) = (agent.as_str(), token.as_str());
    let run = |request| h.rpc_as(true, Some(token), request);
    let ok = |request| h.fixture_ok(Some(token), request);
    let membership = |method, board| h.fixture_membership(method, board, agent);
    for board in ["replay-source", "replay-private"] {
        h.create_fixture_board(board).await?;
    }
    h.fixture_admin(json!({"method":"add_member","params":{"board":"replay-source","agent":agent,"role":"admin"}})).await?;
    let keyed = |method: &str, params: Value| json!({"method":method,"params":params,"meta":{"idempotency_key":method}});
    let board = "replay-source";
    let edits = [
        keyed(
            "update_board",
            json!({"board":board,"instructions":"Private instructions","move_policy":"owner"}),
        ),
        keyed(
            "create_status",
            json!({"board":board,"kind":"task","name":"Review","category":"active"}),
        ),
        keyed(
            "create_label",
            json!({"board":board,"name":"Private label"}),
        ),
        keyed("watch_board", json!({"board":board})),
    ];
    for request in &edits {
        ok(request.clone()).await?;
        assert_eq!(run(request.clone()).await?.1["result"]["replayed"], true);
    }
    let created = ok(json!({"method":"create_item","params":{"board":board,"kind":"task","title":"Claim candidate","status":"Queued"}})).await?;
    let item = &created["result"]["item"]["id"];
    let claim = keyed("claim_next_task", json!({"board":board,"from":["Queued"]}));
    let claimed = ok(claim.clone()).await?;
    assert_eq!(&claimed["result"]["task"]["id"], item);
    ok(json!({"method":"create_item","params":{"board":board,"kind":"task","title":"Delete candidate","parent":item,"owner":"test-agent"}})).await?;
    let update = keyed(
        "update_item",
        json!({"item":"replay-source#2","title":"Child"}),
    );
    let saved = ok(update.clone()).await?;
    assert_eq!(&saved["result"]["item"]["parent_id"], item);
    ok(json!({"method":"update_item","params":{"item":"replay-source#2","parent":null}})).await?;
    h.fixture_ok(
        None,
        json!({"method":"move_item_board","params":{"item":item,"to_board":"replay-private"}}),
    )
    .await?;
    membership("remove_member", "replay-private").await?;
    assert_eq!(run(claim).await?.0, StatusCode::NOT_FOUND);
    let replay = ok(update).await?;
    assert_eq!(replay["result"]["replayed"], true);
    assert!(replay["result"]["item"].get("parent_id").is_none());
    assert_eq!(
        replay["result"]["item"]["version"],
        saved["result"]["item"]["version"]
    );
    assert_eq!(replay["result"]["cursor"], saved["result"]["cursor"]);

    let comment = h.fixture_ok(None, json!({"method":"add_comment","params":{"item":"replay-source#2","body":"Another author's comment"}})).await?;
    let comment = &comment["result"]["comment"]["id"];
    let purge = keyed("purge_comment_revisions", json!({"comment":comment}));
    let delete_comment = keyed("delete_comment", json!({"comment":comment}));
    let upload = || h.fixture_upload(&h.token, "replay-source#2", "removed.txt");
    let response = upload().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    let delete_attachment = keyed(
        "delete_attachment",
        json!({"attachment":reply["result"]["attachment"]["id"]}),
    );
    let delete = keyed("delete_item", json!({"item":"replay-source#2"}));
    let child = "replay-source#2";
    let protected = [
        purge,
        delete_comment,
        delete_attachment,
        keyed("purge_description_revisions", json!({"item":child})),
        keyed(
            "move_item",
            json!({"item":child,"to":{"status":"In Progress"}}),
        ),
    ];
    for request in &protected {
        for replayed in [false, true] {
            let reply = ok(request.clone()).await?;
            assert_eq!(reply["result"]["replayed"], replayed);
        }
    }

    h.fixture_admin(
        json!({"method":"set_member_role","params":{"board":board,"agent":agent,"role":"member"}}),
    )
    .await?;
    for request in protected.iter().chain(&edits[..2]) {
        assert_eq!(run(request.clone()).await?.0, StatusCode::FORBIDDEN);
    }
    for request in &edits[2..] {
        ok(request.clone()).await?;
    }
    h.fixture_ok(
        None,
        json!({"method":"set_owner","params":{"item":child,"owner":null,"steal":true}}),
    )
    .await?;
    assert_eq!(upload().await?.status(), StatusCode::OK);
    let store = h.board.store();
    let reference = "replay-source#2".parse()?;
    let item = store.resolve_item(&reference).await?;
    let actor = h.board.authenticate(token).await?.actor();
    let member = actor.id().ok_or("missing agent")?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp::now(),
        idempotency: Some(board_store::Idempotency {
            key: "delete_item".parse()?,
            method: "delete_item".into(),
            fingerprint: serde_json::from_value::<board_protocol::rpc::Request>(delete.clone())?
                .fingerprint(),
        }),
        surface: None,
        client_session: None,
    };
    let erase = || {
        board_store::write_scope::run(
            member,
            "delete_item",
            board_store::write_scope::Target::Item(reference.clone(), None),
            store.delete_item(
                &ctx,
                item,
                false,
                false,
                board_core::input::Precondition::default(),
            ),
        )
    };
    assert!(!erase().await?.replayed);
    let replay = erase().await?;
    assert!(replay.replayed);
    let source = board_store::ErasureSource::Item(item);
    assert_eq!(replay.erasure, Some(source));
    assert_eq!(store.delete_blob_erasures(source).await?.len(), 1);
    membership("remove_member", board).await?;
    for request in edits {
        assert_eq!(run(request).await?.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(run(delete.clone()).await?.0, StatusCode::NOT_FOUND);
    assert_eq!(store.delete_blob_erasures(source).await?.len(), 1);
    membership("add_member", board).await?;
    assert_eq!(run(delete).await?.0, StatusCode::OK);
    assert_eq!(store.delete_blob_erasures(source).await?.len(), 0);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_read_scope_preserves_local_authority_and_default_reads() -> TestResult {
    for scoped in [false, true] {
        let h = Harness::start_gated(Some(1024), None, "127.0.0.1:0", McpMode::Off, None, scoped)
            .await?;
        let (agent, token) = h.fixture_agent("local-reader").await?;
        let (agent, token) = (agent.as_str(), token.as_str());
        let run = |request| h.rpc_as(true, Some(token), request);
        let ok = |request| h.fixture_ok(Some(token), request);
        let membership = |method, board| h.fixture_membership(method, board, agent);
        let bearer = format!("Bearer {token}");
        let hello = h
            .tcp("/api/v1/hello", &[("Authorization", &bearer)])
            .await?;
        assert_eq!(hello.status(), StatusCode::OK);
        let hello: Welcome =
            serde_json::from_slice(&hello.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            hello
                .manifest
                .has_feature(board_protocol::feature::BOARD_JOIN_REQUIRES_GRANT),
            scoped
        );
        h.create_fixture_board("local-reads").await?;
        h.fixture_ok(None, json!({"method":"create_item","params":{"kind":"task","board":"local-reads","title":"Local item"}})).await?;
        if !scoped {
            let missing = board_core::ItemId::from(board_core::TaskId::new());
            let params = json!({"item":missing,"limit":0});
            let list = json!({"method":"list_attachments","params":params});
            let (status, reply) = run(list).await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert_eq!(reply["error"]["code"], "not_found");
        }
        for request in [
            json!({"method":"list_boards","params":{}}),
            json!({"method":"get_board","params":{"board":"local-reads"}}),
            json!({"method":"get_item","params":{"item":"local-reads#1"}}),
            json!({"method":"list_comments","params":{"item":"local-reads#1"}}),
        ] {
            if !scoped {
                let result = ok(request.clone()).await?;
                if request["method"] == "list_boards" {
                    assert_eq!(result["result"]["items"][0]["slug"], "local-reads");
                }
            }
            let local = if scoped {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            };
            let (status, _) = h.rpc_as(false, None, request.clone()).await?;
            assert_eq!(status, local);
            let mut on_behalf = request;
            on_behalf["meta"] = json!({"on_behalf_of":agent});
            let (status, _) = h.rpc_as(false, None, on_behalf).await?;
            assert_eq!(status, local);
        }
        let (status, denied) = run(json!({"method":"add_comment","params":{"item":"local-reads#1","body":"Local comment"}}),
            )
            .await?;
        let expected = if scoped {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::CONFLICT
        };
        assert_eq!(status, expected);
        let rejected = h.fixture_upload(token, "local-reads#1", "test.txt").await?;
        assert_eq!(rejected.status(), expected);
        let rejected: Value =
            serde_json::from_slice(&rejected.into_body().collect().await?.to_bytes())?;
        assert_eq!(rejected, denied);
        if scoped {
            assert_eq!(
                denied["error"],
                json!({"code":"not_found","message":"item not found","retryable":false})
            );
        } else {
            assert_eq!(denied["error"]["details"]["reason"], "not_a_member");
            assert!(
                denied["error"]["details"]
                    .get("self_join_allowed")
                    .is_none()
            );
            let board_id = denied["error"]["details"]["board"]
                .as_str()
                .ok_or("missing board id in conflict")?;
            assert_eq!(
                denied["error"]["message"],
                format!("agent is not a member of board {board_id}; call join_board")
            );

            let before = ok(json!({"method":"list_boards","params":{"member":true}})).await?;
            assert_eq!(before["result"]["items"], json!([]));

            ok(json!({"method":"join_board","params":{"board":"local-reads"}})).await?;
            let listed = ok(json!({"method":"list_boards","params":{"member":true}})).await?;
            assert_eq!(listed["result"]["items"][0]["slug"], "local-reads");
        }
        let result = h.fixture_admin(json!({"method":"get_agent","params":{"agent":agent},"meta":{"on_behalf_of":agent}})).await?;
        assert_eq!(result["result"]["agent"]["id"], agent);
        if scoped {
            membership("add_member", "local-reads").await?;
        }
        h.create_fixture_board("quota-source").await?;
        let limit = board_core::limits::ATTACHMENT_TOTAL_BYTES_DEFAULT;
        board_store_sqlite::test_support::Connection::open(h.temp.path().join("board.db"))?
            .execute(
                "UPDATE boards SET attachment_bytes=? WHERE slug='quota-source'",
                [i64::try_from(limit)?],
            )?;
        let response = h
            .fixture_upload(token, "local-reads#1", "space.txt")
            .await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let refusal: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        let error = &refusal["error"];
        assert_eq!(error["details"]["reason"], "storage_full");
        assert_eq!(error["details"]["limit"], limit);
        if scoped {
            assert!(error["details"].get("used").is_none());
            assert_eq!(error["message"], "daemon attachment storage full");
            let rotate = json!({"method":"rotate_agent_token","params":{}});
            let (status, rotated) = run(rotate).await?;
            assert_eq!(status, StatusCode::OK);
            let next = rotated["result"]["token"]
                .as_str()
                .ok_or("missing new token")?;
            let whoami = json!({"method":"whoami","params":{}});
            assert_eq!(run(whoami.clone()).await?.0, StatusCode::UNAUTHORIZED);
            assert_eq!(h.rpc_as(true, Some(next), whoami).await?.0, StatusCode::OK);
        } else {
            assert_eq!(error["details"]["used"], limit);
        }
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_direct_board_reads_and_downloads_require_membership() -> TestResult {
    let download_bytes = Bytes::from(vec![b'x'; 48 * 1024]);
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let h = Harness::start_gated(
        Some(64 * 1024),
        None,
        "127.0.0.1:0",
        McpMode::Off,
        Some(Arc::clone(&gate)),
        true,
    )
    .await?;
    let setup = |method, params| h.expect_rpc(None, StatusCode::OK, method, params);
    let reader = setup("register_agent", json!({"name":"scope-reader"})).await?;
    let token = reader["result"]["token"]
        .as_str()
        .ok_or("missing reader token")?;
    let agent = &reader["result"]["agent"]["id"];
    let read = |method, params| h.expect_rpc(Some(token), StatusCode::OK, method, params);
    let membership = |board: &str| json!({"board":board,"agent":agent});
    setup("register_agent", json!({"name":"scope-wait-target"})).await?;
    for slug in ["a-private", "z-shared"] {
        h.create_fixture_board(slug).await?;
    }
    for (slug, title) in [
        ("a-private", "Alpha"),
        ("z-shared", "Bravo"),
        ("z-shared", "Charlie"),
    ] {
        let task = json!({"kind":"task","board":slug,"title":title});
        h.fixture_rpc("create_item", task).await?;
    }

    let expect = |code, method, params| h.expect_rpc(Some(token), code, method, params);
    let query = |params| read("query_items", params);
    let facets = |filter: &str| {
        read(
            "facet_counts",
            json!({
                "all_boards":true,"kind":"task","filter":filter,"property":"board",
            }),
        )
    };
    let all_tasks = json!({"all_boards":true,"kind":"task","filter":""});
    let empty = facets("").await?;
    assert_eq!(empty["result"]["values"], json!([]));
    assert_eq!(empty["result"]["total"], 0);
    assert_eq!(empty["result"]["hidden_by_filters"], 0);

    let backlog = json!({"category":"backlog"});
    for (method, params) in [
        ("query_items", all_tasks.clone()),
        ("find_items", backlog.clone()),
        ("get_unified_column", backlog),
    ] {
        let reply = read(method, params).await?;
        assert_eq!(reply["result"]["items"], json!([]));
        assert!(reply["result"]["next"].is_null());
    }

    setup("add_member", membership("z-shared")).await?;
    let dependency = json!({"item":"z-shared#1","add_dependencies":["a-private#1"]});
    h.fixture_rpc("update_item", dependency).await?;
    let backlog_page = json!({"category":"backlog","limit":1});
    let mut title_page = all_tasks.clone();
    title_page["order"] = json!("title");
    title_page["limit"] = json!(1);
    for (method, mut params) in [
        ("find_items", backlog_page.clone()),
        ("get_unified_column", backlog_page),
        ("query_items", title_page),
    ] {
        for title in ["Bravo", "Charlie"] {
            let page = read(method, params.clone()).await?;
            let cards = page["result"]["items"].as_array().ok_or("missing cards")?;
            assert_eq!(cards.len(), 1);
            assert_eq!(cards[0]["title"], title);
            if method != "query_items" {
                assert!(cards[0]["open_deps"].is_null());
            }
            params["after"] = page["result"]["next"].clone();
            assert_eq!(params["after"].is_string(), title == "Bravo");
        }
    }
    for board in ["a-private", "absent-board"] {
        let preferred = json!({"category":"backlog","prefer_board":board});
        let column = json!({"category":"backlog","boards":[board]});
        let view = json!({"board":board,"kind":"task","per_status":0});
        let status = json!({"board":board,"kind":"task","status":"Backlog"});
        let list = json!({"board":board,"limit":0});
        for (method, params) in [
            ("find_items", preferred),
            ("get_unified_column", column),
            ("find_items", json!({"prefer_board":board})),
            ("get_board_view", view),
            ("list_items", status),
            ("list_items", json!({"board":board,"kind":"task","limit":0})),
            ("list_members", list.clone()),
            ("list_labels", list.clone()),
            ("list_agents", list),
            ("list_inbox", json!({"board":board})),
        ] {
            let reply = expect(StatusCode::NOT_FOUND, method, params).await?;
            assert_eq!(reply["error"]["message"], "board not found");
            assert!(reply["error"]["details"].is_null());
        }
    }
    let inbox = read("list_inbox", json!({"board":"z-shared"})).await?;
    assert!(inbox["result"]["items"].is_array());
    for board in ["z-shared", "a-private", "absent-board"] {
        let granted = board == "z-shared";
        let list = json!({"board":board,"kind":"task","label":"unknown-label"});
        let agents = json!({"board":board,"parent":"unknown-parent"});
        let revision = json!({"item":format!("{board}#1"),"revision":99});
        for (method, params, access, missing) in [
            ("list_items", list, "board", "label; run board label create"),
            ("list_agents", agents, "board", "agent"),
            (
                "get_description_revision",
                revision,
                "item",
                "description revision",
            ),
        ] {
            let reply = expect(StatusCode::NOT_FOUND, method, params).await?;
            let subject = if granted { missing } else { access };
            assert_eq!(
                reply["error"]["message"],
                format!("{subject} not found"),
                "{method}"
            );
            assert_eq!(reply["error"]["code"], "not_found");
            assert!(reply["error"]["details"].is_null());
        }
    }
    for blocked in [true, false] {
        let list = json!({"board":"z-shared","kind":"task","blocked":blocked});
        let page = read("list_items", list).await?;
        let items = page["result"]["items"].as_array().ok_or("missing list")?;
        let expected = if blocked { 0 } else { 2 };
        assert_eq!(items.len(), expected);
        let filter = if blocked { "is:blocked" } else { "-is:blocked" };
        let mut params = all_tasks.clone();
        params["filter"] = json!(filter);
        let flat = query(params.clone()).await?;
        let items = flat["result"]["items"]
            .as_array()
            .ok_or("missing query items")?;
        assert_eq!(items.len(), expected);
        params["group_by"] = json!("board");
        let grouped = query(params).await?;
        let groups = grouped["result"]["groups"]
            .as_array()
            .ok_or("missing query groups")?;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["total"], expected);
        assert_eq!(groups[0]["items"].as_array().map_or(0, Vec::len), expected);
        let reply = facets(filter).await?;
        assert_eq!(reply["result"]["total"], expected);
        assert_eq!(reply["result"]["hidden_by_filters"], 2 - expected);
        assert_eq!(reply["result"]["values"][0]["count"], expected);
    }
    let counted = facets("board:z-shared").await?["result"].take();
    assert_eq!(counted["total"], 2);
    assert_eq!(counted["hidden_by_filters"], 0);
    let values = counted["values"].as_array().ok_or("missing facet values")?;
    assert_eq!(values.len(), 1);
    assert_eq!(values[0]["name"], "z-shared");
    assert_eq!(values[0]["count"], 2);
    for filter in ["board:a-private", "board:missing-board"] {
        let narrowed = facets(filter).await?["result"].take();
        assert_eq!(narrowed["total"], 0);
        assert_eq!(narrowed["hidden_by_filters"], 2);
        assert_eq!(narrowed["values"], counted["values"]);
    }

    let authorization = format!("Bearer {token}");
    let headers = [("Authorization", authorization.as_str())];
    let mut shared_attachment = None;
    for (slug, expected) in [
        ("z-shared", StatusCode::OK),
        ("a-private", StatusCode::NOT_FOUND),
    ] {
        let item = format!("{slug}#1");
        let root = json!({"item":item,"body":"Root comment"});
        let comment = h.fixture_rpc("add_comment", root).await?;
        let root_id = &comment["result"]["comment"]["id"];
        let root = root_id.as_str().ok_or("missing root id")?;
        if expected == StatusCode::NOT_FOUND {
            let reactions = |comment: Value| {
                let params = json!({"item":"z-shared#1","comment":comment});
                expect(StatusCode::NOT_FOUND, "list_reactions", params)
            };
            let denied = reactions(json!(root)).await?;
            assert_eq!(denied["error"]["code"], "not_found");
            assert!(denied["error"]["details"].is_null());
            assert_eq!(
                denied,
                reactions(json!(board_core::CommentId::new())).await?
            );
        }
        let reply = json!({"item":item,"body":"Thread reply","reply_to":root});
        let wait = json!({"item":item,"agent":"scope-wait-target","question":"Ready?"});
        h.fixture_rpc("add_comment", reply).await?;
        h.fixture_rpc("set_waiting", wait).await?;
        let attachment =
            upload_to_comment(&h, &item, root, "read.txt", download_bytes.clone()).await?;

        let board = json!({"board":slug,"kind":"task"});
        let filtered = json!({"boards":[slug],"kind":"task","filter":""});
        let attachments = json!({"item":item,"comment":root});
        let attachment_ref = json!({"attachment":attachment});
        for (method, params, result_field) in [
            ("list_items", board.clone(), "items"),
            ("query_items", filtered, "items"),
            ("get_board_view", board.clone(), "columns"),
            ("list_statuses", board, "statuses"),
            ("get_comment", json!({"comment":root}), "body"),
            ("list_thread", json!({"root":root}), "items"),
            ("list_attachments", attachments, "items"),
            ("get_attachment", attachment_ref, "attachment"),
            ("get_wait", json!({"item":item}), "wait"),
            ("list_members", json!({"board":slug}), "items"),
        ] {
            let reply = expect(expected, method, params).await?;
            if expected == StatusCode::OK {
                let result = &reply["result"][result_field];
                let has_data = !result.is_null() && result != &json!([]);
                assert!(has_data, "{method} gave no data");
            } else {
                assert_eq!(reply["error"]["code"], "not_found", "{method}");
                assert!(reply["error"]["details"].is_null(), "{method}");
                assert!(reply["result"].is_null(), "{method} returned data");
                if method == "get_comment" {
                    let missing = json!({"comment":board_core::CommentId::new()});
                    assert_eq!(reply, expect(expected, method, missing).await?);
                }
            }
        }

        if expected == StatusCode::OK {
            let other = json!({"item":format!("{slug}#2"),"body":"Other item comment"});
            let other = h.fixture_rpc("add_comment", other).await?;
            let list = |comment: &Value| {
                let params = json!({"item":item,"comment":comment});
                expect(StatusCode::NOT_FOUND, "list_attachments", params)
            };
            let foreign = list(&other["result"]["comment"]["id"]).await?;
            assert_eq!(foreign["error"]["code"], "not_found");
            assert!(foreign["error"]["details"].is_null());
            assert_eq!(foreign, list(&json!(board_core::CommentId::new())).await?);
        }
        let path = format!("/api/v1/attachments/{attachment}/content");
        let response = h.tcp(&path, &headers).await?;
        assert_eq!(response.status(), expected, "attachment download on {slug}");
        let body = response.into_body().collect().await?.to_bytes();
        if expected == StatusCode::OK {
            assert_eq!(body, download_bytes);
            shared_attachment = Some(attachment);
        } else {
            let reply: Value = serde_json::from_slice(&body)?;
            assert_eq!(reply["error"]["code"], "not_found");
            assert!(reply["error"]["details"].is_null());
            let local = h.uds_without_auth(download_request(&attachment)?).await?;
            assert_eq!(local.status(), StatusCode::OK);
            let local_bytes = local.into_body().collect().await?.to_bytes();
            assert_eq!(local_bytes, download_bytes);
        }
    }

    let mut page_params = all_tasks.clone();
    page_params["limit"] = json!(1);
    let mut grouped_params = page_params.clone();
    grouped_params["group_by"] = json!("board");
    let grouped = query(grouped_params.clone()).await?;
    let result = &grouped["result"];
    let groups = result["groups"].as_array().ok_or("missing board groups")?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["name"], "z-shared");
    assert_eq!(groups[0]["total"], 2);
    grouped_params["group"] = groups[0]["key"].clone();
    grouped_params["after"] = groups[0]["next"].clone();
    let page = query(grouped_params).await?;
    assert_eq!(page["result"]["items"][0]["title"], "Charlie");
    assert!(page["result"]["next"].is_null());

    assert_hidden_query_references(&h, token).await?;

    let mut boards = Vec::new();
    for index in 0..=board_core::limits::MAX_UNIFIED_BOARDS {
        let slug = format!("extra-scope-{index}");
        h.create_fixture_board(&slug).await?;
        setup("add_member", membership(&slug)).await?;
        boards.push(slug);
    }
    let page = query(page_params).await?;
    assert_eq!(page["result"]["items"][0]["title"], "Bravo");
    assert!(page["result"]["next"].is_string());
    let explicit = json!({"boards":boards,"kind":"task","filter":""});
    expect(StatusCode::BAD_REQUEST, "query_items", explicit).await?;

    let attachment = shared_attachment.ok_or("missing shared attachment")?;
    let revoke = |held: tokio::sync::oneshot::Receiver<()>,
                  release: tokio::sync::oneshot::Sender<()>| async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        setup("remove_member", membership("z-shared")).await?;
        let _ = release.send(());
        TestResult::Ok(())
    };
    let path = format!("/api/v1/attachments/{attachment}/content");
    let download = || h.tcp(&path, &headers);
    let handoff = Duration::from_secs(10);
    let response_timeout = Duration::from_secs(15);
    setup("add_member", membership("a-private")).await?;
    let (held, release) = gate.hold_next_row();
    let (response, removed) = tokio::join!(download(), async {
        tokio::time::timeout(handoff, held).await??;
        setup("remove_member", membership("a-private")).await?;
        let _ = release.send(());
        TestResult::Ok(())
    });
    removed?;
    let response = response?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.into_body().collect().await?.to_bytes(),
        download_bytes
    );

    let (held, release) = gate.hold_next_row();
    let (response, revoked) = tokio::join!(download(), revoke(held, release));
    revoked?;
    let response = response?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let reply: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(reply["error"]["code"], "not_found");
    assert!(reply["error"]["details"].is_null());

    setup("add_member", membership("z-shared")).await?;
    setup("add_member", membership("a-private")).await?;
    let (held, release) = gate.hold_next_body_read();
    let (response, permits) =
        tokio::join!(tokio::time::timeout(response_timeout, download()), async {
            tokio::time::timeout(handoff, held).await??;
            read("update_agent", json!({"display_name":"Scope Reader"})).await?;
            setup("remove_member", membership("a-private")).await?;
            let hold = board_store_sqlite::test_support::hold_read_permits(&h.sqlite);
            let permits = tokio::time::timeout(handoff, hold).await??;
            let _ = release.send(());
            TestResult::Ok(permits)
        });
    let permits = permits?;
    let response = response??;
    assert_eq!(response.status(), StatusCode::OK);
    let body = tokio::time::timeout(Duration::from_secs(3), response.into_body().collect())
        .await?
        .map_err(|_| "unrelated grant removal interrupted the download")?;
    assert_eq!(body.to_bytes(), download_bytes);
    drop(permits);

    let (held, release) = gate.hold_next_body_read();
    let (response, next) =
        tokio::join!(tokio::time::timeout(response_timeout, download()), async {
            tokio::time::timeout(handoff, held).await??;
            let next = gate.hold_next_body_read();
            let _ = release.send(());
            TestResult::Ok(next)
        });
    let response = response??;
    assert_eq!(response.status(), StatusCode::OK);
    let (next, resume) = next?;
    let mut body = response.into_body();
    let first = tokio::time::timeout(handoff, body.frame())
        .await?
        .ok_or("missing first attachment frame")??;
    let bytes = first.data_ref().ok_or("missing first attachment bytes")?;
    assert!(!bytes.is_empty());
    revoke(next, resume).await?;
    assert!(
        tokio::time::timeout(handoff, body.collect())
            .await?
            .is_err()
    );

    setup("add_member", membership("z-shared")).await?;
    let full = download_bytes.len();
    let mut own = Vec::new();
    for body in ["Deleted comment", "Rolled-back comment"] {
        let added = json!({"item":"z-shared#1","body":body});
        let added = h.fixture_rpc("add_comment", added).await?;
        let id = added["result"]["comment"]["id"]
            .as_str()
            .ok_or("missing comment id")?;
        let bytes = download_bytes.clone();
        let attachment = upload_to_comment(&h, "z-shared#1", id, "d.txt", bytes).await?;
        own.push((
            id.to_owned(),
            format!("/api/v1/attachments/{attachment}/content"),
        ));
    }
    let mut elsewhere = Vec::new();
    for body in ["Unrelated comment", "Unrelated early comment"] {
        let added = json!({"item":"a-private#1","body":body});
        elsewhere
            .push(h.fixture_rpc("add_comment", added).await?["result"]["comment"]["id"].clone());
    }
    // A delete on a board without a grant for the reader ends no download.
    let delete = setup("delete_comment", json!({"comment":elsewhere[0]}));
    let (_, total, _) = download_during(&h, &gate, &path, token, delete).await?;
    assert_eq!(total, full, "a delete elsewhere cut the download");
    let (row, row_release) = gate.hold_next_row();
    let before_headers = async {
        tokio::time::timeout(handoff, row).await??;
        setup("delete_comment", json!({"comment":elsewhere[1]})).await?;
        let _ = row_release.send(());
        TestResult::Ok(())
    };
    let (response, stepped) = tokio::join!(download(), before_headers);
    stepped?;
    let response = response?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await?.to_bytes();
    assert_eq!(
        body, download_bytes,
        "a delete elsewhere stopped the headers"
    );
    // A delete of the attachment's own comment that rolls back ends nothing;
    // one that commits stops the download at the held chunk.
    let rollback = json!({"method":"delete_comment","params":{"comment":own[1].0}});
    let none = async { TestResult::Ok(()) };
    let sent = download_across_pending(&h, &gate, &own[1].1, token, rollback, none).await?;
    assert_eq!(sent.1, full, "a rolled-back delete cut the download");
    let delete = setup("delete_comment", json!({"comment":own[0].0}));
    let (first, total, _) = download_during(&h, &gate, &own[0].1, token, delete).await?;
    assert_eq!(first, total, "a chunk went out after the comment delete");
    let rolled_back = async {
        board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
        let remove = json!({"method":"remove_member","params":membership("z-shared")});
        let (status, _) = h.rpc_as(false, None, remove).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        TestResult::Ok(())
    };
    let (_, total, ()) = download_during(&h, &gate, &path, token, rolled_back).await?;
    assert_eq!(total, full, "a rolled-back grant removal cut the download");
    let remove = || json!({"method":"remove_member","params":membership("z-shared")});
    let expires_at = set_agent_expiry(&h, "scope-reader", Some(1_500)).await?;
    let expiry = async {
        until_past(expires_at).await;
        TestResult::Ok(())
    };
    let sent = download_across_pending(&h, &gate, &path, token, remove(), expiry).await?;
    assert_eq!(
        sent.0, sent.1,
        "a chunk went out after the credential expired"
    );
    set_agent_expiry(&h, "scope-reader", None).await?;
    let redaction = async {
        board_store_sqlite::test_support::advance_redaction_generation(&h.sqlite);
        TestResult::Ok(())
    };
    let sent = download_across_pending(&h, &gate, &path, token, remove(), redaction).await?;
    assert_eq!(sent.1, full, "a redaction elsewhere cut the download");
    let rotate = read("rotate_agent_token", json!({}));
    let (first, total, rotated) = download_during(&h, &gate, &path, token, rotate).await?;
    assert_eq!(first, total, "a chunk went out after the token rotation");
    let token = rotated["result"]["token"].as_str().ok_or("missing token")?;
    let disable = setup("disable_agent", json!({"agent":"scope-reader"}));
    let (first, total, _) = download_during(&h, &gate, &path, token, disable).await?;
    assert_eq!(first, total, "a chunk went out after the disable");
    h.finish().await
}

/// Downloads `path` with `token`. The second hosted body chunk reaches its
/// check while the revoking write `remove` waits after a failed commit, so
/// its read watch is pending; `during` runs, then the write rolls back.
/// Returns the bytes of the first chunk and the bytes of the whole download.
async fn download_across_pending(
    h: &Harness,
    gate: &board_http::test_support::EgressGate,
    path: &str,
    token: &str,
    remove: Value,
    during: impl std::future::Future<Output = TestResult>,
) -> TestResult<(usize, usize)> {
    let handoff = Duration::from_secs(10);
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let (held, release) = gate.hold_next_body_read();
    let (response, next) = tokio::join!(h.tcp(path, &auth), async {
        tokio::time::timeout(handoff, held).await??;
        let next = gate.hold_next_body_read();
        let _ = release.send(());
        TestResult::Ok(next)
    });
    let response = response?;
    assert_eq!(response.status(), StatusCode::OK);
    let (next, resume) = next?;
    let mut body = response.into_body();
    let first = tokio::time::timeout(handoff, body.frame())
        .await?
        .ok_or("missing first attachment frame")??
        .into_data()
        .map_err(|_| "missing first attachment bytes")?
        .len();
    tokio::time::timeout(handoff, next).await??;
    board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
    let (at_hold, writer) = board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
    let steps = async {
        tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
        let _ = resume.send(());
        tokio::time::sleep(Duration::from_millis(200)).await;
        during.await?;
        writer.send(())?;
        TestResult::Ok(())
    };
    let (removed, stepped) = tokio::join!(h.rpc_as(false, None, remove), steps);
    stepped?;
    assert_eq!(removed?.0, StatusCode::SERVICE_UNAVAILABLE);
    Ok((first, first + body_len(&mut body, handoff).await?))
}

/// Reads `body` to its end and returns the bytes of its data frames; a
/// body cut short ends at its error. Fails when no frame or end comes
/// within `wait`.
async fn body_len<B>(body: &mut B, wait: Duration) -> TestResult<usize>
where
    B: hyper::body::Body<Data = Bytes> + Unpin,
{
    let mut total = 0;
    loop {
        match tokio::time::timeout(wait, body.frame()).await {
            Err(_) => return Err("the body stalled".into()),
            Ok(None | Some(Err(_))) => return Ok(total),
            Ok(Some(Ok(frame))) => total += frame.into_data().map_or(0, |bytes| bytes.len()),
        }
    }
}

#[tokio::test]
async fn body_len_fails_on_a_stalled_body() -> TestResult {
    let stalled = futures::stream::pending::<Result<Frame<Bytes>, std::convert::Infallible>>();
    let mut body = http_body_util::StreamBody::new(stalled);
    let read = body_len(&mut body, Duration::from_millis(100)).await;
    assert!(read.is_err(), "a stalled body counts as read");
    let mut full = Full::new(Bytes::from_static(b"four"));
    assert_eq!(body_len(&mut full, Duration::from_secs(1)).await?, 4);
    Ok(())
}

/// Downloads `path` with `token` and runs `change` between two hosted body
/// chunks. Returns the bytes of the first chunk, the bytes of the whole
/// download, and the value of `change`.
async fn download_during<T>(
    h: &Harness,
    gate: &board_http::test_support::EgressGate,
    path: &str,
    token: &str,
    change: impl std::future::Future<Output = TestResult<T>>,
) -> TestResult<(usize, usize, T)> {
    let handoff = Duration::from_secs(10);
    let bearer = format!("Bearer {token}");
    let (held, release) = gate.hold_next_body_read();
    let auth = [("Authorization", bearer.as_str())];
    let download = h.tcp(path, &auth);
    let (response, next) = tokio::join!(download, async {
        tokio::time::timeout(handoff, held).await??;
        let next = gate.hold_next_body_read();
        let _ = release.send(());
        TestResult::Ok(next)
    });
    let response = response?;
    assert_eq!(response.status(), StatusCode::OK);
    let (next, resume) = next?;
    let mut body = response.into_body();
    let first = tokio::time::timeout(handoff, body.frame())
        .await?
        .ok_or("missing first attachment frame")??
        .into_data()
        .map_err(|_| "missing first attachment bytes")?
        .len();
    tokio::time::timeout(handoff, next).await??;
    let value = change.await?;
    let _ = resume.send(());
    let total = first + body_len(&mut body, handoff).await?;
    Ok((first, total, value))
}

async fn start_hosted_guard()
-> TestResult<(Harness, Arc<board_http::test_support::EgressGate>, String)> {
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let limit = Some(1 << 20);
    let gated = Some(Arc::clone(&gate));
    let h = Harness::start_gated(limit, None, "127.0.0.1:0", McpMode::Events, gated, true).await?;
    let token = event_test_boards(&h, &["granted", "other"]).await?;
    event_test_write(&h, "granted").await?;
    Ok((h, gate, token))
}

/// A writer hold (`hold_next_revoking_commit`, `hold_next_member_read`)
/// and the pause after the reply goes on.
type WriterHold = (
    (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>),
    Duration,
);

async fn at_guard<T>(
    h: &Harness,
    gate: &board_http::test_support::EgressGate,
    reply: impl std::future::Future<Output = TestResult<T>>,
    change: Value,
) -> TestResult<(T, StatusCode)> {
    at_hold(h, gate.hold_next_guard(), reply, change, None).await
}

type ReplyHold = (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
);

/// Runs `reply` while `hold` holds it, and sends `change` in the hold.
/// With `writer`, the change stops at that writer hold: the reply goes on,
/// and the writer after the pause.
async fn at_hold<T>(
    h: &Harness,
    (held, release): ReplyHold,
    reply: impl std::future::Future<Output = TestResult<T>>,
    change: Value,
    writer: Option<WriterHold>,
) -> TestResult<(T, StatusCode)> {
    let step = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let Some(((at_hold, writer), pause)) = writer else {
            let status = h.rpc(change).await?.0;
            let _ = release.send(());
            return TestResult::Ok(status);
        };
        let wake = async {
            let wait = Duration::from_secs(10);
            tokio::task::spawn_blocking(move || at_hold.recv_timeout(wait)).await??;
            let _ = release.send(());
            tokio::time::sleep(pause).await;
            TestResult::Ok(writer.send(())?)
        };
        let (status, woke) = tokio::join!(h.rpc(change), wake);
        woke?;
        TestResult::Ok(status?.0)
    };
    let (reply, status) = tokio::join!(reply, step);
    Ok((reply?, status?))
}

fn reader_grant(method: &str) -> Value {
    json!({"method":method,"params":{"board":"granted","agent":"event-reader"}})
}

async fn across_changes<T>(
    h: &Harness,
    gate: &board_http::test_support::EgressGate,
    reply: impl std::future::Future<Output = TestResult<T>>,
    changes: impl IntoIterator<Item = Value>,
) -> TestResult<T> {
    let (held, release) = gate.hold_next_reply();
    let step = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        for change in changes {
            h.fixture_ok(None, change).await?;
        }
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, changed) = tokio::join!(reply, step);
    changed?;
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_agent_delivery_when_a_peer_leaves_the_last_shared_board() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let (peer, _) = h.fixture_agent("peer").await?;
    let remove = json!({"method":"remove_member","params":{"board":"granted","agent":"peer"}});
    let get = json!({"method":"get_agent","params":{"agent":"peer"}});
    let list = json!({"method":"list_agents","params":{}});
    let members = json!({"method":"list_members","params":{"board":"granted"}});
    let read = |request| h.rpc_as(true, Some(&token), request);
    for request in [members, get, list] {
        let roster = request["method"] == "list_members";
        let delivery = |reply: Value| -> TestResult<bool> {
            let result = &reply["result"];
            let row = match result["items"].as_array() {
                Some(items) if roster => {
                    return Ok(items
                        .iter()
                        .any(|row| row["agent"]["id"] == peer && !row["delivery"].is_null()));
                }
                Some(items) => items
                    .iter()
                    .find(|row| row["id"] == peer)
                    .ok_or("no peer")?,
                None => &result["agent"],
            };
            assert_eq!(row["id"], peer);
            Ok(!row["delivery"].is_null())
        };
        h.fixture_membership("add_member", "granted", "peer")
            .await?;
        assert!(delivery(read(request.clone()).await?.1)?);
        let held = gate.hold_next_dispatched();
        let ((status, reply), changed) =
            at_hold(&h, held, read(request.clone()), remove.clone(), None).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(status, StatusCode::OK);
        assert!(!delivery(reply)?, "{}", request["method"]);
        h.fixture_membership("add_member", "granted", "peer")
            .await?;
        let ((status, reply), _) = at_guard(&h, &gate, read(request), remove.clone()).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(reply.get("result").is_none());
    }
    h.finish().await
}

#[tokio::test]
async fn hosted_mcp_cancel_refused_during_rotation_leaves_the_wait_open() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let agent = h.board.authenticate(&token).await?.agent.id;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":30}),
    );
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":1}});
    let cancel_wait = async {
        until("the hosted wait is open", || async {
            Ok(board_http::test_support::mcp_open_waits(agent) == 1)
        })
        .await?;
        let call = h.mcp(true, Some(&token), &cancel);
        let reply = at_rotation(&h, gate.hold_next_guard(), call, 5500, true).await?;
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(board_http::test_support::mcp_open_waits(agent), 1);
        let accepted = h.mcp(true, Some(&token), &cancel).await?;
        assert_eq!(accepted.status, StatusCode::ACCEPTED);
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), cancel_wait)?;
    assert_eq!(reply.tool_error_code(), "unavailable");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_cancel_in_a_rotation_that_rolls_back_takes_effect() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let agent = h.board.authenticate(&token).await?.agent.id;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":30}),
    );
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":1}});
    let cancel_wait = async {
        until("the hosted wait is open", || async {
            Ok(board_http::test_support::mcp_open_waits(agent) == 1)
        })
        .await?;
        // The rotation is pending before the cancel's first credential
        // check, and rolls back after it.
        let (at_check, release_check) = gate.hold_next_store_check();
        let call = h.mcp(true, Some(&token), &cancel);
        let rotation = async {
            let wait = Duration::from_secs(10);
            tokio::time::timeout(wait, at_check).await??;
            board_daemon::test_support::refuse_next_credential_change(&h.board);
            let (pending, change) =
                board_daemon::test_support::hold_next_credential_change(&h.board);
            let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
            let rotating = h.rpc_as(false, None, rotate);
            let decide = async {
                tokio::time::timeout(wait, pending).await??;
                let _ = release_check.send(());
                tokio::time::sleep(Duration::from_millis(300)).await;
                drop(change);
                TestResult::Ok(())
            };
            let (rotated, decided) = tokio::join!(rotating, decide);
            assert_ne!(rotated?.0, StatusCode::OK, "the rotation");
            decided
        };
        let (accepted, rotated) = tokio::join!(call, rotation);
        rotated?;
        assert_eq!(accepted?.status, StatusCode::ACCEPTED);
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), cancel_wait)?;
    assert_eq!(reply.tool_error_code(), "unavailable");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_cancel_with_a_rotation_pending_at_its_body_read_takes_effect() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let agent = h.board.authenticate(&token).await?.agent.id;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":30}),
    );
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":1}});
    let cancel_wait = async {
        until("the hosted wait is open", || async {
            Ok(board_http::test_support::mcp_open_waits(agent) == 1)
        })
        .await?;
        // The rotation is pending while the cancel body is read, and rolls
        // back after the body read ends. The cancel reaches its credential
        // check only when the pending change did not end the body read.
        let (at_body, release_body) = gate.hold_next_body_read();
        let (at_check, release_check) = gate.hold_next_store_check();
        let call = h.mcp(true, Some(&token), &cancel);
        let rotation = async {
            let wait = Duration::from_secs(10);
            tokio::time::timeout(wait, at_body).await??;
            board_daemon::test_support::refuse_next_credential_change(&h.board);
            let (pending, change) =
                board_daemon::test_support::hold_next_credential_change(&h.board);
            let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
            let rotating = h.rpc_as(false, None, rotate);
            let decide = async {
                tokio::time::timeout(wait, pending).await??;
                let _ = release_body.send(());
                tokio::time::timeout(wait, at_check)
                    .await
                    .map_err(|_| "the pending change ended the cancel body read")??;
                let _ = release_check.send(());
                drop(change);
                TestResult::Ok(())
            };
            let (rotated, decided) = tokio::join!(rotating, decide);
            assert_ne!(rotated?.0, StatusCode::OK, "the rotation");
            decided
        };
        let (accepted, rotated) = tokio::join!(call, rotation);
        rotated?;
        assert_eq!(accepted?.status, StatusCode::ACCEPTED);
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), cancel_wait)?;
    assert_eq!(reply.tool_error_code(), "unavailable");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_write_replies_ignore_an_unrelated_item_delete() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let update = |id, title, key: Option<&str>| {
        let mut arguments = json!({"item":"granted#1","title":title});
        if let Some(key) = key {
            arguments["idempotency_key"] = json!(key);
        }
        mcp_call(id, "board_item_update", &arguments)
    };
    let unrelated = async || -> TestResult<Value> {
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        Ok(json!({"method":"delete_item","params":{"item":item}}))
    };
    let first = h
        .mcp(true, Some(&token), &update(1, "Keyed", Some("keyed")))
        .await?;
    assert_eq!(first.tool_ok()["item"]["title"], "Keyed", "{}", first.body);
    // A first run and a keyed replay.
    for (message, title, replayed) in [
        (update(2, "Saved", None), "Saved", false),
        (update(3, "Keyed", Some("keyed")), "Keyed", true),
    ] {
        let call = h.mcp(true, Some(&token), &message);
        let (reply, changed) = at_guard(&h, &gate, call, unrelated().await?).await?;
        assert_eq!(changed, StatusCode::OK);
        let result = reply.tool_ok();
        assert_eq!(result["item"]["title"], title, "{}", reply.body);
        assert_eq!(result["replayed"] == true, replayed, "{}", reply.body);
    }
    // The delete of the item that the reply names withholds it.
    let delete = json!({"method":"delete_item","params":{"item":"granted#1"}});
    let gone = update(4, "Gone", None);
    let call = h.mcp(true, Some(&token), &gone);
    let (reply, changed) = at_guard(&h, &gate, call, delete).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.body
    );
    assert_eq!(reply.body["error"]["details"]["read_first"], true);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_body_read_ends_only_on_a_confirmed_revocation() -> TestResult {
    // A change that stays pending past the wait bound, then rolls back; a
    // change that ends with an unknown outcome and closes the signal.
    for unknown in [false, true] {
        let bound = Duration::from_millis(300);
        let tuning = board_http::test_support::McpTuning {
            credential_wait: if unknown {
                Duration::from_secs(30)
            } else {
                bound
            },
            ..board_http::test_support::McpTuning::default()
        };
        let (gate, _queued) = board_http::test_support::EgressGate::new();
        gate.open();
        let mcp = McpMode::EventsTuned(tuning);
        let h =
            Harness::start_gated(None, None, "127.0.0.1:0", mcp, Some(gate.clone()), true).await?;
        let token = event_test_boards(&h, &["granted"]).await?;
        let (at_body, release_body) = gate.hold_next_body_read();
        let (body, mut response) = stalled_upload_as(&h, &format!("Bearer {token}")).await?;
        let wait = Duration::from_secs(10);
        tokio::time::timeout(wait, at_body).await??;
        let (pending, change) = board_daemon::test_support::hold_next_credential_change(&h.board);
        if unknown {
            board_daemon::test_support::fail_next_revocation_read(&h.board);
        } else {
            board_daemon::test_support::refuse_next_credential_change(&h.board);
        }
        let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
        let rotating = h.rpc_as(false, None, rotate);
        let steps = async {
            tokio::time::timeout(wait, pending).await??;
            let _ = release_body.send(());
            // The body read is open past the bound and after the outcome:
            // no reply comes before the body.
            let quiet = Duration::from_millis(700);
            let early = tokio::time::timeout(quiet, &mut response).await;
            assert!(
                early.is_err(),
                "unknown={unknown}: the change ended the read"
            );
            drop(change);
            let early = tokio::time::timeout(quiet, &mut response).await;
            assert!(
                early.is_err(),
                "unknown={unknown}: the outcome ended the read"
            );
            TestResult::Ok(())
        };
        let (_, steps) = tokio::join!(rotating, steps);
        steps?;
        let call = mcp_call(1, "board_whoami", &json!({}));
        body.send(Ok(Frame::data(Bytes::from(serde_json::to_vec(&call)?))))
            .await
            .map_err(|_| "the upload ended before its body was sent")?;
        drop(body);
        let reply = tokio::time::timeout(wait, response).await???;
        assert_ne!(reply.status(), StatusCode::REQUEST_TIMEOUT);
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_body_read_ends_on_a_confirmed_revocation() -> TestResult {
    // The body deadline is far past the wait below: only the confirmed
    // revocation can end the read in time.
    let tuning = board_http::test_support::McpTuning {
        body_timeout: Duration::from_secs(120),
        ..board_http::test_support::McpTuning::default()
    };
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let mcp = McpMode::EventsTuned(tuning);
    let h = Harness::start_gated(None, None, "127.0.0.1:0", mcp, Some(gate.clone()), true).await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    let (at_body, release_body) = gate.hold_next_body_read();
    let (_body, response) = stalled_upload_as(&h, &format!("Bearer {token}")).await?;
    let wait = Duration::from_secs(10);
    tokio::time::timeout(wait, at_body).await??;
    let _ = release_body.send(());
    // The flag rises only after the commit, with the revocation confirmed.
    board_daemon::test_support::skip_precommit_revocation(&h.board);
    let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
    assert_eq!(h.rpc_as(false, None, rotate).await?.0, StatusCode::OK);
    let reply = tokio::time::timeout(wait, response).await???;
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_matches_after_an_unrelated_item_delete() -> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    let agent = h.board.authenticate(&token).await?.agent.id;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":30}),
    );
    let deliver = async {
        until("the hosted wait is open", || async {
            Ok(board_http::test_support::mcp_open_waits(agent) == 1)
        })
        .await?;
        // The delete ends the item watch that the wait opened with, before
        // the message arrives.
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        h.fixture_rpc("delete_item", json!({"item":item})).await?;
        let sent = json!({"recipients":["event-reader"],"body":"after the delete"});
        h.fixture_rpc("send_message", sent).await?;
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), deliver)?;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_ok()["matched"], true);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_timeout_during_the_item_watch_registration_holds_no_reads()
-> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let delete = json!({"method":"delete_item","params":{"item":item}});
    let sent = json!({"recipients":["event-reader"],"body":"about","about":"granted#1"});
    h.fixture_rpc("send_message", sent).await?;
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":1}),
    );
    // The message matches on the first read, and the watch of its item
    // cannot register before the tool deadline passes.
    let (registering, _stalled) = gate.hold_next_item_watch();
    let call = h.mcp(true, Some(&token), &wait);
    let (reply, deleted) = at_guard(&h, &gate, call, delete).await?;
    tokio::time::timeout(Duration::from_secs(10), registering).await??;
    assert_eq!(deleted, StatusCode::OK);
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_ok()["reason"], "timeout");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_unread_match_ignores_an_unrelated_item_move() -> TestResult {
    // The match is on the first page, then on the second page of the scan.
    for later in [0, 100] {
        let (h, gate, token) = start_hosted_guard().await?;
        let about = json!({"recipients":["event-reader"],"body":"about","about":"granted#1"});
        h.fixture_rpc("send_message", about).await?;
        // One sender sends at most 10 messages to one recipient per minute.
        for sender in 0..later / 10 {
            let (_, from) = h.fixture_agent(&format!("sender-{sender}")).await?;
            for _ in 0..10 {
                let plain = json!({"recipients":["event-reader"],"body":"plain"});
                h.expect_rpc(Some(&from), StatusCode::OK, "send_message", plain)
                    .await?;
            }
        }
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        let moved = json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}});
        let wait = mcp_call(
            1,
            "board_inbox_wait",
            &json!({"about":"granted#1","timeout_secs":5}),
        );
        let call = h.mcp(true, Some(&token), &wait);
        let (reply, status) = at_guard(&h, &gate, call, moved).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply.status, StatusCode::OK, "{later}: {}", reply.body);
        assert_eq!(reply.tool_ok()["matched"], true, "{later}");
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_match_refuses_a_move_of_its_item_before_the_item_watch() -> TestResult
{
    // The scan of unread messages matches without `after`; the stream
    // matches with it.
    for with_after in [false, true] {
        let (h, gate, token) = start_hosted_guard().await?;
        // The caller has no grant on this board.
        h.create_fixture_board("hidden").await?;
        let list = json!({"method":"list_inbox","params":{}});
        let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
        let about = json!({"recipients":["event-reader"],"body":"about","about":"granted#1"});
        h.fixture_rpc("send_message", about).await?;
        let moved =
            json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"hidden"}});
        let params = if with_after {
            json!({"after":after,"timeout_secs":5})
        } else {
            json!({"timeout_secs":5})
        };
        let wait = mcp_call(1, "board_inbox_wait", &params);
        // The wait matched; the item moves off the caller's boards before
        // the watch of that item registers.
        let (registering, release) = gate.hold_next_item_watch();
        let moving = async {
            tokio::time::timeout(Duration::from_secs(10), registering).await??;
            let status = h.rpc(moved).await?.0;
            let _ = release.send(());
            TestResult::Ok(status)
        };
        let (reply, status) = tokio::try_join!(h.mcp(true, Some(&token), &wait), moving)?;
        assert_eq!(status, StatusCode::OK);
        let body = &reply.body;
        assert_eq!(
            reply.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{with_after}: {body}"
        );
        assert_eq!(body["error"]["code"], "unavailable", "{with_after}: {body}");
        assert_eq!(body["error"]["retryable"], true, "{with_after}: {body}");
        let message = body["error"]["message"].to_string();
        assert!(
            message.contains("board access changed"),
            "{with_after}: {body}"
        );
        assert!(body.get("result").is_none(), "{with_after}: {body}");
        assert!(
            !body.to_string().contains("matched"),
            "{with_after}: {body}"
        );
        h.finish().await?;
    }
    Ok(())
}

/// A matched duplicate notice is scoped with the other task of its event. A
/// move of that task off the caller's boards, after the scoping and before
/// the reply goes out, withholds the reply.
async fn duplicate_wait_refuses_a_move_of_the_other_task(with_after: bool) -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.create_fixture_board("hidden").await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let copy = json!({"kind":"task","board":"granted","title":"Copy",
        "subscribers":["event-reader"]});
    let copy = h.fixture_rpc("create_item", copy).await?["result"]["item"]["id"].clone();
    let other = json!({"kind":"task","board":"other","title":"Original"});
    let other = h.fixture_rpc("create_item", other).await?["result"]["item"]["id"].clone();
    h.fixture_rpc("mark_duplicate", json!({"item":copy,"of":other}))
        .await?;
    let moved = json!({"method":"move_item_board","params":{"item":other,"to_board":"hidden"}});
    let mut params = json!({"topic":"duplicate","timeout_secs":5});
    if with_after {
        params["after"] = after;
    }
    let wait = mcp_call(1, "board_inbox_wait", &params);
    let call = h.mcp(true, Some(&token), &wait);
    let (reply, status) = at_guard(&h, &gate, call, moved).await?;
    assert_eq!(status, StatusCode::OK);
    let body = &reply.body;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "unavailable", "{body}");
    assert_eq!(body["error"]["retryable"], true, "{body}");
    let message = body["error"]["message"].to_string();
    assert!(message.contains("board access changed"), "{body}");
    assert!(body.get("result").is_none(), "{body}");
    h.finish().await
}

/// The scan of unread messages matches the notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_duplicate_scan_refuses_a_move_of_the_other_task() -> TestResult {
    duplicate_wait_refuses_a_move_of_the_other_task(false).await
}

/// The stream, replayed from `after`, matches the notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_duplicate_stream_refuses_a_move_of_the_other_task() -> TestResult {
    duplicate_wait_refuses_a_move_of_the_other_task(true).await
}

/// A hosted inbox with a subscriber notice about a new task and a direct
/// message about the same task with a subject. Returns the task's id and
/// the inbox cursor from before both.
async fn hosted_inbox_about_task(h: &Harness, token: &str) -> TestResult<(Value, Value)> {
    h.create_fixture_board("hidden").await?;
    let list = json!({"method":"list_inbox","params":{}});
    let before = h.rpc_as(true, Some(token), list).await?.1["result"]["cursor"].clone();
    let task = json!({"kind":"task","board":"granted","title":"Secret title",
        "subscribers":["event-reader"]});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let direct = json!({"recipients":["event-reader"],"subject":"Hand written",
        "body":"about","about":item});
    h.fixture_rpc("send_message", direct).await?;
    Ok((item, before))
}

/// Ends the caller's read access to the task of
/// [`hosted_inbox_about_task`]: the task moves to a board without a grant,
/// or the grant on its board ends.
async fn end_hosted_inbox_access(h: &Harness, item: &Value, moved: bool) -> TestResult {
    if moved {
        let to_board = json!({"item":item,"to_board":"hidden"});
        h.fixture_rpc("move_item_board", to_board).await?;
        // The move can join the task's subscriber to the new board.
        let leave = json!({"method":"remove_member","params":{"board":"hidden",
            "agent":"event-reader"}});
        h.rpc_as(false, None, leave).await?;
        return Ok(());
    }
    h.fixture_membership("remove_member", "granted", "event-reader")
        .await
}

/// The notice and the direct message of [`hosted_inbox_about_task`].
fn notice_and_direct(rows: &[Value]) -> TestResult<(&Value, &Value)> {
    let find = |kind: &str, topic: Option<&str>| {
        let row = rows
            .iter()
            .find(|row| row["kind"] == kind && row["topic"].as_str() == topic);
        row.ok_or("missing inbox row")
    };
    Ok((
        find("notification", Some("subscribe"))?,
        find("direct", None)?,
    ))
}

/// Whether `message` names the task or its board by reference or by title.
fn shows_task(message: &Value) -> bool {
    message["ref"]["item"].is_string()
        || message["ref"]["board"].is_string()
        || message.to_string().contains("Secret title")
}

/// The rows show the task with its subjects while the caller reads its
/// board.
fn assert_task_shown(rows: &[Value], item: &Value) -> TestResult {
    let (notice, direct) = notice_and_direct(rows)?;
    for row in [notice, direct] {
        assert_eq!(row["ref"]["item"], *item, "{row}");
        assert!(row["ref"]["board"].is_string(), "{row}");
    }
    let subject = notice["subject"].as_str().ok_or("no notice subject")?;
    assert!(subject.contains("Secret title"), "{subject}");
    assert_eq!(direct["subject"], "Hand written");
    Ok(())
}

/// After the access ended, the rows give neither a reference nor the
/// generated subject; the subject of the direct message stays.
fn assert_task_hidden(rows: &[Value]) -> TestResult {
    let (notice, direct) = notice_and_direct(rows)?;
    for row in [notice, direct] {
        assert!(!shows_task(row), "{row}");
    }
    assert!(notice.get("subject").is_none(), "{notice}");
    assert_eq!(direct["subject"], "Hand written");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_list_inbox_hides_a_task_after_a_move_or_a_grant_end() -> TestResult {
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, _) = hosted_inbox_about_task(&h, &token).await?;
        let list = json!({"method":"list_inbox","params":{}});
        let rows = |reply: Value| reply["result"]["items"].as_array().cloned();
        let shown = rows(h.rpc_as(true, Some(&token), list.clone()).await?.1);
        let shown = shown.ok_or("no items")?;
        assert_task_shown(&shown, &item)?;
        end_hosted_inbox_access(&h, &item, moved).await?;
        let hidden = rows(h.rpc_as(true, Some(&token), list).await?.1);
        let hidden = hidden.ok_or("no items")?;
        let listed = |id: &Value| hidden.iter().any(|row| row["id"] == *id);
        assert!(
            shown.iter().all(|row| listed(&row["id"])),
            "blanking keeps every row"
        );
        assert_task_hidden(&hidden)?;
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_stream_hides_a_task_after_a_move_or_a_grant_end() -> TestResult {
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, before) = hosted_inbox_about_task(&h, &token).await?;
        end_hosted_inbox_access(&h, &item, moved).await?;
        let path = format!(
            "/api/v1/inbox/events?after={}",
            before.as_str().ok_or("cursor")?
        );
        let bearer = format!("Bearer {token}");
        let response = h.tcp(&path, &[("Authorization", &bearer)]).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let mut parser = SseParser::new();
        // The two stored messages replay, then a live message arrives.
        let rows = inbox_stream_messages(&mut body, &mut parser, |rows| rows.len() >= 2).await?;
        assert_task_hidden(&rows)?;
        let live = json!({"recipients":["event-reader"],"subject":"Live","body":"about",
            "about":item});
        h.fixture_rpc("send_message", live).await?;
        let rows = inbox_stream_messages(&mut body, &mut parser, |rows| {
            rows.iter().any(|row| row["subject"] == "Live")
        })
        .await?;
        let live = rows.iter().find(|row| row["subject"] == "Live");
        assert!(!shows_task(live.ok_or("no live message")?), "{rows:?}");
        drop(body);
        h.finish().await?;
    }
    Ok(())
}

/// Opens the hosted inbox stream of `token`, resumed with `Last-Event-ID`
/// when `after` is given.
async fn open_inbox_stream(
    h: &Harness,
    token: &str,
    after: Option<&Value>,
) -> TestResult<Incoming> {
    let bearer = format!("Bearer {token}");
    let mut headers = vec![("Authorization", bearer.as_str())];
    if let Some(after) = after {
        headers.push(("Last-Event-ID", after.as_str().ok_or("cursor")?));
    }
    let response = h.tcp("/api/v1/inbox/events", &headers).await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(response.into_body())
}

/// The next `count` frames of an inbox stream, each as its event id and
/// its message.
async fn inbox_frames(
    body: &mut Incoming,
    parser: &mut SseParser,
    count: usize,
) -> TestResult<Vec<(Value, Value)>> {
    let mut frames = Vec::new();
    let read = async {
        while frames.len() < count {
            let frame = body.frame().await.ok_or("the inbox stream ended")??;
            let Ok(bytes) = frame.into_data() else {
                continue;
            };
            for event in parser.feed(&bytes) {
                let data: Value = serde_json::from_str(&event.data)?;
                frames.push((json!(event.id), data["data"]["message"].clone()));
            }
        }
        TestResult::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), read).await??;
    Ok(frames)
}

/// The notice and the direct message of [`hosted_inbox_about_task`], as the
/// stream sends them after `before`, while the caller reads the task.
async fn inbox_frames_with_task(
    h: &Harness,
    token: &str,
    before: &Value,
) -> TestResult<[(Value, Value); 2]> {
    let mut body = open_inbox_stream(h, token, Some(before)).await?;
    let [notice, direct]: [_; 2] = inbox_frames(&mut body, &mut SseParser::new(), 2)
        .await?
        .try_into()
        .map_err(|_| "two frames")?;
    assert_eq!(direct.1["subject"], "Hand written", "{direct:?}");
    assert!(shows_task(&notice.1) && shows_task(&direct.1), "{direct:?}");
    Ok([notice, direct])
}

/// Opens the hosted inbox stream and holds its first chunk at the final
/// check. Without `after`, a live message about the task makes that chunk.
/// While the chunk is held, the caller's access to the task ends as `end`
/// says (`Some(moved)`, as [`end_hosted_inbox_access`]; `None` leaves it).
/// Returns the stream with the chunk released.
async fn inbox_chunk_held_while_access_ends(
    (h, gate, token): (&Harness, &board_http::test_support::EgressGate, &str),
    item: &Value,
    end: Option<bool>,
    after: Option<&Value>,
) -> TestResult<Incoming> {
    let (held, release) = gate.hold_next_row();
    let body = open_inbox_stream(h, token, after).await?;
    if after.is_none() {
        let live = json!({"recipients":["event-reader"],"subject":"Live","body":"about",
            "about":item});
        h.fixture_rpc("send_message", live).await?;
    }
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    if let Some(moved) = end {
        end_hosted_inbox_access(h, item, moved).await?;
    }
    let _ = release.send(());
    Ok(body)
}

/// The stream ends with no frame.
async fn assert_inbox_stream_ends(body: &mut Incoming) -> TestResult {
    let mut parser = SseParser::new();
    let read = async {
        while let Some(frame) = body.frame().await {
            let Ok(bytes) = frame?.into_data() else {
                continue;
            };
            let events = parser.feed(&bytes);
            assert!(
                events.is_empty(),
                "the stream sent {} frame(s)",
                events.len()
            );
        }
        TestResult::Ok(())
    };
    // Well under the five seconds that a held chunk waits for its check.
    tokio::time::timeout(Duration::from_secs(2), read).await?
}

/// With no end of access, the held chunk is sent whole; with one, the stream
/// ends with no frame.
async fn assert_inbox_chunk_outcome(
    body: &mut Incoming,
    end: Option<bool>,
    subject: &str,
) -> TestResult {
    if end.is_some() {
        return assert_inbox_stream_ends(body).await;
    }
    let frames = inbox_frames(body, &mut SseParser::new(), 1).await?;
    assert_eq!(frames[0].1["subject"], subject, "{frames:?}");
    assert!(shows_task(&frames[0].1), "{frames:?}");
    Ok(())
}

/// A frame that the producer scoped before the task moved or the grant
/// ended, and that waits at the final check while that happens, is not sent:
/// the stream ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_live_frame_is_withheld_after_a_move_or_grant_end_past_the_scoping_read()
-> TestResult {
    for end in [None, Some(true), Some(false)] {
        let (h, gate, token) = start_hosted_guard().await?;
        let (item, _) = hosted_inbox_about_task(&h, &token).await?;
        let at = (&h, &*gate, token.as_str());
        let mut body = inbox_chunk_held_while_access_ends(at, &item, end, None).await?;
        assert_inbox_chunk_outcome(&mut body, end, "Live").await?;
        h.finish().await?;
    }
    Ok(())
}

/// As the live frame, for the one stored message that the stream replays
/// after the notice: the direct message about the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_replay_frame_is_withheld_after_a_move_or_grant_end_past_the_scoping_read()
-> TestResult {
    for end in [None, Some(true), Some(false)] {
        let (h, gate, token) = start_hosted_guard().await?;
        let (item, before) = hosted_inbox_about_task(&h, &token).await?;
        let [(notice, _), _] = inbox_frames_with_task(&h, &token, &before).await?;
        let at = (&h, &*gate, token.as_str());
        let mut body = inbox_chunk_held_while_access_ends(at, &item, end, Some(&notice)).await?;
        assert_inbox_chunk_outcome(&mut body, end, "Hand written").await?;
        h.finish().await?;
    }
    Ok(())
}

/// The client resumes with `Last-Event-ID` from the last frame that it got.
/// The withheld message comes one time, without the task, then the next
/// message; none repeats and none is skipped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_resume_after_a_withheld_frame_shows_the_hidden_form() -> TestResult {
    for moved in [true, false] {
        let (h, gate, token) = start_hosted_guard().await?;
        let (item, before) = hosted_inbox_about_task(&h, &token).await?;
        let [(notice, _), (direct_id, direct)] =
            inbox_frames_with_task(&h, &token, &before).await?;
        let at = (&h, &*gate, token.as_str());
        let end = Some(moved);
        let mut body = inbox_chunk_held_while_access_ends(at, &item, end, Some(&notice)).await?;
        assert_inbox_stream_ends(&mut body).await?;
        let next = json!({"recipients":["event-reader"],"subject":"Next","body":"x"});
        h.fixture_rpc("send_message", next).await?;
        // The inbox in order, from the direct message through "Next".
        let list = json!({"method":"list_inbox","params":{}});
        let page = h.rpc_as(true, Some(&token), list).await?.1;
        let mut ids: Vec<Value> = page["result"]["items"]
            .as_array()
            .ok_or("inbox items")?
            .iter()
            .map(|row| row["id"].clone())
            .collect();
        ids.reverse();
        let from = ids.iter().position(|id| *id == direct["id"]);
        let expected = &ids[from.ok_or("direct message in the inbox")?..];
        assert_eq!(expected.last(), Some(&page["result"]["items"][0]["id"]));
        let mut body = open_inbox_stream(&h, &token, Some(&notice)).await?;
        let frames = inbox_frames(&mut body, &mut SseParser::new(), expected.len()).await?;
        let got: Vec<&Value> = frames.iter().map(|(_, row)| &row["id"]).collect();
        assert_eq!(got, expected.iter().collect::<Vec<_>>(), "{moved}");
        assert_eq!(frames[0].0, direct_id, "{moved}");
        assert!(!shows_task(&frames[0].1), "{moved}: {}", frames[0].1);
        assert_eq!(frames[0].1["subject"], "Hand written", "{moved}");
        let (_, next) = frames.last().ok_or("frames")?;
        assert_eq!(next["subject"], "Next", "{moved}: {next}");
        let events: std::collections::HashSet<_> =
            frames.iter().map(|(id, _)| id.to_string()).collect();
        assert_eq!(events.len(), frames.len(), "{moved}: an event id repeated");
        let more = tokio::time::timeout(Duration::from_millis(500), body.frame()).await;
        assert!(
            more.is_err(),
            "{moved}: a frame came after the next message"
        );
        drop(body);
        h.finish().await?;
    }
    Ok(())
}

/// A held live frame is withheld when only the task moves: the caller keeps
/// every grant and the task goes to a board that it does not read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_live_frame_is_withheld_after_a_move_alone() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.create_fixture_board("hidden").await?;
    let task = json!({"kind":"task","board":"granted","title":"Secret title"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let (held, release) = gate.hold_next_row();
    let mut body = open_inbox_stream(&h, &token, None).await?;
    let live = json!({"recipients":["event-reader"],"subject":"Live","body":"about",
        "about":item});
    h.fixture_rpc("send_message", live).await?;
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let to_board = json!({"item":item,"to_board":"hidden"});
    h.fixture_rpc("move_item_board", to_board).await?;
    let _ = release.send(());
    assert_inbox_stream_ends(&mut body).await?;
    h.finish().await
}

/// A stream with no message in flight ends after the move or the grant end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_idle_stream_ends_after_a_grant_end() -> TestResult {
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, _) = hosted_inbox_about_task(&h, &token).await?;
        let mut body = open_inbox_stream(&h, &token, None).await?;
        end_hosted_inbox_access(&h, &item, moved).await?;
        assert_inbox_stream_ends(&mut body).await?;
        h.finish().await?;
    }
    Ok(())
}

/// A move between two boards that the caller does not read ends nothing; a
/// move off a board that it reads ends the stream in the same test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_stays_open_for_a_move_between_boards_the_caller_does_not_read()
-> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    for slug in ["hidden", "elsewhere"] {
        h.create_fixture_board(slug).await?;
    }
    let task = json!({"kind":"task","board":"hidden","title":"Elsewhere"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let mut body = open_inbox_stream(&h, &token, None).await?;
    let to_board = json!({"item":item,"to_board":"elsewhere"});
    h.fixture_rpc("move_item_board", to_board).await?;
    let direct = json!({"recipients":["event-reader"],"subject":"After the move","body":"x"});
    h.fixture_rpc("send_message", direct).await?;
    let mut parser = SseParser::new();
    let rows = inbox_stream_messages(&mut body, &mut parser, |rows| !rows.is_empty()).await?;
    assert_eq!(rows[0]["subject"], "After the move", "{rows:?}");
    let read = json!({"kind":"task","board":"granted","title":"Read"});
    let read_item = h.fixture_rpc("create_item", read).await?["result"]["item"]["id"].clone();
    let off = json!({"item":read_item,"to_board":"hidden"});
    h.fixture_rpc("move_item_board", off).await?;
    assert_inbox_stream_ends(&mut body).await?;
    h.finish().await
}

/// A replay of N messages about a task that the caller reads costs one
/// scoping read, and the frames keep their order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_replay_of_n_messages_scopes_in_one_store_read() -> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    let (item, before) = hosted_inbox_about_task(&h, &token).await?;
    for n in 0..3 {
        let direct = json!({"recipients":["event-reader"],"subject":format!("More {n}"),
            "body":"about","about":item});
        h.fixture_rpc("send_message", direct).await?;
    }
    let reads = board_daemon::test_support::scope_inbox_reads(&h.board);
    let mut body = open_inbox_stream(&h, &token, Some(&before)).await?;
    let frames = inbox_frames(&mut body, &mut SseParser::new(), 5).await?;
    // The stream is idle after the fifth frame: no sixth, no read.
    let more = tokio::time::timeout(Duration::from_millis(500), body.frame()).await;
    assert!(more.is_err(), "a frame came after the fifth message");
    let reads = board_daemon::test_support::scope_inbox_reads(&h.board) - reads;
    // Each frame is the message at its place in the stored inbox order.
    let list = json!({"method":"list_inbox","params":{}});
    let page = h.rpc_as(true, Some(&token), list).await?.1;
    let mut stored: Vec<&Value> = page["result"]["items"]
        .as_array()
        .ok_or("inbox items")?
        .iter()
        .map(|row| &row["id"])
        .collect();
    stored.reverse();
    let first = stored.iter().position(|id| **id == frames[0].1["id"]);
    let expected = stored
        .get(first.ok_or("first message in the inbox")?..)
        .and_then(|rest| rest.get(..5))
        .ok_or("five messages in the inbox")?;
    let got: Vec<&Value> = frames.iter().map(|(_, row)| &row["id"]).collect();
    assert_eq!(got.as_slice(), expected, "{frames:?}");
    let subjects: Vec<&Value> = frames.iter().map(|(_, row)| &row["subject"]).collect();
    assert_eq!(frames[0].1["kind"], "notification", "{frames:?}");
    assert_eq!(frames[0].1["topic"], "subscribe", "{frames:?}");
    assert_eq!(
        subjects[1..],
        ["Hand written", "More 0", "More 1", "More 2"]
    );
    assert!(frames.iter().all(|(_, row)| shows_task(row)), "{frames:?}");
    let ids: std::collections::HashSet<String> = frames
        .iter()
        .filter_map(|(id, _)| id.as_str().map(str::to_owned))
        .collect();
    assert_eq!(ids.len(), 5, "five distinct event ids: {frames:?}");
    assert_eq!(reads, 1, "scoping reads for a replay of 5 messages");
    drop(body);
    h.finish().await
}

/// How a stream with a scoping read in flight ends.
#[derive(Clone, Copy, Debug)]
enum ScopingEnd {
    /// The client closes the connection.
    Client,
    /// Only the task moves to a board without a grant; every grant stays.
    Moved,
    /// The grant on the task's board ends.
    Grant,
    /// The agent's token rotates, which revokes the old token.
    Revoked,
    /// The daemon shuts down.
    Shutdown,
}

/// A hosted inbox with a direct message about a new task that has no
/// subscriber. Returns the task's id and the inbox cursor from before.
async fn hosted_inbox_about_unsubscribed_task(
    h: &Harness,
    token: &str,
) -> TestResult<(Value, Value)> {
    h.create_fixture_board("hidden").await?;
    let list = json!({"method":"list_inbox","params":{}});
    let before = h.rpc_as(true, Some(token), list).await?.1["result"]["cursor"].clone();
    let task = json!({"kind":"task","board":"granted","title":"Secret title"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let direct = json!({"recipients":["event-reader"],"subject":"Hand written",
        "body":"about","about":item});
    h.fixture_rpc("send_message", direct).await?;
    Ok((item, before))
}

/// The scoping read of a stream is held and never released. The stream ends
/// with its client or its access: the producer drops the held read, well
/// before the release deadline, and the body ends with no frame.
async fn scoping_read_ends_with_the_stream(end: ScopingEnd) -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let (item, before) = match end {
        ScopingEnd::Moved => hosted_inbox_about_unsubscribed_task(&h, &token).await?,
        ScopingEnd::Client | ScopingEnd::Grant | ScopingEnd::Revoked | ScopingEnd::Shutdown => {
            hosted_inbox_about_task(&h, &token).await?
        }
    };
    let (held, mut release) = gate.hold_next_inbox_scope();
    let opened = open_inbox_stream(&h, &token, Some(&before));
    let mut body = Some(within_12s("open the stream", opened).await?);
    within_12s("the scoping read", async { Ok(held.await?) }).await?;
    let held_at = tokio::time::Instant::now();
    match end {
        ScopingEnd::Client => drop(body.take()),
        ScopingEnd::Moved => {
            let to_board = json!({"item":item,"to_board":"hidden"});
            let moved = async { h.fixture_rpc("move_item_board", to_board).await };
            within_12s("move the task", moved).await?;
        }
        ScopingEnd::Grant => {
            let ended = end_hosted_inbox_access(&h, &item, false);
            within_12s("end the grant", ended).await?;
        }
        ScopingEnd::Revoked => {
            let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
            let rotated = async { Ok(h.rpc_as(false, None, rotate).await?.0) };
            let status = within_12s("rotate the token", rotated).await?;
            assert_eq!(status, StatusCode::OK, "the rotation");
        }
        ScopingEnd::Shutdown => h.board.request_shutdown(),
    }
    let ended = tokio::time::timeout(Duration::from_secs(2), release.closed()).await;
    assert!(ended.is_ok(), "{end:?}: the producer waits for the read");
    // The release deadline, 5 s after the read began, has not passed.
    let closed_after = held_at.elapsed();
    assert!(
        closed_after < Duration::from_millis(3500),
        "{end:?}: the hold closed {closed_after:?} after it fired"
    );
    if let Some(body) = &mut body {
        assert_inbox_stream_ends(body).await?;
    }
    drop(body);
    h.finish().await
}

/// A held scoping read ends when the client closes the connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_scoping_read_ends_with_the_stream_when_the_client_closes() -> TestResult {
    scoping_read_ends_with_the_stream(ScopingEnd::Client).await
}

/// A held scoping read ends when only the task moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_scoping_read_ends_with_the_stream_when_the_task_moves() -> TestResult {
    scoping_read_ends_with_the_stream(ScopingEnd::Moved).await
}

/// A held scoping read ends when the grant on the task's board ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_scoping_read_ends_with_the_stream_when_the_grant_ends() -> TestResult {
    scoping_read_ends_with_the_stream(ScopingEnd::Grant).await
}

/// A held scoping read ends when the agent's token is revoked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_scoping_read_ends_with_the_stream_on_revocation() -> TestResult {
    scoping_read_ends_with_the_stream(ScopingEnd::Revoked).await
}

/// A held scoping read ends when the daemon shuts down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_scoping_read_ends_with_the_stream_on_shutdown() -> TestResult {
    scoping_read_ends_with_the_stream(ScopingEnd::Shutdown).await
}

/// A scoping read that outlasts the release deadline ends the stream with no
/// frame; the client resumes from its last cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_scoping_read_past_the_deadline_ends_the_stream() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let (_, before) = hosted_inbox_about_task(&h, &token).await?;
    let (held, release) = gate.hold_next_inbox_scope();
    let opened = open_inbox_stream(&h, &token, Some(&before));
    let mut body = within_12s("open the stream", opened).await?;
    let start = tokio::time::Instant::now();
    within_12s("the scoping read", async { Ok(held.await?) }).await?;
    let mut parser = SseParser::new();
    let read = async {
        while let Some(frame) = body.frame().await {
            let Ok(bytes) = frame?.into_data() else {
                continue;
            };
            assert!(parser.feed(&bytes).is_empty(), "the stream sent a frame");
        }
        TestResult::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(9), read).await??;
    let waited = start.elapsed();
    assert!(waited >= Duration::from_secs(3), "ended after {waited:?}");
    drop(release);
    h.finish().await
}

/// How the caller's access to the task of [`hosted_mcp_inbox_task`] ends
/// while a frame waits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InboxEnd {
    /// It does not end.
    Kept,
    /// The task moves to a board without a grant.
    Moved,
    /// The grant on the task's board ends.
    Grant,
    /// Only the task moves; every grant stays.
    MovedAlone,
}

/// A hosted `/mcp` harness with a closed gate, the chunks that its stream
/// queues, and the token of a caller that reads `granted` and `other`.
async fn start_hosted_mcp_inbox(
    mode: McpMode,
) -> TestResult<(
    Harness,
    Arc<board_http::test_support::EgressGate>,
    tokio::sync::mpsc::UnboundedReceiver<Bytes>,
    String,
)> {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let gated = Some(Arc::clone(&gate));
    let limit = Some(1 << 20);
    let h = Harness::start_gated(limit, None, "127.0.0.1:0", mode, gated, true).await?;
    let token = event_test_boards(&h, &["granted", "other"]).await?;
    event_test_write(&h, "granted").await?;
    Ok((h, gate, queued, token))
}

/// A task on `granted` and the `events/poll` cursor of a subscription to
/// the messages about it, taken before any of them.
async fn hosted_mcp_inbox_task(
    h: &Harness,
    token: &str,
    subscribed: bool,
) -> TestResult<(Value, Value)> {
    h.create_fixture_board("hidden").await?;
    let subscribers = if subscribed {
        json!(["event-reader"])
    } else {
        json!([])
    };
    let task = json!({"kind":"task","board":"granted","title":"Secret title",
        "subscribers":subscribers});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let params = json!({"name":"fleet_board.inbox_message",
        "arguments":{"about":item},"cursor":null});
    let poll = mcp_events(1, "events/poll", &params);
    let cursor = h.mcp(true, Some(token), &poll).await?.rpc_ok()["cursor"].clone();
    Ok((item, cursor))
}

/// Opens the `/mcp` inbox stream about `item` from `after` (`null`: live,
/// and a message about the task goes out once the stream is active), and
/// holds its first event frame at the credential decision. Returns the
/// stream and the release of that frame.
async fn mcp_inbox_frame_held(
    (h, gate, mut queued): (
        &Harness,
        &board_http::test_support::EgressGate,
        tokio::sync::mpsc::UnboundedReceiver<Bytes>,
    ),
    token: &str,
    (item, after): (&Value, &Value),
) -> TestResult<(SseStream, tokio::sync::oneshot::Sender<()>)> {
    let params = json!({"name":"fleet_board.inbox_message",
        "arguments":{"about":item},"cursor":after});
    let stream = h.open_stream(token, &params).await?;
    // The gate is closed: count the frames that come before the event.
    let mut before = 0;
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(10), queued.recv())
            .await?
            .ok_or("the egress hold closed")?;
        let text = String::from_utf8_lossy(&chunk);
        if text.contains("notifications/events/event") {
            break;
        }
        before += 1;
        if after.is_null() && text.contains("notifications/events/active") {
            let live = json!({"recipients":["event-reader"],"subject":"Live","body":"about",
                "about":item});
            h.fixture_rpc("send_message", live).await?;
        }
    }
    let mut hold = gate.pause_next_decision();
    gate.open();
    for _ in 0..before {
        let (reached, go) = hold;
        tokio::time::timeout(Duration::from_secs(10), reached).await??;
        hold = gate.pause_next_decision();
        let _ = go.send(());
    }
    let (reached, release) = hold;
    tokio::time::timeout(Duration::from_secs(10), reached).await??;
    Ok((stream, release))
}

/// The stream ends, and no event frame comes first.
async fn assert_mcp_stream_ends_with_no_event(stream: &mut SseStream, case: &str) -> TestResult {
    while let Some(message) = stream.next(Duration::from_secs(5)).await? {
        let method = notification(&message);
        assert_ne!(method, "notifications/events/event", "{case}: a frame came");
    }
    Ok(())
}

/// While the first event frame of an `/mcp` inbox stream waits at the
/// credential decision, the caller's access to the task ends as `end` says.
/// The frame is withheld and the stream ends; with no end, the frame goes
/// out whole, so the end comes from the access.
async fn assert_mcp_inbox_frame_outcome(replay: bool, end: InboxEnd) -> TestResult {
    let (h, gate, queued, token) = start_hosted_mcp_inbox(McpMode::Events).await?;
    let subscribed = end != InboxEnd::MovedAlone;
    let (item, cursor) = hosted_mcp_inbox_task(&h, &token, subscribed).await?;
    let live = Value::Null;
    if replay {
        let direct = json!({"recipients":["event-reader"],"subject":"Replayed","body":"about",
            "about":item});
        h.fixture_rpc("send_message", direct).await?;
    }
    let after = if replay { &cursor } else { &live };
    let at = (&h, &*gate, queued);
    let (mut stream, release) = mcp_inbox_frame_held(at, &token, (&item, after)).await?;
    match end {
        InboxEnd::Kept => {}
        InboxEnd::Moved => end_hosted_inbox_access(&h, &item, true).await?,
        InboxEnd::Grant => end_hosted_inbox_access(&h, &item, false).await?,
        InboxEnd::MovedAlone => {
            let to_board = json!({"item":item,"to_board":"hidden"});
            h.fixture_rpc("move_item_board", to_board).await?;
        }
    }
    let _ = release.send(());
    if end == InboxEnd::Kept {
        let event = stream
            .next_where(|message| notification(message) == "notifications/events/event")
            .await?;
        let message = &event["params"]["data"];
        let subject = if replay { "Replayed" } else { "Live" };
        assert_eq!(message["subject"], subject, "{event}");
        assert!(shows_task(message), "{event}");
    } else {
        assert_mcp_stream_ends_with_no_event(&mut stream, &format!("{end:?}")).await?;
    }
    drop(stream);
    h.finish().await
}

/// A live frame that the producer scoped before the task moved or the grant
/// ended, and that waits at the final check while that happens, is not sent:
/// the stream ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_withholds_a_frame_after_a_move_or_grant_end() -> TestResult {
    for end in [
        InboxEnd::Kept,
        InboxEnd::Moved,
        InboxEnd::Grant,
        InboxEnd::MovedAlone,
    ] {
        assert_mcp_inbox_frame_outcome(false, end).await?;
    }
    Ok(())
}

/// As the live frame, for a stored message that the stream replays from an
/// old cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_replay_frame_is_withheld_after_a_move_or_grant_end()
-> TestResult {
    for end in [
        InboxEnd::Kept,
        InboxEnd::Moved,
        InboxEnd::Grant,
        InboxEnd::MovedAlone,
    ] {
        assert_mcp_inbox_frame_outcome(true, end).await?;
    }
    Ok(())
}

/// A move between two boards that the caller does not read ends nothing; a
/// move off a board that it reads ends the stream at its next frame, in the
/// same test.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_stays_open_for_a_move_between_boards_the_caller_does_not_read()
-> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    for slug in ["hidden", "elsewhere"] {
        h.create_fixture_board(slug).await?;
    }
    let task = json!({"kind":"task","board":"hidden","title":"Elsewhere"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let params = json!({"name":"fleet_board.inbox_message","arguments":{},"cursor":null});
    let mut stream = h.open_stream(&token, &params).await?;
    stream
        .next_where(|message| notification(message) == "notifications/events/active")
        .await?;
    // A frame first: it comes after a scoping read, so after the watch.
    let first = json!({"recipients":["event-reader"],"subject":"Before the moves","body":"x"});
    h.fixture_rpc("send_message", first).await?;
    let event = stream
        .next_where(|message| notification(message) == "notifications/events/event")
        .await?;
    assert_eq!(event["params"]["data"]["subject"], "Before the moves");
    let to_board = json!({"item":item,"to_board":"elsewhere"});
    h.fixture_rpc("move_item_board", to_board).await?;
    let direct = json!({"recipients":["event-reader"],"subject":"After the move","body":"x"});
    h.fixture_rpc("send_message", direct).await?;
    let event = stream
        .next_where(|message| notification(message) == "notifications/events/event")
        .await?;
    assert_eq!(event["params"]["data"]["subject"], "After the move");
    let read = json!({"kind":"task","board":"granted","title":"Read"});
    let read_item = h.fixture_rpc("create_item", read).await?["result"]["item"]["id"].clone();
    let off = json!({"item":read_item,"to_board":"hidden"});
    h.fixture_rpc("move_item_board", off).await?;
    let next = json!({"recipients":["event-reader"],"subject":"After the end","body":"x"});
    h.fixture_rpc("send_message", next).await?;
    assert_mcp_stream_ends_with_no_event(&mut stream, "after the end").await?;
    drop(stream);
    h.finish().await
}

/// Runs `body` for at most 12 s, so a red run fails and never hangs.
async fn within<T>(body: impl std::future::Future<Output = TestResult<T>>) -> TestResult<T> {
    tokio::time::timeout(Duration::from_secs(12), body)
        .await
        .map_err(|_| "the test ran past 12 s")?
}

/// A replayed message about a task that the caller reads, no subscriber:
/// the harness, the item, the stream with its first frame held, and the
/// release of that frame, the registrations before the stream opens,
/// and the egress gate. With `fail`, the first registration of the
/// stream watch fails.
async fn mcp_inbox_replay_held(
    mode: McpMode,
    fail: bool,
) -> TestResult<(
    Harness,
    Value,
    SseStream,
    tokio::sync::oneshot::Sender<()>,
    usize,
    Arc<board_http::test_support::EgressGate>,
)> {
    let (h, gate, queued, token) = start_hosted_mcp_inbox(mode).await?;
    let (item, cursor) = hosted_mcp_inbox_task(&h, &token, false).await?;
    let direct = json!({"recipients":["event-reader"],"subject":"Replayed","body":"about",
        "about":item});
    h.fixture_rpc("send_message", direct).await?;
    if fail {
        board_store_sqlite::test_support::fail_next_move_watch(&h.sqlite);
    }
    let before = board_store_sqlite::test_support::move_watch_calls(&h.sqlite);
    let at = (&h, &*gate, queued);
    let (stream, release) = mcp_inbox_frame_held(at, &token, (&item, &cursor)).await?;
    Ok((h, item, stream, release, before, gate))
}

/// A registration of the stream watch that fails answers the retryable
/// "the stream could not start" and leaves no watch in the cell: the retry
/// registers (two registrations in all), and a move of the task then ends
/// the stream with no frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_registration_failure_is_retried_and_then_watches()
-> TestResult {
    within(async {
        let tuning = board_http::test_support::McpTuning {
            stream_timing: board_mcp::StreamTiming {
                heartbeat: Duration::from_millis(200),
                ..board_mcp::StreamTiming::default()
            },
            ..board_http::test_support::McpTuning::default()
        };
        let (h, item, mut stream, release, before, _) =
            mcp_inbox_replay_held(McpMode::EventsTuned(tuning), true).await?;
        let calls = board_store_sqlite::test_support::move_watch_calls(&h.sqlite) - before;
        assert_eq!(calls, 2, "one failed and one retried registration");
        let to_board = json!({"item":item,"to_board":"hidden"});
        h.fixture_rpc("move_item_board", to_board).await?;
        let _ = release.send(());
        let mut error = None;
        while let Some(message) = stream.next(Duration::from_secs(5)).await? {
            match notification(&message) {
                "notifications/events/event" => return Err("a frame came after the move".into()),
                "notifications/events/error" => error = Some(message),
                _ => {}
            }
        }
        let error = error.ok_or("no error frame for the failed registration")?;
        assert_eq!(
            error["params"]["error"]["message"],
            "the stream could not start"
        );
        assert_eq!(
            error["params"]["error"]["data"]["retryable"], true,
            "{error}"
        );
        drop(stream);
        h.finish().await
    })
    .await
}

/// The first frame waits at its last check while the move of its task is
/// pending; the move rolls back, and the frame goes out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_frame_goes_out_after_a_rolled_back_move() -> TestResult {
    within(async {
        let (h, item, mut stream, release, _, gate) =
            mcp_inbox_replay_held(McpMode::Events, false).await?;
        let mut waiting = gate.watch_pending_end();
        board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
        let (at_hold, writer) =
            board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
        let handoff = Duration::from_secs(10);
        let steps = async {
            tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
            let _ = release.send(());
            // The frame waits on the pending move before the rollback.
            tokio::time::timeout(handoff, waiting.recv())
                .await?
                .ok_or("the frame did not wait on the move")?;
            writer.send(())?;
            TestResult::Ok(())
        };
        let to_board = json!({"item":item,"to_board":"hidden"});
        let moved = json!({"method":"move_item_board","params":to_board});
        let (moved, stepped) = tokio::join!(h.rpc(moved), steps);
        stepped?;
        assert_eq!(moved?.0, StatusCode::SERVICE_UNAVAILABLE);
        let event = stream
            .next_where(|message| notification(message) == "notifications/events/event")
            .await?;
        assert_eq!(event["params"]["data"]["subject"], "Replayed", "{event}");
        drop(stream);
        h.finish().await
    })
    .await
}

/// A registration of the stream watch that outlasts its budget is
/// cancelled and leaves the cell empty. The stream sends the retryable
/// error, the retry registers, and a move of the task then ends the
/// stream with no frame. The cancelled registration never reaches the
/// store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_cancelled_registration_is_retried_and_then_watches()
-> TestResult {
    tokio::time::timeout(Duration::from_secs(30), async {
        let tuning = board_http::test_support::McpTuning {
            stream_timing: board_mcp::StreamTiming {
                heartbeat: Duration::from_millis(200),
                ..board_mcp::StreamTiming::default()
            },
            ..board_http::test_support::McpTuning::default()
        };
        let (h, gate, queued, token) = start_hosted_mcp_inbox(McpMode::EventsTuned(tuning)).await?;
        let (item, cursor) = hosted_mcp_inbox_task(&h, &token, false).await?;
        let direct = json!({"recipients":["event-reader"],"subject":"Replayed","body":"about",
            "about":item});
        h.fixture_rpc("send_message", direct).await?;
        let calls = board_store_sqlite::test_support::move_watch_calls;
        let before = calls(&h.sqlite);
        // The sender stays open: the first registration waits for it.
        let (stalled, _stall) = gate.hold_next_stream_watch();
        let at = (&h, &*gate, queued);
        let (mut stream, release) = mcp_inbox_frame_held(at, &token, (&item, &cursor)).await?;
        tokio::time::timeout(Duration::from_secs(10), stalled).await??;
        assert_eq!(calls(&h.sqlite) - before, 1, "only the retry registers");
        let to_board = json!({"item":item,"to_board":"hidden"});
        h.fixture_rpc("move_item_board", to_board).await?;
        let _ = release.send(());
        let mut error = None;
        while let Some(message) = stream.next(Duration::from_secs(5)).await? {
            match notification(&message) {
                "notifications/events/event" => return Err("a frame came after the move".into()),
                "notifications/events/error" => error = Some(message),
                _ => {}
            }
        }
        let error = error.ok_or("no error frame for the cancelled registration")?;
        let text = error["params"]["error"]["message"].to_string();
        assert!(text.contains("ran out of time"), "{error}");
        assert_eq!(
            error["params"]["error"]["data"]["retryable"], true,
            "{error}"
        );
        drop(stream);
        h.finish().await
    })
    .await?
}

/// A heartbeat that meets a pending move of a task at its last check
/// waits for the outcome. After a rollback the stream stays open and
/// goes on with heartbeats. After a commit, or when the wait outlasts
/// the frame's budget, the stream ends with no event frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_heartbeat_waits_for_a_pending_move() -> TestResult {
    let is_heartbeat = |message: &Value| notification(message) == "notifications/events/heartbeat";
    for outcome in ["rollback", "commit", "past the budget"] {
        within(async {
            let tuning = board_http::test_support::McpTuning {
                credential_wait: Duration::from_secs(1),
                stream_timing: board_mcp::StreamTiming {
                    heartbeat: Duration::from_millis(200),
                    ..board_mcp::StreamTiming::default()
                },
                ..board_http::test_support::McpTuning::default()
            };
            let mode = McpMode::EventsTuned(tuning);
            let (h, gate, _queued, token) = start_hosted_mcp_inbox(mode).await?;
            gate.open();
            let (item, _) = hosted_mcp_inbox_task(&h, &token, false).await?;
            let params = json!({"name":"fleet_board.inbox_message","arguments":{},"cursor":null});
            let mut stream = h.open_stream(&token, &params).await?;
            stream
                .next_where(|message| notification(message) == "notifications/events/active")
                .await?;
            let mut waiting = gate.watch_pending_end();
            if outcome != "commit" {
                board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
            }
            let (at_hold, writer) =
                board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
            let handoff = Duration::from_secs(10);
            let steps = async {
                tokio::task::spawn_blocking(move || at_hold.recv_timeout(handoff)).await??;
                // The next heartbeat finds the move pending and waits.
                tokio::time::timeout(handoff, waiting.recv())
                    .await?
                    .ok_or("no frame waited on the move")?;
                if outcome == "past the budget" {
                    // The budget ends the stream before the move ends.
                    assert_mcp_stream_ends_with_no_event(&mut stream, outcome).await?;
                }
                writer.send(())?;
                TestResult::Ok(())
            };
            let to_board = json!({"item":item,"to_board":"hidden"});
            let moved = json!({"method":"move_item_board","params":to_board});
            let (moved, stepped) = tokio::join!(h.rpc(moved), steps);
            stepped?;
            let status = moved?.0;
            if outcome == "commit" {
                assert_eq!(status, StatusCode::OK, "{outcome}");
                assert_mcp_stream_ends_with_no_event(&mut stream, outcome).await?;
            } else {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{outcome}");
            }
            if outcome == "rollback" {
                // More heartbeats than the stream sent before the move.
                for _ in 0..6 {
                    stream.next_where(is_heartbeat).await?;
                }
            }
            drop(stream);
            h.finish().await
        })
        .await?;
    }
    Ok(())
}

/// The stream watch is registered before the first scoping read: a move that
/// commits between the two ends the stream with no frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_watch_comes_before_the_first_scoping_read() -> TestResult {
    within(async {
        let (h, gate, _queued, token) = start_hosted_mcp_inbox(McpMode::Events).await?;
        gate.open();
        let (item, cursor) = hosted_mcp_inbox_task(&h, &token, false).await?;
        let direct = json!({"recipients":["event-reader"],"subject":"Replayed","body":"about",
            "about":item});
        h.fixture_rpc("send_message", direct).await?;
        let (reached, release) = gate.hold_next_stream_scope();
        let params = json!({"name":"fleet_board.inbox_message",
            "arguments":{"about":item},"cursor":cursor});
        let mut stream = h.open_stream(&token, &params).await?;
        tokio::time::timeout(Duration::from_secs(10), reached).await??;
        let to_board = json!({"item":item,"to_board":"hidden"});
        h.fixture_rpc("move_item_board", to_board).await?;
        let _ = release.send(());
        assert_mcp_stream_ends_with_no_event(&mut stream, "move before the scoping read").await?;
        drop(stream);
        h.finish().await
    })
    .await
}

/// The head read that starts a live inbox stream scopes its result, so the
/// stream watch is registered before it: access that ends while that read
/// waits ends the stream, with no `active` frame and no event frame. With no
/// end, the stream opens.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_stream_ends_when_access_ends_during_the_opening_head_read()
-> TestResult {
    for end in [None, Some(true), Some(false)] {
        within(async {
            let (h, gate, _queued, token) = start_hosted_mcp_inbox(McpMode::Events).await?;
            gate.open();
            let (item, _) = hosted_mcp_inbox_task(&h, &token, false).await?;
            let (reached, release) = gate.hold_next_inbox_head_read();
            let calls = board_store_sqlite::test_support::move_watch_calls;
            let before = calls(&h.sqlite);
            let params = json!({"name":"fleet_board.inbox_message","arguments":{},"cursor":null});
            // The stream answers only after its opening read.
            let (stream, ended) = tokio::join!(h.open_stream(&token, &params), async {
                reached.await?;
                if let Some(moved) = end {
                    end_hosted_inbox_access(&h, &item, moved).await?;
                }
                let _ = release.send(());
                TestResult::Ok(())
            });
            ended?;
            let mut stream = stream?;
            let mut frames = Vec::new();
            // A read that times out is an error, not the end.
            while let Some(message) = stream.next(Duration::from_secs(3)).await? {
                let method = notification(&message).to_owned();
                if method.starts_with("notifications/events/") && method.ends_with("event") {
                    frames.push(method);
                } else if method.ends_with("/active") {
                    frames.push(method);
                    if end.is_none() {
                        break;
                    }
                }
            }
            if end.is_none() {
                assert_eq!(frames.len(), 1, "no end: the stream opens");
                // A message about the task is scoped on the open
                // stream. The head read and this read share one
                // registration. Dispatch directly so the send registers
                // no HTTP watch of its own.
                let actor = h.board.authenticate(&h.token).await?.actor();
                let live = json!({"method":"send_message","params":{"recipients":["event-reader"],
                    "subject":"Live","body":"x","about":item}});
                h.board
                    .dispatch(serde_json::from_value(live)?, &actor)
                    .await?;
                stream
                    .next_where(|message| notification(message) == "notifications/events/event")
                    .await?;
                assert_eq!(calls(&h.sqlite) - before, 1, "one registration");
            } else {
                assert!(frames.is_empty(), "end {end:?}: a frame came: {frames:?}");
            }
            drop(stream);
            h.finish().await
        })
        .await?;
    }
    Ok(())
}

/// A `/mcp` stream that does not read the inbox (a board subscription, hosted
/// or not) and a local inbox stream register no stream watch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_event_streams_without_a_hosted_inbox_register_no_stream_watch() -> TestResult {
    within(async {
        let calls = board_store_sqlite::test_support::move_watch_calls;
        let (h, gate, _queued, token) = start_hosted_mcp_inbox(McpMode::Events).await?;
        gate.open();
        let params = json!({"name":"fleet_board.board_event",
            "arguments":{"boards":["granted"]},"cursor":null});
        let mut stream = h.open_stream(&token, &params).await?;
        stream
            .next_where(|message| notification(message) == "notifications/events/active")
            .await?;
        event_test_write(&h, "granted").await?;
        stream
            .next_where(|message| notification(message) == "notifications/events/event")
            .await?;
        assert_eq!(calls(&h.sqlite), 0, "a hosted board stream");
        drop(stream);
        h.finish().await?;
        let h = Harness::start_with_mcp_events().await?;
        let sender = h.register("event-sender").await?;
        let params = json!({"name":"fleet_board.inbox_message","arguments":{},"cursor":null});
        let mut stream = h.open_stream(&h.token, &params).await?;
        stream
            .next_where(|message| notification(message) == "notifications/events/active")
            .await?;
        let send = json!({"method":"send_message","params":{"recipients":["test-agent"],
            "subject":"hi","body":"x"}});
        h.rpc_as(true, Some(&sender), send).await?;
        stream
            .next_where(|message| notification(message) == "notifications/events/event")
            .await?;
        assert_eq!(calls(&h.sqlite), 0, "a local inbox stream");
        drop(stream);
        h.finish().await
    })
    .await
}

/// `read_messages` (a first run and a keyed replay) and `inbox_after` give
/// no item names of a task after a move or a grant end, and keep the
/// subject of the direct message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_read_messages_and_inbox_after_hide_a_task_after_a_move_or_a_grant_end() -> TestResult
{
    // The checks cover the item names, not the body text.
    let names_task = |row: &Value| {
        row["ref"]["item"].is_string()
            || row["ref"]["board"].is_string()
            || row["subject"]
                .as_str()
                .is_some_and(|s| s.contains("Secret title"))
    };
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, before) = hosted_inbox_about_task(&h, &token).await?;
        let list = json!({"method":"list_inbox","params":{}});
        let listed = h.rpc_as(true, Some(&token), list).await?.1;
        let ids: Vec<Value> = listed["result"]["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .map(|row| row["id"].clone())
            .collect();
        let read = json!({"method":"read_messages","params":{"ids":ids}});
        let mut keyed = read.clone();
        keyed["meta"] = json!({"idempotency_key":"hidden-read"});
        let first = h.rpc_as(true, Some(&token), keyed.clone()).await?.1;
        let shown = first["result"]["messages"].as_array().ok_or("messages")?;
        assert!(
            shown.iter().any(|row| row["ref"]["item"] == item),
            "{first}"
        );
        end_hosted_inbox_access(&h, &item, moved).await?;
        let replay = h.rpc_as(true, Some(&token), keyed).await?.1;
        assert_eq!(replay["result"]["replayed"], true, "{moved}: {replay}");
        let fresh = h.rpc_as(true, Some(&token), read).await?.1;
        for reply in [&replay, &fresh] {
            let rows = reply["result"]["messages"].as_array().ok_or("messages")?;
            assert_eq!(rows.len(), ids.len(), "{moved}: {reply}");
            let (notice, direct) = notice_and_direct(rows)?;
            assert!(
                !names_task(notice) && !names_task(direct),
                "{moved}: {reply}"
            );
            assert_eq!(direct["subject"], "Hand written", "{moved}");
            assert_eq!(notice["body"], board_core::HIDDEN_NOTICE_BODY, "{moved}");
            assert_eq!(direct["body"], "about", "{moved}");
        }
        let after = json!({"method":"inbox_after","params":{"after":before}});
        let batch = h.rpc_as(true, Some(&token), after).await?.1;
        let events = batch["result"]["events"].as_array().ok_or("events")?;
        let messages: Vec<Value> = events
            .iter()
            .filter(|event| event["kind"] == "message_received")
            .map(|event| event["data"]["message"].clone())
            .collect();
        let (notice, direct) = notice_and_direct(&messages)?;
        assert!(
            !names_task(notice) && !names_task(direct),
            "{moved}: {batch}"
        );
        assert_eq!(direct["subject"], "Hand written", "{moved}");
        h.finish().await?;
    }
    Ok(())
}

/// A subscriber notice written on one board, then the task moves to a second
/// board and the caller keeps only that one: the reply keeps the task and
/// its current board, and gives neither the generated subject nor the body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_read_messages_keeps_a_readable_moved_task_but_hides_the_notice_text() -> TestResult
{
    let (h, _gate, token) = start_hosted_guard().await?;
    let (item, _) = hosted_inbox_about_task(&h, &token).await?;
    let list = json!({"method":"list_inbox","params":{}});
    let listed = h.rpc_as(true, Some(&token), list).await?.1;
    let rows = listed["result"]["items"].as_array().ok_or("items")?;
    let ids: Vec<Value> = rows.iter().map(|row| row["id"].clone()).collect();
    let (notice, _) = notice_and_direct(rows)?;
    let stored = notice["ref"]["board"].clone();
    let to_board = json!({"item":item,"to_board":"hidden"});
    h.fixture_rpc("move_item_board", to_board).await?;
    let join = json!({"method":"add_member","params":{"board":"hidden","agent":"event-reader"}});
    h.rpc_as(false, None, join).await?;
    h.fixture_membership("remove_member", "granted", "event-reader")
        .await?;
    let read = json!({"method":"read_messages","params":{"ids":ids}});
    let fresh = h.rpc_as(true, Some(&token), read).await?.1;
    let rows = fresh["result"]["messages"].as_array().ok_or("messages")?;
    let (notice, direct) = notice_and_direct(rows)?;
    assert_eq!(notice["ref"]["item"], item, "{fresh}");
    assert!(notice["ref"]["board"].is_string(), "{fresh}");
    assert_ne!(notice["ref"]["board"], stored, "{fresh}");
    assert!(notice.get("subject").is_none(), "{notice}");
    assert_eq!(
        notice["body"],
        board_core::HIDDEN_BOARD_NOTICE_BODY,
        "{notice}"
    );
    assert!(!notice.to_string().contains("Secret title"), "{notice}");
    assert_eq!(direct["subject"], "Hand written");
    h.finish().await?;
    Ok(())
}

/// `inbox_hook` gives no item names of a task after a move or a grant end,
/// and keeps the subject of the direct message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_hook_hides_a_task_after_a_move_or_a_grant_end() -> TestResult {
    // The checks cover the item names, not the body text.
    let names_task =
        |row: &Value| row["ref"]["item"].is_string() || row["ref"]["board"].is_string();
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, _) = hosted_inbox_about_task(&h, &token).await?;
        let hook = json!({"method":"inbox_hook","params":{"session":"s","limit":20}});
        let rows = |reply: &Value| reply["result"]["messages"].as_array().cloned();
        let shown = h.rpc_as(true, Some(&token), hook.clone()).await?.1;
        assert_task_shown(&rows(&shown).ok_or("messages")?, &item)?;
        end_hosted_inbox_access(&h, &item, moved).await?;
        let hidden = h.rpc_as(true, Some(&token), hook).await?.1;
        let hidden = rows(&hidden).ok_or("messages")?;
        let (notice, direct) = notice_and_direct(&hidden)?;
        assert!(
            !names_task(notice) && !names_task(direct),
            "{moved}: {hidden:?}"
        );
        assert!(notice.get("subject").is_none(), "{moved}: {notice}");
        assert_eq!(direct["subject"], "Hand written", "{moved}");
        h.finish().await?;
    }
    Ok(())
}

/// A wait-answer notice keeps its copied answers while the caller reads the
/// task and loses them, in a list and in a keyed replay, after a move or a
/// grant end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_wait_answers_drop_after_a_move_or_a_grant_end() -> TestResult {
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, _) = hosted_inbox_about_task(&h, &token).await?;
        let (questions, rendered) =
            board_core::render_wait_questions(vec![board_core::WaitQuestion {
                id: "q".to_owned(),
                header: "Q".to_owned(),
                question: "Choose one".to_owned(),
                options: vec![board_core::WaitOption {
                    label: "A".to_owned(),
                    description: None,
                }],
                multi_select: false,
                recommended: None,
                context: None,
            }])?;
        let ask = json!({"method":"set_waiting","params":{"item":item,"agent":"test-agent",
            "question":rendered,"questions":questions}});
        let (status, asked) = h.rpc_as(true, Some(&token), ask).await?;
        assert_eq!(status, StatusCode::OK, "{asked}");
        let answer = json!({"item":item,"wait":asked["result"]["item"]["wait_id"],"answers":[
            {"question_id":"q","selected":[0],"freeform":"copied answer"}]});
        h.fixture_rpc("answer_wait", answer).await?;
        let answered = |reply: &Value, key: &str| {
            let rows = reply["result"][key].as_array();
            rows.map(|rows| {
                rows.iter()
                    .filter(|row| row.get("answers").is_some())
                    .count()
            })
        };
        let list = json!({"method":"list_inbox","params":{}});
        let listed = h.rpc_as(true, Some(&token), list.clone()).await?.1;
        assert_eq!(answered(&listed, "items"), Some(1), "{listed}");
        let ids: Vec<Value> = listed["result"]["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .map(|row| row["id"].clone())
            .collect();
        let mut keyed = json!({"method":"read_messages","params":{"ids":ids}});
        keyed["meta"] = json!({"idempotency_key":"answers-read"});
        let first = h.rpc_as(true, Some(&token), keyed.clone()).await?.1;
        assert_eq!(answered(&first, "messages"), Some(1), "{first}");
        end_hosted_inbox_access(&h, &item, moved).await?;
        let listed = h.rpc_as(true, Some(&token), list).await?.1;
        assert_eq!(answered(&listed, "items"), Some(0), "{moved}: {listed}");
        let replay = h.rpc_as(true, Some(&token), keyed).await?.1;
        assert_eq!(replay["result"]["replayed"], true, "{moved}: {replay}");
        assert_eq!(answered(&replay, "messages"), Some(0), "{moved}: {replay}");
        assert!(!replay.to_string().contains("copied answer"), "{replay}");
        h.finish().await?;
    }
    Ok(())
}

/// The messages of the next `message_received` events of an inbox stream,
/// until `done` accepts them.
async fn inbox_stream_messages(
    body: &mut Incoming,
    parser: &mut SseParser,
    done: impl Fn(&[Value]) -> bool,
) -> TestResult<Vec<Value>> {
    let mut messages = Vec::new();
    let read = async {
        while !done(&messages) {
            let frame = body.frame().await.ok_or("the inbox stream ended")??;
            let Ok(bytes) = frame.into_data() else {
                continue;
            };
            for event in parser.feed(&bytes) {
                let data: Value = serde_json::from_str(&event.data)?;
                messages.push(data["data"]["message"].clone());
            }
        }
        TestResult::Ok(())
    };
    tokio::time::timeout(Duration::from_secs(5), read).await??;
    Ok(messages)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_hides_a_task_after_a_move_or_a_grant_end() -> TestResult {
    // The stream matches with `after`; the scan of unread messages without.
    for (moved, with_after) in [(true, true), (false, true), (true, false), (false, false)] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, before) = hosted_inbox_about_task(&h, &token).await?;
        let mut params = json!({"topic":"subscribe","timeout_secs":5});
        if with_after {
            params["after"] = before;
        }
        let wait = mcp_call(1, "board_inbox_wait", &params);
        let shown = h.mcp(true, Some(&token), &wait).await?;
        assert_eq!(shown.tool_ok()["message"]["ref"]["item"], item);
        end_hosted_inbox_access(&h, &item, moved).await?;
        let reply = h.mcp(true, Some(&token), &wait).await?;
        let found = reply.tool_ok();
        assert_eq!(found["matched"], true, "{moved} {with_after}: {found}");
        let message = &found["message"];
        assert!(
            message.get("subject").is_none(),
            "{moved} {with_after}: {message}"
        );
        assert!(!shows_task(message), "{moved} {with_after}: {message}");
        if with_after {
            // The next message, after the first, is the direct message.
            let after = json!({"after":found["cursor"],"timeout_secs":5});
            let wait = mcp_call(1, "board_inbox_wait", &after);
            let next = h.mcp(true, Some(&token), &wait).await?;
            let message = &next.tool_ok()["message"];
            assert_eq!(message["subject"], "Hand written", "{moved}: {message}");
            assert!(!shows_task(message), "{moved}: {message}");
        }
        h.finish().await?;
    }
    Ok(())
}

/// The filters match the stored message: a task that moved to a board
/// without a grant matches the board filter of its stored board, and the
/// message that the wait returns names neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_scan_matches_the_stored_board_of_a_moved_task() -> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    let (item, _) = hosted_inbox_about_task(&h, &token).await?;
    end_hosted_inbox_access(&h, &item, true).await?;
    let params = json!({"topic":"subscribe","board":"granted","timeout_secs":2});
    let wait = mcp_call(1, "board_inbox_wait", &params);
    let reply = h.mcp(true, Some(&token), &wait).await?;
    let found = reply.tool_ok();
    assert_eq!(found["matched"], true, "{found}");
    let message = &found["message"];
    assert!(message.get("subject").is_none(), "{message}");
    assert!(!shows_task(message), "{message}");
    h.finish().await
}

/// An `about` subscription matches the stored item: after the task became
/// unreadable, its message comes without the item names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_about_matches_the_stored_item_of_a_hidden_task() -> TestResult {
    for moved in [true, false] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let (item, _) = hosted_inbox_about_task(&h, &token).await?;
        let poll = |cursor: Value| {
            let params = json!({"name":"fleet_board.inbox_message",
                "arguments":{"about":item},"cursor":cursor});
            mcp_events(1, "events/poll", &params)
        };
        let start = h.mcp(true, Some(&token), &poll(Value::Null)).await?;
        let cursor = start.rpc_ok()["cursor"].clone();
        let live = json!({"recipients":["event-reader"],"subject":"Live","body":"about",
            "about":item});
        h.fixture_rpc("send_message", live).await?;
        end_hosted_inbox_access(&h, &item, moved).await?;
        let got = h.mcp(true, Some(&token), &poll(cursor)).await?;
        let events = got.rpc_ok()["events"].as_array().ok_or("events")?.clone();
        // The message, and for a move the notice of the move.
        let live = events
            .iter()
            .find(|event| event["data"]["subject"] == "Live");
        assert!(live.is_some(), "{moved}: {} events", events.len());
        for event in &events {
            assert!(!shows_task(&event["data"]), "{moved}: {}", event["data"]);
        }
        h.finish().await?;
    }
    Ok(())
}

/// A page of matching messages about one task is scoped in one store read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_event_page_scopes_its_messages_in_one_read() -> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    let (item, _) = hosted_inbox_about_task(&h, &token).await?;
    let poll = |cursor: Value| {
        let params = json!({"name":"fleet_board.inbox_message",
            "arguments":{"about":item},"cursor":cursor});
        mcp_events(1, "events/poll", &params)
    };
    let start = h.mcp(true, Some(&token), &poll(Value::Null)).await?;
    let cursor = start.rpc_ok()["cursor"].clone();
    for n in 0..4 {
        let body = format!("about {n}");
        let direct = json!({"recipients":["event-reader"],"body":body,"about":item});
        h.fixture_rpc("send_message", direct).await?;
    }
    let before = board_daemon::test_support::scope_inbox_reads(&h.board);
    let got = h.mcp(true, Some(&token), &poll(cursor)).await?;
    let reads = board_daemon::test_support::scope_inbox_reads(&h.board) - before;
    let events = got.rpc_ok()["events"].as_array().ok_or("events")?.clone();
    assert_eq!(events.len(), 4, "{}", got.body);
    assert_eq!(
        reads,
        1,
        "scoping reads for one page of {} events",
        events.len()
    );
    h.finish().await
}

/// A scoping read that fails after the first run of `read_messages` marked
/// its messages read gives the retryable reread answer, keyed or not. A
/// keyed replay holds no marking: its failure is a plain retryable error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_read_messages_scoping_failure_after_commit_keeps_reread_ids() -> TestResult {
    let (h, _gate, token) = start_hosted_guard().await?;
    hosted_inbox_about_task(&h, &token).await?;
    let list = json!({"method":"list_inbox","params":{}});
    let listed = h.rpc_as(true, Some(&token), list).await?.1;
    let rows = listed["result"]["items"].as_array().ok_or("items")?;
    let ids: Vec<Value> = rows.iter().map(|row| row["id"].clone()).collect();
    let count = Some(ids.len());
    let plain = json!({"method":"read_messages","params":{"ids":ids}});
    let mut keyed = plain.clone();
    keyed["meta"] = json!({"idempotency_key":"scoping"});
    let send = |request: &Value| h.rpc_as(true, Some(&token), request.clone());
    for (request, keyed) in [(&plain, false), (&keyed, true)] {
        board_daemon::test_support::fail_next_inbox_scoping(&h.board);
        let (status, reply) = send(request).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{keyed}: {reply}");
        assert_eq!(reply["error"]["retryable"], true, "{keyed}: {reply}");
        assert_eq!(
            reply["error"]["details"]["reread_ids"], true,
            "{keyed}: {reply}"
        );
        // The same ids read the messages again.
        let (status, again) = send(request).await?;
        assert_eq!(status, StatusCode::OK, "{keyed}: {again}");
        let messages = again["result"]["messages"].as_array().map(Vec::len);
        assert_eq!(messages, count, "{keyed}: {again}");
    }
    // The second keyed call was a replay of the stored result.
    board_daemon::test_support::fail_next_inbox_scoping(&h.board);
    let (status, reply) = send(&keyed).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(reply["error"]["retryable"], true, "{reply}");
    assert!(reply["error"]["details"]["reread_ids"].is_null(), "{reply}");
    h.finish().await
}

/// The requests of the scoping-failure tests: a hosted caller with two
/// unread messages, read as a plain call, as a keyed call and over `/mcp`.
struct ScopingRead {
    h: Harness,
    gate: Arc<board_http::test_support::EgressGate>,
    token: String,
    plain: Value,
    keyed: Value,
    mcp: Value,
    count: Option<usize>,
}

impl ScopingRead {
    async fn start() -> TestResult<Self> {
        let (h, gate, token) = start_hosted_guard().await?;
        hosted_inbox_about_task(&h, &token).await?;
        let list = json!({"method":"list_inbox","params":{}});
        let listed = h.rpc_as(true, Some(&token), list).await?.1;
        let rows = listed["result"]["items"].as_array().ok_or("items")?;
        let ids: Vec<Value> = rows.iter().map(|row| row["id"].clone()).collect();
        let plain = json!({"method":"read_messages","params":{"ids":ids}});
        let mut keyed = plain.clone();
        keyed["meta"] = json!({"idempotency_key":"ends"});
        Ok(Self {
            mcp: mcp_call(1, "board_inbox_read", &json!({"ids":ids})),
            count: Some(ids.len()),
            h,
            gate,
            token,
            plain,
            keyed,
        })
    }

    async fn send(&self, request: &Value) -> TestResult<(StatusCode, Value)> {
        self.h
            .rpc_as(true, Some(&self.token), request.clone())
            .await
    }

    /// Runs `reply` with a failing scoping read, and moves a task off the
    /// caller's board while the dispatch is held.
    async fn read_while_the_watch_ends<T>(
        &self,
        what: &str,
        reply: impl std::future::Future<Output = TestResult<T>>,
    ) -> TestResult<T> {
        // The change is built before the hold: its own calls pass the gate.
        let moved = json!({"kind":"task","board":"granted","title":"Moved"});
        let created = self.h.fixture_rpc("create_item", moved);
        let item = within_12s("build the move", created).await?["result"]["item"]["id"].clone();
        let change = json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}});
        board_daemon::test_support::fail_next_inbox_scoping(&self.h.board);
        let held = self.gate.hold_next_dispatched();
        let (reply, moved) = within_12s(what, at_hold(&self.h, held, reply, change, None)).await?;
        assert_eq!(moved, StatusCode::OK, "{what}");
        Ok(reply)
    }
}

/// A scoping read that failed after the first run of `read_messages` marked
/// its messages read keeps `reread_ids` when the watch of the read ends
/// before the reply is released, plain or keyed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_read_messages_scoping_failure_keeps_reread_ids_when_the_watch_ends() -> TestResult {
    let s = ScopingRead::start().await?;
    for (request, what) in [(&s.plain, "plain read"), (&s.keyed, "keyed read")] {
        let (status, reply) = s.read_while_the_watch_ends(what, s.send(request)).await?;
        assert_eq!(
            reply["error"]["details"]["reread_ids"], true,
            "the answer did not carry reread_ids: {what}: {reply}"
        );
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {reply}");
        assert_eq!(reply["error"]["retryable"], true, "{what}: {reply}");
        let (status, again) = within_12s("reread", s.send(request)).await?;
        assert_eq!(status, StatusCode::OK, "{what}: {again}");
        let messages = again["result"]["messages"].as_array().map(Vec::len);
        assert_eq!(messages, s.count, "{what}: {again}");
    }
    s.h.finish().await
}

/// The same over `/mcp` `board_inbox_read`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_read_scoping_failure_keeps_reread_ids_when_the_watch_ends() -> TestResult
{
    let s = ScopingRead::start().await?;
    let call = s.h.mcp(true, Some(&s.token), &s.mcp);
    let reply = s.read_while_the_watch_ends("mcp read", call).await?;
    assert_eq!(
        reply.body["error"]["details"]["reread_ids"], true,
        "the answer did not carry reread_ids: {}",
        reply.body
    );
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.body
    );
    assert_eq!(reply.body["error"]["retryable"], true, "{}", reply.body);
    s.h.finish().await
}

/// A keyed replay holds no marking to reread, and a credential that a
/// rotation ended is refused: neither answer carries `reread_ids`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_read_messages_scoping_failure_keeps_replay_and_refusal_answers() -> TestResult {
    let s = ScopingRead::start().await?;
    let (status, first) = within_12s("keyed first run", s.send(&s.keyed)).await?;
    assert_eq!(status, StatusCode::OK, "{first}");
    let replay = s.send(&s.keyed);
    let (_, reply) = s.read_while_the_watch_ends("keyed replay", replay).await?;
    assert!(reply["error"]["details"]["reread_ids"].is_null(), "{reply}");
    assert!(reply["error"].is_object(), "{reply}");

    board_daemon::test_support::fail_next_inbox_scoping(&s.h.board);
    let held = s.gate.hold_next_guard();
    let rotated = at_rotation(&s.h, held, s.send(&s.plain), 300, false);
    let (status, reply) = within_12s("refused credential", rotated).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{reply}");
    assert!(reply["error"]["details"]["reread_ids"].is_null(), "{reply}");
    s.h.finish().await
}

/// Runs `step` within 12 s: a step with no answer fails the test and names
/// itself, and the test does not hang.
async fn within_12s<T>(
    what: &str,
    step: impl std::future::Future<Output = TestResult<T>>,
) -> TestResult<T> {
    tokio::time::timeout(Duration::from_secs(12), step)
        .await
        .map_err(|_| format!("{what}: no answer within 12 s"))?
}

/// A matched message whose scoping read is held past the reply deadline
/// ends the wait with a retryable `unavailable`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_scoping_read_past_the_deadline_is_unavailable() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let sent = json!({"recipients":["event-reader"],"body":"about","about":"granted#1"});
    h.fixture_rpc("send_message", sent).await?;
    // The wait matches in its first read. Its scoping read stays held: only the
    // reply deadline of five seconds ends the wait before its own timeout.
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":20}),
    );
    let (reading, _stalled) = gate.hold_next_scope_read();
    let call = async {
        let call = h.mcp(true, Some(&token), &wait);
        tokio::time::timeout(Duration::from_secs(12), call).await?
    };
    let held = async {
        tokio::time::timeout(Duration::from_secs(10), reading).await??;
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(call, held)?;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply.body
    );
    assert_eq!(reply.body["error"]["code"], "unavailable", "{}", reply.body);
    assert_eq!(reply.body["error"]["retryable"], true, "{}", reply.body);
    assert!(reply.body.get("result").is_none(), "{}", reply.body);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_stream_match_ignores_an_unrelated_move_that_commits_first()
-> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let item = h
        .fixture_rpc("get_item", json!({"item":"granted#1"}))
        .await?["result"]["item"]["id"]
        .clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"about":"granted#1","timeout_secs":5}),
    );
    // Two messages are in the stream before it reads: the first does not
    // match, and the second is buffered when the wait reads for it.
    let (reading, release) = gate.hold_next_stream_read();
    let changing = async {
        tokio::time::timeout(Duration::from_secs(10), reading).await??;
        let (buffered, release_buffered) = gate.hold_next_stream_read();
        let plain = json!({"recipients":["event-reader"],"body":"plain"});
        h.fixture_rpc("send_message", plain).await?;
        let about = json!({"recipients":["event-reader"],"body":"about","about":"granted#1"});
        h.fixture_rpc("send_message", about).await?;
        let _ = release.send(());
        // An unrelated move commits after the wait read the first message
        // and before it reads the second one, which is buffered.
        tokio::time::timeout(Duration::from_secs(10), buffered).await??;
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let other = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        let moved = json!({"item":other,"to_board":"other"});
        h.fixture_rpc("move_item_board", moved).await?;
        // The ended watch opens a new stream, which the wait reads before
        // it takes the second message: it does not take that message from
        // the stream that the move ended the watch of.
        let (reopened, release_reopened) = gate.hold_next_stream_read();
        let _ = release_buffered.send(());
        tokio::time::timeout(Duration::from_secs(10), reopened)
            .await
            .map_err(|_| "the wait took the buffered message and did not reopen its stream")??;
        let _ = release_reopened.send(());
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), changing)?;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_ok()["matched"], true, "{}", reply.body);
    assert_eq!(
        reply.tool_ok()["message"]["ref"]["item"],
        item,
        "{}",
        reply.body
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_stream_reopens_from_the_last_cursor_when_a_move_is_pending()
-> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let item = h
        .fixture_rpc("get_item", json!({"item":"granted#1"}))
        .await?["result"]["item"]["id"]
        .clone();
    let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
    let other = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"about":"granted#1","timeout_secs":5}),
    );
    let (first, release_first) = gate.hold_next_stream_read();
    let changing = async {
        tokio::time::timeout(Duration::from_secs(10), first).await??;
        let plain = json!({"recipients":["event-reader"],"body":"plain"});
        h.fixture_rpc("send_message", plain).await?;
        let about = json!({"recipients":["event-reader"],"body":"about","about":"granted#1"});
        h.fixture_rpc("send_message", about).await?;
        // The wait takes the first message (no match), checks its watch and
        // stops before it reads the second one, which is ready.
        let (second, release_second) = gate.hold_next_stream_read();
        let _ = release_first.send(());
        tokio::time::timeout(Duration::from_secs(10), second).await??;
        // An unrelated move commits but is still pending: the watch is not
        // open, and its end has not reached the wait.
        let (at_commit, commit) =
            board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
        let (reopened, release_reopened) = gate.hold_next_stream_read();
        let (matched, release_match) = gate.hold_next_item_watch();
        let moving = h.fixture_rpc("move_item_board", json!({"item":other,"to_board":"other"}));
        let settling = async {
            let wait = Duration::from_secs(10);
            tokio::task::spawn_blocking(move || at_commit.recv_timeout(wait)).await??;
            let _ = release_second.send(());
            // While the move is pending, a wait that takes the message
            // reaches the watch of its item; a wait that reopens its stream
            // stops at the registration of the new watch. The pause only
            // gives the first kind time to get there.
            let took = tokio::time::timeout(Duration::from_secs(1), matched)
                .await
                .is_ok();
            drop(release_match);
            commit.send(())?;
            TestResult::Ok(took)
        };
        let (moved, took) = tokio::join!(moving, settling);
        moved?;
        assert!(!took?, "the wait holds the message while a move is pending");
        // The wait drops the second message, which the ended watch did not
        // cover, and reads it again on a new stream that starts after the
        // first message. A start at the original cursor reads the first
        // message again and stops at this hold.
        tokio::time::timeout(Duration::from_secs(10), reopened)
            .await
            .map_err(|_| "the wait reopens its stream")??;
        let (again, _release_again) = gate.hold_next_stream_read();
        let _ = release_reopened.send(());
        TestResult::Ok(again)
    };
    let (reply, mut again) = tokio::try_join!(h.mcp(true, Some(&token), &wait), changing)?;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_ok()["matched"], true, "{}", reply.body);
    assert_eq!(
        reply.tool_ok()["message"]["ref"]["item"],
        item,
        "{}",
        reply.body
    );
    assert!(again.try_recv().is_err(), "the first message is read once");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_snapshot_required_reply_ignores_an_unrelated_move() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    // A cursor of this store at a position that the inbox never had.
    let store = after.as_str().and_then(|text| text.split('.').next());
    let stale = format!("{}.999999.00000000", store.ok_or("cursor")?);
    let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
    let other = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let moved = json!({"method":"move_item_board","params":{"item":other,"to_board":"other"}});
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":stale,"timeout_secs":5}),
    );
    let call = h.mcp(true, Some(&token), &wait);
    let (reply, status) = at_guard(&h, &gate, call, moved).await?;
    assert_eq!(status, StatusCode::OK);
    let body = reply.body.to_string();
    assert!(!body.contains("board access changed"), "{body}");
    assert!(body.contains("no longer available"), "{body}");
    assert_eq!(reply.tool_error_code(), "snapshot_required");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_stream_match_after_an_idle_wait_past_the_reply_budget() -> TestResult
{
    let (h, gate, token) = start_hosted_guard().await?;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":30}),
    );
    // The wait registered its watches and reads the stream. The message
    // arrives after the five second reply budget of a decision has passed.
    let (reading, release) = gate.hold_next_stream_read();
    let delivering = async {
        tokio::time::timeout(Duration::from_secs(10), reading).await??;
        let _ = release.send(());
        tokio::time::sleep(Duration::from_millis(5500)).await;
        let sent = json!({"recipients":["event-reader"],"body":"late","about":"granted#1"});
        h.fixture_rpc("send_message", sent).await?;
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), delivering)?;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_ok()["matched"], true, "{}", reply.body);
    h.finish().await
}

#[test]
fn hosted_mcp_wait_restart_clears_the_item_delete_flag() {
    assert!(board_http::test_support::mcp_restart_clears_item_deletes());
}

#[test]
fn hosted_mcp_inbox_hand_off_clears_the_item_delete_flag() {
    assert!(board_http::test_support::mcp_hand_off_clears_item_deletes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_inbox_wait_ends_on_a_cancel_during_its_first_watch_registration() -> TestResult
{
    let (h, gate, token) = start_hosted_guard().await?;
    let agent = h.board.authenticate(&token).await?.agent.id;
    let wait = mcp_call(1, "board_inbox_wait", &json!({"timeout_secs":30}));
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":1}});
    // The registration stays held: the cancel ends the wait without it.
    let (registering, _stalled) = gate.hold_next_wait_watch();
    let cancelling = async {
        tokio::time::timeout(Duration::from_secs(10), registering).await??;
        let accepted = h.mcp(true, Some(&token), &cancel).await?;
        assert_eq!(accepted.status, StatusCode::ACCEPTED);
        TestResult::Ok(())
    };
    let call = async {
        let call = h.mcp(true, Some(&token), &wait);
        tokio::time::timeout(Duration::from_secs(10), call).await?
    };
    let (reply, ()) = tokio::try_join!(call, cancelling)?;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(
        reply.body.to_string().contains("cancelled"),
        "{}",
        reply.body
    );
    until("the wait released its permit", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 0)
    })
    .await?;
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_wait_timeout_and_cancel_replies_ignore_an_unrelated_delete() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let agent = h.board.authenticate(&token).await?.agent.id;
    let list = json!({"method":"list_inbox","params":{}});
    let after = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let unrelated = async || -> TestResult<Value> {
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        Ok(json!({"method":"delete_item","params":{"item":item}}))
    };
    // A timeout reply holds no board data: a delete between the wait and the
    // release does not refuse it.
    let wait = mcp_call(
        1,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":1}),
    );
    let delete = unrelated().await?;
    let call = h.mcp(true, Some(&token), &wait);
    let (reply, deleted) = at_guard(&h, &gate, call, delete).await?;
    assert_eq!(deleted, StatusCode::OK);
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_ok()["matched"], false);
    assert_eq!(reply.tool_ok()["reason"], "timeout");
    // A cancel reply holds none either: the delete commits while the wait is
    // open.
    let wait = mcp_call(
        2,
        "board_inbox_wait",
        &json!({"after":after,"timeout_secs":30}),
    );
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":2}});
    let cancel_wait = async {
        until("the hosted wait is open", || async {
            Ok(board_http::test_support::mcp_open_waits(agent) == 1)
        })
        .await?;
        h.fixture_ok(None, unrelated().await?).await?;
        let accepted = h.mcp(true, Some(&token), &cancel).await?;
        assert_eq!(accepted.status, StatusCode::ACCEPTED);
        TestResult::Ok(())
    };
    let (reply, ()) = tokio::try_join!(h.mcp(true, Some(&token), &wait), cancel_wait)?;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.tool_error_code(), "unavailable");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_replies_lose_access_before_release() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let get = mcp_call(1, "board_item_get", &json!({"item":"granted#1"}));
    h.mcp(true, Some(&token), &get).await?.tool_ok();
    let after = h.board.store().head().await?;
    // The wait follows the reader's own inbox log: its cursor comes from the
    // inbox, before the message arrives.
    let list = json!({"method":"list_inbox","params":{}});
    let inbox = h.rpc_as(true, Some(&token), list).await?.1["result"]["cursor"].clone();
    let sent = json!({"recipients":["event-reader"],"body":"guarded"});
    let ids = h.fixture_rpc("send_message", sent).await?["result"]["ids"].clone();
    let read = mcp_call(2, "board_inbox_read", &json!({"ids":ids}));
    let events = mcp_call(3, "board_events_after", &json!({"after":after}));
    let wait = mcp_call(
        4,
        "board_inbox_wait",
        &json!({"after":inbox,"timeout_secs":2}),
    );
    let matched = h.mcp(true, Some(&token), &wait).await?;
    assert_eq!(matched.tool_ok()["matched"], true, "{}", matched.body);
    assert_eq!(matched.tool_ok()["message"]["id"], ids[0]);
    let create = mcp_call(
        5,
        "board_item_create",
        &json!({"board":"granted","kind":"task","title":"Guarded","idempotency_key":"guarded-mcp"}),
    );
    let claim = mcp_call(
        6,
        "board_item_claim",
        &json!({"item":"granted#1","steal":false}),
    );
    let owned = json!({"item":"granted#1","steal":false,"owner":"test-agent"});
    h.fixture_rpc("claim_item", owned).await?;
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    for (message, expected, marker) in [
        (&get, unavailable, None),
        (&events, unavailable, None),
        (&wait, unavailable, None),
        (&read, unavailable, Some("reread_ids")),
        (&create, unavailable, Some("read_first")),
        (&create, StatusCode::GONE, None),
        (&claim, StatusCode::GONE, None),
    ] {
        let call = h.mcp(true, Some(&token), message);
        let (reply, changed) = at_guard(&h, &gate, call, reader_grant("remove_member")).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(reply.status, expected, "{}", message["id"]);
        let error = &reply.body["error"];
        assert!(reply.body.get("result").is_none());
        assert!(!reply.body.to_string().contains("test-agent"));
        if let Some(field) = marker {
            assert_eq!(error["details"][field], true);
        } else {
            assert!(error["details"].is_null());
        }
        assert_eq!(
            error["retryable"],
            expected == unavailable && marker != Some("read_first")
        );
        h.fixture_admin(reader_grant("add_member")).await?;
    }
    let held = gate.hold_next_dispatched();
    let call = h.mcp(true, Some(&token), &get);
    at_rotation(&h, held, call, 200, true).await?.tool_ok();
    let held = gate.hold_next_dispatched();
    let call = h.mcp(true, Some(&token), &get);
    let (reply, _) = at_hold(&h, held, call, reader_grant("remove_member"), None).await?;
    assert_eq!(reply.tool_error_code(), "not_found");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_mcp_grant_is_pending_past_the_read_deadline() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let get = mcp_call(1, "board_item_get", &json!({"item":"granted#1"}));
    let (held, release) = gate.hold_next_guard();
    let (at_commit, commit) =
        board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
    let call = async {
        let reply = h.mcp(true, Some(&token), &get).await?;
        TestResult::Ok((reply, std::time::Instant::now()))
    };
    // The reply spends 3 s of its 5 s budget before the hand-off. The grant
    // change stays pending past the original deadline (at 3 s + 3.5 s after
    // the guard) and ends before a deadline that starts at the hand-off
    // would (at 3 s + 5 s).
    let change = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let remove = h.rpc(reader_grant("remove_member"));
        let settle = async {
            let wait = Duration::from_secs(10);
            tokio::task::spawn_blocking(move || at_commit.recv_timeout(wait)).await??;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = release.send(());
            tokio::time::sleep(Duration::from_millis(3500)).await;
            let settled = std::time::Instant::now();
            commit.send(())?;
            TestResult::Ok(settled)
        };
        let (removed, settled) = tokio::join!(remove, settle);
        assert_eq!(removed?.0, StatusCode::OK);
        settled
    };
    let (reply, settled) = tokio::join!(call, change);
    let (reply, replied) = reply?;
    assert!(replied < settled?, "the reply waited past its deadline");
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        reply.body["error"]["message"]
            .to_string()
            .contains("in time"),
        "{}",
        reply.body
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_first_run_messages_match_the_release_decision() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let withheld = |status, reply: &Value, reason: &str| {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let error = &reply["error"];
        assert_eq!(error["retryable"], false);
        assert_eq!(error["details"]["read_first"], true);
        assert_eq!(
            error["message"],
            format!(
                "the change committed, but {reason}; read the current state, and do not send this request again as it is"
            )
        );
    };
    let comment = add_comment(&h, "granted#1", "Remove").await?;
    let delete = json!({"method":"delete_comment","params":{"comment":comment}});
    let access = "board access changed before the reply was sent";
    let late = "its reply was not released in time";
    for (change, reason) in [
        (delete, "a delete committed before the reply was sent"),
        (reader_grant("remove_member"), access),
        (reader_grant("remove_member"), late),
    ] {
        let update = json!({"method":"update_item","params":{"item":"granted#1","title":reason}});
        let write = h.rpc_as(true, Some(&token), update);
        let writer = (reason == late).then(|| {
            let hold = board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
            (hold, Duration::from_secs(6))
        });
        let ((status, reply), changed) =
            at_hold(&h, gate.hold_next_guard(), write, change, writer).await?;
        assert_eq!(changed, StatusCode::OK);
        withheld(status, &reply, reason);
        if reason == access || reason == late {
            h.fixture_admin(reader_grant("add_member")).await?;
        }
    }
    let info = h
        .fixture_rpc("get_board", json!({"board":"granted"}))
        .await?;
    let board = fixture_id(&info, "board")?;
    let body = Full::new(Bytes::from_static(b"a"));
    let wiki = wiki_write::create(&board, "page.md").body(body.clone())?;
    let upload = upload_request("granted#1", "a.txt", "text/plain", Some(1), body)?;
    for mut request in [wiki, upload] {
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse()?);
        let remove = reader_grant("remove_member");
        let (response, changed) = at_guard(&h, &gate, h.uds(request), remove).await?;
        assert_eq!(changed, StatusCode::OK);
        let status = response.status();
        let bytes = response.into_body().collect().await?.to_bytes();
        withheld(status, &serde_json::from_slice(&bytes)?, access);
        h.fixture_admin(reader_grant("add_member")).await?;
    }
    assert_eq!(gate.first_run_withheld_count(), 5);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_writes_across_item_moves_and_deletes() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let send = |request| h.rpc_as(true, Some(&token), request);
    let create = async |board: &str| -> TestResult<Value> {
        let params = json!({"board":board,"kind":"task","title":"Candidate","status":"Queued"});
        Ok(h.fixture_rpc("create_item", params).await?["result"]["item"]["id"].clone())
    };
    let claim = json!({"method":"claim_next_task","params":{"board":"granted","from":["Queued"]}});
    let update = json!({"method":"update_item","params":{"item":"granted#1","title":"Saved"},
        "meta":{"idempotency_key":"saved"}});
    let keyed = json!({"method":"create_item","params":{"kind":"task","board":"granted","title":"Saved"},
        "meta":{"idempotency_key":"created"}});
    let mark =
        json!({"method":"mark_read","params":{"all":true},"meta":{"idempotency_key":"mark"}});
    let requests = [&update, &keyed, &mark];
    for request in requests {
        assert_eq!(send(request.clone()).await?.0, StatusCode::OK);
    }
    let upload = || h.fixture_upload(&token, "granted#1", "saved.txt");
    for delete in [false, true] {
        let change = |item: Value| {
            if delete {
                json!({"method":"delete_item","params":{"item":item}})
            } else {
                json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}})
            }
        };
        create("granted").await?;
        let unrelated = async || -> TestResult<Value> { Ok(change(create("granted").await?)) };
        let ((status, reply), changed) =
            at_guard(&h, &gate, send(claim.clone()), unrelated().await?).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(status, StatusCode::OK, "claim delete={delete}");
        assert!(reply["result"]["task"]["id"].is_string());
        let (response, changed) = at_guard(&h, &gate, upload(), unrelated().await?).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(response.status(), StatusCode::OK, "upload delete={delete}");
        for request in requests {
            let ((status, reply), changed) =
                at_guard(&h, &gate, send(request.clone()), unrelated().await?).await?;
            assert_eq!(changed, StatusCode::OK);
            assert_eq!(
                status,
                StatusCode::OK,
                "{} delete={delete}",
                request["method"]
            );
            assert_eq!(reply["result"]["replayed"], true);
        }
    }
    assert_eq!(gate.first_run_withheld_count(), 0);
    let remove = reader_grant("remove_member");
    let ((status, _), changed) = at_guard(&h, &gate, send(claim), remove).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    h.fixture_admin(reader_grant("add_member")).await?;
    let move_item =
        json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"other"}});
    let (response, changed) = at_guard(&h, &gate, upload(), move_item).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let delete = json!({"method":"delete_item","params":{"item":"granted#1"}});
    let ((status, _), changed) = at_guard(&h, &gate, send(update), delete).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(gate.first_run_withheld_count(), 2);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn favorite_replies_across_comment_deletion_follow_board_membership() -> TestResult {
    let (harness, gate, token) = start_hosted_guard().await?;
    event_test_write(&harness, "other").await?;
    let send = |method: &str| {
        let request = json!({"method":method,"params":{"item":"granted#1"}});
        harness.rpc_as(true, Some(&token), request)
    };
    for method in ["favorite", "unfavorite"] {
        let comment = add_comment(&harness, "other#1", "Note").await?;
        let delete = json!({"method":"delete_comment","params":{"comment":comment}});
        let ((status, reply), changed) = at_guard(&harness, &gate, send(method), delete).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(status, StatusCode::OK, "{method}");
        assert_eq!(reply["result"]["replayed"], false);
        assert!(reply["result"]["cursor"].is_string());
        assert!(reply["result"]["inbox_cursor"].is_string());
    }
    assert_eq!(gate.first_run_withheld_count(), 0);
    let leave = reader_grant("remove_member");
    let ((status, reply), changed) = at_guard(&harness, &gate, send("favorite"), leave).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply["error"]["details"]["read_first"], true);
    harness.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_writes_by_reference_ignore_changes_to_other_targets() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.fixture_agent("peer").await?;
    h.fixture_membership("add_member", "granted", "peer")
        .await?;
    let admin = json!({"method":"set_member_role","params":{"board":"granted","agent":"event-reader","role":"admin"}});
    h.fixture_admin(admin).await?;
    let unrelated = async |delete: bool| -> TestResult<Value> {
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        Ok(if delete {
            json!({"method":"delete_item","params":{"item":item}})
        } else {
            json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}})
        })
    };
    let task = h
        .fixture_rpc("get_item", json!({"item":"granted#1"}))
        .await?;
    let params = json!({"kind":"project","board":"granted","title":"Release","key":"release"});
    let project = h.fixture_rpc("create_item", params).await?;
    for (reference, target, key) in [
        ("granted#1", task, "star-task"),
        ("granted/release", project, "star-project"),
    ] {
        let id = &target["result"]["item"]["id"];
        let add =
            json!({"method":"favorite","params":{"item":reference},"meta":{"idempotency_key":key}});
        let remove = json!({"method":"unfavorite","params":{"item":reference}});
        for (request, delete, replayed, expected) in [
            (add.clone(), false, false, json!([id])),
            (add, true, true, json!([id])),
            (remove, true, false, json!([])),
        ] {
            let call = h.rpc_as(true, Some(&token), request);
            let ((status, reply), changed) =
                at_guard(&h, &gate, call, unrelated(delete).await?).await?;
            assert_eq!(changed, StatusCode::OK);
            assert_eq!(status, StatusCode::OK, "{reference}: {reply}");
            assert_eq!(reply["result"]["replayed"], replayed);
            let list = json!({"method":"list_favorites","params":{}});
            let page = h.fixture_ok(Some(&token), list).await?;
            assert_eq!(page["result"]["items"], expected);
        }
    }
    // A reaction names its item as `board#number`, and a role change names
    // its board by slug: neither reply holds the id.
    let react = |name| json!({"method":"react","params":{"item":"granted#1","name":name}});
    let role = json!({"method":"set_member_role","params":{"board":"granted","agent":"peer","role":"admin"}});
    let leave = json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}});
    let cases = [
        (react("eyes"), unrelated(true).await?),
        (react("heart"), unrelated(false).await?),
        (role, leave),
    ];
    for (request, change) in cases {
        let call = h.rpc_as(true, Some(&token), request.clone());
        let ((status, reply), changed) = at_guard(&h, &gate, call, change).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(status, StatusCode::OK, "{}: {reply}", request["method"]);
    }
    assert_eq!(gate.first_run_withheld_count(), 0);
    let add = json!({"method":"favorite","params":{"item":"granted#1"}});
    let call = h.rpc_as(true, Some(&token), add);
    let move_target =
        json!({"method":"move_item_board","params":{"item":"granted#1","to_board":"other"}});
    let ((status, reply), changed) = at_guard(&h, &gate, call, move_target).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply["error"]["details"]["read_first"], true);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_write_watches_the_board_that_its_dispatch_resolved() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.fixture_agent("peer").await?;
    let role = json!({"method":"set_member_role","params":{"board":"granted","agent":"peer","role":"admin"}});
    let (before, release_before) = gate.hold_next_before_dispatch();
    let call = h.rpc_as(true, Some(&token), role);
    let steps = async {
        let wait = Duration::from_secs(10);
        tokio::time::timeout(wait, before).await??;
        // The slug names another board when the dispatch resolves it.
        let rename = json!({"board":"granted","slug":"granted-old"});
        h.fixture_rpc("update_board", rename).await?;
        let alias = json!({"board":"granted-old","alias":"granted"});
        h.fixture_rpc("release_board_alias", alias).await?;
        h.create_fixture_board("granted").await?;
        h.fixture_membership("add_member", "granted", "peer")
            .await?;
        let admin = json!({"board":"granted","agent":"event-reader","role":"admin"});
        h.fixture_rpc("add_member", admin).await?;
        // The guard holds the next reply: the one of the write.
        let (guarded, release_guard) = gate.hold_next_guard();
        let _ = release_before.send(());
        tokio::time::timeout(wait, guarded).await??;
        let leave = json!({"board":"granted-old","agent":"event-reader"});
        h.fixture_rpc("remove_member", leave).await?;
        let _ = release_guard.send(());
        TestResult::Ok(())
    };
    let (reply, steps) = tokio::join!(call, steps);
    steps?;
    let (status, reply) = reply?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_keyed_delete_replay_by_id_ignores_an_unrelated_move() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let task = json!({"kind":"task","board":"granted","title":"Doomed"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let delete =
        json!({"method":"delete_item","params":{"item":item},"meta":{"idempotency_key":"doomed"}});
    assert_eq!(
        h.rpc_as(true, Some(&token), delete.clone()).await?.0,
        StatusCode::OK
    );
    let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
    let other = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let moved = json!({"method":"move_item_board","params":{"item":other,"to_board":"other"}});
    let call = h.rpc_as(true, Some(&token), delete);
    let ((status, reply), changed) = at_guard(&h, &gate, call, moved).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["replayed"], true);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_keyed_reaction_replay_by_number_keeps_the_wide_check() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let id = h
        .fixture_rpc("get_item", json!({"item":"granted#1"}))
        .await?["result"]["item"]["id"]
        .clone();
    // The reply of a reaction holds no item id: a replay by number cannot
    // name its item, and a replay by id can.
    for (item, wide) in [(json!("granted#1"), true), (id, false)] {
        let react = json!({"method":"react","params":{"item":item,"name":"eyes"},
            "meta":{"idempotency_key":format!("eyes-{wide}")}});
        let send = || h.rpc_as(true, Some(&token), react.clone());
        assert_eq!(send().await?.0, StatusCode::OK);
        let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
        let other = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
        let moved = json!({"method":"move_item_board","params":{"item":other,"to_board":"other"}});
        let ((status, reply), changed) = at_guard(&h, &gate, send(), moved).await?;
        assert_eq!(changed, StatusCode::OK);
        let expected = if wide {
            StatusCode::GONE
        } else {
            StatusCode::OK
        };
        assert_eq!(status, expected, "wide={wide}: {reply}");
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_write_with_a_cross_board_dependency_ends_with_that_grant() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let dependency = json!({"kind":"task","board":"other","title":"Dependency"});
    h.fixture_rpc("create_item", dependency).await?;
    // The new card counts a task on another board.
    let create = json!({"method":"create_item","params":{"kind":"task","board":"granted",
        "title":"Needs","dependencies":["other#1"]}});
    let call = h.rpc_as(true, Some(&token), create);
    let remove =
        json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}});
    let ((status, reply), changed) = at_guard(&h, &gate, call, remove).await?;
    assert_eq!(changed, StatusCode::OK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(reply["error"]["details"]["read_first"], true);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_upload_reserves_a_watch_only_for_valid_names() -> TestResult {
    use board_store_sqlite::test_support::write_watch_calls;

    let (h, _gate, token) = start_hosted_guard().await?;
    let item = "granted#1";
    let calls = write_watch_calls(&h.sqlite);
    let name = format!("docs%2F{}x", guard_token("plain"));
    let response = h.fixture_upload(&token, item, &name).await?;
    let status = response.status();
    let body: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_token_refused(status, &body, "attachment.name", "hosted upload");
    assert_eq!(write_watch_calls(&h.sqlite), calls);
    let accepted = h.fixture_upload(&token, item, "note.txt").await?;
    assert_eq!(accepted.status(), StatusCode::OK);
    let _ = accepted.into_body().collect().await?;
    assert_eq!(write_watch_calls(&h.sqlite), calls + 1);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_unauthenticated_upload_rejects_before_checking_name() -> TestResult {
    use board_store_sqlite::test_support::write_watch_calls;

    let (h, _, _) = start_hosted_guard().await?;
    let calls = write_watch_calls(&h.sqlite);
    let name = format!("{}x.txt", guard_token("plain"));
    let request = upload_request(
        "granted#1",
        &name,
        "text/plain",
        Some(1),
        Full::new(Bytes::from_static(b"x")),
    )?;
    let response = h.uds_without_auth(request).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(
        !response
            .headers()
            .values()
            .any(|value| value.to_str().is_ok_and(|value| value.contains(&name)))
    );
    let body = response.into_body().collect().await?.to_bytes();
    assert!(!std::str::from_utf8(&body)?.contains(&name));
    assert_eq!(write_watch_calls(&h.sqlite), calls);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_upload_by_key_reserves_the_item_that_it_commits_to() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let keyed = |title: &str| json!({"kind":"task","board":"granted","title":title,"key":"k"});
    let old = h.fixture_rpc("create_item", keyed("Old")).await?["result"]["item"]["id"].clone();
    let (before, proceed) = gate.hold_next_before_dispatch();
    let (admitted, commit) = h.hold_next_upload_admitted();
    let wait = Duration::from_secs(10);
    let drive = async {
        // The key names another item after the request is admitted and
        // before it commits; later changes fill the watch's 64 keys.
        tokio::time::timeout(wait, before).await??;
        h.fixture_rpc("delete_item", json!({"item":old})).await?;
        let new = h.fixture_rpc("create_item", keyed("New")).await?["result"]["item"]["id"].clone();
        let _ = proceed.send(());
        tokio::time::timeout(wait, admitted).await??;
        for _ in 0..64 {
            let task = json!({"kind":"task","board":"granted","title":"Other"});
            let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
            h.fixture_rpc("delete_item", json!({"item":item})).await?;
        }
        commit
            .send(())
            .map_err(|()| "upload stopped before commit")?;
        TestResult::Ok(new)
    };
    let (response, driven) = tokio::join!(h.fixture_upload(&token, "granted/k", "x.txt"), drive);
    let new = driven?;
    let response = response?;
    assert_eq!(response.status(), StatusCode::OK);
    // Both lookups of the store count: the request resolves its reference
    // one time, from the request to its reply.
    let reference = "granted/k".parse::<board_core::ItemRef>()?;
    let resolved = board_store_sqlite::test_support::item_resolutions(&h.sqlite, &reference);
    assert_eq!(resolved, 1);
    let body: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    let uploaded = &body["result"]["attachment"];
    assert_eq!(uploaded["item_id"], new, "{body}");
    let listed = h
        .fixture_rpc("list_attachments", json!({"item":new}))
        .await?;
    assert_eq!(listed["result"]["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        listed["result"]["items"][0]["id"], uploaded["id"],
        "{listed}"
    );
    h.finish().await
}

/// A board write with its two values, the read of the stored value and the
/// extraction of that value from the read.
type BoardWriteArm = (
    fn(&str) -> Value,
    [&'static str; 2],
    (&'static str, Value),
    fn(&Value) -> Option<String>,
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_board_write_replies_end_with_the_grant() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    h.fixture_agent("peer").await?;
    h.fixture_membership("add_member", "granted", "peer")
        .await?;
    h.fixture_rpc("create_label", json!({"board":"granted","name":"bug"}))
        .await?;
    let admin = json!({"board":"granted","agent":"event-reader","role":"admin"});
    h.fixture_rpc("set_member_role", admin.clone()).await?;
    // Each arm writes two different values, so each write emits its own
    // change event. The read shows the value that the write stored.
    let arms: [BoardWriteArm; 3] = [
        (
            |role| json!({"method":"set_member_role","params":{"board":"granted","agent":"peer","role":role}}),
            ["admin", "member"],
            ("list_members", json!({"board":"granted"})),
            |reply| {
                let members = reply["result"]["items"].as_array()?;
                let peer = members.iter().find(|m| m["agent"]["name"] == "peer")?;
                peer["role"].as_str().map(str::to_owned)
            },
        ),
        (
            |text| json!({"method":"update_label","params":{"board":"granted","label":"bug","description":text}}),
            ["first label", "second label"],
            ("list_labels", json!({"board":"granted"})),
            |reply| {
                let labels = reply["result"]["items"].as_array()?;
                let bug = labels.iter().find(|l| l["name"] == "bug")?;
                bug["description"].as_str().map(str::to_owned)
            },
        ),
        (
            |text| json!({"method":"update_board","params":{"board":"granted","description":text}}),
            ["first board", "second board"],
            ("get_board", json!({"board":"granted"})),
            |reply| {
                reply["result"]["board"]["description"]
                    .as_str()
                    .map(str::to_owned)
            },
        ),
    ];
    for (write, values, (read, read_params), stored) in arms {
        // The end of the grant on another board leaves the reply as it is.
        let other = json!({"board":"other","agent":"event-reader"});
        let call = h.rpc_as(true, Some(&token), write(values[0]));
        let leave = json!({"method":"remove_member","params":other});
        let ((status, reply), changed) = at_guard(&h, &gate, call, leave).await?;
        let case = format!("{}: {reply}", values[0]);
        assert_eq!(changed, StatusCode::OK, "{case}");
        assert_eq!(status, StatusCode::OK, "{case}");
        assert_eq!(reply["ok"], true, "{case}");
        h.fixture_rpc("add_member", other).await?;
        // The end of the grant on the board of the write withholds it.
        let call = h.rpc_as(true, Some(&token), write(values[1]));
        let remove = reader_grant("remove_member");
        let ((status, reply), changed) = at_guard(&h, &gate, call, remove).await?;
        let case = format!("{}: {reply}", values[1]);
        assert_eq!(changed, StatusCode::OK, "{case}");
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}");
        assert_eq!(reply["error"]["details"]["read_first"], true, "{case}");
        let message = reply["error"]["message"].to_string();
        assert!(message.contains("board access changed"), "{case}");
        let read = h.fixture_rpc(read, read_params).await?;
        assert_eq!(stored(&read).as_deref(), Some(values[1]), "{read}");
        h.fixture_rpc("add_member", admin.clone()).await?;
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_write_replies_end_with_the_items_that_they_name() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    // A board move needs an admin of the source board.
    let admin = json!({"board":"granted","agent":"event-reader","role":"admin"});
    h.fixture_rpc("set_member_role", admin).await?;
    let send = |request| h.rpc_as(true, Some(&token), request);
    let make = async |kind: &str, link: Option<(&str, &Value)>| -> TestResult<Value> {
        let mut params = json!({"board":"granted","kind":kind,"title":kind});
        if let Some((field, id)) = link {
            params[field] = id.clone();
        }
        Ok(h.fixture_rpc("create_item", params).await?["result"]["item"]["id"].clone())
    };
    let update = |item: &Value| json!({"method":"update_item","params":{"item":item,"title":"T"}});
    let move_off = |item: &Value| json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}});
    let delete = |item: &Value, detach| json!({"method":"delete_item","params":{"item":item,"detach":detach}});
    // Each case runs with a change of an unrelated item, which leaves the
    // reply as it is, and with a change of the item that the reply names.
    for related in [false, true] {
        let spare = async |deleted: bool| -> TestResult<Value> {
            let item = make("task", None).await?;
            Ok(if deleted {
                delete(&item, false)
            } else {
                move_off(&item)
            })
        };
        let mut cases = Vec::new();
        // The related items of a card: the project and the canonical task.
        // A delete of a project ends its watch alone: the reply's redaction
        // check leaves item deletes to the item watches. A parent with a
        // child cannot move or be deleted without that child.
        let project = make("project", None).await?;
        let task = make("task", Some(("project", &project))).await?;
        let change = if related {
            delete(&project, true)
        } else {
            spare(true).await?
        };
        cases.push(("project", update(&task), change));
        let canonical = make("task", None).await?;
        let copy = make("task", None).await?;
        let marked = json!({"item":copy,"of":canonical});
        h.fixture_rpc("mark_duplicate", marked).await?;
        let change = if related {
            move_off(&canonical)
        } else {
            spare(false).await?
        };
        cases.push(("duplicate_of", update(&copy), change));
        // The relations that a board move clears.
        let project = make("project", None).await?;
        let task = make("task", Some(("project", &project))).await?;
        let change = if related {
            delete(&project, false)
        } else {
            spare(true).await?
        };
        cases.push(("cleared project", move_off(&task), change));
        let parent = make("task", None).await?;
        let child = make("task", Some(("parent", &parent))).await?;
        let change = if related {
            delete(&parent, false)
        } else {
            spare(true).await?
        };
        cases.push(("cleared parent", move_off(&child), change));
        // The item of a comment, of the root of a thread and of an
        // attachment.
        let noted = make("task", None).await?;
        let comment = json!({"method":"add_comment","params":{"item":noted,"body":"Mine"}});
        let id = send(comment).await?.1["result"]["comment"]["id"].clone();
        let edit = json!({"method":"edit_comment","params":{"comment":id,"body":"Edited"}});
        let change = if related {
            move_off(&noted)
        } else {
            spare(false).await?
        };
        cases.push(("comment item", edit, change));
        let noted = make("task", None).await?;
        let comment = json!({"method":"add_comment","params":{"item":noted,"body":"Root"}});
        let root = send(comment).await?.1["result"]["comment"]["id"].clone();
        let resolve = json!({"method":"resolve_thread","params":{"root":root}});
        let change = if related {
            move_off(&noted)
        } else {
            spare(false).await?
        };
        cases.push(("root item", resolve, change));
        let filed = make("task", None).await?;
        let uploaded = h
            .fixture_upload(&token, filed.as_str().ok_or("id")?, "a.txt")
            .await?;
        let uploaded: Value =
            serde_json::from_slice(&uploaded.into_body().collect().await?.to_bytes())?;
        let attachment = uploaded["result"]["attachment"]["id"].clone();
        let remove = json!({"method":"delete_attachment","params":{"attachment":attachment}});
        let change = if related {
            move_off(&filed)
        } else {
            spare(false).await?
        };
        cases.push(("attachment item", remove, change));
        for (name, request, change) in cases {
            let ((status, reply), changed) = at_guard(&h, &gate, send(request), change).await?;
            let case = format!("related={related} {name}: {reply}");
            assert_eq!(changed, StatusCode::OK, "{case}");
            if !related {
                assert_eq!(status, StatusCode::OK, "{case}");
                assert_eq!(reply["ok"], true, "{case}");
                continue;
            }
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}");
            assert_eq!(reply["error"]["details"]["read_first"], true, "{case}");
            let message = reply["error"]["message"].to_string();
            assert!(message.contains("board access changed"), "{case}");
        }
    }
    h.finish().await
}

#[test]
fn hosted_write_watch_is_broad_when_a_related_id_does_not_parse() {
    let request = json!({"method":"update_item","params":{"item":"granted#1","title":"T"}});
    let id = board_core::TaskId::new().to_string();
    let scoped = |card: Value, cleared: Value| {
        let reply = json!({"item": card, "cleared": cleared});
        board_http::test_support::write_watch_is_scoped(&request, &reply)
    };
    let valid = json!({"id": id, "parent_id": id, "project_id": null, "duplicate_of": {"id": id}});
    assert!(scoped(valid, json!({"project":{"id": id}})));
    for field in ["parent_id", "project_id"] {
        assert!(
            !scoped(json!({"id": id, field: "bad"}), Value::Null),
            "{field}"
        );
    }
    assert!(!scoped(
        json!({"id": id, "duplicate_of": {"id": 7}}),
        Value::Null
    ));
    for field in ["project", "parent"] {
        assert!(
            !scoped(json!({"id": id}), json!({field: {"id": "bad"}})),
            "{field}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_write_across_a_committed_rotation_reports_the_credential() -> TestResult {
    // The rotation commits before the reply's last check. Its outcome is
    // confirmed, or unknown.
    for unknown in [false, true] {
        let (h, gate, token) = start_hosted_guard().await?;
        let h = Arc::new(h);
        let (at_check, release_check) = gate.hold_next_credential_read();
        let create = json!({"method":"create_item","params":{"kind":"task","board":"granted","title":"Created"}});
        let mut call = {
            let (h, token) = (Arc::clone(&h), token.clone());
            tokio::spawn(async move { h.rpc_as(true, Some(&token), create).await })
        };
        let wait = Duration::from_secs(10);
        tokio::time::timeout(wait, at_check).await??;
        let (committed, release_commit) =
            board_daemon::test_support::hold_next_credential_commit(&h.board);
        if unknown {
            board_daemon::test_support::fail_next_revocation_read(&h.board);
        }
        let rotation = {
            let h = Arc::clone(&h);
            let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
            tokio::spawn(async move { h.rpc_as(false, None, rotate).await })
        };
        tokio::time::timeout(wait, committed).await??;
        let _ = release_check.send(());
        // The reply waits for the credential outcome.
        let early = tokio::time::timeout(Duration::from_millis(700), &mut call).await;
        assert!(
            early.is_err(),
            "unknown={unknown}: the reply left early: {early:?}"
        );
        let _ = release_commit.send(());
        let (status, reply) = tokio::time::timeout(wait, call).await???;
        rotation.await??;
        if unknown {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
            let message = reply["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("credential check"), "{message}");
        } else {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{reply}");
        }
        Arc::try_unwrap(h)
            .map_err(|_| "the harness has other owners")?
            .finish()
            .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_replies_check_visibility_at_release() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let as_reader = |request: Value| h.rpc_as(true, Some(&token), request);
    let meta = json!({"idempotency_key":"guarded-create"});
    let create = json!({"method":"create_item","params":{"kind":"task","board":"granted","title":"Keyed"},"meta":meta});
    let created = as_reader(create.clone()).await?.1;
    let sent = json!({"recipients":["event-reader"],"body":"guarded"});
    let ids = h.fixture_rpc("send_message", sent).await?["result"]["ids"].clone();
    let read = json!({"method":"read_messages","params":{"ids":ids}});
    let mut keyed_read = read.clone();
    keyed_read["meta"] = json!({"idempotency_key":"guarded-read"});
    let get_item = json!({"method":"get_item","params":{"item":"granted#1"}});
    let move_off = async || -> TestResult<Value> {
        let moved = json!({"kind":"task","board":"granted","title":"Moved"});
        let item = h.fixture_rpc("create_item", moved).await?["result"]["item"]["id"].clone();
        Ok(json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}}))
    };
    let delete_comment = async |body: &str| -> TestResult<Value> {
        let id = add_comment(&h, "granted#1", body).await?;
        Ok(json!({"method":"delete_comment","params":{"comment":id}}))
    };
    let cases = [
        (get_item.clone(), false),
        (json!({"method":"list_inbox","params":{}}), false),
        (create.clone(), true),
        (read.clone(), false),
        (keyed_read, true),
    ];
    for (request, keyed) in cases {
        for revoke in [true, false] {
            if keyed {
                assert_eq!(as_reader(request.clone()).await?.0, StatusCode::OK);
            }
            let change = if revoke {
                reader_grant("remove_member")
            } else if request == create {
                let item = &created["result"]["item"]["id"];
                json!({"method":"move_item_board","params":{"item":item,"to_board":"other"}})
            } else {
                move_off().await?
            };
            let reply = as_reader(request.clone());
            let ((status, reply), changed) = at_guard(&h, &gate, reply, change).await?;
            assert_eq!(changed, StatusCode::OK);
            let case = format!("{} revoke={revoke}: {reply}", request["method"]);
            let first_read = request["method"] == "read_messages" && !keyed;
            let (expected, code) = if keyed {
                (StatusCode::GONE, "snapshot_required")
            } else {
                (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
            };
            let error = &reply["error"];
            assert_eq!(status, expected, "{case}");
            assert_eq!(error["code"], code, "{case}");
            assert_eq!(error["retryable"], !keyed, "{case}");
            assert_eq!(error["details"]["reread_ids"] == true, first_read, "{case}");
            if revoke {
                h.fixture_admin(reader_grant("add_member")).await?;
            }
        }
    }
    let who = as_reader(json!({"method":"whoami","params":{}})).await?.1;
    let agents = json!([who["result"]["agent"]["id"]]);
    let presence = json!({"method":"get_presence","params":{"agents":agents}});
    let ((status, reply), _) = at_guard(&h, &gate, as_reader(presence), move_off().await?).await?;
    assert_eq!(status, StatusCode::OK, "a global presence read: {reply}");

    // The watch is taken before the dispatch: an access change while the
    // read runs makes it run again, with the store's answer.
    let (unrelated, held) = (move_off().await?, gate.hold_next_dispatched());
    let ((status, reply), _) =
        at_hold(&h, held, as_reader(get_item.clone()), unrelated, None).await?;
    assert_eq!(status, StatusCode::OK, "an unrelated move: {reply}");
    let (remove, held) = (reader_grant("remove_member"), gate.hold_next_dispatched());
    let ((status, reply), _) = at_hold(&h, held, as_reader(get_item.clone()), remove, None).await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "grant ended: {reply}");
    h.fixture_admin(reader_grant("add_member")).await?;

    // A first-run write with board data is withheld read-first, and runs once.
    let update = json!({"method":"update_item","params":{"item":"granted#1","title":"Once"}});
    let remove = reader_grant("remove_member");
    let ((status, reply), _) = at_guard(&h, &gate, as_reader(update), remove).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(reply["error"]["details"]["read_first"], true, "{reply}");
    h.fixture_admin(reader_grant("add_member")).await?;
    let item = h.fixture_ok(None, get_item.clone()).await?;
    assert_eq!(item["result"]["item"]["title"], "Once");

    // An error that names protected state becomes a data-free refusal.
    let owned = json!({"item":"granted#1","steal":false,"owner":"test-agent"});
    h.fixture_rpc("claim_item", owned).await?;
    let claim = json!({"method":"claim_item","params":{"item":"granted#1","steal":false}});
    let conflict = as_reader(claim.clone()).await?.1;
    assert_eq!(conflict["error"]["details"]["reason"], "already_owned");
    let root = add_comment(&h, "granted#1", "Root").await?;
    let params = json!({"item":"granted#1","body":"Reply","reply_to":root});
    let child = h.fixture_rpc("add_comment", params).await?;
    let id = &child["result"]["comment"]["id"];
    let thread = json!({"method":"list_thread","params":{"root":id}});
    let invalid = as_reader(thread.clone()).await?.1;
    assert!(invalid["error"]["message"].to_string().contains(&root));
    assert!(invalid["error"]["details"].is_null());
    for request in [claim, thread] {
        let remove = reader_grant("remove_member");
        let ((status, reply), _) = at_guard(&h, &gate, as_reader(request), remove).await?;
        assert_eq!(status, StatusCode::GONE, "{reply}");
        assert!(reply["error"]["details"].is_null(), "{reply}");
        assert!(!reply.to_string().contains(&root));
        h.fixture_admin(reader_grant("add_member")).await?;
    }

    // A keyed `mark_read` is watched from before its ledger read: its
    // replay goes out after a delete that rolls back.
    let mark =
        json!({"method":"mark_read","params":{"all":true},"meta":{"idempotency_key":"mark"}});
    assert_eq!(as_reader(mark.clone()).await?.0, StatusCode::OK);
    let delete = delete_comment("Mark").await?;
    board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
    let ((status, reply), _) = at_guard(&h, &gate, as_reader(mark), delete).await?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["replayed"], true);

    let replay = as_reader(create.clone()).await?.1;
    assert_eq!(replay["result"]["replayed"], true);
    let item = &created["result"]["item"]["id"];
    assert_eq!(&replay["result"]["item"]["id"], item);

    let delete = delete_comment("Reload").await?;
    let remove = reader_grant("remove_member");
    let changes = [remove, reader_grant("add_member"), delete];
    let (status, reply) = across_changes(&h, &gate, as_reader(create.clone()), changes).await?;
    assert_eq!(status, StatusCode::GONE, "{reply}");
    assert_eq!(reply["error"]["code"], "snapshot_required");

    let delete = delete_comment("Rolled back").await?;
    board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
    let reply = as_reader(get_item.clone());
    let ((status, reply), deleted) = at_guard(&h, &gate, reply, delete).await?;
    assert_eq!(deleted, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(status, StatusCode::OK, "rolled back: {reply}");

    let delete = delete_comment("Committed").await?;
    let withheld = gate.first_run_withheld_count();
    let ((status, reply), deleted) = at_guard(&h, &gate, as_reader(read.clone()), delete).await?;
    assert_eq!(deleted, StatusCode::OK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(reply["error"]["retryable"], true, "{reply}");
    assert_eq!(reply["error"]["details"]["reread_ids"], true, "{reply}");
    assert_eq!(gate.first_run_withheld_count(), withheld);
    let again = as_reader(read).await?.1;
    let messages = again["result"]["messages"].as_array().map(Vec::len);
    assert_eq!(messages, Some(1));

    let deleted = json!({"kind":"task","board":"granted","title":"Deleted"});
    let deleted = h.fixture_rpc("create_item", deleted).await?["result"]["item"]["id"].clone();
    let delete = json!({"method":"delete_item","params":{"item":deleted}});
    let hold = board_store_sqlite::test_support::hold_next_member_read(&h.sqlite);
    let writer = Some((hold, Duration::from_millis(200)));
    let reply = as_reader(get_item.clone());
    let ((status, reply), _) = at_hold(&h, gate.hold_next_guard(), reply, delete, writer).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    let message = reply["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("access changed"), "{reply}");

    for (request, keyed, expire) in [
        (get_item.clone(), false, false),
        (create, true, false),
        (get_item, false, true),
    ] {
        if expire {
            set_agent_expiry(&h, "event-reader", Some(1_500)).await?;
        }
        let hold = board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
        let writer = Some((hold, Duration::from_secs(6)));
        let (guard, remove) = (gate.hold_next_guard(), reader_grant("remove_member"));
        let ((status, reply), removed) =
            at_hold(&h, guard, as_reader(request), remove, writer).await?;
        assert_eq!(removed, StatusCode::OK);
        if expire {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "expiry: {reply}");
            break;
        }
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
        assert_eq!(reply["error"]["retryable"], !keyed, "{reply}");
        let message = reply["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("in time"), "no delete claimed: {reply}");
        h.fixture_admin(reader_grant("add_member")).await?;
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_read_retries_share_the_release_deadline() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let request = json!({"method":"get_item","params":{"item":"granted#1"}});
    let read = h.rpc_as(true, Some(&token), request);
    let held = gate.hold_next_dispatched();
    let delete = json!({"method":"delete_item","params":{"item":"granted#1"}});
    let hold = board_store_sqlite::test_support::hold_next_member_read(&h.sqlite);
    let writer = Some((hold, Duration::from_secs(6)));
    let ((status, reply), deleted) = at_hold(&h, held, read, delete, writer).await?;
    assert_eq!(deleted, StatusCode::OK);
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(reply["error"]["retryable"], true);
    h.finish().await
}

#[tokio::test]
async fn expired_hosted_read_skips_the_unread_lookup() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let _hold = gate.hold_next_dispatched();
    gate.fail_next_unread();
    let request = json!({"method":"get_item","params":{"item":"granted#1"}});
    let (status, _) = h.rpc_as(true, Some(&token), request).await?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let next = h.uds(get("/api/v1/hello")?).await?;
    assert_eq!(next.status(), StatusCode::OK);
    assert!(!next.headers().contains_key("x-board-unread"));
    h.finish().await
}

#[tokio::test]
async fn hosted_named_reads_ignore_unrelated_changes() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let item = h
        .fixture_rpc("get_item", json!({"item":"granted#1"}))
        .await?;
    let id = &item["result"]["item"]["id"];
    let comments = json!({"method":"list_comments","params":{"item":id}});
    let board = json!({"method":"get_board","params":{"board":"granted"}});
    let remove =
        json!({"method":"remove_member","params":{"board":"other","agent":"event-reader"}});
    let task = json!({"kind":"task","board":"granted","title":"Unrelated"});
    let other = h.fixture_rpc("create_item", task).await?;
    let moved = json!({"item":other["result"]["item"]["id"],"to_board":"other"});
    let change = json!({"method":"move_item_board","params":moved});
    for (request, change) in [(comments, change), (board, remove)] {
        let read = h.rpc_as(true, Some(&token), request);
        let ((status, reply), changed) = at_guard(&h, &gate, read, change).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    h.finish().await
}

#[tokio::test]
async fn hosted_grant_ends_during_the_rpc_and_wiki_store_reads() -> TestResult {
    use board_store_sqlite::test_support::{
        AuthAction, AuthContext, Authorization, on_every_reader,
    };
    let (h, _gate, token) = start_hosted_guard().await?;
    let info = h
        .fixture_rpc("get_board", json!({"board":"granted"}))
        .await?;
    let board = fixture_id(&info, "board")?;
    let create = wiki_write::create(&board, "page.md").body(Full::new(Bytes::from_static(b"a")))?;
    assert_eq!(h.uds(create).await?.status(), StatusCode::OK);
    let mut statuses = Vec::new();
    for (table, column) in [("items", "data"), ("wiki_pages", "markdown")] {
        let (reached, held) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let hold = Arc::new(std::sync::Mutex::new(Some((reached, resume))));
        on_every_reader(&h.sqlite, move |conn| {
            let probe = Arc::clone(&hold);
            conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name,
                    column_name,
                } = ctx.action
                    && (table_name, column_name) == (table, column)
                {
                    let pause = probe.lock().unwrap().take();
                    if let Some((reached, resume)) = pause {
                        let _ = reached.send(());
                        if resume.recv_timeout(Duration::from_secs(4)).is_err() {
                            return Authorization::Deny;
                        }
                    }
                }
                Authorization::Allow
            }))
            .map_err(|error| board_store::StoreError::Internal(error.to_string()))
        })
        .await?;
        let read = async {
            if table == "items" {
                let get = json!({"method":"get_item","params":{"item":"granted#1"}});
                return TestResult::Ok(h.rpc_as(true, Some(&token), get).await?.0);
            }
            let request = wiki_write::read(&board, "page.md")
                .header("Authorization", format!("Bearer {token}"))
                .body(Full::new(Bytes::new()))?;
            Ok(h.uds(request).await?.status())
        };
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(4), held).await??;
            h.fixture_admin(reader_grant("remove_member")).await?;
            release.send(())?;
            TestResult::Ok(())
        };
        let (reply, revoked) = tokio::join!(read, revoke);
        revoked?;
        statuses.push(reply?);
        h.fixture_admin(reader_grant("add_member")).await?;
    }
    assert_eq!(statuses, [StatusCode::NOT_FOUND; 2]);
    h.finish().await
}

#[tokio::test]
async fn hosted_wiki_reads_repeat_after_a_grant_ends() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let info = h
        .fixture_rpc("get_board", json!({"board":"granted"}))
        .await?;
    let board = fixture_id(&info, "board")?;
    let create = wiki_write::create(&board, "page.md").body(Full::new(Bytes::from_static(b"a")))?;
    assert_eq!(h.uds(create).await?.status(), StatusCode::OK);
    let read = wiki_write::read(&board, "page.md").body(Full::new(Bytes::new()))?;
    let list = get(&format!("/api/v1/wiki/pages?board={board}"))?;
    for mut request in [read, list] {
        let auth = format!("Bearer {token}").parse()?;
        request.headers_mut().insert("Authorization", auth);
        let held = gate.hold_next_dispatched();
        let remove = reader_grant("remove_member");
        let (reply, changed) = at_hold(&h, held, h.uds(request), remove, None).await?;
        assert_eq!(changed, StatusCode::OK);
        assert_eq!(reply.status(), StatusCode::NOT_FOUND);
        h.fixture_admin(reader_grant("add_member")).await?;
    }
    h.finish().await
}

async fn at_rotation<T>(
    h: &Harness,
    (held, release): ReplyHold,
    reply: impl std::future::Future<Output = TestResult<T>>,
    pause: u64,
    refuse: bool,
) -> TestResult<T> {
    let wait = Duration::from_secs(10);
    let steps = async {
        tokio::time::timeout(wait, held).await??;
        if refuse {
            board_daemon::test_support::refuse_next_credential_change(&h.board);
        }
        let (pending, change) = board_daemon::test_support::hold_next_credential_change(&h.board);
        let decide = async {
            tokio::time::timeout(wait, pending).await??;
            let _ = release.send(());
            tokio::time::sleep(Duration::from_millis(pause)).await;
            drop(change);
            TestResult::Ok(())
        };
        let rotate = json!({"method":"rotate_agent_token","params":{"agent":"event-reader"}});
        let (rotated, decided) = tokio::join!(h.rpc_as(false, None, rotate), decide);
        assert_eq!(rotated?.0 == StatusCode::OK, !refuse, "the rotation");
        decided
    };
    let (reply, rotated) = tokio::join!(reply, steps);
    rotated?;
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_keyed_replay_across_three_rolled_back_deletes() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let comment = add_comment(&h, "granted#1", "Keep").await?;
    let delete = json!({"method":"delete_comment","params":{"comment":comment}});
    let mark =
        json!({"method":"mark_read","params":{"all":true},"meta":{"idempotency_key":"keep"}});
    let send = || h.rpc_as(true, Some(&token), mark.clone());
    let (status, expected) = send().await?;
    assert_eq!(status, StatusCode::OK);
    let (held, mut release) = gate.hold_next_dispatched();
    let changes = async {
        held.await?;
        let mut at_guard = false;
        for attempt in 1..=3 {
            board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
            assert_eq!(
                h.rpc(delete.clone()).await?.0,
                StatusCode::SERVICE_UNAVAILABLE
            );
            if !at_guard && attempt < 3 {
                let (dispatch, resume) = gate.hold_next_dispatched();
                let (guard, finish) = gate.hold_next_guard();
                drop(release);
                release = tokio::select! {
                    ready = dispatch => { ready?; resume },
                    ready = guard => { ready?; at_guard = true; finish },
                };
            }
        }
        drop(release);
        TestResult::Ok(())
    };
    let (replay, changed) = tokio::join!(
        send(),
        tokio::time::timeout(Duration::from_secs(5), changes)
    );
    changed??;
    let (status, reply) = replay?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["result"]["replayed"], true);
    assert_eq!(reply["result"]["cursor"], expected["result"]["cursor"]);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_replies_wait_for_a_credential_decision() -> TestResult {
    let (h, gate, token) = start_hosted_guard().await?;
    let get_item = json!({"method":"get_item","params":{"item":"granted#1"}});
    let sent = json!({"recipients":["event-reader"],"body":"lock"});
    let ids = h.fixture_rpc("send_message", sent).await?["result"]["ids"].clone();
    let read = json!({"method":"read_messages","params":{"ids":ids}});
    let mark =
        json!({"method":"mark_read","params":{"all":true},"meta":{"idempotency_key":"lock"}});
    let send = |request| h.rpc_as(true, Some(&token), request);
    assert_eq!(send(mark.clone()).await?.0, StatusCode::OK);
    let mut hold = gate.hold_next_dispatched();
    let exhaust = async {
        for run in 1..=3 {
            let (held, release) = hold;
            tokio::time::timeout(Duration::from_secs(10), held).await??;
            board_store_sqlite::test_support::advance_redaction_generation(&h.sqlite);
            if run == 3 {
                tokio::time::sleep(Duration::from_millis(5100)).await;
                break;
            }
            hold = gate.hold_next_dispatched();
            drop(release);
        }
        TestResult::Ok(())
    };
    let (replay, ended) = tokio::join!(send(mark.clone()), exhaust);
    ended?;
    let error = &replay?.1["error"];
    assert_eq!(error["details"]["read_first"], true);
    assert!(error["message"].to_string().contains("in time"));
    let busy = StatusCode::SERVICE_UNAVAILABLE;
    for (request, early, pause, expected) in [
        (mark, true, 6_000, busy),
        (get_item.clone(), true, 300, StatusCode::OK),
        (get_item.clone(), false, 300, StatusCode::OK),
        (get_item.clone(), false, 6_000, busy),
        (read, false, 6_000, busy),
        (get_item, false, 300, StatusCode::UNAUTHORIZED),
    ] {
        let held = if early {
            gate.hold_next_reply()
        } else {
            gate.hold_next_guard()
        };
        let refuse = expected != StatusCode::UNAUTHORIZED;
        let reread = request["method"] == "read_messages";
        let (status, reply) = at_rotation(&h, held, send(request), pause, refuse).await?;
        assert_eq!(status, expected, "pause={pause} refuse={refuse}: {reply}");
        let error = &reply["error"];
        assert_eq!(error["details"]["reread_ids"] == true, reread, "{reply}");
        if early && expected == busy {
            assert_eq!(error["retryable"], false);
            assert_eq!(error["details"]["read_first"], true);
        }
    }
    h.finish().await
}

/// A release decision whose final check sees a delete answers a confirmed
/// refusal first, then read-first for a keyed replay, then a pending
/// credential change before the delete of a read.
#[tokio::test]
async fn release_answers_put_a_pending_change_before_a_read_redaction() -> TestResult {
    use board_protocol::ApiError;
    use board_store::Store as _;
    let lock = board_daemon::CredentialLock::default();
    assert!(board_http::test_support::reply_holds_decision(&lock));
    assert!(lock.try_decide().is_some());
    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let expired = Some(ApiError::unauthorized("the agent credential expired"));
    let pending = Some(ApiError::credential_change_pending());
    let gone = Some(board_daemon::board::stored_result_gone());
    for (replay, refused, expected) in [
        (false, None, &pending),
        (true, None, &gone),
        (false, expired.clone(), &expired),
        (true, expired.clone(), &expired),
    ] {
        let noted = store.redaction_generation().finished;
        let calls = std::sync::atomic::AtomicU32::new(0);
        // The delete commits at the first credential read; a refusal shows
        // from the second read on.
        let credential = || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                board_store_sqlite::test_support::advance_redaction_generation(&store);
                return (None, pending.clone());
            }
            (refused.clone(), pending.clone())
        };
        let answer = board_http::test_support::release_answer(&store, noted, replay, credential);
        let answer = answer.await.err();
        assert_eq!(answer.as_ref(), expected.as_ref(), "replay={replay}");
    }
    store.close().await?;
    Ok(())
}

/// The lock is free and the deadline has passed when the release decision
/// takes the credential lock after a watch ended: the deadline answers.
#[tokio::test]
async fn release_answers_the_deadline_when_the_lock_and_the_deadline_are_ready() -> TestResult {
    use board_protocol::ApiError;
    let lock = board_daemon::CredentialLock::default();
    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let watch = board_store::ReadWatch::default();
    let marked = watch.begin_end();
    watch.finish_end(marked, true, &[None]);
    let within = Duration::from_millis(400);
    let started = std::time::Instant::now();
    let calls = std::sync::atomic::AtomicU32::new(0);
    // The first credential read finds a change pending. The clock passes the
    // deadline during it, and the change has ended at the next read.
    let credential = || {
        if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            std::thread::sleep(
                within.saturating_sub(started.elapsed()) + Duration::from_millis(50),
            );
            return (None, Some(ApiError::credential_change_pending()));
        }
        (None, None)
    };
    let answer = board_http::test_support::release_with_lock(
        &store, &watch, &lock, within, true, credential,
    )
    .await;
    let error = answer.err().ok_or("the reply was released")?;
    assert!(error.message.contains("not released in time"), "{error:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_download_release_checks_visibility_within_its_deadline() -> TestResult {
    use tower::ServiceExt as _;
    let (h, gate, token) = start_hosted_guard().await?;
    let bytes = Bytes::from(vec![b'x'; 256 * 1024]);
    let length = Some(u64::try_from(bytes.len())?);
    let upload = upload_request("granted#1", "d.txt", "text/plain", length, Full::new(bytes))?;
    let uploaded: Value =
        serde_json::from_slice(&h.uds(upload).await?.into_body().collect().await?.to_bytes())?;
    let attachment = &uploaded["result"]["attachment"];
    let id = attachment["id"].as_str().ok_or("missing attachment id")?;
    let path = format!("/api/v1/attachments/{id}/content");
    board_store_sqlite::test_support::fail_next_revoking_commit(&h.sqlite);
    let local = h.uds_without_auth(get(&path)?);
    let delete = json!({"method":"delete_item","params":{"item":"granted#1"}});
    let (local, deleted) = at_hold(&h, gate.hold_next_row(), local, delete, None).await?;
    assert_eq!(deleted, StatusCode::SERVICE_UNAVAILABLE);
    let headers_ok = local.status() == StatusCode::OK;
    let sent = local.into_body().collect().await?.to_bytes().len();
    assert!(!headers_ok || sent == 256 * 1024, "body of {sent} bytes");
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    h.create_fixture_board("hidden").await?;
    let item = &attachment["item_id"];
    let move_to =
        |board| json!({"method":"move_item_board","params":{"item":item,"to_board":board}});
    for changes in [
        [reader_grant("remove_member"), reader_grant("add_member")],
        [move_to("hidden"), move_to("granted")],
    ] {
        let response = across_changes(&h, &gate, h.tcp(&path, &auth), changes).await?;
        assert_eq!(response.status(), StatusCode::GONE);
    }
    // A keyed upload replay is checked against the grant at release.
    let upload = || {
        let body = Full::new(Bytes::from_static(b"r"));
        let mut request = upload_request("granted#1", "r.txt", "text/plain", Some(1), body)?;
        let headers = request.headers_mut();
        headers.insert("Authorization", bearer.parse()?);
        headers.insert("X-Board-Idempotency-Key", "upload".parse()?);
        TestResult::Ok(request)
    };
    assert_eq!(h.uds(upload()?).await?.status(), StatusCode::OK);
    let board = attachment["board_id"].as_str().ok_or("board")?;
    let wiki = wiki_write::create(board, "page.md")
        .header("Authorization", &bearer)
        .header("X-Board-Idempotency-Key", "wiki")
        .body(Full::new(Bytes::from_static(b"page")))?;
    assert_eq!(h.uds(wiki.clone()).await?.status(), StatusCode::OK);
    let mut download = get(&path)?;
    download
        .headers_mut()
        .insert("Authorization", bearer.parse()?);
    let router = board_http::router(Arc::clone(&h.board), board_http::Transport::Unix);
    let response = router.oneshot(download.clone()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let reader = h.board.authenticate(&token).await.map_err(|_| "auth")?;
    let lock = reader.credential;
    let held = lock.try_decide().ok_or("busy before first frame")?;
    let mut frame = body.frame();
    let wait = Duration::from_millis(200);
    assert!(tokio::time::timeout(wait, &mut frame).await.is_err());
    let next = lock.decide(Duration::from_secs(2));
    tokio::pin!(next);
    assert!(futures::poll!(&mut next).is_pending());
    drop(held);
    let (first, queued) = tokio::join!(frame, next);
    drop(queued.ok_or("second decision timed out")?);
    let first = first.ok_or("missing frame")??;
    let bytes = first.into_data().map_err(|_| "data")?;
    let rest = body.collect().await?.to_bytes();
    assert_eq!(bytes.len() + rest.len(), 256 * 1024);
    for request in [upload()?, download, wiki] {
        let held = gate.hold_next_reply();
        let response = at_rotation(&h, held, h.uds(request), 300, true).await?;
        assert_eq!(response.status(), StatusCode::OK);
    }
    let remove = reader_grant("remove_member");
    let (replayed, _) = at_guard(&h, &gate, h.uds(upload()?), remove).await?;
    assert_eq!(replayed.status(), StatusCode::GONE, "upload replay");
    h.fixture_admin(reader_grant("add_member")).await?;
    let read = gate.hold_next_credential_read();
    let remove = reader_grant("remove_member");
    let (response, _) = at_hold(&h, read, h.tcp(&path, &auth), remove, None).await?;
    assert_eq!(response.status(), StatusCode::GONE);
    let reply: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(reply["error"]["code"], "snapshot_required");
    h.fixture_admin(reader_grant("add_member")).await?;

    let late = async {
        tokio::time::sleep(Duration::from_secs(6)).await;
        TestResult::Ok(())
    };
    let remove = reader_grant("remove_member");
    let (first, total) = download_across_pending(&h, &gate, &path, &token, remove, late).await?;
    assert_eq!(first, total, "a chunk went out past its decision deadline");
    set_agent_expiry(&h, "event-reader", Some(1_500)).await?;
    let hold = board_store_sqlite::test_support::hold_next_revoking_commit(&h.sqlite);
    let (row, remove) = (gate.hold_next_row(), reader_grant("remove_member"));
    let late = Some((hold, Duration::from_secs(6)));
    let (expired, _) = at_hold(&h, row, h.tcp(&path, &auth), remove, late).await?;
    assert_eq!(expired.status(), StatusCode::UNAUTHORIZED, "grant wait");
    set_agent_expiry(&h, "event-reader", None).await?;
    h.fixture_admin(reader_grant("add_member")).await?;
    // A chunk waits for a pending credential change alone: a refused one
    // lets the download go on, a committed one ends it.
    for refuse in [true, false] {
        let held = gate.hold_next_body_read();
        let response = at_rotation(&h, held, h.tcp(&path, &auth), 300, refuse).await?;
        let sent = body_len(&mut response.into_body(), Duration::from_secs(10)).await?;
        assert_eq!(sent == 256 * 1024, refuse, "refuse={refuse}: {sent} bytes");
    }
    let agent = "downloader";
    let (_, token) = h.fixture_agent(agent).await?;
    h.fixture_membership("add_member", "granted", agent).await?;
    let bearer = format!("Bearer {token}");
    let auth = [("Authorization", bearer.as_str())];
    let (held, release) = gate.hold_next_guard();
    let end = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        h.fixture_membership("remove_member", "granted", agent)
            .await?;
        let rotate = json!({"method":"rotate_agent_token","params":{"agent":agent}});
        h.fixture_admin(rotate).await?;
        drop(release);
        TestResult::Ok(())
    };
    let (reply, ended) = tokio::join!(h.tcp(&path, &auth), end);
    ended?;
    assert_eq!(reply?.status(), StatusCode::UNAUTHORIZED);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_hosted_reply_leaves_through_its_release_check() -> TestResult {
    use board_protocol::wiki::{PATH_WIKI_PAGES, PATH_WIKI_READ, PATH_WIKI_WRITE};
    use board_protocol::{
        PATH_ATTACHMENT_CONTENT, PATH_ATTACHMENTS, PATH_HELLO, PATH_MCP, PATH_RPC,
    };
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let gated = Some(Arc::clone(&gate));
    let limit = Some(1 << 20);
    let h = Harness::start_gated(limit, None, "127.0.0.1:0", McpMode::Events, gated, true).await?;
    let token = event_test_boards(&h, &["granted"]).await?;
    event_test_write(&h, "granted").await?;
    let data = Full::new(Bytes::from_static(b"x"));
    let upload = upload_request("granted#1", "test.txt", "text/plain", Some(1), data.clone())?;
    let uploaded = h.uds(upload.clone()).await?.into_body().collect().await?;
    let info: Value = serde_json::from_slice(&uploaded.to_bytes())?;
    let id = fixture_id(&info, "attachment")?;
    let board = info["result"]["attachment"]["board_id"]
        .as_str()
        .ok_or("board")?;
    let page = wiki_write::create(board, "a.md").body(data.clone())?;
    assert_eq!(h.uds(page).await?.status(), StatusCode::OK);
    let rpc = json!({"method":"get_board","params":{"board":board}});
    let routes = board_http::test_support::route_paths();
    for (path, _) in routes.into_iter().filter(|(_, sse)| !sse) {
        for unchecked in [false, true] {
            let name = if unchecked { "c.md" } else { "b.md" };
            let mut request = match path {
                PATH_HELLO => get(path)?,
                PATH_MCP => Request::post(path)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json, text/event-stream")
                    .header("MCP-Protocol-Version", "2025-11-25")
                    .body(Full::new(Bytes::from(serde_json::to_vec(&mcp_list(1))?)))?,
                PATH_RPC => Request::post(path)
                    .header("Content-Type", "application/json")
                    .body(Full::new(Bytes::from(serde_json::to_vec(&rpc)?)))?,
                PATH_WIKI_WRITE => wiki_write::create(board, name).body(data.clone())?,
                PATH_WIKI_READ => wiki_write::read(board, "a.md").body(Full::default())?,
                PATH_WIKI_PAGES => get(&format!("{path}?board={board}"))?,
                PATH_ATTACHMENTS => upload.clone(),
                PATH_ATTACHMENT_CONTENT => download_request(&id)?,
                _ => return Err(format!("untested route {path}").into()),
            };
            let headers = request.headers_mut();
            headers.insert("Host", h.address.to_string().parse()?);
            headers.insert("Authorization", format!("Bearer {token}").parse()?);
            if unchecked {
                gate.drop_next_check();
            }
            let reply = send(TcpStream::connect(h.address).await?, request).await?;
            let status = reply.status();
            let body = reply.into_body().collect().await?.to_bytes();
            if unchecked {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}");
                let error = board_protocol::ApiError::internal("the reply has no release check");
                let expected = json!({"ok":false,"error":error});
                assert_eq!(serde_json::from_slice::<Value>(&body)?, expected, "{path}");
            } else {
                assert_eq!(status, StatusCode::OK, "{path}");
                if path == PATH_ATTACHMENT_CONTENT {
                    assert_eq!(body, "x");
                    continue;
                }
                let value: Value = serde_json::from_slice(&body)?;
                let result = &value["result"];
                match path {
                    PATH_HELLO => assert_eq!(value["protocol"], 4),
                    PATH_MCP => assert!(
                        result["tools"]
                            .as_array()
                            .is_some_and(|tools| !tools.is_empty())
                    ),
                    PATH_RPC => assert_eq!(result["board"]["id"], board),
                    PATH_WIKI_WRITE => assert_eq!(result["revision"], 1),
                    PATH_WIKI_READ => assert_eq!(result["markdown"], "x"),
                    PATH_WIKI_PAGES => assert_eq!(result["items"][0]["path"], "a.md"),
                    PATH_ATTACHMENTS => assert_eq!(result["attachment"]["board_id"], board),
                    _ => return Err(format!("unchecked result {path}").into()),
                }
            }
        }
    }
    h.finish().await
}

async fn assert_hidden_query_references(h: &Harness, token: &str) -> TestResult {
    let bad_query =
        |method, params| h.expect_rpc(Some(token), StatusCode::BAD_REQUEST, method, params);
    for (field, kind, missing) in [
        (
            "parent",
            "task",
            board_core::ItemId::from(board_core::TaskId::new()),
        ),
        (
            "project",
            "project",
            board_core::ItemId::from(board_core::ProjectId::new()),
        ),
    ] {
        let params = json!({"kind":kind,"board":"a-private","title":"Hidden reference"});
        let created = h.fixture_rpc("create_item", params).await?;
        let item_id = &created["result"]["item"]["id"];
        let forbidden = item_id.as_str().ok_or("missing item id")?;
        let missing = missing.to_string();
        for key in [forbidden, missing.as_str()] {
            let list = json!({"board":"z-shared","kind":"task",(field):key});
            let reply = h
                .expect_rpc(Some(token), StatusCode::NOT_FOUND, "list_items", list)
                .await?;
            assert_eq!(reply["error"]["code"], "not_found");
            assert_eq!(reply["error"]["message"], "item not found");
            assert!(reply["error"]["details"].is_null());
            let filter = format!("{field}:{key}");
            let mut query = json!({"all_boards":true,"kind":"task","filter":filter});
            let details = json!({"field":field,"value":key});
            let reply = bad_query("query_items", query.clone()).await?;
            assert_eq!(reply["error"]["details"], details);
            assert_eq!(
                reply["error"]["message"],
                format!("No item named \"{key}\" in the scope.")
            );
            query["property"] = json!(field);
            let reply = bad_query("facet_counts", query).await?;
            assert_eq!(reply["error"]["details"], details);
            let group =
                json!({"all_boards":true,"kind":"task","filter":"","group_by":field,"group":key});
            let reply = bad_query("query_items", group).await?;
            assert_eq!(reply["error"]["details"], json!({"group":key}));
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_direct_item_detail_hides_links_to_ungranted_boards() -> TestResult {
    for scoped in [false, true] {
        let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, scoped).await?;
        let setup = |method, params| h.expect_rpc(None, StatusCode::OK, method, params);
        let reader = setup("register_agent", json!({"name":"link-reader"})).await?;
        let token = reader["result"]["token"]
            .as_str()
            .ok_or("missing reader token")?;
        let read = |method, params| h.expect_rpc(Some(token), StatusCode::OK, method, params);
        let agent = &reader["result"]["agent"]["id"];
        for slug in ["links-home", "links-shared", "links-private"] {
            h.create_fixture_board(slug).await?;
            if slug != "links-private" {
                setup("add_member", json!({"board":slug,"agent":agent})).await?;
            }
            for suffix in ["first", "second"] {
                let params = json!({"kind":"task","board":slug,"title":format!("{slug} {suffix}")});
                h.fixture_rpc("create_item", params).await?;
            }
        }
        let item = "links-home#1";
        let deps = json!({"item":item,"add_dependencies":["links-home#2","links-shared#1","links-private#1"]});
        h.fixture_rpc("update_item", deps).await?;
        for slug in ["links-home", "links-shared", "links-private"] {
            let other = format!("{slug}#2");
            h.fixture_rpc("relate_items", json!({"a":item,"b":other}))
                .await?;
            if slug != "links-home" {
                let patch = json!({"item":other,"add_dependencies":[item]});
                h.fixture_rpc("update_item", patch).await?;
            }
        }
        let duplicate = json!({"item":item,"of":"links-private#1"});
        h.fixture_rpc("mark_duplicate", duplicate).await?;
        let extra = json!({"item":"links-home#2","add_dependencies":["links-private#1"]});
        h.fixture_rpc("update_item", extra).await?;
        let reply = read("get_item", json!({"item":item})).await?;
        let detail = &reply["result"]["item"];
        assert_eq!(detail["duplicate_of"].is_null(), scoped);
        assert_eq!(detail["relations"]["duplicate_of"].is_null(), scoped);
        assert_eq!(detail["dep_count"], if scoped { 2 } else { 3 });
        assert_eq!(detail["open_deps"], if scoped { 2 } else { 3 });
        let board = json!({"board":"links-home","kind":"task"});
        let flat = json!({"boards":["links-home"],"kind":"task","filter":""});
        let grouped = json!({"all_boards":true,"kind":"task","filter":"","group_by":"board"});
        for (method, params, groups) in [
            ("list_items", board.clone(), None),
            ("get_board_view", board, Some("columns")),
            ("query_items", flat, None),
            ("query_items", grouped, Some("groups")),
        ] {
            let reply = read(method, params).await?;
            let result = &reply["result"];
            let sources = match groups {
                Some(groups) => result[groups]
                    .as_array()
                    .ok_or("missing groups")?
                    .as_slice(),
                None => std::slice::from_ref(result),
            };
            let card = sources
                .iter()
                .filter_map(|source| source["items"].as_array())
                .flatten()
                .find(|card| card["id"] == detail["id"])
                .ok_or("missing linked card")?;
            for field in ["duplicate_of", "dep_count", "open_deps"] {
                assert_eq!(card[field], detail[field], "{method}: {field}");
            }
            let other = sources
                .iter()
                .filter_map(|source| source["items"].as_array())
                .flatten()
                .find(|card| card["title"] == "links-home second")
                .ok_or("missing second linked card")?;
            for field in ["dep_count", "open_deps"] {
                assert_eq!(
                    other[field],
                    json!((!scoped).then_some(1)),
                    "{method}: {field}"
                );
            }
        }
        for (links, suffix, home) in [
            (&detail["relations"]["related"], "second", true),
            (&detail["dependencies"], "first", true),
            (&detail["dependents"], "second", false),
        ] {
            let links = links.as_array().ok_or("missing links")?;
            for (slug, expected) in [
                ("links-home", home),
                ("links-shared", true),
                ("links-private", !scoped),
            ] {
                let suffix = if slug == "links-home" {
                    "second"
                } else {
                    suffix
                };
                let title = format!("{slug} {suffix}");
                assert_eq!(links.iter().any(|link| link["title"] == title), expected);
            }
        }
        let local =
            json!({"method":"get_item","params":{"item":item},"meta":{"on_behalf_of":agent}});
        let (status, reply) = h.rpc_as(false, None, local).await?;
        if scoped {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(reply["result"]["item"]["dep_count"], 3);
            assert_eq!(reply["result"]["item"]["open_deps"], 3);
            assert!(reply["result"]["item"]["duplicate_of"].is_object());
        } else {
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        h.finish().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn member_filtered_board_list_and_local_admin_move_refusal() -> TestResult {
    let h = Harness::start().await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"member-source"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");

    let (status, registered) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"member-outsider"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "register_agent failed");
    let other_token = registered["result"]["token"]
        .as_str()
        .ok_or("registration omitted agent token")?;
    let (status, _) = h
        .rpc_as(
            false,
            Some(other_token),
            json!({"method":"create_board","params":{"slug":"member-target"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");

    let (status, filtered) = h
        .rpc(json!({"method":"list_boards","params":{"member":true}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "list_boards failed");
    assert_eq!(
        filtered["result"]["items"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(filtered["result"]["items"][0]["slug"], "member-source");

    let (status, created) = h
        .rpc(json!({
            "method":"create_item",
            "params":{"kind":"task","board":"member-source","title":"local admin must not move"}
        }))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let item = created["result"]["item"]["id"]
        .as_str()
        .ok_or("create response omitted item id")?;
    let move_item = json!({
        "method":"move_item",
        "params":{"item":item,"to":{"status":"Backlog","position":"bottom"}}
    });
    let move_item_board = json!({
        "method":"move_item_board",
        "params":{"item":item,"to_board":"member-target"}
    });
    let (same_board_status, same_board_error) = h.rpc_as(false, None, move_item).await?;
    let (cross_board_status, cross_board_error) = h.rpc_as(false, None, move_item_board).await?;
    assert_eq!(
        same_board_status,
        StatusCode::UNAUTHORIZED,
        "move_item was not refused"
    );
    assert_eq!(
        cross_board_status, same_board_status,
        "move_item_board is not refused like move_item"
    );
    assert_eq!(same_board_error["error"]["code"], "unauthorized");
    assert_eq!(cross_board_error["error"]["code"], "unauthorized");
    assert_eq!(
        cross_board_error["error"]["message"],
        same_board_error["error"]["message"]
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_access_matrix_on_both_listeners() -> TestResult {
    let h = Harness::start().await?;
    let (_,registered)=h.rpc_as(false,None,json!({"method":"register_agent","params":{"name":"second","kind":"human","harness":"codex","harness_ref":"session"}})).await?;
    let second = registered["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    let (status, board) = h
        .rpc(json!({"method":"create_board","params":{"slug":"roles-access"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let (status, _) = h
        .rpc_as(
            false,
            Some(second),
            json!({"method":"join_board","params":{"board":"roles-access"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "join_board failed");
    let (status, denied) = h
        .rpc_as(
            false,
            Some(second),
            json!({"method":"delete_status","params":{"board":"roles-access","kind":"task","status":"Backlog"}}),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "delete_status was not refused"
    );
    assert_eq!(denied["error"]["details"]["reason"], "admin_required");
    assert_eq!(
        denied["error"]["details"]["board"],
        board["result"]["board"]["id"]
    );
    let anonymous_stream = send(
        UnixStream::connect(&h.socket).await?,
        get("/api/v1/events")?,
    )
    .await?;
    assert_eq!(anonymous_stream.status(), StatusCode::UNAUTHORIZED);
    let mut identities = vec![None, Some(h.token.as_str()), Some(second)];
    for tcp in [false, true] {
        for token in &identities {
            let admin = token.is_none() && !tcp;
            let authenticated = token.is_some();
            for (request, allowed) in [
                (
                    json!({"method":"daemon_status","params":{}}),
                    admin || authenticated,
                ),
                (
                    json!({"method":"get_agent","params":{"agent":"@second"}}),
                    admin || authenticated,
                ),
                (
                    json!({"method":"list_agents","params":{}}),
                    admin || authenticated,
                ),
                (json!({"method":"whoami","params":{}}), authenticated),
                (json!({"method":"list_boards","params":{}}), authenticated),
                (
                    json!({"method":"create_board","params":{"slug":format!("matrix-{}-{}",u8::from(tcp),if token==&Some(h.token.as_str()) {"one"} else {"two"})}}),
                    authenticated,
                ),
                (
                    json!({"method":"update_agent","params":{"agent":"second","display_name":"Second"}}),
                    admin || token == &Some(second),
                ),
                (
                    json!({"method":"update_agent","params":{"agent":"second","harness":"fleet"}}),
                    admin,
                ),
                (
                    json!({"method":"update_agent","params":{"agent":"second","harness_ref":null}}),
                    admin || token == &Some(second),
                ),
                (
                    json!({"method":"update_agent","params":{"agent":"second","delivery_prefs":{"digest_secs":1800}}}),
                    admin || token == &Some(second),
                ),
            ] {
                let (status, _) = h.rpc_as(tcp, *token, request.clone()).await?;
                let expected = if allowed {
                    StatusCode::OK
                } else if authenticated {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                };
                assert_eq!(
                    status,
                    expected,
                    "tcp={tcp} method={} authenticated={authenticated} delivery_prefs={}",
                    request["method"],
                    request["params"].get("delivery_prefs").is_some()
                );
            }
            let (status,_)=h.rpc_as(tcp,*token,json!({"method":"register_agent","params":{"name":if tcp {"tcp-register"} else {"uds-register"}}})).await?;
            assert_eq!(
                status,
                if admin {
                    StatusCode::OK
                } else if authenticated {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                },
                "register_agent failed"
            );
            for method in ["rotate_agent_token", "disable_agent"] {
                if authenticated {
                    // Use the other agent so the matrix does not revoke its fixtures.
                    let target = if token == &Some(second) {
                        "test-agent"
                    } else {
                        "second"
                    };
                    let (status, _) = h
                        .rpc_as(
                            tcp,
                            *token,
                            json!({"method":method,"params":{"agent":target}}),
                        )
                        .await?;
                    assert_eq!(status, StatusCode::FORBIDDEN, "{method} was not refused");
                } else if tcp {
                    assert_eq!(
                        h.rpc_as(
                            tcp,
                            None,
                            json!({"method":method,"params":{"agent":"second"}})
                        )
                        .await?
                        .0,
                        StatusCode::UNAUTHORIZED
                    );
                }
            }
        }
        for invalid in ["unknown-token", ""] {
            assert_eq!(
                h.rpc_as(
                    tcp,
                    Some(invalid),
                    json!({"method":"list_agents","params":{}})
                )
                .await?
                .0,
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                h.rpc_as(
                    tcp,
                    Some(invalid),
                    json!({"method":"register_agent","params":{"name":"bad"}})
                )
                .await?
                .0,
                StatusCode::UNAUTHORIZED
            );
        }
    }
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({
                "method":"update_agent",
                "params":{
                    "agent":"second",
                    "delivery_channels":[
                        {"kind":"fleet","session":"ses_current"},
                        {"kind":"exec","argv":["/bin/echo","notice"]}
                    ]
                }
            }),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "update_agent failed");
    for (tcp, replacement) in [(false, "self-session-uds"), (true, "self-session-tcp")] {
        let (status, result) = h
            .rpc_as(
                tcp,
                Some(second),
                json!({"method":"update_agent","params":{"harness_ref":replacement}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "update_agent failed");
        assert_eq!(result["result"]["agent"]["harness_ref"], replacement);
    }
    let (status, channels) = h
        .rpc_as(
            false,
            None,
            json!({
                "method":"update_agent",
                "params":{
                    "agent":"second",
                    "delivery_channels":[
                        {"kind":"fleet","session":"ses_current"},
                        {"kind":"exec","argv":["/bin/echo","{session}"]}
                    ]
                }
            }),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "update_agent failed");
    let fleet_channel = channels["result"]["agent"]["delivery_channels"]
        .as_array()
        .and_then(|channels| channels.iter().find(|channel| channel["kind"] == "fleet"))
        .and_then(|channel| channel["id"].as_str())
        .ok_or("fleet channel missing")?
        .to_owned();
    let (status, blocked) = h
        .rpc_as(
            false,
            Some(second),
            json!({"method":"update_agent","params":{"harness_ref":"blocked-session"}}),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "update_agent was not refused"
    );
    assert_eq!(blocked["error"]["details"]["reason"], "admin_required");
    let (status, blocked) = h
        .rpc_as(
            false,
            Some(second),
            json!({
                "method":"update_agent",
                "params":{
                    "delivery_channels":[{"kind":"exec","argv":["/bin/echo"]}]
                }
            }),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "update_agent was not refused"
    );
    assert_eq!(blocked["error"]["details"]["reason"], "admin_required");

    for (tcp, session) in [(false, "ses_repoint_uds"), (true, "ses_repoint_tcp")] {
        let (status, result) = h
            .rpc_as(
                tcp,
                Some(second),
                json!({
                    "method":"repoint_fleet_channel",
                    "params":{"channel":fleet_channel,"session":session}
                }),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "repoint_fleet_channel failed");
        let channels = result["result"]["agent"]["delivery_channels"]
            .as_array()
            .ok_or("delivery channels missing")?;
        let repointed = channels
            .iter()
            .find(|channel| channel["id"] == fleet_channel)
            .ok_or("repointed channel missing")?;
        assert_eq!(repointed["pending_session"], session);
        assert_eq!(repointed["session"], "ses_current");
    }
    let (status, blocked) = h
        .rpc_as(
            false,
            Some(second),
            json!({
                "method":"repoint_fleet_channel",
                "params":{
                    "agent":"test-agent",
                    "channel":fleet_channel,
                    "session":"ses_other_agent"
                }
            }),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "repoint_fleet_channel was not refused"
    );
    assert_eq!(blocked["error"]["details"]["reason"], "admin_required");
    identities.clear();
    for method in ["register_agent", "rotate_agent_token"] {
        let params = if method == "register_agent" {
            json!({"name":"no-ledger"})
        } else {
            json!({"agent":"second"})
        };
        let(status,_)=h.rpc_as(false,None,json!({"method":method,"params":params,"meta":{"idempotency_key":"never-store-token"}})).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{method} was not refused");
    }
    let (status, _) = h
        .rpc_as(
            true,
            Some(&h.token),
            json!({"method":"shutdown","params":{}}),
        )
        .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "shutdown was not refused");
    h.finish().await
}

/// How long after an agent's `expires_at` its stream may take to close: the
/// sweep's wakeup, the revocation and the stream teardown.
const EXPIRY_CLOSE_MARGIN: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credential_revocation_closes_streams_and_preserves_attribution() -> TestResult {
    let h = Harness::start_with_presence_window(Duration::from_millis(200)).await?;
    let (_, created) = h
        .rpc(json!({"method":"create_board","params":{"slug":"identity"},"meta":{"actor":"spoof"}}))
        .await?;
    assert_eq!(created["ok"], true);
    let (_, item) = h
        .rpc(json!({"method":"create_item","params":{"kind":"task","board":"identity","title":"Identity"}}))
        .await?;
    let(_,comment)=h.rpc(json!({"method":"add_comment","params":{"item":"identity#1","body":"Written by the authenticated agent"},"meta":{"actor":"spoof"}})).await?;
    let (status,_)=h.rpc(json!({"method":"events_after","params":{"after":"brd_00000000000000000000000000.1.00000001"}})).await?;
    assert_eq!(status, StatusCode::GONE);
    let (_, who) = h.rpc(json!({"method":"whoami","params":{}})).await?;
    let id = &who["result"]["agent"]["id"];
    let tracked_agent = h
        .board
        .store()
        .get_agent(&AgentLookup::Name(AgentName::parse("test-agent")?))
        .await?;
    assert_eq!(&item["result"]["item"]["created_by"]["id"], id);
    assert_eq!(&comment["result"]["comment"]["author"]["id"], id);
    let (_, events) = h
        .rpc(json!({"method":"events_after","params":{"after":created["result"]["cursor"]}}))
        .await?;
    for event in events["result"]["events"]
        .as_array()
        .ok_or("events absent")?
    {
        assert_eq!(&event["actor"], id);
        assert_eq!(event["actor_name"], "test-agent");
    }
    let mut token = h.token.clone();
    for disable in [false, true] {
        let request = Request::builder()
            .uri("/api/v1/events")
            .header("Host", "localhost")
            .header("Authorization", format!("Bearer {token}"))
            .body(Full::new(Bytes::new()))?;
        let mut body = send(UnixStream::connect(&h.socket).await?, request)
            .await?
            .into_body();
        let method = if disable {
            "disable_agent"
        } else {
            "rotate_agent_token"
        };
        let (status, result) = h
            .rpc_as(
                false,
                None,
                json!({"method":method,"params":{"agent":"test-agent"}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{method} failed");
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(frame) = body.frame().await {
                frame?;
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await??;
        let after_window = Timestamp::now();
        if disable {
            assert_eq!(
                h.board
                    .presence_for(tracked_agent.id, after_window)
                    .map(|presence| presence.state),
                Some(PresenceState::Disabled)
            );
        } else {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if h.board
                        .presence_for(tracked_agent.id, after_window)
                        .is_some_and(|presence| presence.state == PresenceState::Inactive)
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
        }
        for tcp in [false, true] {
            assert_eq!(
                h.rpc_as(tcp, Some(&token), json!({"method":"whoami","params":{}}))
                    .await?
                    .0,
                StatusCode::UNAUTHORIZED
            );
        }
        if !disable {
            token = result["result"]["token"]
                .as_str()
                .ok_or("missing rotated token")?
                .to_owned();
        }
    }
    let token = "bat_expiry_stream";
    let digest = board_core::TokenDigest::new([
        0x65, 0xbc, 0x34, 0x35, 0x77, 0xee, 0x88, 0xce, 0x41, 0x17, 0xf6, 0x0f, 0x45, 0x3d, 0x06,
        0xc7, 0x63, 0x1e, 0x21, 0x56, 0x0f, 0x39, 0xd0, 0x36, 0xa8, 0x40, 0xae, 0x61, 0x1b, 0x9e,
        0x43, 0x4d,
    ]);
    let expires_at = Timestamp(Timestamp::now().0.saturating_add(5_000));
    let registered = h
        .board
        .store()
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(expires_at.0.saturating_sub(60_000)),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_core::NewAgent {
                name: "expiry-stream".parse()?,
                parent: None,
                ttl_secs: Some(60),
                kind: board_core::AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            digest,
        )
        .await?
        .value;
    assert_eq!(registered.expires_at, Some(expires_at));
    h.board.authenticate(token).await?;
    let worker = h
        .board
        .start_delivery(board_daemon::delivery::DeliveryConfig {
            home: h.socket.parent().ok_or("socket directory")?.to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        })?;
    let request = Request::builder()
        .uri("/api/v1/events")
        .header("Host", "localhost")
        .header("Authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::new()))?;
    let response = send(UnixStream::connect(&h.socket).await?, request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    // The expiry sweep closes the stream once `expires_at` has passed. Wait for
    // that instant plus a margin for the sweep's wakeup, the revocation and the
    // stream teardown, rather than a fixed 5 s that races the 5 s expiry.
    let until_expiry = Duration::from_millis(
        u64::try_from(expires_at.0.saturating_sub(Timestamp::now().0)).unwrap_or(0),
    );
    tokio::time::timeout(until_expiry + EXPIRY_CLOSE_MARGIN, async {
        while let Some(frame) = body.frame().await {
            frame?;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    assert!(
        Timestamp::now() >= expires_at,
        "the stream closes because the credential expired, not before"
    );
    h.finish().await?;
    tokio::time::timeout(Duration::from_secs(5), worker).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_identity_self_rotation_and_last_seen_throttle() -> TestResult {
    let h = Harness::start().await?;
    let anonymous = h.tcp("/api/v1/hello", &[]).await?;
    let anonymous: Value =
        serde_json::from_slice(&anonymous.into_body().collect().await?.to_bytes())?;
    assert!(anonymous.get("agent").is_none_or(Value::is_null));
    let hello = h
        .tcp("/api/v1/hello", &[("Authorization", &h.bearer)])
        .await?;
    let hello: Value = serde_json::from_slice(&hello.into_body().collect().await?.to_bytes())?;
    assert_eq!(hello["agent"]["name"], "test-agent");
    let (_, first) = h.rpc(json!({"method":"whoami","params":{}})).await?;
    let seen = first["result"]["agent"]["last_seen_at"].clone();
    assert!(seen.is_number());
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (_, second) = h.rpc(json!({"method":"whoami","params":{}})).await?;
    assert_eq!(second["result"]["agent"]["last_seen_at"], seen);
    let(status,_)=h.rpc(json!({"method":"update_agent","params":{"display_name":"Self"},"meta":{"idempotency_key":"self-name"}})).await?;
    assert_eq!(status, StatusCode::OK, "update_agent failed");
    let(_,replayed)=h.rpc(json!({"method":"update_agent","params":{"display_name":"Self"},"meta":{"idempotency_key":"self-name"}})).await?;
    assert_eq!(replayed["result"]["replayed"], true);
    let(status,_)=h.rpc(json!({"method":"rotate_agent_token","params":{},"meta":{"idempotency_key":"no-token-replay"}})).await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "rotate_agent_token was not refused"
    );
    let (status, result) = h
        .rpc(json!({"method":"rotate_agent_token","params":{}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    let rotated = result["result"]["token"].as_str().ok_or("missing token")?;
    assert!(rotated.starts_with("bat_"));
    assert_eq!(
        h.rpc_as(true, Some(rotated), json!({"method":"whoami","params":{}}))
            .await?
            .0,
        StatusCode::OK
    );
    assert_eq!(
        h.rpc_as(
            false,
            Some(&h.token),
            json!({"method":"whoami","params":{}})
        )
        .await?
        .0,
        StatusCode::UNAUTHORIZED
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boards_projects_members_labels_and_status_messages_over_http() -> TestResult {
    let h = Harness::start().await?;
    let (_, registered) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"collaborator"}}),
        )
        .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("missing collaborator token")?;
    let (_,created)=h.rpc(json!({"method":"create_board","params":{"slug":"phase-six","instructions":"Claim first; report progress."}})).await?;
    assert_eq!(created["ok"], true, "create_board failed");
    let (status,blocked)=h.rpc_as(true,Some(token),json!({"method":"create_item","params":{"board":"phase-six","kind":"task","title":"blocked"}})).await?;
    assert_eq!(status, StatusCode::CONFLICT, "create_item was not refused");
    assert_eq!(blocked["error"]["details"]["reason"], "not_a_member");
    let (_,project)=h.rpc(json!({"method":"create_item","params":{"board":"phase-six","kind":"project","title":"Release","key":"release","labels":["release"],"create_missing":true}})).await?;
    assert_eq!(project["ok"], true, "create_item failed");
    assert!(
        project["result"]["item"]["id"]
            .as_str()
            .is_some_and(|id| id.starts_with("prj_"))
    );
    for request in [
        json!({"method":"create_item","params":{"board":"phase-six","kind":"project","title":"invalid","parent":"phase-six#9999"}}),
        json!({"method":"create_item","params":{"board":"phase-six","kind":"project","title":"invalid","project":"phase-six#9999"}}),
        json!({"method":"list_items","params":{"board":"phase-six","kind":"project","project":"phase-six#9999"}}),
        json!({"method":"update_item","params":{"item":"phase-six/release","parent":"phase-six#9999"}}),
        json!({"method":"update_item","params":{"item":"phase-six/release","project":null}}),
    ] {
        let (status, _) = h.rpc(request).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "the request was not refused"
        );
    }
    let (_,owned)=h.rpc(json!({"method":"set_owner","params":{"item":"phase-six/release","owner":"@collaborator"}})).await?;
    assert_eq!(
        owned["result"]["item"]["owner"]["name"], "collaborator",
        "{owned}"
    );
    let (_, joined) = h
        .rpc_as(
            true,
            Some(token),
            json!({"method":"join_board","params":{"board":"phase-six"}}),
        )
        .await?;
    assert_eq!(
        joined["result"]["board"]["instructions"],
        "Claim first; report progress."
    );
    assert_eq!(
        joined["result"]["task_statuses"].as_array().map(Vec::len),
        Some(6)
    );
    assert_eq!(
        joined["result"]["project_statuses"]
            .as_array()
            .map(Vec::len),
        Some(5)
    );
    let (_,task)=h.rpc_as(true,Some(token),json!({"method":"create_item","params":{"board":"phase-six","kind":"task","title":"Build","project":"phase-six#1","subscribers":["test-agent"],"labels":["release"],"key":"build"}})).await?;
    assert_eq!(task["ok"], true, "create_item failed");
    assert_eq!(task["result"]["item"]["number"], 2);
    // The named subscriber, and the creator at the default `all`.
    assert_eq!(task["result"]["item"]["subscriber_count"], 2);
    let (_, progress) = h
        .rpc(json!({"method":"get_item","params":{"item":"phase-six/release"}}))
        .await?;
    assert_eq!(progress["result"]["item"]["task_count"], 1);
    assert_eq!(progress["result"]["item"]["open_task_count"], 1);
    let (_,moved)=h.rpc_as(true,Some(token),json!({"method":"move_item","params":{"item":"phase-six/build","to":{"status":"Done"},"message":"All checks passed"}})).await?;
    assert_eq!(moved["ok"], true, "move_item failed");
    let (_, history) = h
        .rpc(json!({"method":"item_history","params":{"item":"phase-six/build"}}))
        .await?;
    assert!(
        history["result"]["items"]
            .as_array()
            .ok_or("missing history")?
            .iter()
            .any(|e| e["kind"] == "item_moved" && e["data"]["message"] == "All checks passed")
    );
    let (_, progress) = h
        .rpc(json!({"method":"get_item","params":{"item":"phase-six/release"}}))
        .await?;
    assert_eq!(progress["result"]["item"]["open_task_count"], 0);
    let (_, view) = h
        .rpc(json!({"method":"get_board_view","params":{"board":"phase-six","kind":"project"}}))
        .await?;
    assert_eq!(view["result"]["labels"].as_array().map(Vec::len), Some(1));
    let (_,assigned)=h.rpc(json!({"method":"set_owner","params":{"item":"phase-six/build","owner":"collaborator"}})).await?;
    assert_eq!(assigned["ok"], true, "set_owner failed");
    let (status,conflict)=h.rpc(json!({"method":"release_item","params":{"item":"phase-six/build","to_status":"Queued","if_status":"In Progress","message":"Handing off","steal":true}})).await?;
    assert_eq!(status, StatusCode::CONFLICT, "release_item was not refused");
    assert_eq!(conflict["error"]["details"]["reason"], "status_mismatch");
    let (_,released)=h.rpc(json!({"method":"release_item","params":{"item":"phase-six/build","to_status":"Queued","if_status":"Done","message":"Handing off","steal":true}})).await?;
    assert_eq!(released["ok"], true, "release_item failed");
    assert!(released["result"]["item"]["owner"].is_null());
    let (_, progress) = h
        .rpc(json!({"method":"get_item","params":{"item":"phase-six/release"}}))
        .await?;
    assert_eq!(progress["result"]["item"]["open_task_count"], 1);
    let (_, group) = h
        .rpc(json!({"method":"create_label","params":{"board":"phase-six","name":"Type"}}))
        .await?;
    assert_eq!(group["ok"], true, "create_label failed");
    let (_,bug)=h.rpc(json!({"method":"create_label","params":{"board":"phase-six","name":"Bug","group":"Type","applies_to":"task"}})).await?;
    assert_eq!(bug["ok"], true, "create_label failed");
    let (_,feature)=h.rpc(json!({"method":"create_label","params":{"board":"phase-six","name":"Feature","group":"Type"}})).await?;
    assert_eq!(feature["ok"], true, "create_label failed");
    let (_,renamed)=h.rpc(json!({"method":"update_label","params":{"board":"phase-six","label":"Bug","name":"Defect","color":"#ff0000"}})).await?;
    assert_eq!(
        renamed["result"]["label"]["id"],
        bug["result"]["label"]["id"]
    );
    let (_,labeled)=h.rpc(json!({"method":"update_item","params":{"item":"phase-six/build","add_labels":["Defect","Feature"]}})).await?;
    assert_eq!(
        labeled["result"]["item"]["labels"].as_array().map(Vec::len),
        Some(2)
    );
    assert!(
        labeled["result"]["item"]["labels"]
            .as_array()
            .ok_or("labels missing")?
            .contains(&feature["result"]["label"]["id"])
    );
    let (_, removed) = h
        .rpc(json!({"method":"delete_label","params":{"board":"phase-six","label":"Feature"}}))
        .await?;
    assert_eq!(removed["ok"], true, "delete_label failed");
    let (_, catalog) = h
        .rpc(json!({"method":"list_labels","params":{"board":"phase-six"}}))
        .await?;
    assert_eq!(catalog["result"]["items"].as_array().map(Vec::len), Some(3));
    let (_,subscribed)=h.rpc(json!({"method":"add_subscribers","params":{"item":"phase-six/release","agents":["test-agent"]}})).await?;
    assert_eq!(
        subscribed["result"]["item"]["subscriber_count"], 1,
        "add_subscribers failed"
    );
    let (_,unsubscribed)=h.rpc(json!({"method":"remove_subscribers","params":{"item":"phase-six/release","agents":["test-agent"]}})).await?;
    assert_eq!(
        unsubscribed["result"]["item"]["subscriber_count"], 0,
        "remove_subscribers failed"
    );
    let mut missing_kind = json!({"method":"create_item","params":{"board":"phase-six","kind":"task","title":"missing kind"}});
    let _ = missing_kind["params"]
        .as_object_mut()
        .ok_or("params missing")?
        .remove("kind");
    let (status, _) = h.rpc_as(false, Some(&h.token), missing_kind).await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a request with no kind was not refused"
    );
    let (status, blocked) = h
        .rpc(json!({"method":"delete_item","params":{"item":"phase-six/release"}}))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT, "delete_item was not refused");
    assert_eq!(blocked["error"]["details"]["reason"], "has_tasks");
    let (_, deleted) = h
        .rpc(json!({"method":"delete_item","params":{"item":"phase-six/release","detach":true}}))
        .await?;
    assert_eq!(deleted["ok"], true, "delete_item failed");
    let (_, task) = h
        .rpc(json!({"method":"get_item","params":{"item":"phase-six/build"}}))
        .await?;
    assert!(task["result"]["item"]["project_id"].is_null());
    h.finish().await
}

/// The unread count of a reply has a deadline. A slow count never holds a
/// reply, the SSE headers or an MCP tool result: each comes without
/// `X-Board-Unread`. The header comes back when the count is fast again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_unread_count_never_holds_a_reply() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let bearer = format!("Bearer {}", h.token);
    let auth = [("Authorization", bearer.as_str())];
    let limit = Duration::from_secs(5);
    // One unread message, so a fast count shows in the header and the tool
    // result (#221 review run 1, R1-D03).
    let (code, _) = h
        .rpc(
            json!({"method":"send_message","params":{"recipients":["test-agent"],"body":"unread"}}),
        )
        .await?;
    assert_eq!(code, StatusCode::OK, "send_message failed");
    board_store_sqlite::test_support::set_unread_delay(&h.sqlite, Some(Duration::from_secs(60)));

    let hello = tokio::time::timeout(limit, h.tcp("/api/v1/hello", &auth))
        .await
        .map_err(|_| "the hello reply waited for the unread count")??;
    assert_eq!(hello.status(), StatusCode::OK, "hello failed");
    assert!(
        hello.headers().get("x-board-unread").is_none(),
        "hello has an unread header"
    );

    let events = tokio::time::timeout(limit, h.tcp("/api/v1/events", &auth))
        .await
        .map_err(|_| "the SSE headers waited for the unread count")??;
    assert_eq!(events.status(), StatusCode::OK, "events failed");
    assert!(
        events.headers().get("x-board-unread").is_none(),
        "events has an unread header"
    );
    drop(events);

    let whoami = mcp_call(1, "board_whoami", &json!({}));
    let reply = tokio::time::timeout(limit, h.mcp(true, Some(&h.token), &whoami))
        .await
        .map_err(|_| "the MCP tool result waited for the unread count")??;
    reply.tool_ok();
    assert!(
        reply.body["result"]["_meta"]["dev.fleet-board/unread"].is_null(),
        "the slow tool result has an unread notice"
    );

    board_store_sqlite::test_support::set_unread_delay(&h.sqlite, None);
    let hello = h.tcp("/api/v1/hello", &auth).await?;
    assert_eq!(hello.status(), StatusCode::OK, "hello failed");
    assert_eq!(
        hello
            .headers()
            .get("x-board-unread")
            .map(http::HeaderValue::as_bytes),
        Some(&b"1"[..]),
        "hello has no unread header"
    );
    let reply = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(2, "board_whoami", &json!({})),
        )
        .await?;
    reply.tool_ok();
    assert_eq!(
        reply.body["result"]["_meta"]["dev.fleet-board/unread"], 1,
        "the tool result has no unread notice"
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_private_flow_settings_and_headers_on_both_listeners() -> TestResult {
    let h = Harness::start().await?;
    let (_, registered) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"inbox-reader"}}),
        )
        .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    let (_, human) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"inbox-human","kind":"human"}}),
        )
        .await?;
    let human = human["result"]["token"]
        .as_str()
        .ok_or("missing human token")?;
    for tcp in [false, true] {
        let (status, settings) = h
            .rpc_as(
                tcp,
                Some(token),
                json!({"method":"get_settings","params":{}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "get_settings failed");
        assert_eq!(
            settings["result"]["settings"]["inbox"]["read_retention"],
            604_800
        );
        let (status,_)=h.rpc_as(tcp,Some(token),json!({"method":"set_settings","params":{"settings":{"inbox":{"notify_self":true}}}})).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "set_settings was not refused"
        );
        let (status,sent)=h.rpc_as(tcp,Some(&h.token),json!({"method":"send_message","params":{"recipients":["inbox-reader"],"subject":"hello","body":"private **body**"}})).await?;
        assert_eq!(status, StatusCode::OK, "send_message failed");
        assert!(sent["result"]["thread"].as_str().is_some());
        let (_, list) = h
            .rpc_as(
                tcp,
                Some(token),
                json!({"method":"list_inbox","params":{"unread_only":true}}),
            )
            .await?;
        let id = list["result"]["items"][0]["id"].clone();
        assert!(
            list["result"]["items"][0].get("body").is_none(),
            "list_inbox failed"
        );
        let (status, _) = h
            .rpc_as(
                tcp,
                Some(&h.token),
                json!({"method":"read_messages","params":{"ids":[id.clone()]}}),
            )
            .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "read_messages was not refused"
        );
        let unread_response = h
            .tcp(
                "/api/v1/hello",
                &[("Authorization", &format!("Bearer {token}"))],
            )
            .await?;
        assert_eq!(unread_response.headers()["x-board-unread"], "1");
        let (status, read) = h
            .rpc_as(
                tcp,
                Some(token),
                json!({"method":"read_messages","params":{"ids":[id]}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "read_messages failed");
        assert_eq!(read["result"]["messages"][0]["body"], "private **body**");
        assert!(read["result"]["inbox_cursor"].as_str().is_some());
        let response = if tcp {
            h.tcp(
                "/api/v1/hello",
                &[("Authorization", &format!("Bearer {token}"))],
            )
            .await?
        } else {
            send(
                UnixStream::connect(&h.socket).await?,
                Request::builder()
                    .uri("/api/v1/hello")
                    .header("Host", "localhost")
                    .header("Authorization", format!("Bearer {token}"))
                    .body(Full::new(Bytes::new()))?,
            )
            .await?
        };
        assert_eq!(response.headers()["x-board-unread"], "0");
        let (status,_)=h.rpc_as(tcp,Some(human),json!({"method":"set_settings","params":{"settings":{"inbox":{"read_retention":3600,"notify_self":true}}}})).await?;
        assert_eq!(status, StatusCode::OK, "set_settings failed");
        // Reset defaults for the next listener's assertions.
        h.rpc_as(false,None,json!({"method":"set_settings","params":{"settings":{"inbox":{"read_retention":604_800,"notify_self":false}}}})).await?;
    }
    let (status, _) = h
        .rpc_as(false, None, json!({"method":"list_inbox","params":{}}))
        .await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "list_inbox was not refused"
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_sse_is_private_replays_and_closes_on_revocation() -> TestResult {
    inbox_sse_privacy(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_inbox_sse_is_private_replays_and_closes_on_revocation() -> TestResult {
    inbox_sse_privacy(true).await
}

async fn inbox_sse_privacy(hosted: bool) -> TestResult {
    let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::Off, None, hosted).await?;
    let (_, registration) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"stream-reader"}}),
        )
        .await?;
    let token = registration["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    assert_eq!(
        h.tcp(
            "/api/v1/inbox/events?protocol=2",
            &[("Authorization", &format!("Bearer {token}"))]
        )
        .await?
        .status(),
        StatusCode::UPGRADE_REQUIRED
    );
    for tcp in [false, true] {
        let (_, list) = h
            .rpc_as(tcp, Some(token), json!({"method":"list_inbox","params":{}}))
            .await?;
        let cursor = list["result"]["cursor"]
            .as_str()
            .ok_or("missing inbox cursor")?;
        let path = format!("/api/v1/inbox/events?after={cursor}&agent=test-agent");
        let bearer = format!("Bearer {token}");
        let send_pair = || async {
            let (status, _) = h.rpc(json!({"method":"send_message","params":{"recipients":["test-agent"],"body":"another inbox"}})).await?;
            assert_eq!(status, StatusCode::OK);
            let (status, sent) = h.rpc(json!({"method":"send_message","params":{"recipients":["stream-reader"],"body":"private stream"}})).await?;
            assert_eq!(status, StatusCode::OK);
            Ok::<_, Box<dyn Error + Send + Sync>>(sent["result"]["ids"][0].clone())
        };
        let replayed = if tcp { None } else { Some(send_pair().await?) };
        let response = if tcp {
            h.tcp(&path, &[("Authorization", &bearer)]).await?
        } else {
            send(
                UnixStream::connect(&h.socket).await?,
                Request::builder()
                    .uri(&path)
                    .header("Host", "localhost")
                    .header("Authorization", &bearer)
                    .body(Full::new(Bytes::new()))?,
            )
            .await?
        };
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let expected = match replayed {
            Some(id) => id,
            None => send_pair().await?,
        };
        let message = next_message(&mut body, &mut SseParser::new()).await?;
        assert_eq!(message.event.as_deref(), Some("message_received"));
        let event: Value = serde_json::from_str(&message.data)?;
        // The first event is stream-reader's own message, not the one sent
        // to test-agent just before it.
        assert_eq!(
            event["data"]["message"]["id"], expected,
            "the first event is not the sent message"
        );
        assert!(event.get("recipient").is_none());
        assert!(event["data"]["message"].get("body").is_none());
        assert_eq!(message.id.as_deref(), event["cursor"].as_str());
        drop(body);
    }
    let bearer = format!("Bearer {token}");
    let response = h
        .tcp("/api/v1/inbox/events", &[("Authorization", &bearer)])
        .await?;
    let mut body = response.into_body();
    h.rpc_as(
        false,
        None,
        json!({"method":"rotate_agent_token","params":{"agent":"stream-reader"}}),
    )
    .await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await?
            .is_none()
    );
    h.finish().await
}

/// Reads SSE bytes until the stream ends or goes quiet for `quiet`.
async fn read_until_end_or_quiet(
    body: &mut Incoming,
    quiet: Duration,
) -> TestResult<(Vec<u8>, bool)> {
    let mut read = Vec::new();
    loop {
        match tokio::time::timeout(quiet, body.frame()).await {
            Ok(Some(frame)) => {
                if let Ok(data) = frame?.into_data() {
                    read.extend_from_slice(&data);
                }
            }
            Ok(None) => return Ok((read, true)),
            Err(_) => return Ok((read, false)),
        }
    }
}

/// Security boundary: a slow SSE client leaves chunks in boardd's
/// egress queue, after the hub checked them. A comment delete that commits
/// while a chunk with its text waits there must not see that chunk sent
/// after it: the stream ends at the stale chunk and drops the queue, and
/// the client's resume replays the redacted payloads. The test gate holds
/// every chunk in the queue until the delete commits; it stops no process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_egress_queues_drop_text_queued_before_a_comment_delete() -> TestResult {
    const SECRET: &str = "ghp_LVP08EgressQueueSecret012345";
    let (gate, mut queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_egress_gate(Arc::clone(&gate)).await?;
    let (_, registration) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"egress-reader"}}),
        )
        .await?;
    let reader = registration["result"]["token"]
        .as_str()
        .ok_or("missing token")?
        .to_owned();
    let (_, board) = h
        .rpc(json!({"method":"create_board","params":{"slug":"egress"}}))
        .await?;
    let start = board["result"]["cursor"]
        .as_str()
        .ok_or("missing cursor")?
        .to_owned();
    h.rpc_as(
        false,
        Some(&reader),
        json!({"method":"join_board","params":{"board":"egress"}}),
    )
    .await?;
    h.rpc(
        json!({"method":"create_item","params":{"kind":"task","board":"egress","title":"queued"}}),
    )
    .await?;
    // test-agent asks egress-reader a structured question: the answer's
    // wait-clear notice copies the answer text into test-agent's inbox.
    let (questions, rendered) =
        board_core::render_wait_questions(vec![board_core::WaitQuestion {
            id: "q".to_owned(),
            header: "Q".to_owned(),
            question: "Choose one".to_owned(),
            options: vec![
                board_core::WaitOption {
                    label: "A".to_owned(),
                    description: None,
                },
                board_core::WaitOption {
                    label: "B".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            recommended: None,
            context: None,
        }])?;
    let (status, asked) = h
        .rpc(json!({"method":"set_waiting","params":{
            "item":"egress#1","agent":"egress-reader","question":rendered,"questions":questions
        }}))
        .await?;
    assert_eq!(status, StatusCode::OK, "set_waiting failed");
    let wait = asked["result"]["item"]["wait_id"]
        .as_str()
        .ok_or("set_waiting gave no wait id")?
        .to_owned();
    let (_, inbox) = h.rpc(json!({"method":"list_inbox","params":{}})).await?;
    let inbox_start = inbox["result"]["cursor"]
        .as_str()
        .ok_or("missing inbox cursor")?
        .to_owned();

    // Both streams open; their bodies stay unread, so every chunk waits in
    // the egress queue behind the gate. The board stream is egress-reader's,
    // the private one test-agent's.
    let open = |path: String, bearer: String| {
        let socket = h.socket.clone();
        async move {
            send(
                UnixStream::connect(&socket).await?,
                Request::builder()
                    .uri(&path)
                    .header("Host", "localhost")
                    .header("Authorization", &bearer)
                    .body(Full::new(Bytes::new()))?,
            )
            .await
        }
    };
    let reader_bearer = format!("Bearer {reader}");
    let events = open(
        format!("/api/v1/events?after={start}&board=egress"),
        reader_bearer.clone(),
    )
    .await?;
    let notices = open(
        format!("/api/v1/inbox/events?after={inbox_start}"),
        h.bearer.clone(),
    )
    .await?;
    let (status, answered) = h
        .rpc_as(
            false,
            Some(&reader),
            json!({"method":"answer_wait","params":{"item":"egress#1","wait":wait,"answers":[
                {"question_id":"q","selected":[0],"freeform":SECRET}
            ]}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "answer_wait failed");
    let comment_id = answered["result"]["comment"]["id"]
        .as_str()
        .ok_or("missing answer comment id")?
        .to_owned();
    // Heartbeats also arrive: the deadline bounds the whole wait.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (mut board_chunk, mut inbox_chunk) = (false, false);
    let mut seen = Vec::new();
    while !(board_chunk && inbox_chunk) {
        let chunk = tokio::time::timeout_at(deadline, queued.recv())
            .await
            .map_err(|_| {
                format!(
                    "the text never reached both queues: {} chunks seen",
                    seen.len()
                )
            })?
            .ok_or("the gate closed")?;
        let text = String::from_utf8_lossy(&chunk).into_owned();
        if text.contains(SECRET) {
            board_chunk |= text.contains("event: comment_added");
            inbox_chunk |= text.contains("event: message_received");
        }
        seen.push(text);
    }

    // The delete commits while both chunks with the text wait in the queues.
    let (status, _) = h
        .rpc_as(
            false,
            Some(&reader),
            json!({"method":"delete_comment","params":{"comment":comment_id}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_comment failed");
    gate.open();
    for (name, response) in [("events", events), ("inbox", notices)] {
        let mut body = response.into_body();
        let (read, ended) = read_until_end_or_quiet(&mut body, Duration::from_secs(5)).await?;
        let read = String::from_utf8_lossy(&read).into_owned();
        assert!(
            !read.contains(SECRET),
            "the {name} stream sent text queued before the delete"
        );
        assert!(ended, "the {name} stream ended at the stale chunk");
    }

    // The client resumes from its last cursor and gets the redacted payloads.
    let mut body = open(
        format!("/api/v1/events?after={start}&board=egress"),
        reader_bearer,
    )
    .await?
    .into_body();
    let mut parser = SseParser::new();
    loop {
        let message = next_message(&mut body, &mut parser).await?;
        assert!(
            !message.data.contains(SECRET),
            "the resumed replay is redacted"
        );
        if message.event.as_deref() == Some("comment_deleted") {
            break;
        }
    }
    drop(body);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_messages_enforce_pair_rate_limit() -> TestResult {
    let h = Harness::start().await?;
    for _ in 0..10 {
        let (status,_)=h.rpc(json!({"method":"send_message","params":{"recipients":["test-agent"],"body":"rate limited"}})).await?;
        assert_eq!(status, StatusCode::OK, "send_message failed");
    }
    let (status,response)=h.rpc(json!({"method":"send_message","params":{"recipients":["test-agent"],"body":"rate limited"}})).await?;
    assert_eq!(
        status,
        StatusCode::TOO_MANY_REQUESTS,
        "send_message was not refused"
    );
    assert_eq!(response["error"]["code"], "rate_limited");
    assert_eq!(response["error"]["retryable"], true);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_message_about_an_item_records_its_board_and_item() -> TestResult {
    let h = Harness::start().await?;
    let (_, registered) = h
        .rpc_as(
            false,
            None,
            json!({"method":"register_agent","params":{"name":"about-reader"}}),
        )
        .await?;
    let token = registered["result"]["token"]
        .as_str()
        .ok_or("missing token")?;
    let (_, board) = h
        .rpc(json!({"method":"create_board","params":{"slug":"about"}}))
        .await?;
    let (_, task) = h
        .rpc(json!({"method":"create_item","params":{"board":"about","kind":"task","title":"Topic","key":"topic"}}))
        .await?;
    let (status, _) = h
        .rpc(json!({"method":"send_message","params":{"recipients":["about-reader"],"body":"see this","about":"about/topic"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let (_, list) = h
        .rpc_as(
            true,
            Some(token),
            json!({"method":"list_inbox","params":{}}),
        )
        .await?;
    let reference = &list["result"]["items"][0]["ref"];
    assert_eq!(
        reference["item"], task["result"]["item"]["id"],
        "list_inbox failed"
    );
    assert_eq!(
        reference["board"], board["result"]["board"]["id"],
        "list_inbox failed"
    );
    let (status, _) = h
        .rpc(json!({"method":"send_message","params":{"recipients":["about-reader"],"body":"gone","about":"about/nothing"}}))
        .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "send_message was not refused"
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_channel_administration_and_hook_session_privacy() -> TestResult {
    let h = Harness::start().await?;
    let channels = json!([
        {"kind":"exec","argv":["/usr/bin/true"],"content":"notice"},
        {"kind":"webhook","url":"http://127.0.0.1:12345/notify","format":"board_v1"},
        {"kind":"fleet","session":"ses_test","wake":["idle","parked"]}
    ]);
    let (status, registered) = h.rpc_as(false, None, json!({"method":"register_agent","params":{"name":"delivery-reader","delivery_channels":channels}})).await?;
    assert_eq!(status, StatusCode::OK, "register_agent failed");
    assert_eq!(
        registered["result"]["agent"]["delivery_channels"]
            .as_array()
            .ok_or("missing channels")?
            .len(),
        3
    );
    let token = registered["result"]["token"].as_str().ok_or("token")?;
    for tcp in [false, true] {
        for token in [Some(h.token.as_str()), Some(token)] {
            let (status, _) = h.rpc_as(tcp,token,json!({"method":"update_agent","params":{"agent":"delivery-reader","delivery_channels":[]}})).await?;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "update_agent was not refused"
            );
        }
    }
    let (_, own) = h
        .rpc_as(false, Some(token), json!({"method":"whoami","params":{}}))
        .await?;
    assert!(own["result"]["agent"]["delivery_channels"].is_array());
    let (_, other) = h
        .rpc(json!({"method":"get_agent","params":{"agent":"delivery-reader"}}))
        .await?;
    assert!(other["result"]["agent"].get("delivery_channels").is_none());
    let (status, _) = h.rpc(json!({"method":"test_delivery","params":{"agent":"delivery-reader","channel":"unknown"}})).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "test_delivery was not refused"
    );
    let (_, sent) = h.rpc(json!({"method":"send_message","params":{"recipients":["delivery-reader"],"body":"private hook text"}})).await?;
    assert_eq!(sent["ok"], true, "send_message failed");
    let fetch = |session| json!({"method":"inbox_hook","params":{"session":session,"harness":"codex","limit":20}});
    let (status, first) = h.rpc_as(false, Some(token), fetch("session-a")).await?;
    assert_eq!(status, StatusCode::OK, "inbox_hook failed");
    assert_eq!(first["result"]["messages"][0]["body"], "private hook text");
    let (_, repeated) = h.rpc_as(false, Some(token), fetch("session-a")).await?;
    assert_eq!(first, repeated, "fetch must not acknowledge output");
    let (_, acknowledged) = h.rpc_as(false,Some(token),json!({"method":"ack_inbox_hook","params":{"session":"session-a","through":first["result"]["through"]}})).await?;
    assert_eq!(acknowledged["ok"], true, "ack_inbox_hook failed");
    let (_, empty) = h.rpc_as(false, Some(token), fetch("session-a")).await?;
    assert_eq!(empty["result"]["messages"], json!([]));
    let (_, second) = h.rpc_as(false, Some(token), fetch("session-b")).await?;
    assert_eq!(second["result"]["messages"], first["result"]["messages"]);
    let (_, counts) = h
        .rpc_as(
            false,
            Some(token),
            json!({"method":"inbox_counts","params":{}}),
        )
        .await?;
    assert_eq!(counts["result"]["unread"], 1, "injected is not read");
    let (status, _) = h
        .rpc_as(
            false,
            Some(token),
            json!({"method":"inbox_hook","params":{"session":"session-a","limit":21}}),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "inbox_hook was not refused"
    );
    let (status, cleared) = h.rpc_as(false,None,json!({"method":"update_agent","params":{"agent":"delivery-reader","delivery_channels":[]}})).await?;
    assert_eq!(status, StatusCode::OK, "update_agent failed");
    assert!(
        cleared["result"]["agent"]
            .get("delivery_channels")
            .is_none()
    );
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_delivery_runs_in_worker_for_owner_and_local_administrator() -> TestResult {
    let h = Harness::start().await?;
    let worker = h
        .board
        .start_delivery(board_daemon::delivery::DeliveryConfig {
            home: h.socket.parent().ok_or("socket directory")?.to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        })?;
    let (status,updated)=h.rpc_as(false,None,json!({"method":"update_agent","params":{"agent":"test-agent","delivery_channels":[{"kind":"exec","argv":["/usr/bin/true"]}]}})).await?;
    assert_eq!(status, StatusCode::OK, "update_agent failed");
    let channel = updated["result"]["agent"]["delivery_channels"][0]["id"]
        .as_str()
        .ok_or("channel id")?;
    for (tcp, token, agent) in [
        (true, Some(h.token.as_str()), Value::Null),
        (false, None, json!("test-agent")),
    ] {
        let mut params = json!({"channel":channel});
        if !agent.is_null() {
            params["agent"] = agent;
        }
        let (status, probe) = h
            .rpc_as(
                tcp,
                token,
                json!({"method":"test_delivery","params":params}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "test_delivery failed");
        assert_eq!(probe["result"]["channel"], channel);
        assert_eq!(probe["result"]["outcome"], "delivered");
        assert_eq!(probe["result"]["replayed"], false);
    }
    assert!(
        h.board.store().delivery_counts().await?.is_empty(),
        "a probe never creates an inbox message or outbox row"
    );
    h.board.request_shutdown();
    tokio::time::timeout(Duration::from_secs(30), worker).await??;
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_wait_feature_reserves_the_inbox_topic() -> TestResult {
    let harness = Harness::start().await?;
    let request = json!({"method":"list_inbox","params":{"topic":"wait_requested"}});
    let (status, reply) = harness.rpc(request).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply["error"]["code"], "invalid_request");
    harness.finish().await
}

async fn active_wait(h: &Harness) -> TestResult<(String, String, Value)> {
    let item = create_item(h, "options").await?;
    let (_, token) = h.fixture_agent("responder").await?;
    let params = json!({"item":item,"agent":"responder","question":"Ready?"});
    let set = h.fixture_rpc("set_waiting", params).await?;
    let wait = &set["result"]["item"]["wait_id"];
    assert!(wait.is_string());
    Ok((item, token, wait.clone()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_options_reject_unsupported_clears_and_keep_the_id_guard() -> TestResult {
    let h = Harness::start().await?;
    let (item, _, wait) = active_wait(&h).await?;
    for params in [
        json!({"item":item,"agent":"test-agent"}),
        json!({"item":item,"asker":"responder"}),
        json!({"item":item,"force":true}),
        json!({"item":item,"reason":"Resolved"}),
    ] {
        let request = json!({"method":"clear_waiting","params":params});
        let (status, reply) = h.rpc(request).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(reply["error"]["code"], "invalid_request");
    }
    let stale = json!({"item":item,"wait":board_core::WaitId::new(),"force":false});
    let (status, reply) = h
        .rpc(json!({"method":"clear_waiting","params":stale}))
        .await?;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"]["details"]["reason"], "wait_cleared");
    let read = h.fixture_rpc("get_item", json!({"item":item})).await?;
    assert_eq!(read["result"]["item"]["wait_id"], wait);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_options_reject_a_stale_comment_target_without_a_write() -> TestResult {
    let h = Harness::start().await?;
    let (item, token, wait) = active_wait(&h).await?;
    let params = json!({"item":item,"body":"Done","clear_wait":board_core::WaitId::new()});
    let request = json!({"method":"add_comment","params":params});
    let (status, reply) = h.rpc_as(true, Some(&token), request).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply["error"]["code"], "invalid_request");
    let read = h.fixture_rpc("get_item", json!({"item":item})).await?;
    assert_eq!(read["result"]["item"]["wait_id"], wait);
    assert_eq!(read["result"]["item"]["comment_count"], 0);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_options_reject_unsupported_read_filters() -> TestResult {
    let h = Harness::start().await?;
    let (item, _, wait) = active_wait(&h).await?;
    for params in [
        json!({"item":item,"wait":board_core::WaitId::new()}),
        json!({"item":item,"agent":"test-agent"}),
        json!({"item":item,"asker":"responder"}),
    ] {
        let request = json!({"method":"get_wait","params":params});
        let (status, reply) = h.rpc(request).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(reply["error"]["code"], "invalid_request");
    }
    let read = h.fixture_rpc("get_wait", json!({"item":item})).await?;
    assert_eq!(read["result"]["wait"]["wait_id"], wait);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_rpc_rejects_a_mismatched_replacement_without_a_write() -> TestResult {
    let h = Harness::start().await?;
    let item = create_item(&h, "replace").await?;
    h.fixture_agent("responder").await?;
    let mut params = json!({"item":item,"agent":"responder","question":"Ready?"});
    let set = h.fixture_rpc("set_waiting", params.clone()).await?;
    let active = &set["result"]["item"];
    assert!(active["wait_id"].is_string());
    params["question"] = json!("Complete?");
    params["replace_wait"] = json!(board_core::WaitId::new());
    let reply = h
        .expect_rpc(
            Some(&h.token),
            StatusCode::BAD_REQUEST,
            "set_waiting",
            params,
        )
        .await?;
    assert_eq!(reply["error"]["code"], "invalid_request");
    let read = h.fixture_rpc("get_item", json!({"item":item})).await?;
    assert_eq!(read["result"]["item"]["wait_id"], active["wait_id"]);
    assert_eq!(read["result"]["item"]["version"], active["version"]);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_rpc_resolves_the_recipient_for_waiting_sort() -> TestResult {
    let h = Harness::start().await?;
    let item = create_item(&h, "waiting").await?;
    h.fixture_agent("responder").await?;
    let wait = json!({"item":item,"agent":"responder","question":"Ready?"});
    h.fixture_rpc("set_waiting", wait).await?;
    let params = json!({"waiting_on":"responder","sort":"waiting"});
    let found = h.fixture_rpc("find_items", params).await?;
    assert_eq!(found["result"]["items"][0]["id"], item);
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_requests_and_cross_board_search_on_both_listeners() -> TestResult {
    let h = Harness::start().await?;
    for tcp in [false, true] {
        let slug = if tcp { "pr-tcp" } else { "pr-uds" };
        let (status, _) = h
            .rpc_as(
                tcp,
                Some(&h.token),
                json!({"method":"create_board","params":{"slug":slug}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "create_board failed");
        let (status, created) = h.rpc_as(tcp, Some(&h.token), json!({"method":"create_item","params":{"board":slug,"kind":"task","title":"Linked work","pull_requests":["OpenAI/Fleet#12","https://github.com/OpenAI/Fleet/pull/12/files?diff=split#top"]}})).await?;
        assert_eq!(status, StatusCode::OK, "create_item failed");
        assert_eq!(
            created["result"]["item"]["pull_requests"],
            json!(["openai/fleet#12"])
        );
        let reference = format!("{slug}#1");
        let update = json!({"method":"update_item","params":{"item":reference,"add_pull_requests":["openai/fleet#13"],"remove_pull_requests":["openai/fleet#12"]},"meta":{"idempotency_key":format!("pr-{slug}")}});
        let (status, updated) = h.rpc_as(tcp, Some(&h.token), update.clone()).await?;
        assert_eq!(status, StatusCode::OK, "update_item failed");
        assert_eq!(
            updated["result"]["item"]["pull_requests"],
            json!(["openai/fleet#13"])
        );
        let (_, replay) = h.rpc_as(tcp, Some(&h.token), update).await?;
        assert_eq!(replay["result"]["replayed"], true);
        for filter in [
            json!({"pull_request":"https://github.com/OpenAI/Fleet/pull/13"}),
            json!({"repo":"OpenAI/Fleet"}),
        ] {
            let mut params = filter;
            params["board"] = json!(slug);
            params["kind"] = json!("task");
            let (status, listed) = h
                .rpc_as(
                    tcp,
                    Some(&h.token),
                    json!({"method":"list_items","params":params}),
                )
                .await?;
            assert_eq!(status, StatusCode::OK, "list_items failed");
            assert_eq!(listed["result"]["items"].as_array().map(Vec::len), Some(1));
        }
        let (status, found) = h
            .rpc_as(
                tcp,
                Some(&h.token),
                json!({"method":"find_items","params":{"repo":"OPENAI/FLEET","limit":1}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "find_items failed");
        assert_eq!(found["result"]["items"].as_array().map(Vec::len), Some(1));
        assert!(found["result"]["cursor"].is_string());
        if tcp {
            let after = found["result"]["next"].as_str().ok_or("next page token")?;
            let (_, next) = h.rpc_as(tcp, Some(&h.token), json!({"method":"find_items","params":{"repo":"openai/fleet","limit":1,"after":after}})).await?;
            assert_eq!(next["result"]["items"].as_array().map(Vec::len), Some(1));
            assert_ne!(
                found["result"]["items"][0]["id"],
                next["result"]["items"][0]["id"]
            );
        }
        let (status, _) = h
            .rpc_as(
                tcp,
                Some(&h.token),
                json!({"method":"find_items","params":{"pull_request":"OpenAI/Fleet#13"}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "find_items failed");
        for request in [
            json!({"method":"create_item","params":{"board":slug,"kind":"project","title":"Invalid","pull_requests":["a/b#1"]}}),
            json!({"method":"create_item","params":{"board":slug,"kind":"task","title":"Invalid","pull_requests":["https://example.com/a/b/pull/1"]}}),
            json!({"method":"update_item","params":{"item":reference,"add_pull_requests":["a/b#0"]}}),
            json!({"method":"list_items","params":{"board":slug,"kind":"task","repo":"../invalid"}}),
            json!({"method":"list_items","params":{"board":slug,"kind":"task","pull_request":"bad"}}),
            json!({"method":"find_items","params":{}}),
            json!({"method":"find_items","params":{"pull_request":"a/b#1","repo":"a/b"}}),
            json!({"method":"find_items","params":{"repo":"bad"}}),
            json!({"method":"find_items","params":{"pull_request":"a/b#0"}}),
        ] {
            let (status, body) = h.rpc_as(tcp, Some(&h.token), request).await?;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "find_items was not refused"
            );
            assert_eq!(body["error"]["code"], "invalid_request");
        }
        let (_, history) = h
            .rpc_as(
                tcp,
                Some(&h.token),
                json!({"method":"item_history","params":{"item":reference}}),
            )
            .await?;
        assert!(
            history["result"]["items"]
                .as_array()
                .ok_or("history")?
                .iter()
                .any(|e| e["kind"] == "item_updated"
                    && e["data"]["fields"] == json!(["pull_requests"]))
        );
    }
    h.finish().await
}

/// One raw HTTP/1.1 exchange over TCP (the request text as written, so a test
/// can send forms the client won't build: absolute-form and asterisk targets,
/// a backslash); returns the status, the headers (lowercased names) and the body.
async fn raw_tcp(
    address: SocketAddr,
    request: &str,
) -> TestResult<(u16, Vec<(String, String)>, Vec<u8>)> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await?;
    let split = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no header end")?;
    let head = String::from_utf8_lossy(&reply[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .ok_or("no status")?
        .parse()?;
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    Ok((status, headers, reply[split + 4..].to_vec()))
}

/// What a row of the alias table expects.
enum Expect {
    /// 307 to exactly this `Location`, with `no-store` and an empty body.
    Redirect(String),
    /// The UI document itself (200, the CSP header).
    Served,
    /// This status.
    Status(u16),
    /// Refused (400) by the HTTP parser, or a redirect that stays on the listener.
    RefusedOrOnListener,
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

async fn check_alias_table(h: &Harness, rows: &[(&str, String, Expect)]) -> TestResult {
    // Every redirect lands on the URL discovery publishes (and `board web`
    // prints), followed by a path.
    let canonical = &h.http_url;
    for (name, request, expect) in rows {
        let (status, headers, body) = raw_tcp(h.address, request).await?;
        match expect {
            Expect::Redirect(location) => {
                assert_eq!(status, 307, "{name}");
                assert_eq!(
                    header(&headers, "location"),
                    Some(location.as_str()),
                    "{name}"
                );
                assert!(
                    location.starts_with(&format!("{canonical}/")),
                    "{name}: {location} is not under the discovery URL {canonical}"
                );
                assert_eq!(
                    header(&headers, "cache-control"),
                    Some("no-store"),
                    "{name}"
                );
                assert!(body.is_empty(), "{name}: a redirect carries no body");
                assert!(
                    header(&headers, "content-security-policy").is_none(),
                    "{name}: no UI document"
                );
            }
            Expect::Served => {
                assert_eq!(status, 200, "{name}");
                assert!(
                    header(&headers, "content-security-policy").is_some(),
                    "{name}: the UI document"
                );
            }
            Expect::Status(code) => {
                assert_eq!(status, *code, "{name}");
                // A refusal is never cached, on a UI path as on the API.
                assert_eq!(
                    header(&headers, "cache-control"),
                    Some("no-store"),
                    "{name}"
                );
            }
            Expect::RefusedOrOnListener => {
                if status == 307 {
                    let location = header(&headers, "location").unwrap_or_default();
                    assert!(
                        location.starts_with(&format!("{canonical}/")),
                        "{name}: the redirect is not under the discovery URL"
                    );
                } else {
                    assert_eq!(status, 400, "{name}");
                }
            }
        }
    }
    Ok(())
}

/// The UI only on the listener's own host, table-driven over
/// the request forms a browser, a proxy or an attacker can send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ui_alias_table() -> TestResult {
    let h = Harness::start().await?;
    let port = h.address.port();
    let here = h.address.to_string();
    let to = |path: &str| Expect::Redirect(format!("http://{here}{path}"));
    let get = |target: &str, host: &str, extra: &str| {
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n")
    };
    let alias = format!("localhost:{port}");
    let v6 = format!("[::1]:{port}");
    let mut rows: Vec<(&str, String, Expect)> = vec![
        ("alias GET", get("/", &alias, ""), to("/")),
        (
            "alias HEAD",
            format!("HEAD /b/web?x=1 HTTP/1.1\r\nHost: {v6}\r\nConnection: close\r\n\r\n"),
            to("/b/web?x=1"),
        ),
        (
            "forwarded headers ignored on an alias",
            get(
                "/",
                &alias,
                "X-Forwarded-Host: evil.example\r\nForwarded: host=evil.example;proto=https\r\n",
            ),
            to("/"),
        ),
        (
            "forwarded headers ignored on the listener",
            get(
                "/",
                &here,
                &format!("X-Forwarded-Host: {alias}\r\nForwarded: host={alias}\r\n"),
            ),
            Expect::Served,
        ),
        (
            "absolute-form on an alias",
            get(&format!("http://{alias}/x?y=1"), &alias, ""),
            to("/x?y=1"),
        ),
        (
            "absolute-form on an alias, empty path with a query",
            get(&format!("http://{alias}?y=1"), &alias, ""),
            to("/?y=1"),
        ),
        (
            "absolute-form naming another host",
            get("http://evil.example/x", &here, ""),
            Expect::Status(421),
        ),
        (
            "absolute-form naming an alias, Host the listener",
            get(&format!("http://{alias}/x"), &here, ""),
            Expect::Status(421),
        ),
        (
            "asterisk on an alias",
            format!("OPTIONS * HTTP/1.1\r\nHost: {alias}\r\nConnection: close\r\n\r\n"),
            Expect::Status(421),
        ),
        // Only origin-form (a path) or an absolute-form target for this host
        // is served: never a redirect to `http://{listener}*`.
        (
            "asterisk GET on an alias",
            get("*", &alias, ""),
            Expect::Status(421),
        ),
        (
            "asterisk GET on the listener",
            get("*", &here, ""),
            Expect::Status(421),
        ),
        (
            "asterisk OPTIONS on the listener",
            format!("OPTIONS * HTTP/1.1\r\nHost: {here}\r\nConnection: close\r\n\r\n"),
            Expect::Status(421),
        ),
        // Authority-form (`GET host:port`, a target with no path): refused the
        // same way, on an alias and on the listener, never redirected.
        (
            "authority-form GET on an alias",
            get(&alias, &alias, ""),
            Expect::Status(421),
        ),
        (
            "authority-form GET on the listener",
            get(&here, &here, ""),
            Expect::Status(421),
        ),
        (
            "authority-form CONNECT on the listener",
            format!("CONNECT {here} HTTP/1.1\r\nHost: {here}\r\nConnection: close\r\n\r\n"),
            Expect::Status(421),
        ),
        (
            "backslash on an alias",
            get("/\\evil.example", &alias, ""),
            Expect::RefusedOrOnListener,
        ),
        (
            "percent-encoding kept",
            get("/b/%2F%2Fevil.example/%E2%9C%93?q=a%26b", &alias, ""),
            to("/b/%2F%2Fevil.example/%E2%9C%93?q=a%26b"),
        ),
    ];
    for host in [
        format!("LOCALHOST:{port}"),
        format!("localhost.:{port}"),
        format!("[::1%25lo0]:{port}"),
        format!("localhost:{}", port.wrapping_add(1)),
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        format!("[::]:{port}"),
        format!("0.0.0.0:{port}"),
    ] {
        rows.push((
            "host variant on the UI",
            get("/", &host, ""),
            Expect::Status(421),
        ));
        rows.push((
            "host variant on the API",
            get("/api/v1/hello", &host, ""),
            Expect::Status(421),
        ));
    }
    check_alias_table(&h, &rows).await?;
    h.finish().await?;

    // An IPv6 listener: its own host serves the UI, and both other loopback names go to it.
    let h = Harness::start_on("[::1]:0").await?;
    let port = h.address.port();
    let here = h.address.to_string();
    assert_eq!(here, format!("[::1]:{port}"));
    let get = |target: &str, host: &str| {
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
    };
    let rows = vec![
        (
            "v6 listener serves its own host",
            get("/", &here),
            Expect::Served,
        ),
        (
            "v6 listener: 127.0.0.1",
            get("/x", &format!("127.0.0.1:{port}")),
            Expect::Redirect(format!("http://{here}/x")),
        ),
        (
            "v6 listener: localhost",
            get("/", &format!("localhost:{port}")),
            Expect::Redirect(format!("http://{here}/")),
        ),
        (
            "v6 listener: [::]",
            get("/", &format!("[::]:{port}")),
            Expect::Status(421),
        ),
    ];
    check_alias_table(&h, &rows).await?;
    h.finish().await
}

/// The router's internal helpers, formerly unit tests in `src/lib.rs`.
mod internals {
    use board_http::test_support::{needs_credential_recheck, presence_error_chunk};
    use board_protocol::{ApiError, sse};
    use serde_json::json;

    #[tokio::test]
    async fn lagged_presence_receiver_formats_a_resync_hint() {
        let (feed, mut receiver) = tokio::sync::broadcast::channel(1);
        assert!(feed.send(()).is_ok());
        assert!(feed.send(()).is_ok());

        let error = receiver.recv().await.unwrap_err();
        assert_eq!(
            presence_error_chunk(&error),
            Some(sse::format_presence_resync())
        );
    }

    #[test]
    fn reads_and_replays_recheck_their_credential_executed_writes_do_not() {
        let ok = |v: serde_json::Value| -> Result<serde_json::Value, ApiError> { Ok(v) };
        assert!(needs_credential_recheck(false, &ok(json!({"board": {}}))));
        assert!(needs_credential_recheck(
            true,
            &ok(json!({"replayed": true}))
        ));
        assert!(!needs_credential_recheck(
            true,
            &ok(json!({"replayed": false}))
        ));
        assert!(!needs_credential_recheck(
            true,
            &ok(json!({"agent": {}, "token": "x"}))
        ));
        assert!(!needs_credential_recheck(
            false,
            &Err(ApiError::not_found("missing"))
        ));
    }
}

/// `board-ui`'s asset-table tests: that crate links no test binary of its
/// own, and this binary serves its assets.
mod ui_assets {
    use board_ui::test_support::{Entry, entries, lookup, to_asset};
    use board_ui::{Asset, asset, assets, index, is_built};

    static SYNTHETIC: &[Entry] = &[
        Entry {
            path: "assets/app.js",
            bytes: b"app",
            content_type: "text/javascript; charset=utf-8",
            etag: "\"0000000000000001\"",
            immutable: true,
        },
        Entry {
            path: "index.html",
            bytes: b"index",
            content_type: "text/html; charset=utf-8",
            etag: "\"0000000000000002\"",
            immutable: false,
        },
    ];

    #[test]
    fn lookup_uses_the_sorted_table_as_an_allow_list() {
        assert_eq!(
            lookup(SYNTHETIC, "assets/app.js").map(to_asset),
            Some(Asset {
                bytes: b"app",
                content_type: "text/javascript; charset=utf-8",
                etag: "\"0000000000000001\"",
                immutable: true,
            })
        );
        assert_eq!(lookup(SYNTHETIC, "assets/missing.js"), None);
        assert_eq!(lookup(SYNTHETIC, "/assets/app.js"), None);
    }

    #[test]
    fn embedded_table_has_expected_invariants() {
        assert!(entries().windows(2).all(|pair| pair[0].path < pair[1].path));
        assert!(assets().all(|(path, entry)| {
            !path.starts_with('/')
                && !entry.content_type.is_empty()
                && is_strong_etag(entry.etag)
                && entry.immutable == path.starts_with("assets/")
        }));
        let page = index();
        assert_eq!(page.content_type, "text/html; charset=utf-8");
        assert!(is_strong_etag(page.etag));

        if is_built() {
            assert!(asset("index.html").is_some());
            assert!(
                assets().any(|(path, entry)| { path.starts_with("assets/") && entry.immutable })
            );
        } else {
            assert_eq!(entries().len(), 1);
            assert!(String::from_utf8_lossy(page.bytes).contains("scripts/build-ui.sh"));
            assert!(asset("assets/nope.js").is_none());
        }
    }

    fn is_strong_etag(etag: &str) -> bool {
        let Some(hash) = etag
            .strip_prefix('\"')
            .and_then(|tag| tag.strip_suffix('\"'))
        else {
            return false;
        };
        hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
}

/// One `/mcp` exchange as the reply's status, headers, raw body bytes and
/// JSON-RPC message (from a JSON body or the first SSE `data:` line).
struct McpReply {
    status: StatusCode,
    headers: http::HeaderMap,
    bytes: Bytes,
    body: Value,
}

impl McpReply {
    fn no_store(&self) -> bool {
        self.headers
            .get("cache-control")
            .is_some_and(|value| value == "no-store")
    }

    /// The structured content of a successful tool result.
    fn tool_ok(&self) -> &Value {
        assert_eq!(self.status, StatusCode::OK, "the tool call failed");
        assert_eq!(
            self.body["result"]["isError"], false,
            "the tool call failed"
        );
        &self.body["result"]["structuredContent"]
    }

    /// The error code of a tool execution error.
    fn tool_error_code(&self) -> &Value {
        assert_eq!(
            self.body["result"]["isError"], true,
            "the tool call did not fail"
        );
        &self.body["result"]["structuredContent"]["error"]["code"]
    }
}

/// A `/mcp` request: the method, the path (with any query), the listener
/// (TCP with `host`, the listener's own when `None`; or the Unix socket), the
/// token, the JSON-RPC message and extra headers.
struct McpRequest<'a> {
    method: &'a str,
    path: &'a str,
    tcp: bool,
    host: Option<&'a str>,
    token: Option<&'a str>,
    message: Option<&'a Value>,
    /// The body as it is, instead of `message` (a body that is no JSON).
    raw: Option<&'a [u8]>,
    extra: &'a [(&'a str, &'a str)],
}

impl Default for McpRequest<'_> {
    fn default() -> Self {
        Self {
            method: "POST",
            path: board_protocol::PATH_MCP,
            tcp: true,
            host: None,
            token: None,
            message: None,
            raw: None,
            extra: &[],
        }
    }
}

impl Harness {
    async fn mcp_send(&self, request: McpRequest<'_>) -> TestResult<McpReply> {
        let host = match (request.tcp, request.host) {
            (_, Some(host)) => host.to_owned(),
            (true, None) => self.address.to_string(),
            (false, None) => "localhost".to_owned(),
        };
        let mut builder = Request::builder()
            .method(request.method)
            .uri(request.path)
            .header("Host", host)
            .header("Accept", "application/json, text/event-stream");
        if !request
            .extra
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))
        {
            builder = builder.header("Content-Type", "application/json");
        }
        if !request
            .extra
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("MCP-Protocol-Version"))
        {
            builder = builder.header("MCP-Protocol-Version", "2025-11-25");
        }
        if let Some(token) = request.token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        for (name, value) in request.extra {
            builder = builder.header(*name, *value);
        }
        let body = match (request.raw, request.message) {
            (Some(raw), _) => Bytes::copy_from_slice(raw),
            (None, Some(message)) => Bytes::from(serde_json::to_vec(message)?),
            (None, None) => Bytes::new(),
        };
        let http_request = builder.body(Full::new(body))?;
        let response = if request.tcp {
            send(TcpStream::connect(self.address).await?, http_request).await?
        } else {
            send(UnixStream::connect(&self.socket).await?, http_request).await?
        };
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await?.to_bytes();
        let body = serde_json::from_slice(&bytes)
            .ok()
            .or_else(|| {
                String::from_utf8_lossy(&bytes)
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .find_map(|data| serde_json::from_str(data.trim()).ok())
            })
            .unwrap_or(Value::Null);
        Ok(McpReply {
            status,
            headers,
            bytes,
            body,
        })
    }

    /// POSTs `message` to `/mcp` with `token`, over TCP or the Unix socket.
    async fn mcp(&self, tcp: bool, token: Option<&str>, message: &Value) -> TestResult<McpReply> {
        self.mcp_send(McpRequest {
            tcp,
            token,
            message: Some(message),
            ..McpRequest::default()
        })
        .await
    }

    /// Registers `name` as the local administrator; returns its token.
    async fn register(&self, name: &str) -> TestResult<String> {
        let (status, registered) = self
            .rpc_as(
                false,
                None,
                json!({"method":"register_agent","params":{"name":name}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "register_agent failed");
        Ok(registered["result"]["token"]
            .as_str()
            .ok_or("missing token")?
            .to_owned())
    }
}

fn mcp_call(id: u64, tool: &str, arguments: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments } })
}

fn mcp_list(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/list" })
}

/// H1, H2: `/mcp` needs a valid agent token on both listeners. A tokenless
/// request is 401 with the Bearer challenge, never the local administrator
/// (a tokenless Unix-socket RPC is the administrator); a bogus, rotated or
/// disabled token is 401; a session id grants nothing (ADR 0002).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_requires_an_agent_token_on_both_listeners() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let rotated = h.register("rotated-agent").await?;
    let disabled = h.register("disabled-agent").await?;
    for (method, agent) in [
        ("rotate_agent_token", "rotated-agent"),
        ("disable_agent", "disabled-agent"),
    ] {
        let (status, _) = h
            .rpc_as(
                false,
                None,
                json!({"method":method,"params":{"agent":agent}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{method} failed");
    }
    let whoami = mcp_call(1, "board_whoami", &json!({}));
    for tcp in [false, true] {
        for token in [
            None,
            Some("bat_bogus"),
            Some(rotated.as_str()),
            Some(disabled.as_str()),
        ] {
            let reply = h
                .mcp_send(McpRequest {
                    tcp,
                    token,
                    message: Some(&whoami),
                    extra: &[("Mcp-Session-Id", "a-session-grants-nothing")],
                    ..McpRequest::default()
                })
                .await?;
            assert_eq!(
                reply.status,
                StatusCode::UNAUTHORIZED,
                "tcp={tcp}: the request was not refused"
            );
            assert_eq!(
                reply
                    .headers
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok()),
                Some("Bearer realm=\"fleet-board\""),
                "tcp={tcp}"
            );
            assert!(reply.no_store(), "tcp={tcp}");
            assert_eq!(reply.body["error"]["code"], "unauthorized", "tcp={tcp}");
        }
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_discovery_omits_join_when_membership_requires_a_grant() -> TestResult {
    for hosted in [false, true] {
        let h = Harness::start_gated(None, None, "127.0.0.1:0", McpMode::On(None), None, hosted)
            .await?;
        let reply = h.mcp(true, Some(&h.token), &mcp_list(1)).await?;
        assert_eq!(reply.status, StatusCode::OK);
        let tools = reply.body["result"]["tools"].as_array().ok_or("tools")?;
        assert!(tools.iter().any(|tool| tool["name"] == "board_get"));
        for name in ["board_join", "board_leave"] {
            assert_eq!(tools.iter().any(|tool| tool["name"] == name), !hosted);
        }
        h.finish().await?;
    }
    Ok(())
}

/// A6, H3 to H6: with a token, `/mcp` serves the tool registry on both
/// listeners and on the loopback aliases (#84), with `no-store`; GET and
/// DELETE are 405; a foreign Origin is 403; the never-exposed methods have
/// no tool; `?toolsets=` widens the listing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_serves_tools_on_both_listeners_and_alias_hosts() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let port = h.address.port();
    let list = mcp_list(1);
    for tcp in [false, true] {
        let reply = h.mcp(tcp, Some(&h.token), &list).await?;
        assert_eq!(reply.status, StatusCode::OK, "tools/list failed");
        assert!(reply.no_store(), "tcp={tcp}");
        let names: Vec<&str> = reply.body["result"]["tools"]
            .as_array()
            .ok_or("tools")?
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(
            names.contains(&"board_task_claim_next"),
            "board_task_claim_next is not listed"
        );
        assert!(
            !names.contains(&"board_status_create"),
            "core is the default"
        );
        assert!(
            !names.iter().any(
                |name| ["rotate", "register", "shutdown", "backup", "disable"]
                    .iter()
                    .any(|word| name.contains(word))
            ),
            "an administrator tool is listed"
        );
    }
    for host in [format!("localhost:{port}"), format!("[::1]:{port}")] {
        let reply = h
            .mcp_send(McpRequest {
                host: Some(&host),
                token: Some(&h.token),
                message: Some(&mcp_call(2, "board_whoami", &json!({}))),
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(reply.tool_ok()["agent"]["name"], "test-agent", "{host}");
        assert!(reply.no_store(), "{host}");
    }
    let all = h
        .mcp_send(McpRequest {
            path: "/mcp?toolsets=all",
            token: Some(&h.token),
            message: Some(&list),
            ..McpRequest::default()
        })
        .await?;
    assert!(
        all.body.to_string().contains("\"board_status_create\""),
        "board_status_create is not listed"
    );
    let hidden = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(3, "board_rotate_agent_token", &json!({})),
        )
        .await?;
    assert_eq!(
        hidden.body["error"]["code"], -32602,
        "board_rotate_agent_token is not hidden"
    );
    for method in ["GET", "DELETE"] {
        let reply = h
            .mcp_send(McpRequest {
                method,
                token: Some(&h.token),
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert!(reply.no_store(), "{method}");
    }
    let foreign = h
        .mcp_send(McpRequest {
            token: Some(&h.token),
            message: Some(&list),
            extra: &[("Origin", "http://evil.example")],
            ..McpRequest::default()
        })
        .await?;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    assert!(foreign.headers.get("access-control-allow-origin").is_none());
    h.finish().await
}

/// H7, H10: a body over 1 MiB is refused; without `--mcp-http`, `/mcp` is
/// 404 and the manifest has no `mcp.http`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_refuses_large_bodies_and_is_absent_when_off() -> TestResult {
    let on = Harness::start_with_mcp().await?;
    let big = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "board_comment_add",
        "arguments": { "item": "web#1", "body": "x".repeat(2 * 1024 * 1024) } } });
    let reply = on.mcp(true, Some(&on.token), &big).await?;
    assert_eq!(
        reply.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "the large body was not refused"
    );
    // A body that is not valid JSON, or valid JSON that is no JSON-RPC
    // message, is HTTP 400 with a JSON-RPC error (rmcp 3.12; rmcp 3.10 sent
    // HTTP 415); an unsupported Content-Type stays HTTP 415.
    for (raw, code, id) in [
        (&b"{"[..], -32700, Value::Null),
        (&b""[..], -32700, Value::Null),
        (&b"[]"[..], -32600, Value::Null),
        (
            &br#"{"jsonrpc":"1.0","id":8,"method":"ping"}"#[..],
            -32600,
            json!(8),
        ),
    ] {
        let reply = on
            .mcp_send(McpRequest {
                token: Some(&on.token),
                raw: Some(raw),
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{raw:?}");
        assert_eq!(reply.headers["content-type"], "application/json", "{raw:?}");
        assert_eq!(reply.body["error"]["code"], code, "{raw:?}");
        assert_eq!(reply.body["id"], id, "{raw:?}");
    }
    let unsupported = on
        .mcp_send(McpRequest {
            token: Some(&on.token),
            message: Some(&mcp_list(1)),
            extra: &[("Content-Type", "text/plain")],
            ..McpRequest::default()
        })
        .await?;
    assert_eq!(unsupported.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let announces = |welcome: &Value| {
        welcome["manifest"]["features"]
            .as_array()
            .is_some_and(|features| features.contains(&json!("mcp.http")))
    };
    let hello: Value = serde_json::from_slice(
        &on.uds(get("/api/v1/hello")?)
            .await?
            .into_body()
            .collect()
            .await?
            .to_bytes(),
    )?;
    assert!(announces(&hello), "hello does not announce MCP");
    on.finish().await?;

    let off = Harness::start().await?;
    for tcp in [false, true] {
        let reply = off
            .mcp(
                tcp,
                Some(&off.token),
                &mcp_call(1, "board_whoami", &json!({})),
            )
            .await?;
        assert_eq!(
            reply.status,
            StatusCode::NOT_FOUND,
            "tcp={tcp}: /mcp is not absent"
        );
        assert!(reply.no_store(), "tcp={tcp}");
    }
    let hello: Value = serde_json::from_slice(
        &off.uds(get("/api/v1/hello")?)
            .await?
            .into_body()
            .collect()
            .await?
            .to_bytes(),
    )?;
    assert!(!announces(&hello), "hello announces MCP");
    off.finish().await
}

/// A5 over HTTP, H8, H9: inline waits match, an agent's waits share one cap
/// across requests (the ninth is `rate_limited`), and a revoked token ends
/// every open wait with `unauthorized`; the old token then gets 401.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_waits_match_share_a_cap_and_end_on_revocation() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "web").await?;
    let sender = h.register("sender-agent").await?;

    // A task wait matches when the task reaches its status.
    let waiting = {
        let h = Arc::clone(&h);
        let item = item.clone();
        tokio::spawn(async move {
            h.mcp(
                true,
                Some(&h.token),
                &mcp_call(
                    1,
                    "board_task_wait",
                    &json!({ "item": item, "status": "done", "timeout_secs": 30 }),
                ),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"done"}}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "move_item failed");
    let matched = waiting.await??;
    assert_eq!(matched.tool_ok()["matched"], true, "the wait did not match");

    // An inbox wait matches a message sent while it waits.
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move {
            h.mcp(
                false,
                Some(&h.token),
                &mcp_call(
                    2,
                    "board_inbox_wait",
                    &json!({ "from": "sender-agent", "timeout_secs": 30 }),
                ),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"ready","body":"hello"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let matched = waiting.await??;
    assert_eq!(matched.tool_ok()["matched"], true, "the wait did not match");

    // Eight waits hold the agent's cap across eight requests.
    let open: Vec<_> = (0..8)
        .map(|n| {
            let h = Arc::clone(&h);
            let item = item.clone();
            tokio::spawn(async move {
                h.mcp(
                    n % 2 == 0,
                    Some(&h.token),
                    &mcp_call(
                        10 + n,
                        "board_inbox_wait",
                        &json!({ "about": item, "timeout_secs": 60 }),
                    ),
                )
                .await
            })
        })
        .collect();
    let mut refused = None;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let ninth = h
            .mcp(
                true,
                Some(&h.token),
                &mcp_call(
                    20,
                    "board_inbox_wait",
                    &json!({ "about": item, "timeout_secs": 1 }),
                ),
            )
            .await?;
        if ninth.body["result"]["isError"] == true {
            refused = Some(ninth);
            break;
        }
    }
    let refused = refused.ok_or("the ninth wait was never refused")?;
    assert_eq!(
        refused.tool_error_code(),
        "rate_limited",
        "{}",
        refused.body
    );

    // Revoking the token ends every open wait at once.
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    for wait in open {
        let ended = tokio::time::timeout(Duration::from_secs(5), wait).await???;
        // A token revoked during a call gets 401 with the challenge at the
        // reply's last check (ADR 0002, "Errors").
        assert_eq!(
            ended.status,
            StatusCode::UNAUTHORIZED,
            "the wait did not end with a 401"
        );
        assert!(
            ended.headers.contains_key("www-authenticate"),
            "no challenge on a revocation during a wait"
        );
    }
    let old = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(30, "board_whoami", &json!({})),
        )
        .await?;
    assert_eq!(old.status, StatusCode::UNAUTHORIZED);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Findings 3, 4 and 7 of review run 1: the HTTP task wait refuses an unknown
/// status name at once, sees a status the task enters and leaves at once
/// (each event carries the state it recorded), and sees a status rename that
/// makes the task's current status name match, as the stdio wait does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_sees_passing_statuses_and_renames() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "sem").await?;
    let wait = |id: u64, item: &str, status: &str| {
        let h = Arc::clone(&h);
        let message = mcp_call(
            id,
            "board_task_wait",
            &json!({ "item": item, "status": status, "timeout_secs": 30 }),
        );
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };

    let unknown = tokio::time::timeout(Duration::from_secs(5), wait(1, &item, "Dnoe")).await???;
    assert_eq!(
        unknown.tool_error_code(),
        "invalid_request",
        "{}",
        unknown.body
    );
    assert!(
        !unknown.body.to_string().contains("Dnoe"),
        "the unknown status error repeats the status"
    );

    let passing = wait(2, &item, "In Review");
    tokio::time::sleep(Duration::from_millis(300)).await;
    for status in ["In Review", "Done"] {
        let (code, _) = h
            .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":status}}}))
            .await?;
        assert_eq!(code, StatusCode::OK, "move_item failed");
    }
    let passed = passing.await??;
    assert_eq!(passed.tool_ok()["matched"], true, "the wait did not match");

    let (code, second) = h
        .rpc(json!({"method":"create_item","params":{"board":"sem","kind":"task","title":"Renamed"}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "create_item failed");
    let second = second["result"]["item"]["id"]
        .as_str()
        .ok_or("id")?
        .to_owned();
    let renamed = wait(3, &second, "Queued");
    tokio::time::sleep(Duration::from_millis(300)).await;
    for (from, to) in [("Queued", "Later"), ("Backlog", "Queued")] {
        let (code, _) = h
            .rpc(json!({"method":"update_status","params":{"board":"sem","kind":"task","status":from,"name":to}}))
            .await?;
        assert_eq!(code, StatusCode::OK, "update_status failed");
    }
    let renamed = tokio::time::timeout(Duration::from_secs(10), renamed).await???;
    assert_eq!(renamed.tool_ok()["matched"], true, "the wait did not match");

    // A project is not a task.
    let (code, project) = h
        .rpc(json!({"method":"create_item","params":{"board":"sem","kind":"project","title":"Plan"}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "create_item failed");
    let project = project["result"]["item"]["id"]
        .as_str()
        .ok_or("id")?
        .to_owned();
    let refused =
        tokio::time::timeout(Duration::from_secs(5), wait(4, &project, "Done")).await???;
    assert_eq!(
        refused.tool_error_code(),
        "invalid_request",
        "{}",
        refused.body
    );

    // A wait whose board is deleted ends as `item_deleted`.
    let (code, last) = h
        .rpc(json!({"method":"create_item","params":{"board":"sem","kind":"task","title":"Last"}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "create_item failed");
    let last = last["result"]["item"]["id"]
        .as_str()
        .ok_or("id")?
        .to_owned();
    let doomed = wait(5, &last, "Done");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (code, _) = h
        .rpc(json!({"method":"delete_board","params":{"board":"sem"}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "delete_board failed");
    let doomed = tokio::time::timeout(Duration::from_secs(10), doomed).await???;
    assert_eq!(
        doomed.tool_ok(),
        &json!({ "matched": false, "reason": "item_deleted" }),
        "the wait did not end with item_deleted"
    );
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Finding 2 of review run 1: a wait result is checked against the
/// credential again before it is returned, so a match that is ready as the
/// token is revoked answers `unauthorized`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wait_result_is_rechecked_against_a_revoked_token() -> TestResult {
    use board_http::test_support::mcp_wait_recheck;
    let h = Harness::start_with_mcp().await?;
    let auth = h.board.authenticate(&h.token).await?;
    assert_eq!(mcp_wait_recheck(&h.board, &auth, Ok(7)).await?, 7);
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    let refused = mcp_wait_recheck(&h.board, &auth, Ok(7))
        .await
        .err()
        .ok_or("a revoked token answered a wait")?;
    assert_eq!(refused.code, board_protocol::ErrorCode::Unauthorized);
    let passed = mcp_wait_recheck::<u8>(
        &h.board,
        &auth,
        Err(board_protocol::ApiError::not_found("gone")),
    )
    .await
    .err()
    .ok_or("an error result stays an error")?;
    assert_eq!(passed.code, board_protocol::ErrorCode::NotFound);
    h.finish().await
}

/// A `MakeWriter` into one shared buffer.
#[derive(Clone, Default)]
struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Finding 1 of review run 1 (AGENTS.md: message text is never logged): with
/// every target at `trace`, the daemon's filter still keeps rmcp's request
/// and result payloads, and so message text, out of the log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_never_logs_tool_arguments_or_message_text() -> TestResult {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::filter::{EnvFilter, FilterExt as _, filter_fn};
    use tracing_subscriber::layer::SubscriberExt as _;
    let log = Captured::default();
    let writer = log.clone();
    let filter = EnvFilter::new("trace").and(filter_fn(board_http::log_allowed));
    let subscriber = tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .with_filter(filter),
    );
    // The process-wide subscriber: tracing caches callsite interest for the
    // whole process, so a thread-local one misses events while other tests
    // run. No other test in this binary installs one.
    tracing::subscriber::set_global_default(subscriber)?;
    // The driver and TLS targets pass only at `error`; the platform
    // verifier's target never passes, at any level.
    for target_marker in ["driver-trace-marker", "driver-debug-marker"] {
        tracing::trace!(target: "tokio_postgres::connection", "{target_marker}");
        tracing::debug!(target: "rustls::client::hs", "{target_marker}");
    }
    tracing::error!(target: "tokio_postgres::connection", "driver-error-marker");
    tracing::error!(target: "rustls::client::hs", "tls-error-marker");
    tracing::error!(target: "rustls_platform_verifier::verification", "verifier-error-marker");
    tracing::trace!(target: "rustls_platform_verifier", "verifier-trace-marker");
    let h = Harness::start_with_mcp().await?;
    let secret = "message-text-that-must-never-be-logged";
    let sent = h
        .mcp(
            false,
            Some(&h.token),
            &mcp_call(
                1,
                "board_inbox_send",
                &json!({ "recipients": ["test-agent"], "subject": secret, "body": secret }),
            ),
        )
        .await?;
    // The failure messages in this test name a check only: a reply can hold
    // the message text or a token.
    assert!(
        sent.status == StatusCode::OK && sent.body["result"]["isError"] == false,
        "board_inbox_send: not a tool result"
    );
    let list = h
        .mcp(
            false,
            Some(&h.token),
            &mcp_call(2, "board_inbox_list", &json!({})),
        )
        .await?;
    assert!(
        list.body.to_string().contains(secret),
        "board_inbox_list: no message text"
    );
    // A token sent as a tool name is repeated neither in the error nor in
    // the log (rmcp logs a handler's whole error at `warn`).
    let sent_token = format!("bat_{}", "q7".repeat(26));
    let unknown = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(3, &format!("board_{sent_token}"), &json!({})),
        )
        .await?;
    assert!(
        unknown.body["error"]["code"] == -32602,
        "unknown tool: another error code"
    );
    assert!(
        !unknown.body.to_string().contains(&sent_token),
        "unknown tool: the error repeats the tool name"
    );
    // A plain name gets the same reply.
    let plain = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(5, "board_plain_name_marker", &json!({})),
        )
        .await?;
    assert!(
        !plain.body.to_string().contains("plain_name_marker"),
        "unknown tool: the error repeats a plain tool name"
    );
    // rmcp logs a request it rejects at `warn`, with the parse error, which
    // can repeat what the client sent.
    let client_text = "client-text-that-must-never-be-logged";
    let rejected =
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": client_text });
    h.mcp(true, Some(&h.token), &rejected).await?;
    // A refused write logs `write.token_refused` with the
    // method and the field only, over RPC and over MCP, and never the text.
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"guard-log"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board");
    let (status, _) = h
        .rpc(json!({"method":"create_item","params":{"board":"guard-log","kind":"task","title":"Log target"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item");
    let (status, refused) = h
        .rpc(json!({"method":"add_comment","params":{"item":"guard-log#1","body":marked("invisible")}}))
        .await?;
    assert_token_refused(status, &refused, "body", "rpc add_comment");
    let refused = h
        .mcp(
            false,
            Some(&h.token),
            &mcp_call(
                5,
                "board_comment_add",
                &json!({ "item": "guard-log#1", "body": marked("plain") }),
            ),
        )
        .await?;
    // Not `tool_error_code`: its failure prints the reply, which can hold the text.
    let context = "mcp board_comment_add";
    assert!(
        refused.body["result"]["isError"] == true,
        "{context}: not a tool error"
    );
    let error = &refused.body["result"]["structuredContent"]["error"];
    assert!(error["code"] == "invalid_request", "{context}: code");
    assert!(
        error["details"]["reason"] == "token_in_text",
        "{context}: reason"
    );
    assert!(error["details"]["field"] == "body", "{context}: field");
    assert!(error["retryable"] == false, "{context}: retryable");
    assert_no_echo(&refused.body.to_string(), context);
    // A task wait whose page read meets a stored event that does not decode
    // logs a fixed error class, never the store error's text. The first
    // page read waits for a query
    // permit while an event after the wait's cursor is added and spoiled.
    let stored_text = "stored-text-that-must-never-be-logged";
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"wait-log"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board wait-log");
    let (status, _) = h
        .rpc(json!({"method":"create_item","params":{"board":"wait-log","kind":"task","title":"Wait target"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item wait-log");
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    let waited = mcp_call(
        6,
        "board_task_wait",
        &json!({ "item": "wait-log#1", "status": "Done", "timeout_secs": 30 }),
    );
    let spoil = async {
        until("the wait's read waited for a query permit", || {
            std::future::ready(Ok(board_store_sqlite::test_support::query_permit_users(
                &h.sqlite,
            ) > 1))
        })
        .await?;
        let head = h.board.store().head().await?;
        let (status, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":"wait-log#1","body":"note"}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment wait-log");
        let db = h.temp.path().join("board.db");
        let after = i64::try_from(head.seq.0)?;
        // A JSON string where an event belongs, so the read fails to decode.
        let spoil_sql = format!("UPDATE events SET data = '\"{stored_text}\"' WHERE seq > ?1");
        tokio::task::spawn_blocking(move || -> TestResult {
            let connection = board_store_sqlite::test_support::Connection::open(db)?;
            connection.busy_timeout(Duration::from_secs(5))?;
            let changed = connection.execute(&spoil_sql, [after])?;
            assert!(changed >= 1, "no event to spoil");
            Ok(())
        })
        .await??;
        drop(held);
        TestResult::Ok(head)
    };
    let (ended, spoiled) = tokio::join!(h.mcp(true, Some(&h.token), &waited), spoil);
    let head = spoiled?.to_string();
    assert_eq!(
        ended?.tool_error_code(),
        "unavailable",
        "the failed read did not end the wait as unavailable"
    );
    // The same spoiled row through an `events_after` read (the store's
    // internal error) and through the event stream's replay (the hub).
    let (status, _) = h
        .rpc(json!({"method":"events_after","params":{"after":head}}))
        .await?;
    assert_ne!(status, StatusCode::OK, "events_after read the spoiled row");
    let request = Request::builder()
        .uri("/api/v1/events")
        .header("Last-Event-ID", head.as_str())
        .body(Full::new(Bytes::new()))?;
    let response = h.uds(request).await?;
    // The replay meets the row and ends the stream; the body is not checked.
    let _ = tokio::time::timeout(Duration::from_secs(5), response.into_body().collect()).await;
    h.finish().await?;
    let text = String::from_utf8(log.0.lock().map_err(|_| "poisoned")?.clone())?;
    assert!(
        text.contains("budgeted page read failed"),
        "the subscriber did not see the failed page read"
    );
    assert!(
        text.contains("daemon.store.failed"),
        "the subscriber did not see the internal store error"
    );
    assert!(
        text.contains("event hub store read failed"),
        "the subscriber did not see the failed replay"
    );
    assert!(
        !text.contains(stored_text),
        "the log carried stored text from a store error"
    );
    assert!(
        text.contains("driver-error-marker") && text.contains("tls-error-marker"),
        "the driver and TLS targets dropped their error events"
    );
    assert!(
        !text.contains("driver-trace-marker") && !text.contains("driver-debug-marker"),
        "a driver or TLS target logged below error"
    );
    assert!(
        !text.contains("verifier-error-marker") && !text.contains("verifier-trace-marker"),
        "the platform verifier's target logged"
    );
    let refusals: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("write.token_refused"))
        .collect();
    // The subscriber is process-wide, so it also sees the refusals of other
    // tests that run meanwhile (token_guard_refuses_every_stored_text_field):
    // this test's two are among them, and every refusal event carries the
    // method and the field path only.
    let ours = refusals
        .iter()
        .filter(|line| line.ends_with("write.token_refused method=\"add_comment\" field=\"body\""))
        .count();
    // The messages give counts only: a log line that breaks the rule can
    // hold the text.
    assert!(
        ours >= 2,
        "one event per refusal: {ours} of {} refusal lines",
        refusals.len()
    );
    for line in &refusals {
        assert!(line.contains("WARN"), "a refusal line is not at WARN");
        let fields = line
            .split_once("write.token_refused ")
            .map_or("", |(_, fields)| fields);
        let plain = |value: &str| {
            value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .is_some_and(|v| {
                    !v.is_empty()
                        && v.bytes().all(|b| {
                            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'[' | b']')
                        })
                })
        };
        let only_method_and_field = fields.split_once(' ').is_some_and(|(method, field)| {
            method.strip_prefix("method=").is_some_and(plain)
                && field.strip_prefix("field=").is_some_and(plain)
        });
        assert!(
            only_method_and_field,
            "a refusal line has more than the method and the field"
        );
    }
    assert_no_echo(&text, "log");
    assert!(
        text.contains("mcp.tool_call"),
        "the subscriber saw the calls"
    );
    assert!(!text.contains(secret), "the log carried message text");
    assert!(
        !text.contains(&sent_token),
        "the log carried a token sent as a tool name"
    );
    assert!(
        !text.contains(client_text),
        "the log carried the client's own text"
    );
    assert!(!text.contains(&h_token_prefix()), "the log carried a token");
    Ok(())
}

fn h_token_prefix() -> String {
    "Bearer bat_".to_owned()
}

/// Finding 5 of review run 2: over stateless HTTP, `notifications/cancelled`
/// ends the agent's own wait with that request id and frees its permits; it
/// never ends another agent's wait. The test waits on the server's count of
/// open waits, so no probe can take a permit before the eight waits hold
/// theirs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_cancelled_waits_end_and_free_their_permits() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "cancel").await?;
    let other = h.register("other-agent").await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let open_waits = || board_http::test_support::mcp_open_waits(agent);
    let open: Vec<_> = (0..8u64)
        .map(|n| {
            let h = Arc::clone(&h);
            let item = item.clone();
            tokio::spawn(async move {
                h.mcp(
                    n % 2 == 0,
                    Some(&h.token),
                    &mcp_call(
                        60 + n,
                        "board_inbox_wait",
                        &json!({ "about": item, "timeout_secs": 60 }),
                    ),
                )
                .await
            })
        })
        .collect();
    let probe = |id: u64| {
        mcp_call(
            id,
            "board_inbox_wait",
            &json!({ "about": item, "timeout_secs": 1 }),
        )
    };
    until("the eight waits are open", || {
        std::future::ready(Ok(open_waits() == 8))
    })
    .await?;
    let ninth = h.mcp(true, Some(&h.token), &probe(70)).await?;
    assert_eq!(
        ninth.tool_error_code(),
        "rate_limited",
        "the ninth wait was not refused"
    );
    let cancel = |id: u64| {
        json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "test" } })
    };
    // Another agent's cancellation names the same id, and ends nothing.
    let foreign = h.mcp(true, Some(&other), &cancel(60)).await?;
    assert!(foreign.status.is_success(), "{}", foreign.status);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        open.iter().all(|wait| !wait.is_finished()),
        "another agent ended a wait"
    );
    for n in 0..8u64 {
        let reply = h.mcp(n % 2 == 1, Some(&h.token), &cancel(60 + n)).await?;
        assert!(reply.status.is_success(), "{}", reply.status);
    }
    for wait in open {
        let ended = tokio::time::timeout(Duration::from_secs(5), wait).await???;
        assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.status);
    }
    until("the cancelled waits freed their permits", || {
        std::future::ready(Ok(open_waits() == 0))
    })
    .await?;
    let after = h.mcp(true, Some(&h.token), &probe(71)).await?;
    assert_eq!(after.tool_ok()["reason"], "timeout", "{}", after.body);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Findings 1 and 6 of review run 3: the HTTP task wait applies each event's
/// recorded status in log order, also across boards, so a status the task
/// enters and leaves on its new board is seen. Real events (a move to
/// another board, then into `Done` and out again) are fed through the wait's
/// event step after the fact, so the result does not depend on timing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_task_wait_follows_recorded_statuses_across_boards() -> TestResult {
    use board_core::{BoardId, EventBody, ItemId, ItemKind, Status, StatusId, StatusName};
    use board_http::test_support::{McpStatus, McpStep, McpTaskWatch};
    use board_mcp::TaskCondition;
    let h = Harness::start_with_mcp().await?;
    let item = create_item(&h, "from").await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"to"}}))
        .await?;
    assert_eq!(status, StatusCode::OK);
    let (_, read) = h
        .rpc(json!({"method":"get_item","params":{"item":item}}))
        .await?;
    // The card's fields are flattened into the item on the wire.
    let card = &read["result"]["item"];
    let (_, listed) = h
        .rpc(json!({"method":"list_statuses","params":{"board":"from","kind":"task"}}))
        .await?;
    let statuses: Vec<Status> = serde_json::from_value(listed["result"]["statuses"].clone())?;
    let after = listed["result"]["cursor"].clone();
    let id: ItemId = serde_json::from_value(card["id"].clone())?;
    let board: BoardId = serde_json::from_value(card["board_id"].clone())?;
    let status: StatusId = serde_json::from_value(card["status_id"].clone())?;
    let mut watch = McpTaskWatch::new(
        board,
        ItemKind::Task,
        status,
        statuses.iter().map(McpStatus::from_status).collect(),
    );
    let done = TaskCondition::Status(StatusName::parse("Done")?);
    assert!(!watch.meets(&done));

    for step in [
        json!({"method":"move_item_board","params":{"item":item,"to_board":"to"}}),
        json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}),
        json!({"method":"move_item","params":{"item":item,"to":{"status":"In Progress"}}}),
    ] {
        let (status, _) = h.rpc(step).await?;
        assert_eq!(status, StatusCode::OK, "move_item failed");
    }
    let (_, batch) = h
        .rpc(json!({"method":"events_after","params":{"after":after,"boards":[],"limit":500}}))
        .await?;
    let mut matched = false;
    for envelope in batch["result"]["events"].as_array().ok_or("events")? {
        let body: EventBody =
            serde_json::from_value(json!({ "kind": envelope["kind"], "data": envelope["data"] }))?;
        let board: Option<BoardId> = serde_json::from_value(envelope["board"].clone())?;
        let step = watch.apply(id, board, &body);
        assert_ne!(step, McpStep::Confirm, "an event confirmed the wait");
        matched |= watch.meets(&done);
    }
    assert!(matched, "the wait never saw Done on the new board");
    assert!(!watch.meets(&done), "the task left Done again");
    h.finish().await
}

/// Findings 2 and 3 of review run 3: an error that rmcp makes itself (here
/// a refused `MCP-Protocol-Version`) has its token redacted, and a second
/// call with the id of a call still in progress is refused, so a
/// cancellation names exactly one call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_redacts_rmcp_errors_and_refuses_a_duplicate_call_id() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "dup").await?;
    let header_token = format!("bat_{}", "z3".repeat(26));
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": { "name": "t", "version": "1" } } });
    let refused = h
        .mcp_send(McpRequest {
            token: Some(&h.token),
            message: Some(&init),
            extra: &[("MCP-Protocol-Version", header_token.as_str())],
            ..McpRequest::default()
        })
        .await?;
    assert!(
        !refused.body.to_string().contains(&header_token),
        "{}",
        refused.status
    );

    let query_token = format!("bat_{}", "k4".repeat(26));
    let path = format!("/mcp?toolsets={query_token}");
    let refused = h
        .mcp_send(McpRequest {
            path: &path,
            token: Some(&h.token),
            message: Some(&mcp_list(2)),
            ..McpRequest::default()
        })
        .await?;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        refused.status
    );
    assert!(
        !refused.body.to_string().contains(&query_token),
        "{}",
        refused.status
    );

    // Ids as rmcp reads them: a cancellation with `81` ends the call `81.0`,
    // and `82.0` is the same id as a running `82`.
    let integral = {
        let h = Arc::clone(&h);
        let message = json!({ "jsonrpc": "2.0", "id": 81.0, "method": "tools/call", "params": {
            "name": "board_inbox_wait", "arguments": { "about": item, "timeout_secs": 30 } } });
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    let running = {
        let h = Arc::clone(&h);
        let message = mcp_call(
            82,
            "board_inbox_wait",
            &json!({ "about": item, "timeout_secs": 30 }),
        );
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let same = json!({ "jsonrpc": "2.0", "id": 82.0, "method": "tools/call", "params": {
        "name": "board_inbox_wait", "arguments": { "about": item, "timeout_secs": 1 } } });
    let same = h.mcp(false, Some(&h.token), &same).await?;
    assert_eq!(same.body["error"]["code"], -32600, "{}", same.status);
    for id in [81, 82] {
        let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id } });
        h.mcp(true, Some(&h.token), &cancel).await?;
    }
    for wait in [integral, running] {
        let ended = tokio::time::timeout(Duration::from_secs(5), wait).await???;
        assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.status);
    }

    // A duplicate string id is echoed redacted.
    let id_token = format!("bat_{}", "m5".repeat(26));
    let tokened = json!({ "jsonrpc": "2.0", "id": id_token, "method": "tools/call", "params": {
        "name": "board_inbox_wait", "arguments": { "about": item, "timeout_secs": 30 } } });
    let holding = {
        let h = Arc::clone(&h);
        let tokened = tokened.clone();
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &tokened).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let echoed = h.mcp(false, Some(&h.token), &tokened).await?;
    assert_eq!(echoed.body["error"]["code"], -32600, "{}", echoed.status);
    assert!(
        !echoed.body.to_string().contains(&id_token),
        "{}",
        echoed.status
    );
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": id_token } });
    h.mcp(true, Some(&h.token), &cancel).await?;
    let ended = tokio::time::timeout(Duration::from_secs(5), holding).await???;
    assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.status);
    // A tool error passes through the same redaction: its id is redacted.
    assert!(
        !ended.body.to_string().contains(&id_token),
        "{}",
        ended.status
    );

    let wait = mcp_call(
        80,
        "board_inbox_wait",
        &json!({ "about": item, "timeout_secs": 30 }),
    );
    let first = {
        let h = Arc::clone(&h);
        let wait = wait.clone();
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &wait).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let second = h.mcp(false, Some(&h.token), &wait).await?;
    assert_eq!(
        second.body["error"]["code"], -32600,
        "a duplicate call id was not refused"
    );
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 80 } });
    h.mcp(true, Some(&h.token), &cancel).await?;
    let ended = tokio::time::timeout(Duration::from_secs(5), first).await???;
    assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.body);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Finding 5 of review run 3: a cancellation whose token is revoked while
/// its body uploads is refused, so it cannot end the wait that the new token
/// started.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_revoked_token_cannot_cancel_during_a_slow_upload() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "slow").await?;
    let (body, frames) =
        tokio::sync::mpsc::channel::<Result<Frame<Bytes>, std::convert::Infallible>>(1);
    let request = Request::builder()
        .method("POST")
        .uri(board_protocol::PATH_MCP)
        .header("Host", h.address.to_string())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-11-25")
        .header("Authorization", &h.bearer)
        .body(StreamBody::new(
            tokio_stream::wrappers::ReceiverStream::new(frames),
        ))?;
    let slow = tokio::spawn(send(TcpStream::connect(h.address).await?, request));
    tokio::time::sleep(Duration::from_millis(300)).await;
    // No flag before the commit: the upload ends on the confirmed
    // revocation (401), not on the pending change (a retryable 503).
    board_daemon::test_support::skip_precommit_revocation(&h.board);
    let (status, rotated) = h
        .rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    let fresh = rotated["result"]["token"]
        .as_str()
        .ok_or("the rotation returned no token")?
        .to_owned();
    let wait = {
        let h = Arc::clone(&h);
        let fresh = fresh.clone();
        let message = mcp_call(
            91,
            "board_inbox_wait",
            &json!({ "about": item, "timeout_secs": 30 }),
        );
        tokio::spawn(async move { h.mcp(true, Some(&fresh), &message).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 91 } });
    let _ = body
        .send(Ok(Frame::data(Bytes::from(serde_json::to_vec(&cancel)?))))
        .await;
    drop(body);
    let response = tokio::time::timeout(Duration::from_secs(5), slow).await???;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !wait.is_finished(),
        "a revoked token cancelled the new token's wait"
    );
    h.mcp(true, Some(&fresh), &cancel).await?;
    let ended = tokio::time::timeout(Duration::from_secs(5), wait).await???;
    assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.body);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// A task wait whose budgeted page read finds that its cursor left the
/// retained log (`snapshot_required`, here from a test hook) takes a new
/// snapshot; when it then times out, the result says so with
/// `may_have_missed: true` (#217 review run 5, R5-D02).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_task_wait_timeout_after_snapshot_required_says_so() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let item = create_item(&h, "resnap").await?;
    board_store_sqlite::test_support::fail_next_events_after_budgeted(
        &h.sqlite,
        board_store::StoreError::SnapshotRequired,
    );
    let ended = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(
                1,
                "board_task_wait",
                &json!({ "item": item, "status": "Done", "timeout_secs": 1 }),
            ),
        )
        .await?;
    let result = ended.tool_ok();
    assert_eq!(result["matched"], false, "the wait matched");
    assert_eq!(result["reason"], "timeout", "the wait did not time out");
    assert_eq!(
        result["may_have_missed"], true,
        "a timeout after snapshot_required does not say so"
    );
    h.finish().await
}

/// A store that never serves an operation answers over HTTP with 501,
/// `unsupported`, `retryable: false` and `details.reason: store_unsupported`,
/// and the fixed message. The real store returns the gap from the event read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_gap_answers_501_over_http() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    board_store_sqlite::test_support::fail_next_events_after_budgeted(
        &h.sqlite,
        board_store::StoreError::Unsupported("member-scoped event reads"),
    );
    let after = board_core::Cursor::start(h.board.store().store_id());
    let (status, reply) = h
        .rpc(json!({"method":"events_after","params":{"after":after,"budgeted":true}}))
        .await?;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{reply}");
    assert_eq!(
        reply["error"],
        json!({
            "code": "unsupported",
            "message": "member-scoped event reads is not supported by this store",
            "details": { "reason": "store_unsupported" },
            "retryable": false,
        })
    );
    h.finish().await
}

/// A stream that fails to start keeps a store gap as its reply; every other
/// failure is the fixed retryable reply.
#[test]
fn a_stream_start_failure_keeps_a_store_gap() {
    use board_protocol::{ApiError, ErrorCode};
    let gap =
        board_http::test_support::stream_start_error(ApiError::store_unsupported("scoped reads"));
    assert_eq!(gap.code, ErrorCode::Unsupported);
    assert!(!gap.retryable);
    assert_eq!(gap.details, Some(json!({"reason": "store_unsupported"})));
    for error in [
        ApiError::unavailable("database is locked", true),
        ApiError::unsupported("unknown method"),
        ApiError::internal("internal store error"),
    ] {
        let reply = board_http::test_support::stream_start_error(error);
        assert_eq!(reply.code, ErrorCode::Unavailable);
        assert!(reply.retryable);
        assert_eq!(reply.message, "the stream could not start");
    }
}

/// The HTTP MCP task wait reads the log in budgeted pages
/// (the store's query probe counts each one) and holds no hub subscription
/// (the daemon status shows 0 subscribers while it waits), so no catch-up
/// read leaves the query budget. It still sees the task reach its status.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_reads_only_budgeted_pages() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "bud").await?;
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let probe: board_store_sqlite::test_support::Probe = Arc::new(move |step, _| {
        if matches!(step, board_store_sqlite::test_support::Step::End) {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, Some(probe));
    let message = mcp_call(
        1,
        "board_task_wait",
        &json!({ "item": item, "status": "Done", "timeout_secs": 30 }),
    );
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    until("the wait read a budgeted page", || {
        std::future::ready(Ok(reads.load(std::sync::atomic::Ordering::SeqCst) > 0))
    })
    .await?;
    // 150 events that cannot change the task (more than one 128-event page).
    // They do not wake the caught-up wait, so they cost (almost) no reads
    // (#207 review run 1, R1-D01); a lagged feed may cost one.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let idle = reads.load(std::sync::atomic::Ordering::SeqCst);
    for n in 0..150 {
        let (code, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":format!("note {n}")}}))
            .await?;
        assert_eq!(code, StatusCode::OK, "add_comment failed");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let woken = reads.load(std::sync::atomic::Ordering::SeqCst) - idle;
    assert!(
        woken <= 2,
        "{woken} budgeted reads for 150 events that cannot change the task"
    );
    let (code, status) = h.rpc(json!({"method":"daemon_status","params":{}})).await?;
    assert_eq!(code, StatusCode::OK, "daemon_status failed");
    assert_eq!(
        status["result"]["subscribers"], 0,
        "the task wait holds a hub subscription"
    );
    // The caught-up wait moved its cursor over those events (#207 review
    // run 2, R2-D01), and it takes the move, which comes right after its
    // cursor, from the feed: no page read at all (#207 review run 3, R3-D01).
    let before_move = reads.load(std::sync::atomic::Ordering::SeqCst);
    let (code, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "move_item failed");
    let matched = tokio::time::timeout(Duration::from_secs(10), waiting).await???;
    assert_eq!(matched.tool_ok()["matched"], true, "the wait did not match");
    let after_move = reads.load(std::sync::atomic::Ordering::SeqCst) - before_move;
    assert_eq!(
        after_move, 0,
        "{after_move} budgeted reads after the move (expected 0)"
    );
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, None);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// #207 review run 4, R4-D01: a feed copy of an event that a page read
/// already applied costs no read. The store commits a batch before it
/// publishes its events, so a page read can apply an event whose feed copy
/// comes later, at or behind the cursor. The test holds the publication of
/// a claim of the task by a subscribed agent (three relevant events in one
/// batch that do not match: copies strictly behind the cursor and at it)
/// in the commit probe until the wait has read its page and caught up. The
/// read count is taken after the final match, so a late extra read fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_skips_feed_events_it_already_read() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "dup").await?;
    let (code, _) = h
        .rpc(json!({"method":"add_subscribers","params":{"item":item,"agents":["test-agent"]}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "add_subscribers failed");
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let probe: board_store_sqlite::test_support::Probe = Arc::new(move |step, _| {
        if matches!(step, board_store_sqlite::test_support::Step::End) {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, Some(probe));
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    let message = mcp_call(
        1,
        "board_task_wait",
        &json!({ "item": item, "status": "Done", "timeout_secs": 30 }),
    );
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    until("the wait's read waited for a query permit", || {
        std::future::ready(Ok(board_store_sqlite::test_support::query_permit_users(
            &h.sqlite,
        ) > 1))
    })
    .await?;
    // The next batch with events commits, then waits in the commit probe
    // before it publishes them. Later batches pass.
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let in_probe = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let held_events = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let commit_probe: board_store_sqlite::CommitProbe = {
        let gate = Arc::clone(&gate);
        let armed = Arc::clone(&armed);
        let in_probe = Arc::clone(&in_probe);
        let held_events = Arc::clone(&held_events);
        Arc::new(move |_, events| {
            if events.is_empty() || !armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            held_events.store(events.len(), std::sync::atomic::Ordering::SeqCst);
            in_probe.store(true, std::sync::atomic::Ordering::SeqCst);
            let (lock, ready) = &*gate;
            let mut open = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*open {
                open = ready
                    .wait(open)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        })
    };
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, Some(commit_probe));
    let claimed = {
        let h = Arc::clone(&h);
        let item = item.clone();
        tokio::spawn(async move {
            h.rpc(json!({"method":"claim_item","params":{"item":item,"steal":false,"owner":"test-agent"}}))
                .await
        })
    };
    until("the claim committed", || {
        std::future::ready(Ok(in_probe.load(std::sync::atomic::Ordering::SeqCst)))
    })
    .await?;
    // Precondition: the held batch has a copy behind the last one.
    let batch = held_events.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        batch >= 2,
        "the held batch has {batch} event(s), not 2 or more"
    );
    let before = reads.load(std::sync::atomic::Ordering::SeqCst);
    drop(held);
    // The page read applies the committed change; the next read finds
    // nothing more, and the wait waits on the feed.
    until("the wait read its page and caught up", || {
        std::future::ready(Ok(
            reads.load(std::sync::atomic::Ordering::SeqCst) - before >= 2
        ))
    })
    .await?;
    // Now the claim is published: its feed copies are behind the wait's
    // cursor and at it.
    {
        let (lock, ready) = &*gate;
        *lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        ready.notify_all();
    }
    let (code, _) = claimed.await??;
    assert_eq!(code, StatusCode::OK, "claim_item failed");
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
    // The move comes after the claim's feed copies, so the wait's match
    // proves that it took them: the read count after the match is final.
    let (code, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "move_item failed");
    let matched = tokio::time::timeout(Duration::from_secs(10), waiting).await???;
    assert_eq!(matched.tool_ok()["matched"], true, "the wait did not match");
    let after = reads.load(std::sync::atomic::Ordering::SeqCst) - before;
    assert_eq!(
        after, 2,
        "{after} budgeted reads after the permits came back (expected 2)"
    );
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, None);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// #207 review run 1, R1-D02: a page read that fails (here a stored event
/// that does not decode) ends the task wait as `unavailable` and retryable,
/// as the hub path did, never as an internal error. The test holds every
/// query permit before the wait's first page read, then adds an event after
/// the wait's cursor and spoils its stored row, so that first read meets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_a_failed_page_read_is_retryable() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "bad").await?;
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    let message = mcp_call(
        1,
        "board_task_wait",
        &json!({ "item": item, "status": "Done", "timeout_secs": 30 }),
    );
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    // The wait took its snapshot, and its first page read waits for a permit.
    until("the wait's read waited for a query permit", || {
        std::future::ready(Ok(board_store_sqlite::test_support::query_permit_users(
            &h.sqlite,
        ) > 1))
    })
    .await?;
    let head = h.board.store().head().await?;
    let (code, _) = h
        .rpc(json!({"method":"add_comment","params":{"item":item,"body":"note"}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "add_comment failed");
    let db = h.temp.path().join("board.db");
    let after = i64::try_from(head.seq.0)?;
    tokio::task::spawn_blocking(move || -> TestResult {
        let connection = board_store_sqlite::test_support::Connection::open(db)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let changed =
            connection.execute("UPDATE events SET data='not json' WHERE seq > ?1", [after])?;
        assert!(changed >= 1, "no event to spoil");
        Ok(())
    })
    .await??;
    // The permits come back; the first page read meets the bad row.
    drop(held);
    let ended = tokio::time::timeout(Duration::from_secs(10), waiting).await???;
    assert_eq!(
        ended.tool_error_code(),
        "unavailable",
        "the failed read did not end the wait as unavailable"
    );
    // #207 review run 2, R2-D02: the client may retry.
    assert_eq!(
        ended.body["result"]["structuredContent"]["error"]["retryable"], true,
        "the failed read was not retryable"
    );
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// A task wait whose budgeted read stops (every query
/// permit is held, so the read is `query_busy`) does not end with an error:
/// it reads again, and it ends with its match once a read can run. While
/// the permits are held, 150 events and then the move come after the wait's
/// cursor, so the match is on the second 128-event page: the wait continues
/// after a full page with one more budgeted read (#207 review run 3, R3-D02).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_reads_again_after_a_budget_stop() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "bus").await?;
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let probe: board_store_sqlite::test_support::Probe = Arc::new(move |step, _| {
        if matches!(step, board_store_sqlite::test_support::Step::End) {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, Some(probe));
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    let message = mcp_call(
        1,
        "board_task_wait",
        &json!({ "item": item, "status": "Done", "timeout_secs": 30 }),
    );
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    // Precondition: the wait's budgeted read waits for a permit.
    until("the wait's read waited for a query permit", || {
        std::future::ready(Ok(board_store_sqlite::test_support::query_permit_users(
            &h.sqlite,
        ) > 1))
    })
    .await?;
    // More than one page of events that cannot change the task, then the
    // move: the match is on the second page.
    for n in 0..150 {
        let (code, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":format!("note {n}")}}))
            .await?;
        assert_eq!(code, StatusCode::OK, "add_comment failed");
    }
    let (code, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "move_item failed");
    // Let the read meet its deadline at least once while the permits are held.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        !waiting.is_finished(),
        "the wait ended while every read was busy"
    );
    let before = reads.load(std::sync::atomic::Ordering::SeqCst);
    drop(held);
    let matched = tokio::time::timeout(Duration::from_secs(10), waiting).await???;
    assert_eq!(matched.tool_ok()["matched"], true, "the wait did not match");
    let pages = reads.load(std::sync::atomic::Ordering::SeqCst) - before;
    assert_eq!(
        pages, 2,
        "{pages} budgeted page reads after the permits came back (expected 2)"
    );
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, None);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// A short task wait whose first budgeted read stopped still reads again
/// before its deadline: the backoff after a stopped read is cut to the time
/// left. The wait has 1 s; its first read waits 500 ms for a query permit
/// and stops. The task meets the condition in the meantime, and the
/// permits come back at once, so the next read finds the match.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_reads_again_before_a_short_deadline() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "short").await?;
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    let message = mcp_call(
        1,
        "board_task_wait",
        &json!({ "item": item, "status": "Done", "timeout_secs": 1 }),
    );
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    until("the wait's read waited for a query permit", || {
        std::future::ready(Ok(board_store_sqlite::test_support::query_permit_users(
            &h.sqlite,
        ) > 1))
    })
    .await?;
    let (code, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "move_item failed");
    until("the wait's read stopped without a permit", || {
        std::future::ready(Ok(board_store_sqlite::test_support::query_permit_users(
            &h.sqlite,
        ) == 1))
    })
    .await?;
    drop(held);
    let ended = tokio::time::timeout(Duration::from_secs(10), waiting).await???;
    assert_eq!(
        ended.tool_ok()["matched"],
        true,
        "the wait timed out in its backoff"
    );
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// A gap in the store feed starts a page read, whatever event comes after
/// it. The feed copy of the task's move is left out (a test hook), and the
/// next feed event is a comment on another board, which cannot change the
/// task: the wait reads a page from its cursor and finds the move.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_task_wait_reads_a_page_after_a_feed_gap() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "gap").await?;
    let other = create_item(&h, "elsewhere").await?;
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&reads);
    let probe: board_store_sqlite::test_support::Probe = Arc::new(move |step, _| {
        if matches!(step, board_store_sqlite::test_support::Step::End) {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, Some(probe));
    let message = mcp_call(
        1,
        "board_task_wait",
        &json!({ "item": item, "status": "Done", "timeout_secs": 5 }),
    );
    let waiting = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    until("the wait read a budgeted page", || {
        std::future::ready(Ok(reads.load(std::sync::atomic::Ordering::SeqCst) > 0))
    })
    .await?;
    // The wait is caught up and waits on the feed.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let before_gap = reads.load(std::sync::atomic::Ordering::SeqCst);
    board_store_sqlite::test_support::drop_next_feed_batch(&h.sqlite);
    let (code, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"Done"}}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "move_item failed");
    let (code, _) = h
        .rpc(json!({"method":"add_comment","params":{"item":other,"body":"after the gap"}}))
        .await?;
    assert_eq!(code, StatusCode::OK, "add_comment failed");
    let ended = tokio::time::timeout(Duration::from_secs(10), waiting).await???;
    assert_eq!(
        ended.tool_ok()["matched"],
        true,
        "the wait missed the move behind a feed gap"
    );
    // The match came from a page read after the gap, not from a feed copy
    // of the move (#234 review run 1, R1-D02).
    let after_gap = reads.load(std::sync::atomic::Ordering::SeqCst) - before_gap;
    assert!(after_gap >= 1, "no page read after the gap");
    board_store_sqlite::test_support::set_query_probe(&h.sqlite, None);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Run-3 finding 6: the task wait's snapshot pairs the statuses with the task
/// only when the task did not change between its two reads, retries when it
/// changed or its board is gone, and reports a gone task. Real cards and a
/// real status list go through the snapshot step, so no timing is involved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_task_wait_snapshot_is_consistent() -> TestResult {
    use board_core::{ItemCard, StatusName};
    use board_http::test_support::{McpSnapshotStep, mcp_snapshot_step};
    use board_mcp::TaskCondition;
    use board_protocol::rpc::StatusList;
    use board_protocol::{ApiError, ErrorCode};
    let h = Harness::start_with_mcp().await?;
    let item = create_item(&h, "snap").await?;
    let (_, read) = h
        .rpc(json!({"method":"get_item","params":{"item":item}}))
        .await?;
    // The card's fields are flattened into the item on the wire.
    let before: ItemCard = serde_json::from_value(read["result"]["item"].clone())?;
    let (_, listed) = h
        .rpc(json!({"method":"list_statuses","params":{"board":"snap","kind":"task"}}))
        .await?;
    let list = || -> Result<StatusList, serde_json::Error> {
        serde_json::from_value(listed["result"].clone())
    };
    let backlog = TaskCondition::Status(StatusName::parse("Backlog")?);

    match mcp_snapshot_step(&before, Ok(list()?), Some(before.clone()))? {
        McpSnapshotStep::Done(observed, _) => assert!(observed.meets(&backlog)),
        _ => panic!("an unchanged task does not pair with its statuses"),
    }
    let mut changed = before.clone();
    changed.version += 1;
    assert!(matches!(
        mcp_snapshot_step(&before, Ok(list()?), Some(changed))?,
        McpSnapshotStep::Retry(_)
    ));
    let board_gone = || ApiError::not_found("board not found");
    assert!(matches!(
        mcp_snapshot_step(&before, Err(board_gone()), Some(before.clone()))?,
        McpSnapshotStep::Retry(_)
    ));
    assert!(matches!(
        mcp_snapshot_step(&before, Err(board_gone()), None)?,
        McpSnapshotStep::Gone
    ));
    assert!(matches!(
        mcp_snapshot_step(&before, Ok(list()?), None)?,
        McpSnapshotStep::Gone
    ));
    let failed = mcp_snapshot_step(
        &before,
        Err(ApiError::internal("disk")),
        Some(before.clone()),
    )
    .err()
    .ok_or("another error is reported")?;
    assert_eq!(failed.code, ErrorCode::Internal);
    h.finish().await
}

/// Gate item 4: a successful exchange on the advertised protocol
/// `2026-07-28` (no initialize; SEP-2243 headers and per-request `_meta`),
/// on both listeners.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_serves_protocol_2026_07_28() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let meta = json!({ "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {} });
    let list =
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": { "_meta": meta } });
    let call = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "board_whoami", "arguments": {}, "_meta": meta } });
    for tcp in [false, true] {
        let listed = h
            .mcp_send(McpRequest {
                tcp,
                token: Some(&h.token),
                message: Some(&list),
                extra: &[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "tools/list"),
                ],
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(listed.status, StatusCode::OK, "tools/list failed");
        assert!(listed.no_store());
        assert!(
            listed.body["result"]["tools"]
                .as_array()
                .is_some_and(|tools| tools
                    .iter()
                    .any(|tool| tool["name"] == "board_task_claim_next")),
            "tools/list failed"
        );
        let called = h
            .mcp_send(McpRequest {
                tcp,
                token: Some(&h.token),
                message: Some(&call),
                extra: &[
                    ("MCP-Protocol-Version", "2026-07-28"),
                    ("Mcp-Method", "tools/call"),
                    ("Mcp-Name", "board_whoami"),
                ],
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(called.tool_ok()["agent"]["name"], "test-agent", "tcp={tcp}");
    }
    h.finish().await
}

/// A request to `/mcp` whose body the test sends later (or never).
async fn stalled_upload(
    h: &Harness,
) -> TestResult<(
    tokio::sync::mpsc::Sender<Result<Frame<Bytes>, std::convert::Infallible>>,
    JoinHandle<TestResult<Response<Incoming>>>,
)> {
    stalled_upload_as(h, &h.bearer).await
}

/// [`stalled_upload`] with another agent's `Authorization` value.
async fn stalled_upload_as(
    h: &Harness,
    bearer: &str,
) -> TestResult<(
    tokio::sync::mpsc::Sender<Result<Frame<Bytes>, std::convert::Infallible>>,
    JoinHandle<TestResult<Response<Incoming>>>,
)> {
    let (body, frames) = tokio::sync::mpsc::channel(4);
    let request = Request::builder()
        .method("POST")
        .uri(board_protocol::PATH_MCP)
        .header("Host", h.address.to_string())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2025-11-25")
        .header("Authorization", bearer)
        .body(StreamBody::new(
            tokio_stream::wrappers::ReceiverStream::new(frames),
        ))?;
    let io = TcpStream::connect(h.address).await?;
    Ok((body, tokio::spawn(send(io, request))))
}

/// Polls `check` until it holds, for at most 30 s: a test waits for a
/// condition, not for a guess at how long the daemon needs under load.
async fn until<F, Fut>(what: &str, mut check: F) -> TestResult
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = TestResult<bool>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if check().await? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting for: {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Stalled uploads held by the server.
type Held = Vec<(
    String,
    tokio::sync::mpsc::Sender<Result<Frame<Bytes>, std::convert::Infallible>>,
    JoinHandle<TestResult<Response<Incoming>>>,
)>;

/// Opens `per` stalled uploads for each of `bearers` and returns once the
/// server holds them all: a probe from `probe_token` is refused with 429.
/// The stalled uploads are then the only holders of the cap, so the 429
/// proves each one is inside. A probe that is admitted while the uploads
/// still connect can take one's place (that upload gets 429 and ends), so
/// an ended upload is replaced before the next probe.
async fn hold_uploads(
    h: &Harness,
    bearers: &[String],
    per: usize,
    probe_token: &str,
) -> TestResult<Held> {
    let mut held = Held::new();
    for bearer in bearers {
        for _ in 0..per {
            let (body, response) = stalled_upload_as(h, bearer).await.map_err(|error| {
                format!("open a stalled upload (raise `ulimit -n` on macOS): {error}")
            })?;
            held.push((bearer.clone(), body, response));
        }
    }
    let mut probe = 1000;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        for slot in &mut held {
            if slot.2.is_finished() {
                let (body, response) = stalled_upload_as(h, &slot.0).await?;
                slot.1 = body;
                slot.2 = response;
            }
        }
        probe += 1;
        let reply = h.mcp(true, Some(probe_token), &mcp_list(probe)).await?;
        if reply.status == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(
                reply.body["error"]["code"], "rate_limited",
                "{}",
                reply.body
            );
            return Ok(held);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("timed out waiting for the server to hold the stalled uploads".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Gate item 1 and guard cases: a stalled upload cannot exhaust the daemon
/// or hold its shutdown. A chunked body over 1 MiB without `Content-Length`
/// is 413; an agent's uploads are capped (the 17th request is 429) and free
/// their permits when they close; and a shutdown ends stalled uploads (503)
/// and open waits (`unavailable`), so the daemon stops at once. The body
/// deadline is an hour here, so only the cap and the shutdown can end an
/// upload, and each phase waits for a condition, not for elapsed time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_uploads_are_capped_and_end_on_shutdown() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp_deadline(Duration::from_secs(3600)).await?);
    let item = create_item(&h, "upl").await?;
    let own = std::slice::from_ref(&h.bearer);

    // A chunked body over the cap, with no Content-Length: exactly one byte
    // over, and the body stays open, so the server has read all that was
    // sent when it refuses it and closes cleanly (no reset races the 413).
    let (body, big) = stalled_upload(&h).await?;
    let over = 1024 * 1024 + 1;
    for chunk in [512 * 1024, 512 * 1024, over - 1024 * 1024] {
        body.send(Ok(Frame::data(Bytes::from(vec![b' '; chunk]))))
            .await?;
    }
    let big = tokio::time::timeout(Duration::from_secs(30), big).await???;
    assert_eq!(big.status(), StatusCode::PAYLOAD_TOO_LARGE);
    drop(body);

    // Sixteen stalled uploads fill the agent's cap: the 17th request is 429.
    let held = hold_uploads(&h, own, 16, &h.token).await?;
    // Closed uploads free their permits: each answers only after the server
    // has dropped its permit, so once all have answered, the cap is free.
    for (_, body, response) in held {
        drop(body);
        tokio::time::timeout(Duration::from_secs(30), response).await???;
    }
    assert_eq!(
        h.mcp(true, Some(&h.token), &mcp_list(2)).await?.status,
        StatusCode::OK,
        "the cap is free again"
    );

    // Eight open task waits: each holds one receiver of the store's event
    // feed while it waits, which the test reads without
    // taking a wait permit of its own.
    let subscribed = board_store_sqlite::test_support::feed_receivers(&h.sqlite);
    let waits: Vec<_> = (0..8u64)
        .map(|n| {
            let h = Arc::clone(&h);
            let message = mcp_call(
                10 + n,
                "board_task_wait",
                &json!({ "item": item, "status": "Done", "timeout_secs": 300 }),
            );
            tokio::spawn(async move { h.mcp(n % 2 == 0, Some(&h.token), &message).await })
        })
        .collect();
    until("the eight waits are open", || async {
        Ok(board_store_sqlite::test_support::feed_receivers(&h.sqlite) >= subscribed + 8)
    })
    .await?;
    // Sixteen stalled uploads fill the cap again.
    let held = hold_uploads(&h, own, 16, &h.token).await?;
    // A shutdown ends them all at once.
    h.board.request_shutdown();
    for (_, body, response) in held {
        let response = tokio::time::timeout(Duration::from_secs(30), response).await???;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        drop(body);
    }
    for wait in waits {
        let ended = tokio::time::timeout(Duration::from_secs(30), wait).await???;
        assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.body);
    }
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Gate item 1: a body that does not arrive by the deadline is 408. The
/// deadline is short here, and the test waits for the 408 itself, with a
/// generous bound, not for a measured time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_stalled_upload_ends_at_its_deadline() -> TestResult {
    let h = Harness::start_with_mcp_deadline(Duration::from_millis(300)).await?;
    let (body, response) = stalled_upload(&h).await?;
    let response = tokio::time::timeout(Duration::from_secs(30), response).await???;
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    drop(body);
    // No request follows under the same short deadline: under load it could
    // get a 408 itself. The cap test shows that a closed upload frees its
    // permit, and the permit drops on every exit from the body read.
    h.finish().await
}

/// Gate item 2: a cancellation that rmcp refuses (an unsupported protocol
/// version, a wrong media type) cancels nothing; a valid one then does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_refused_cancellation_leaves_the_wait_running() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "refuse").await?;
    let wait = {
        let h = Arc::clone(&h);
        let message = mcp_call(
            95,
            "board_inbox_wait",
            &json!({ "about": item, "timeout_secs": 30 }),
        );
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 95 } });
    // A `notifications/cancelled` with an id is a request: rmcp refuses it
    // (`-32601`, HTTP 200), and it cancels nothing.
    let with_id = json!({ "jsonrpc": "2.0", "id": 96, "method": "notifications/cancelled",
        "params": { "requestId": 95 } });
    let refused = h.mcp(true, Some(&h.token), &with_id).await?;
    assert_eq!(
        refused.body["error"]["code"], -32601,
        "a cancel with an id was not refused"
    );
    // A malformed cancel (a number as `reason`) is not the typed cancel
    // notification: rmcp accepts it as a custom notification (202), and it
    // cancels nothing.
    let malformed = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 95, "reason": 7 } });
    let accepted = h.mcp(true, Some(&h.token), &malformed).await?;
    assert!(accepted.status.is_success(), "{}", accepted.status);
    for extra in [
        &[("MCP-Protocol-Version", "1999-01-01")][..],
        &[("Content-Type", "text/plain")][..],
    ] {
        let refused = h
            .mcp_send(McpRequest {
                token: Some(&h.token),
                message: Some(&cancel),
                extra,
                ..McpRequest::default()
            })
            .await?;
        assert!(
            refused.status.is_client_error(),
            "{extra:?}: {}",
            refused.status
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!wait.is_finished(), "a refused cancellation ended the wait");
    let accepted = h.mcp(true, Some(&h.token), &cancel).await?;
    assert!(accepted.status.is_success(), "{}", accepted.status);
    let ended = tokio::time::timeout(Duration::from_secs(5), wait).await???;
    assert_eq!(ended.tool_error_code(), "unavailable", "{}", ended.body);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Guard cases: a client that disconnects frees its wait permits, a
/// malformed `Authorization` is 401, and a bad `Host` is 421. The test waits
/// on the server's count of open waits (a state read with a bounded wait),
/// not on a fixed number of probes, so a loaded machine cannot fail it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_disconnects_free_permits_and_bad_headers_are_refused() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp().await?);
    let item = create_item(&h, "drop").await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let open_waits = || board_http::test_support::mcp_open_waits(agent);
    let open: Vec<_> = (0..8u64)
        .map(|n| {
            let h = Arc::clone(&h);
            let message = mcp_call(
                100 + n,
                "board_inbox_wait",
                &json!({ "about": item, "timeout_secs": 60 }),
            );
            tokio::spawn(async move { h.mcp(true, Some(&h.token), &message).await })
        })
        .collect();
    let probe = |id: u64| {
        mcp_call(
            id,
            "board_inbox_wait",
            &json!({ "about": item, "timeout_secs": 1 }),
        )
    };
    until("the eight waits are open", || {
        std::future::ready(Ok(open_waits() == 8))
    })
    .await?;
    // The cap holds: a ninth wait is refused at once.
    let refused = h.mcp(true, Some(&h.token), &probe(110)).await?;
    assert_eq!(
        refused.body["result"]["isError"], true,
        "the ninth wait was not refused"
    );
    // The clients go away: their connections close, and the server frees
    // their permits.
    for wait in &open {
        wait.abort();
    }
    until("closed connections freed their wait permits", || {
        std::future::ready(Ok(open_waits() == 0))
    })
    .await?;
    // A new wait now runs (and times out after its 1 s).
    let reply = h.mcp(true, Some(&h.token), &probe(111)).await?;
    assert_eq!(reply.tool_ok()["reason"], "timeout", "{}", reply.body);

    for (index, authorization) in ["Basic dGVzdDp0ZXN0", "Bearer ", "Bearer"]
        .into_iter()
        .enumerate()
    {
        let reply = h
            .mcp_send(McpRequest {
                message: Some(&mcp_list(120)),
                extra: &[("Authorization", authorization)],
                ..McpRequest::default()
            })
            .await?;
        assert_eq!(
            reply.status,
            StatusCode::UNAUTHORIZED,
            "authorization header {index}"
        );
    }
    let bad_host = h
        .mcp_send(McpRequest {
            host: Some("evil.example:80"),
            token: Some(&h.token),
            message: Some(&mcp_list(121)),
            ..McpRequest::default()
        })
        .await?;
    assert_eq!(bad_host.status, StatusCode::MISDIRECTED_REQUEST);
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// Gate re-check item 3: the daemon-wide upload cap. Sixteen agents hold
/// sixteen stalled uploads each (256 in all), and a seventeenth agent's
/// request is 429. The test opens about 520 sockets: on macOS, raise
/// `ulimit -n` above the default 256 to run it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_the_daemon_upload_cap_holds_across_agents() -> TestResult {
    // An hour's body deadline: opening 256 uploads under load must not race it.
    let h = Harness::start_with_mcp_deadline(Duration::from_secs(3600)).await?;
    let mut bearers = Vec::new();
    for n in 0..17 {
        bearers.push(format!(
            "Bearer {}",
            h.register(&format!("uploader-{n}")).await?
        ));
    }
    let last = bearers[16].trim_start_matches("Bearer ").to_owned();
    // The server holds all 256: the seventeenth agent is refused.
    let stalled = hold_uploads(&h, &bearers[..16], 16, &last).await?;
    let refused = h.mcp(true, Some(&last), &mcp_list(1)).await?;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the seventeenth agent was not refused"
    );
    assert_eq!(
        refused.body["error"]["code"], "rate_limited",
        "{}",
        refused.body
    );
    // The seventeenth agent's own cap was free: the daemon's cap refused it.
    // Once every upload has closed and answered, the daemon's cap is free.
    for (_, body, response) in stalled {
        drop(body);
        tokio::time::timeout(Duration::from_secs(30), response).await???;
    }
    assert_eq!(
        h.mcp(true, Some(&last), &mcp_list(2)).await?.status,
        StatusCode::OK,
        "the daemon cap is free again"
    );
    h.finish().await
}

/// the client-surface work (#126): a write through `/mcp` records the `mcp` client surface on
/// its event, as `board mcp` does on stdio.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_writes_record_the_mcp_surface() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"surf"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let (_, before) = h.rpc(json!({"method":"daemon_status","params":{}})).await?;
    let created = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(
                1,
                "board_item_create",
                &json!({ "board": "surf", "kind": "task", "title": "Via MCP" }),
            ),
        )
        .await?;
    let id = created.tool_ok()["item"]["id"].clone();
    let (_, batch) = h
        .rpc(json!({"method":"events_after","params":{"after":before["result"]["cursor"],"boards":[],"limit":100}}))
        .await?;
    let event = batch["result"]["events"]
        .as_array()
        .ok_or("events")?
        .iter()
        .find(|event| event["kind"] == "item_created" && event["item"] == id)
        .ok_or("no item_created event")?
        .clone();
    assert_eq!(event["surface"], "mcp", "{event}");
    h.finish().await
}

/// The body of a token-shaped text: base32 of the bytes 0..32, a fixed
/// pattern, never an issued token.
const GUARD_BODY: &str = "aaaqeayeaudaocajbifqydiob4ibceqtcqkrmfyydenbwha5dypq";

/// Marker text around each token, which no refusal or log line may repeat.
const GUARD_MARKER: &str = "guard-marker-text";

/// A token-shaped text in one spelling of the shared vectors' kinds.
fn guard_token(kind: &str) -> String {
    let body = GUARD_BODY;
    match kind {
        "plain" => format!("bat_{body}"),
        "case" => format!("BAT_{}", body.to_uppercase()),
        "percent" => format!("bat%5F{body}"),
        "entity" => format!("bat&lowbar;{body}"),
        "nfkc" => format!("bat_{body}")
            .chars()
            .map(|c| char::from_u32(u32::from(c) + 0xFEE0).unwrap_or(c))
            .collect(),
        "invisible" => format!("bat_{body}")
            .chars()
            .map(String::from)
            .collect::<Vec<_>>()
            .join("\u{200b}"),
        "strike" => format!("bat_{body}")
            .chars()
            .flat_map(|c| [c, '\u{0336}'])
            .collect(),
        "break" => format!("bat_{}\n{}", &body[..20], &body[20..]),
        "continuation" => format!("> bat_{}\n> {}", &body[..20], &body[20..]),
        "escape" => format!("bat\\_{body}"),
        "overlong" => format!("bat_{}%F0%82%80%8B{}", &body[..26], &body[26..]),
        "markup" => format!("bat_{}**{}**{}", &body[..26], &body[26..40], &body[40..]),
        other => panic!("no spelling {other}"),
    }
}

/// `text` with marker text around it.
fn marked(kind: &str) -> String {
    format!("{GUARD_MARKER} {} {GUARD_MARKER}", guard_token(kind))
}

/// What `text` repeats of a guarded text: the marker, or eight characters of
/// the token's body. Never the text itself.
fn echo(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if text.contains(GUARD_MARKER) {
        Some("the output repeats the marker text")
    } else if (0..=GUARD_BODY.len() - 8).any(|start| lower.contains(&GUARD_BODY[start..start + 8]))
    {
        Some("the output repeats part of the token")
    } else {
        None
    }
}

/// Whether `text` holds `bat_` and 52 base32 characters (any ASCII case) in
/// one run with no letter or digit right after: a token as a reader that
/// decodes nothing shows it. Independent of the matcher under test.
fn shows_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).any(|at| {
        let end = at + 4 + GUARD_BODY.len();
        bytes
            .get(at..at + 4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bat_"))
            && bytes.get(at + 4..end).is_some_and(|run| {
                run.iter()
                    .all(|byte| matches!(byte.to_ascii_lowercase(), b'a'..=b'z' | b'2'..=b'7'))
            })
            && !bytes.get(end).is_some_and(u8::is_ascii_alphanumeric)
    })
}

/// B3: a refusal names the field and repeats no part of the text. A failure
/// names the context only.
fn assert_no_echo(text: &str, context: &str) {
    if let Some(echo) = echo(text) {
        panic!("{context}: {echo}");
    }
}

/// How one refusal differs from `invalid_request`, not retryable, reason
/// `token_in_text`, the expected field path, advice that names the field,
/// and no echo. It names the status, and whether the error code, the reason
/// and the field path match, only: a response or a request can hold a token
/// (a guard regression, or a newly issued agent token), so a failure never
/// prints one.
fn refusal_mismatch(status: StatusCode, response: &Value, field: &str) -> Option<String> {
    let error = &response["error"];
    let details = &error["details"];
    let code = error["code"] == "invalid_request";
    let reason = details["reason"] == "token_in_text";
    let path = details["field"] == field;
    if status != StatusCode::BAD_REQUEST || !(code && reason && path) {
        return Some(format!(
            "status {status}, code matches {code}, reason matches {reason}, field matches {path}"
        ));
    }
    if error["retryable"] != false {
        return Some("retryable".to_owned());
    }
    let message = error["message"].as_str().unwrap_or_default();
    if !message.contains(&format!("`{field}`")) || !message.contains("rotate-token") {
        return Some("the message names no field or no rotate advice".to_owned());
    }
    echo(&response.to_string()).map(str::to_owned)
}

/// Checks one refusal ([`refusal_mismatch`]).
fn assert_token_refused(status: StatusCode, response: &Value, field: &str, context: &str) {
    if let Some(mismatch) = refusal_mismatch(status, response, field) {
        panic!("{context}: {mismatch}");
    }
}

/// Every stored text field of every method,
/// in each spelling the matcher reads, is refused through the real HTTP
/// dispatch with its field path, the local administrator included; nothing
/// is written; the refusal repeats no text; a refused keyed request is
/// refused again on resend while a clean one with the same key runs; and an
/// upload whose name holds a token is refused before any byte is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_guard_refuses_every_stored_text_field() -> TestResult {
    let h = Harness::start_with_attachments(1024).await?;
    for slug in ["guard", "guard-to"] {
        let (status, _) = h
            .rpc(json!({"method":"create_board","params":{"slug":slug}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "create_board {slug}");
    }
    for title in ["Guard target", "Guard canonical"] {
        let (status, _) = h
            .rpc(json!({"method":"create_item","params":{"board":"guard","kind":"task","title":title}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "create_item {title}");
    }
    // A clean comment for `edit_comment` to change.
    let (status, comment) = h
        .rpc(json!({"method":"add_comment","params":{"item":"guard#1","body":"A clean comment"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "add_comment");
    let comment_id = comment["result"]["comment"]["id"].clone();
    // A message to test-agent, so a hook acknowledgement has a position to
    // store; a clean session reads it.
    let (status, _) = h
        .rpc(json!({"method":"send_message","params":{"recipients":["test-agent"],"body":"Guard hook target"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message");
    let hook_fetch = |session: &str| json!({"method":"inbox_hook","params":{"session":session,"harness":"codex","limit":20}});
    let (status, fetched) = h.rpc(hook_fetch("guard-clean")).await?;
    assert_eq!(status, StatusCode::OK, "inbox_hook");
    let through = fetched["result"]["through"].clone();
    let hook_session = marked("plain");
    let inbox_cursor = |page: &Value| page["result"]["cursor"].clone();
    let (status, page) = h.rpc(json!({"method":"list_inbox","params":{}})).await?;
    assert_eq!(status, StatusCode::OK, "list_inbox");
    let inbox_cursor_before = inbox_cursor(&page);
    let (status, inbox_before) = h.rpc(json!({"method":"inbox_counts","params":{}})).await?;
    assert_eq!(status, StatusCode::OK, "inbox_counts");
    // The caller's own fleet channel, which any agent can repoint: the store
    // keeps the new session before the delivery worker checks it.
    let (status, _) = h
        .rpc_as(false, None, json!({"method":"update_agent","params":{"agent":"test-agent","delivery_channels":[{"kind":"fleet","session":"guard-session"}]}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "update_agent delivery_channels");
    let fleet_channel = || async {
        let (status, read) = h
            .rpc_as(
                false,
                None,
                json!({"method":"get_agent","params":{"agent":"test-agent"}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "get_agent");
        TestResult::Ok(
            read["result"]["agent"]["delivery_channels"]
                .as_array()
                .and_then(|channels| channels.iter().find(|channel| channel["kind"] == "fleet"))
                .cloned()
                .ok_or("no fleet channel")?,
        )
    };
    let channel_before = fleet_channel().await?;
    let channel_id = channel_before["id"].clone();
    let head = h.board.store().head().await?;

    let item = "guard#1";
    let escape = |c: char| format!("%{:02X}", u32::from(c));
    let reference = |c: char| format!("&#{};", u32::from(c));
    let wait_question = |questions: Value| json!({"method":"set_waiting","params":{"item":item,"agent":"test-agent","question":"Ready?","questions":questions}});
    let question = |patch: Value| {
        let mut base = json!({"id":"q1","header":"Choice","question":"Which one?","options":[{"label":"Yes"},{"label":"No"}]});
        if let (Some(base), Some(patch)) = (base.as_object_mut(), patch.as_object()) {
            for (key, value) in patch {
                base.insert(key.clone(), value.clone());
            }
        }
        json!([base])
    };
    // (local administrator, request, field path)
    let rows: Vec<(bool, Value, &str)> = vec![
        (
            true,
            json!({"method":"register_agent","params":{"name":guard_token("plain")}}),
            "name",
        ),
        (
            true,
            json!({"method":"register_agent","params":{"name":"guard-two","display_name":guard_token("case")}}),
            "display_name",
        ),
        (
            true,
            json!({"method":"register_agent","params":{"name":"guard-three","harness_ref":marked("percent")}}),
            "harness_ref",
        ),
        (
            true,
            json!({"method":"update_agent","params":{"agent":"test-agent","display_name":guard_token("plain")}}),
            "display_name",
        ),
        (
            true,
            json!({"method":"set_settings","params":{"settings":{"delivery":{"escalate_to":guard_token("plain")}}}}),
            "settings.delivery.escalate_to",
        ),
        // #173 review run 4: the urgent senders (R4-D01), with a duplicate
        // clean name first, so the path names the position as sent (R4-D06).
        (
            true,
            json!({"method":"set_settings","params":{"settings":{"delivery":{"urgent_senders":["test-agent","test-agent",guard_token("case")]}}}}),
            "settings.delivery.urgent_senders[2]",
        ),
        (
            false,
            json!({"method":"update_agent","params":{"display_name":guard_token("entity")}}),
            "display_name",
        ),
        (
            false,
            json!({"method":"update_agent","params":{"harness_ref":guard_token("nfkc")}}),
            "harness_ref",
        ),
        (
            false,
            json!({"method":"create_board","params":{"slug":"guard-new","name":guard_token("plain")}}),
            "name",
        ),
        (
            false,
            json!({"method":"create_board","params":{"slug":"guard-new","description":marked("invisible")}}),
            "description",
        ),
        (
            false,
            json!({"method":"create_board","params":{"slug":"guard-new","instructions":marked("break")}}),
            "instructions",
        ),
        (
            false,
            json!({"method":"create_board","params":{"slug":"guard-new","task_statuses":[{"name":"Todo","category":"queued"},{"name":guard_token("case"),"category":"active"}]}}),
            "task_statuses[1].name",
        ),
        (
            false,
            json!({"method":"create_board","params":{"slug":"guard-new","project_statuses":[{"name":guard_token("plain"),"category":"active"}]}}),
            "project_statuses[0].name",
        ),
        (
            false,
            json!({"method":"update_board","params":{"board":"guard","name":guard_token("plain")}}),
            "name",
        ),
        (
            false,
            json!({"method":"update_board","params":{"board":"guard","description":marked("strike")}}),
            "description",
        ),
        (
            false,
            json!({"method":"update_board","params":{"board":"guard","instructions":marked("continuation")}}),
            "instructions",
        ),
        (
            false,
            json!({"method":"update_board","params":{"board":"guard","append_instructions":marked("markup")}}),
            "append_instructions",
        ),
        (
            false,
            json!({"method":"create_status","params":{"board":"guard","kind":"task","name":guard_token("plain"),"category":"active"}}),
            "name",
        ),
        (
            false,
            json!({"method":"update_status","params":{"board":"guard","kind":"task","status":"Todo","name":guard_token("case")}}),
            "name",
        ),
        (
            false,
            json!({"method":"create_label","params":{"board":"guard","name":guard_token("plain")}}),
            "name",
        ),
        (
            false,
            json!({"method":"create_label","params":{"board":"guard","name":"ok","description":marked("escape")}}),
            "description",
        ),
        (
            false,
            json!({"method":"update_label","params":{"board":"guard","label":"ok","name":guard_token("case")}}),
            "name",
        ),
        (
            false,
            json!({"method":"update_label","params":{"board":"guard","label":"ok","description":marked("overlong")}}),
            "description",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":marked("plain")}}),
            "title",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","description":marked("markup")}}),
            "description",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","key":guard_token("plain")}}),
            "key",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","links":[{"kind":"url","target":"https://ci.example.com/"},{"kind":"url","target":format!("https://ci.example.com/hook?auth={}", guard_token("percent"))}]}}),
            "links[1].target",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","links":[{"kind":"url","target":"https://ci.example.com/","title":marked("entity")}]}}),
            "links[0].title",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","fields":{"build":"green","deploy":marked("plain")}}}),
            "fields[1].value",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","fields":{guard_token("plain"):"v"}}}),
            "fields[0].key",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","pull_requests":["example/repo#1",format!("https://github.com/example/{}/pull/2", guard_token("plain"))]}}),
            "pull_requests[1]",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","labels":["bug",guard_token("plain")],"create_missing":true}}),
            "labels[1]",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"title":marked("case")}}),
            "title",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"description":marked("nfkc")}}),
            "description",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"add_links":[{"kind":"url","target":"https://ci.example.com/","title":marked("plain")}]}}),
            "add_links[0].title",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"set_fields":{"a":"1",guard_token("plain"):"2"}}}),
            "set_fields[1].key",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"add_pull_requests":[format!("example/{}#3", guard_token("case"))]}}),
            "add_pull_requests[0]",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"add_labels":[guard_token("case")]}}),
            "add_labels[0]",
        ),
        (
            false,
            json!({"method":"move_item","params":{"item":item,"to":{"status":"Todo"},"message":marked("overlong")}}),
            "message",
        ),
        (
            false,
            json!({"method":"move_item_board","params":{"item":item,"to_board":"guard-to","message":marked("plain")}}),
            "message",
        ),
        (
            false,
            json!({"method":"mark_duplicate","params":{"item":item,"of":"guard#2","message":marked("plain")}}),
            "message",
        ),
        (
            false,
            json!({"method":"set_owner","params":{"item":item,"owner":"test-agent","message":marked("invisible")}}),
            "message",
        ),
        (
            false,
            json!({"method":"claim_item","params":{"item":item,"message":marked("break")}}),
            "message",
        ),
        (
            false,
            json!({"method":"claim_next_task","params":{"board":"guard","message":marked("plain")}}),
            "message",
        ),
        (
            false,
            json!({"method":"claim_next_owned_task","params":{"board":"guard","message":marked("plain")}}),
            "message",
        ),
        (
            false,
            json!({"method":"release_item","params":{"item":item,"message":marked("escape")}}),
            "message",
        ),
        (
            false,
            json!({"method":"set_waiting","params":{"item":item,"agent":"test-agent","question":marked("plain")}}),
            "question",
        ),
        (
            false,
            wait_question(question(json!({"id":guard_token("plain")}))),
            "questions[0].id",
        ),
        (
            false,
            wait_question(question(json!({"question":marked("markup")}))),
            "questions[0].question",
        ),
        (
            false,
            wait_question(question(
                json!({"options":[{"label":"Yes"},{"label":guard_token("plain")}]}),
            )),
            "questions[0].options[1].label",
        ),
        (
            false,
            wait_question(question(
                json!({"options":[{"label":"Yes","description":marked("entity")},{"label":"No"}]}),
            )),
            "questions[0].options[0].description",
        ),
        (
            false,
            wait_question(question(
                json!({"context":format!("https://ci.example.com/?t={}", guard_token("plain"))}),
            )),
            "questions[0].context",
        ),
        (
            false,
            json!({"method":"answer_wait","params":{"item":item,"answers":[{"question_id":"q1","selected":[0],"freeform":marked("percent")}]}}),
            "answers[0].freeform",
        ),
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":marked("invisible")}}),
            "body",
        ),
        (
            false,
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":marked("plain"),"body":"hello"}}),
            "subject",
        ),
        (
            false,
            json!({"method":"send_message","params":{"recipients":["test-agent"],"body":marked("continuation")}}),
            "body",
        ),
        // Codex test run of PR #173: a named reference the first table missed
        // (`&planckh;` reads as `h`), and a token in the request's meta.
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} bat_{}&planckh; {GUARD_MARKER}", "a".repeat(51))}}),
            "body",
        ),
        (
            false,
            json!({"method":"edit_comment","params":{"comment":comment_id,"body":marked("break")}}),
            "body",
        ),
        // #173 review run 1: a token split at a code span's edge right after
        // a letter (R1-D01), and one that ends in `&incare;` (R1-D02).
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} see`bat_{}`{} {GUARD_MARKER}", &GUARD_BODY[..26], &GUARD_BODY[26..])}}),
            "body",
        ),
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} bat_{}&incare; {GUARD_MARKER}", "a".repeat(51))}}),
            "body",
        ),
        // #173 review run 2, R2-D01: a mixed-encoding token after a decoded
        // letter (the daemon keeps no left edge).
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} &incare;bat%5F{GUARD_BODY} {GUARD_MARKER}")}}),
            "body",
        ),
        // #173 review run 3, R3-D01: the right-edge mirror (built at run
        // time).
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} bat{}{GUARD_BODY}{} {GUARD_MARKER}", escape('_'), reference('9'))}}),
            "body",
        ),
        // The spec's right edge: the underscore and the letter after the
        // body in the same layer (built at run time).
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} bat{}{GUARD_BODY}{} {GUARD_MARKER}", escape('_'), escape('a'))}}),
            "body",
        ),
        // #173 review run 4: the session of a hook acknowledgement, which the
        // store keeps on the cursor and in an event (R4-D02).
        (
            false,
            json!({"method":"ack_inbox_hook","params":{"session":hook_session,"through":through}}),
            "session",
        ),
        // Pre-merge gate: the caller repoints its own fleet channel, and the
        // store would keep the session (a valid session reference).
        (
            false,
            json!({"method":"repoint_fleet_channel","params":{"channel":channel_id,"session":guard_token("plain")}}),
            "session",
        ),
        // R4-D04: blanks at a line's end before a hard break, as the web
        // reads them (built at run time).
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} bat_{}{}{}\n{} {GUARD_MARKER}", &GUARD_BODY[..26], '\\', " ".repeat(2), &GUARD_BODY[26..])}}),
            "body",
        ),
        // A Markdown-escaped backslash before a line break: the shown
        // backslash and the break are a hard break, as the web reads them
        // (built at run time).
        (
            false,
            json!({"method":"add_comment","params":{"item":item,"body":format!("{GUARD_MARKER} bat_{}{}\n{} {GUARD_MARKER}", &GUARD_BODY[..26], "\\".repeat(2), &GUARD_BODY[26..])}}),
            "body",
        ),
        // R4-D06: a duplicate clean entry before the one that holds the
        // token: the path names the position as sent.
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","labels":["bug","Bug",guard_token("plain")],"create_missing":true}}),
            "labels[2]",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","pull_requests":["example/repo#1","https://github.com/example/repo/pull/1",format!("example/{}#2", guard_token("plain"))]}}),
            "pull_requests[2]",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"add_labels":["bug","bug",guard_token("case")]}}),
            "add_labels[2]",
        ),
        (
            false,
            json!({"method":"update_item","params":{"item":item,"add_pull_requests":["example/repo#4","example/repo#4",format!("example/{}#5", guard_token("case"))]}}),
            "add_pull_requests[2]",
        ),
        (
            false,
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"Clean title"},"meta":{"idempotency_key":guard_token("plain")}}),
            "meta.idempotency_key",
        ),
        (
            true,
            json!({"method":"register_agent","params":{"name":"guard-four"},"meta":{"idempotency_key":guard_token("case")}}),
            "meta.idempotency_key",
        ),
    ];
    // Every row runs; a failure names each wrong row by its method and field.
    let mut wrong = Vec::new();
    for (admin, request, field) in &rows {
        let (status, response) = if *admin {
            h.rpc_as(false, None, request.clone()).await?
        } else {
            h.rpc(request.clone()).await?
        };
        if let Some(mismatch) = refusal_mismatch(status, &response, field) {
            wrong.push(format!("{} {field}: {mismatch}", request["method"]));
        }
    }
    assert!(wrong.is_empty(), "rows not refused as expected: {wrong:#?}");

    // Sizes and counts come before the guard: an oversized plain field and
    // an over-count list that also hold a token get their usual limit error,
    // so each text the guard reads is within its size limit.
    let oversized = format!(
        "{} {}",
        marked("plain"),
        "x".repeat(board_core::limits::MAX_BOARD_DESCRIPTION_BYTES)
    );
    let mut labels: Vec<String> = (0..board_core::limits::MAX_LABELS)
        .map(|index| format!("limit-{index}"))
        .collect();
    labels.push(guard_token("plain"));
    let long_pull_request = {
        let start = "https://github.com/example/repo/pull/5?";
        format!(
            "{start}{}",
            "x".repeat(board_core::limits::MAX_PULL_REQUEST_REF_BYTES + 1 - start.len())
        )
    };
    let limit_rows = [
        (
            json!({"method":"update_agent","params":{"harness_ref":"x".repeat(board_core::limits::MAX_HARNESS_REF_BYTES + 1)}}),
            "invalid harness_ref: must be at most 1024 bytes",
        ),
        (
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","pull_requests":[long_pull_request]}}),
            "invalid pull request: must be at most 2048 bytes",
        ),
        (
            json!({"method":"update_item","params":{"item":item,"remove_pull_requests":[long_pull_request]}}),
            "invalid pull request: must be at most 2048 bytes",
        ),
        (
            json!({"method":"create_board","params":{"slug":"guard-new","description":oversized}}),
            "invalid description: must be at most 4096 bytes",
        ),
        (
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","labels":labels,"create_missing":true}}),
            "invalid labels: at most 32 labels",
        ),
    ];
    for (request, message) in &limit_rows {
        let (status, response) = h.rpc(request.clone()).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
        assert!(
            response["error"]["code"] == "invalid_request",
            "{message}: another error code"
        );
        assert!(
            response["error"]["message"] == *message,
            "{message}: another error message"
        );
        assert_no_echo(&response.to_string(), message);
    }

    // B2: nothing was written: no event, no agent, no message.
    assert_eq!(
        h.board.store().head().await?,
        head,
        "a refusal wrote an event"
    );
    let (status, inbox_after) = h.rpc(json!({"method":"inbox_counts","params":{}})).await?;
    assert_eq!(status, StatusCode::OK, "inbox_counts");
    assert!(
        inbox_after["result"] == inbox_before["result"],
        "a refusal changed the inbox counts"
    );
    // The refused hook acknowledgement wrote no inbox event and stored no
    // cursor: its session still reads the message.
    let (status, page) = h.rpc(json!({"method":"list_inbox","params":{}})).await?;
    assert_eq!(status, StatusCode::OK, "list_inbox");
    assert!(
        inbox_cursor(&page) == inbox_cursor_before,
        "a refusal wrote an inbox event"
    );
    let (status, fetched) = h.rpc(hook_fetch(&hook_session)).await?;
    assert_eq!(status, StatusCode::OK, "inbox_hook");
    assert!(
        fetched["result"]["messages"]
            .as_array()
            .is_some_and(|messages| !messages.is_empty()),
        "a refused acknowledgement stored its cursor"
    );
    assert!(
        fleet_channel().await? == channel_before,
        "a refused repoint changed the fleet channel"
    );
    for name in ["guard-two", "guard-three", "guard-four"] {
        let (status, _) = h
            .rpc(json!({"method":"get_agent","params":{"agent":name}}))
            .await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "get_agent {name}");
    }

    // B4: a refused keyed request is not stored under its key.
    let keyed = |title: String| json!({"method":"create_item","params":{"board":"guard","kind":"task","title":title},"meta":{"idempotency_key":"guard-key"}});
    for _ in 0..2 {
        let (status, refused) = h.rpc(keyed(marked("plain"))).await?;
        assert_token_refused(status, &refused, "title", "keyed resend");
    }
    assert_eq!(h.board.store().head().await?, head);
    let (status, created) = h.rpc(keyed("Clean title".to_owned())).await?;
    assert_eq!(status, StatusCode::OK, "keyed create");
    assert!(
        created["result"]["replayed"] == false,
        "keyed create: replayed"
    );

    // The refusal's advice works: with a space after `bat_`, or shortened to
    // 51 characters, the text is posted.
    for (body, context) in [
        (format!("bat_ {GUARD_BODY}"), "a space after the prefix"),
        (format!("bat_{}", &GUARD_BODY[..51]), "51 characters"),
    ] {
        let (status, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":body}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{context}");
    }

    // The write runs, and no reader output holds a contiguous token (the
    // text is built at run time).
    assert!(
        shows_token(&guard_token("plain")) && !shows_token(&format!("bat_{GUARD_BODY}a")),
        "the contiguous-token check"
    );
    let (status, before) = h
        .rpc_as(false, None, json!({"method":"daemon_status","params":{}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "daemon_status");
    let (first, rest) = GUARD_BODY.split_at(26);
    for (between, context) in [
        ("\n- ".to_owned(), "a list marker after the line break"),
        (
            "\n1. ".to_owned(),
            "an ordered list marker after the line break",
        ),
    ] {
        let body = format!("bat_{first}{between}{rest}");
        let (status, written) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":body}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{context}");
        let id = &written["result"]["comment"]["id"];
        let (status, comments) = h
            .rpc(json!({"method":"list_comments","params":{"item":item}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{context}: list_comments");
        let stored = comments["result"]["items"]
            .as_array()
            .and_then(|all| all.iter().find(|comment| comment["id"] == *id))
            .and_then(|comment| comment["body"].as_str())
            .ok_or("no stored comment")?;
        assert!(stored == body, "{context}: another stored body");
        let (status, events) = h
            .rpc(json!({"method":"events_after","params":{"after":before["result"]["cursor"],"item":item}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{context}: events_after");
        for (output, reader) in [
            (stored.to_owned(), "the stored body"),
            (written.to_string(), "the write's reply"),
            (comments.to_string(), "list_comments"),
            (events.to_string(), "events_after"),
        ] {
            assert!(!shows_token(&output), "{context}: {reader} shows a token");
        }
    }

    // The guard reads a pull request reference in its stored form: a part
    // that the parser drops is never stored, so the write runs and the
    // stored references hold no token.
    let dropped_rows = [
        (
            json!({"method":"create_item","params":{"board":"guard","kind":"task","title":"ok","pull_requests":["example/repo#1",format!("https://github.com/example/repo/pull/2?{}", guard_token("plain"))]}}),
            json!(["example/repo#1", "example/repo#2"]),
        ),
        (
            json!({"method":"update_item","params":{"item":item,"add_pull_requests":[format!("https://github.com/example/repo/pull/3#{}", guard_token("plain"))]}}),
            json!(["example/repo#3"]),
        ),
    ];
    for (request, stored) in &dropped_rows {
        let context = request["method"].as_str().unwrap_or_default();
        let (status, written) = h.rpc(request.clone()).await?;
        assert_eq!(status, StatusCode::OK, "{context}");
        let id = written["result"]["item"]["id"].clone();
        let (status, read) = h
            .rpc(json!({"method":"get_item","params":{"item":id}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "{context}: get_item");
        let references = &read["result"]["item"]["pull_requests"];
        assert_no_echo(&references.to_string(), "stored pull requests");
        assert!(
            references == stored,
            "{context}: other stored pull requests"
        );
    }

    // B8: the upload's name (percent-encoded as the header carries it, and
    // with a named reference the first table missed), its idempotency key
    // header and its declared content type, each refused before any write.
    let head = h.board.store().head().await?;
    let token = guard_token("plain");
    let uploads: [(String, String, Option<&str>, &str); 4] = [
        (
            format!("report-bat%5F{GUARD_BODY}.txt"),
            "text/plain".to_owned(),
            None,
            "attachment.name",
        ),
        (
            format!("report-bat_{}&planckh;.txt", "a".repeat(51)),
            "text/plain".to_owned(),
            None,
            "attachment.name",
        ),
        (
            "notes.txt".to_owned(),
            "text/plain".to_owned(),
            Some(token.as_str()),
            "idempotency_key",
        ),
        (
            "notes.txt".to_owned(),
            format!("text/{token}"),
            None,
            "content_type",
        ),
    ];
    for (name, content_type, key, field) in &uploads {
        let mut request = upload_request(
            item,
            name,
            content_type,
            Some(5),
            Full::new(Bytes::from_static(b"hello")),
        )?;
        if let Some(key) = key {
            request
                .headers_mut()
                .insert("X-Board-Idempotency-Key", key.parse()?);
        }
        let response = h.uds(request).await?;
        let status = response.status();
        let refused: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_token_refused(status, &refused, field, &format!("upload {field}"));
    }
    let (status, listed) = h
        .rpc(json!({"method":"list_attachments","params":{"item":item}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "list_attachments");
    assert!(
        listed["result"]["items"] == json!([]),
        "a refused upload stored an attachment"
    );
    assert_eq!(
        h.board.store().head().await?,
        head,
        "a refused upload wrote an event"
    );
    h.finish().await
}

/// A JSON-RPC request for an `events/*` method.
fn mcp_events(id: u64, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

impl McpReply {
    /// The result of a successful JSON-RPC request.
    fn rpc_ok(&self) -> &Value {
        assert_eq!(self.status, StatusCode::OK, "the MCP request failed");
        assert!(self.body.get("error").is_none(), "the MCP request failed");
        &self.body["result"]
    }
}

/// M2 (A1, C2): `events/poll` on `fleet_board.board_event`. A null cursor
/// starts from now (no events, a cursor); a change then appears exactly
/// once, with a stable `eventId` and the event envelope as its data; the
/// next poll is empty but still returns a cursor; a cursor from another
/// database is a gap (`truncated: true` and the head), never a silent skip.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_poll_board_events() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "ev").await?;
    let poll = |id: u64, cursor: Value| {
        mcp_events(
            id,
            "events/poll",
            &json!({ "name": "fleet_board.board_event", "arguments": { "boards": ["ev"] }, "cursor": cursor }),
        )
    };
    let listed = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_events(1, "events/list", &json!({})),
        )
        .await?;
    let names: Vec<&str> = listed.rpc_ok()["events"]
        .as_array()
        .ok_or("events")?
        .iter()
        .filter_map(|event| event["name"].as_str())
        .collect();
    assert_eq!(
        names,
        [
            "fleet_board.board_event",
            "fleet_board.item_status",
            "fleet_board.inbox_message"
        ]
    );

    let start = h.mcp(true, Some(&h.token), &poll(2, Value::Null)).await?;
    let start = start.rpc_ok().clone();
    assert_eq!(start["events"], json!([]), "the first poll is not empty");
    assert_eq!(start["truncated"], false);
    assert_eq!(start["nextPollMs"], 2000);
    let cursor = start["cursor"].as_str().ok_or("cursor")?.to_owned();

    let (status, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"In Progress"}}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "move_item failed");
    let first = h
        .mcp(false, Some(&h.token), &poll(3, json!(cursor)))
        .await?;
    let first = first.rpc_ok().clone();
    let events = first["events"].as_array().ok_or("events")?;
    assert_eq!(events.len(), 1, "the poll did not give one event");
    let event = &events[0];
    assert_eq!(event["name"], "fleet_board.board_event");
    assert_eq!(event["data"]["kind"], "item_moved", "{event}");
    let store = event["data"]["cursor"]
        .as_str()
        .ok_or("cursor")?
        .split('.')
        .next()
        .ok_or("store")?
        .to_owned();
    assert_eq!(
        event["eventId"],
        format!("fb:b:{store}:{}", event["data"]["seq"]),
        "the event id does not match"
    );
    assert!(
        event["timestamp"]
            .as_str()
            .is_some_and(|t| t.ends_with('Z')),
        "the event timestamp is not UTC"
    );

    let again = h
        .mcp(true, Some(&h.token), &poll(4, first["cursor"].clone()))
        .await?;
    let again = again.rpc_ok().clone();
    assert_eq!(again["events"], json!([]), "the second poll is not empty");
    assert!(again["cursor"].is_string());

    // A cursor bound to other arguments is refused.
    let other = mcp_events(
        5,
        "events/poll",
        &json!({ "name": "fleet_board.board_event", "arguments": { "boards": ["other"] }, "cursor": cursor }),
    );
    let refused = h.mcp(true, Some(&h.token), &other).await?;
    assert_eq!(
        refused.body["error"]["code"], -32602,
        "a poll of another board was not refused"
    );

    // Input limits (gate fix 3): `maxEvents` 1 to 500; at most 200 boards
    // and 64 kinds, checked before any lookup (so repeats count).
    let many = |n: usize| vec![json!("ev"); n];
    for (case, params) in [
        (
            "maxEvents 0",
            json!({ "name": "fleet_board.board_event", "maxEvents": 0 }),
        ),
        (
            "maxEvents 501",
            json!({ "name": "fleet_board.board_event", "maxEvents": 501 }),
        ),
        (
            "201 boards",
            json!({ "name": "fleet_board.board_event", "arguments": { "boards": many(201) } }),
        ),
        (
            "65 kinds",
            json!({ "name": "fleet_board.board_event", "arguments": { "kinds": vec!["item_moved"; 65] } }),
        ),
        (
            "201 status boards",
            json!({ "name": "fleet_board.item_status", "arguments": { "boards": many(201) } }),
        ),
    ] {
        let refused = h
            .mcp(true, Some(&h.token), &mcp_events(8, "events/poll", &params))
            .await?;
        assert_eq!(
            refused.body["error"]["code"], -32602,
            "{case}: the poll was not refused"
        );
    }
    // 200 repeats of one board are one board: one lookup, one target.
    let repeated = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_events(
                9,
                "events/poll",
                &json!({ "name": "fleet_board.board_event", "arguments": { "boards": many(200) }, "cursor": null }),
            ),
        )
        .await?;
    assert!(repeated.rpc_ok()["cursor"].is_string());

    // An unknown event type is -32023 with data.kind "event".
    let unknown = mcp_events(6, "events/poll", &json!({ "name": "fleet_board.nope" }));
    let unknown = h.mcp(true, Some(&h.token), &unknown).await?;
    assert_eq!(
        unknown.body["error"]["code"], -32023,
        "an unknown event type was not refused"
    );
    assert_eq!(unknown.body["error"]["data"]["kind"], "event");
    assert!(
        !unknown.body.to_string().contains("nope"),
        "the unknown event error repeats the name"
    );
    // An unknown method gets the same kind of reply.
    let method = json!({ "jsonrpc": "2.0", "id": 7, "method": "plain_method_marker" });
    let method = h.mcp(true, Some(&h.token), &method).await?;
    assert_eq!(method.body["error"]["code"], -32601, "{}", method.body);
    assert!(
        !method.body.to_string().contains("plain_method_marker"),
        "the unknown method error repeats the name"
    );

    // A decode error names the field when its position is known: `name` for
    // omitted params, `arguments` for arguments of the wrong type. Params that
    // are not an object are refused before the Events code (no field).
    for method in ["events/poll", "events/stream"] {
        let omitted = json!({ "jsonrpc": "2.0", "id": 8, "method": method });
        let wrong_type = mcp_events(
            9,
            method,
            &json!({ "name": "fleet_board.board_event", "arguments": 5 }),
        );
        for (message, field) in [(omitted, "name"), (wrong_type, "arguments")] {
            let refused = h.mcp(true, Some(&h.token), &message).await?;
            assert_eq!(
                refused.body["error"]["code"], -32602,
                "{method}: {}",
                refused.body
            );
            assert_eq!(
                refused.body["error"]["data"],
                json!({ "reason": "malformed_request", "field": field }),
                "{method}: {}",
                refused.body
            );
        }
        let not_object = h
            .mcp(true, Some(&h.token), &mcp_events(10, method, &json!([1])))
            .await?;
        assert_eq!(not_object.status, StatusCode::BAD_REQUEST, "{method}");
        assert_eq!(not_object.body["error"]["code"], -32600, "{method}");
        assert!(
            not_object.body["error"].get("data").is_none(),
            "{method}: {}",
            not_object.body
        );
    }
    h.finish().await
}

/// M2 (C2): a cursor from another database (a restored or reset store) is a
/// gap: `truncated: true` and the head cursor, with no events.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_poll_reports_a_gap_for_a_foreign_cursor() -> TestResult {
    let first = Harness::start_with_mcp_events().await?;
    create_item(&first, "gap").await?;
    let poll = |cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({ "name": "fleet_board.board_event", "cursor": cursor }),
        )
    };
    let old = first
        .mcp(true, Some(&first.token), &poll(Value::Null))
        .await?;
    let old = old.rpc_ok()["cursor"].clone();
    first.finish().await?;
    // Another daemon, another store: the old cursor's store is unknown here.
    let second = Harness::start_with_mcp_events().await?;
    let gap = second
        .mcp(true, Some(&second.token), &poll(old.clone()))
        .await?;
    let gap = gap.rpc_ok().clone();
    assert_eq!(gap["truncated"], true, "the old cursor did not give a gap");
    assert_eq!(gap["events"], json!([]));
    assert_ne!(gap["cursor"], old);
    second.finish().await
}

/// M2 (A3, C1): `fleet_board.inbox_message` reports a message without its
/// body and leaves it unread; another agent cannot use the cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_inbox_is_private_and_bodyless() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let sender = h.register("event-sender").await?;
    let poll = |cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({ "name": "fleet_board.inbox_message", "arguments": { "from": "event-sender" }, "cursor": cursor }),
        )
    };
    let start = h.mcp(true, Some(&h.token), &poll(Value::Null)).await?;
    let cursor = start.rpc_ok()["cursor"].clone();
    let body = "the-private-body-text";
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"hi","body":body}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let got = h.mcp(true, Some(&h.token), &poll(cursor.clone())).await?;
    let got = got.rpc_ok().clone();
    // Never print `got`: it could carry the message text.
    assert!(
        !got.to_string().contains(body),
        "the payload carried the message body"
    );
    let events = got["events"].as_array().ok_or("events")?;
    assert_eq!(events.len(), 1, "{} events", events.len());
    assert!(
        events[0]["eventId"]
            .as_str()
            .is_some_and(|id| id.starts_with("fb:i:")),
        "the eventId is not an inbox id"
    );
    let (_, counts) = h.rpc(json!({"method":"inbox_counts","params":{}})).await?;
    assert_eq!(counts["result"]["unread"], 1, "inbox_counts failed");

    // The sender uses the recipient's cursor: refused, no data.
    let foreign = h.mcp(true, Some(&sender), &poll(cursor)).await?;
    assert_eq!(
        foreign.body["error"]["code"], -32602,
        "a foreign cursor was not refused"
    );
    assert!(foreign.body.get("result").is_none());
    h.finish().await
}

/// M2 (C3): a subscription to one item keeps working after the item is
/// deleted, also when it names the item by `board#n`: the targets are
/// resolved to ids when the subscription starts. `item_status` and
/// `board_event` report the deletion; `inbox_message` with `about` still
/// reports a message about the item. A target that does not exist when the
/// subscription starts is `-32023` with its `data.kind`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_item_status_reports_a_deletion() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "del").await?;
    let sender = h.register("about-sender").await?;
    let poll = |name: &str, arguments: Value, cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({ "name": name, "arguments": arguments, "cursor": cursor }),
        )
    };
    let subscriptions = [
        ("fleet_board.item_status", json!({ "item": item })),
        ("fleet_board.item_status", json!({ "item": "del#1" })),
        (
            "fleet_board.board_event",
            json!({ "item": "del#1", "boards": ["del"] }),
        ),
        ("fleet_board.inbox_message", json!({ "about": "del#1" })),
    ];
    let mut cursors = Vec::new();
    for (name, arguments) in &subscriptions {
        let start = h
            .mcp(
                true,
                Some(&h.token),
                &poll(name, arguments.clone(), Value::Null),
            )
            .await?;
        cursors.push(start.rpc_ok()["cursor"].clone());
    }
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"about it","body":"x","about":"del#1"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let (status, _) = h
        .rpc(json!({"method":"delete_item","params":{"item":item}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_item failed");
    for ((name, arguments), cursor) in subscriptions.iter().zip(cursors) {
        let got = h
            .mcp(true, Some(&h.token), &poll(name, arguments.clone(), cursor))
            .await?;
        let got = got.rpc_ok().clone();
        let events = got["events"].as_array().ok_or("events")?;
        if *name == "fleet_board.inbox_message" {
            assert_eq!(events.len(), 1, "{name}: {} events", events.len());
            assert_eq!(events[0]["data"]["subject"], "about it");
            continue;
        }
        let kinds: Vec<&str> = events
            .iter()
            .filter_map(|event| event["data"]["kind"].as_str())
            .collect();
        assert_eq!(
            kinds.last(),
            Some(&"item_deleted"),
            "{name}: the last event is not item_deleted"
        );
    }

    // The item is gone: a new subscription to it has no target, by ref or
    // by id; so has one to a board or an agent that does not exist.
    for (name, arguments, kind) in [
        (
            "fleet_board.item_status",
            json!({ "item": "del#1" }),
            "item",
        ),
        ("fleet_board.board_event", json!({ "item": item }), "item"),
        (
            "fleet_board.inbox_message",
            json!({ "about": item }),
            "item",
        ),
        (
            "fleet_board.board_event",
            json!({ "boards": ["nope"] }),
            "board",
        ),
        (
            "fleet_board.inbox_message",
            json!({ "from": "nobody-here" }),
            "agent",
        ),
        // Ids are looked up too (review run 3's verifier).
        (
            "fleet_board.board_event",
            json!({ "boards": [board_core::BoardId::new()] }),
            "board",
        ),
        (
            "fleet_board.inbox_message",
            json!({ "from": board_core::AgentId::new() }),
            "agent",
        ),
    ] {
        let missing = h
            .mcp(
                true,
                Some(&h.token),
                &poll(name, arguments.clone(), Value::Null),
            )
            .await?;
        assert_eq!(
            missing.body["error"]["code"], -32023,
            "{name}: the subscription was not refused"
        );
        assert_eq!(
            missing.body["error"]["data"]["kind"], kind,
            "{name}: the wrong kind"
        );
    }
    h.finish().await
}

/// M2 (gate fix 4): `fleet_board.item_status` on one item reports its
/// move to another board (`item_board_changed`, the departure and the
/// arrival), and follows it there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_item_status_follows_a_move_to_another_board() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "mv").await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"mv-to"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let poll = |cursor: Value| {
        mcp_events(
            1,
            "events/poll",
            &json!({ "name": "fleet_board.item_status", "arguments": { "item": "mv#1" }, "cursor": cursor }),
        )
    };
    let start = h.mcp(true, Some(&h.token), &poll(Value::Null)).await?;
    let cursor = start.rpc_ok()["cursor"].clone();
    let (status, _) = h
        .rpc(json!({"method":"move_item_board","params":{"item":item,"to_board":"mv-to"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "move_item_board failed");
    let (status, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":"In Progress"}}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "move_item failed");
    let got = h.mcp(true, Some(&h.token), &poll(cursor)).await?;
    let got = got.rpc_ok().clone();
    let events = got["events"].as_array().ok_or("events")?;
    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|event| event["data"]["kind"].as_str())
        .collect();
    // The board log records the move twice: the departure from the old
    // board and the arrival on the new one. Then the move on the new board.
    assert_eq!(
        kinds,
        ["item_board_changed", "item_board_changed", "item_moved"],
        "the move events are not as expected"
    );
    assert_eq!(events[0]["data"]["data"]["departure"], true);
    assert_eq!(events[1]["data"]["data"]["departure"], false);
    h.finish().await
}

/// M2 (re-check fix 1): `notifications/cancelled` ends an active
/// `events/poll` at once and frees its call permit. The polls stay active
/// because the store's query permits are held, so each budgeted replay
/// waits for one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancelled_poll_ends_at_once_and_frees_its_permit() -> TestResult {
    let h = Arc::new(Harness::start_with_mcp_events().await?);
    create_item(&h, "cpoll").await?;
    let poll = |id: u64, cursor: Value| {
        mcp_events(
            id,
            "events/poll",
            &json!({ "name": "fleet_board.board_event", "cursor": cursor }),
        )
    };
    let start = h.mcp(true, Some(&h.token), &poll(1, Value::Null)).await?;
    let cursor = start.rpc_ok()["cursor"].clone();
    board_store_sqlite::test_support::set_query_budget(&h.sqlite, Duration::from_secs(60));
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    // Sixteen polls hold the agent's sixteen call permits.
    let open: Vec<_> = (0..16u64)
        .map(|n| {
            let (h, request) = (Arc::clone(&h), poll(100 + n, cursor.clone()));
            tokio::spawn(async move { h.mcp(true, Some(&h.token), &request).await })
        })
        .collect();
    let mut full = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        // A probe with a null cursor needs no replay, so it never waits.
        let probe = h.mcp(true, Some(&h.token), &poll(200, Value::Null)).await?;
        if probe.body["error"]["data"]["limit"] == "agent_calls" {
            full = true;
            break;
        }
    }
    assert!(full, "the sixteen polls never held the call cap");

    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 100, "reason": "test" } });
    let reply = h.mcp(true, Some(&h.token), &cancel).await?;
    assert!(reply.status.is_success(), "{}", reply.status);
    let mut open = open.into_iter();
    let first = open.next().ok_or("no poll")?;
    let ended = tokio::time::timeout(Duration::from_secs(5), first).await???;
    assert_eq!(
        ended.body["error"]["data"]["reason"], "unavailable",
        "{}",
        ended.body
    );
    assert_eq!(ended.body["error"]["data"]["retryable"], true);

    // Its permit is free: a new poll is admitted (it waits like the others).
    let admitted = {
        let (h, request) = (Arc::clone(&h), poll(201, cursor.clone()));
        tokio::spawn(async move { h.mcp(true, Some(&h.token), &request).await })
    };
    drop(held);
    let admitted = tokio::time::timeout(Duration::from_secs(10), admitted).await???;
    assert!(
        admitted.rpc_ok()["cursor"].is_string(),
        "the admitted poll failed"
    );
    // The others end too: with a page, or at their own deadline.
    for rest in open {
        let done = tokio::time::timeout(Duration::from_secs(15), rest).await???;
        assert!(done.status.is_success(), "{}", done.status);
    }
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

/// An `events/stream` response, read one SSE message at a time (or the one
/// JSON message of a refusal).
struct SseStream {
    body: Incoming,
    buffer: String,
    /// The response was JSON (a refusal), not SSE.
    json: bool,
}

impl SseStream {
    /// The next JSON-RPC message, or `None` when the response ends.
    async fn next(&mut self, limit: Duration) -> TestResult<Option<Value>> {
        loop {
            let end = if self.json {
                None
            } else {
                self.buffer.find("\n\n")
            };
            if let Some(end) = end {
                let event: String = self.buffer.drain(..end + 2).collect();
                let data: Vec<&str> = event
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                // Comments (`: keep-alive`) and empty priming events.
                if data.iter().all(|line| line.is_empty()) {
                    continue;
                }
                return Ok(Some(serde_json::from_str(&data.join("\n"))?));
            }
            match tokio::time::timeout(limit, self.body.frame()).await? {
                Some(frame) => {
                    if let Ok(data) = frame?.into_data() {
                        self.buffer.push_str(&String::from_utf8_lossy(&data));
                    }
                }
                None if self.json && !self.buffer.is_empty() => {
                    let message = serde_json::from_str(&self.buffer)?;
                    self.buffer.clear();
                    return Ok(Some(message));
                }
                None => return Ok(None),
            }
        }
    }

    /// The next message whose `method` (or, without one, the final result)
    /// `keep` accepts; others are dropped.
    async fn next_where(&mut self, keep: impl Fn(&Value) -> bool) -> TestResult<Value> {
        loop {
            let message = self
                .next(Duration::from_secs(10))
                .await?
                .ok_or("the stream ended")?;
            if keep(&message) {
                return Ok(message);
            }
        }
    }
}

impl Harness {
    /// Opens `events/stream` over TCP as `token`, on a socket with a small
    /// receive buffer (so a reader that stops reading stalls the server).
    async fn open_stream(&self, token: &str, params: &Value) -> TestResult<SseStream> {
        Ok(self.open_stream_from(token, params).await?.0)
    }

    /// [`Self::open_stream`], with the client's local address (the server's
    /// TCP peer).
    async fn open_stream_from(
        &self,
        token: &str,
        params: &Value,
    ) -> TestResult<(SseStream, std::net::SocketAddr)> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_recv_buffer_size(4096)?;
        let io = socket.connect(self.address).await?;
        let local = io.local_addr()?;
        let message = mcp_events(1, "events/stream", params);
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("Host", self.address.to_string())
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Authorization", format!("Bearer {token}"))
            .body(Full::new(Bytes::from(serde_json::to_vec(&message)?)))?;
        let response = send(io, request).await?;
        let json = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("application/json"));
        Ok((
            SseStream {
                body: response.into_body(),
                buffer: String::new(),
                json,
            },
            local,
        ))
    }
}

fn notification(message: &Value) -> &str {
    message["method"].as_str().unwrap_or("")
}

/// M2.2 (S1, S2, S3): `events/stream` confirms with `active`, delivers each
/// event once with its cursor and the subscription id, resumes from a
/// cursor in seq order, and reports a foreign cursor as a gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_stream_delivers_resumes_and_reports_a_gap() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "st").await?;
    let mut boards = vec!["st".to_owned()];
    for i in 1..65 {
        let slug = format!("stream-{i}");
        let (status, _) = h
            .rpc(json!({"method":"create_board","params":{"slug":slug}}))
            .await?;
        assert_eq!(status, StatusCode::OK);
        boards.push(slug);
    }
    let params = |cursor: Value| {
        json!({ "name": "fleet_board.board_event",
            "arguments": { "boards": boards, "kinds": ["item_moved"] }, "cursor": cursor })
    };
    let mut stream = h.open_stream(&h.token, &params(Value::Null)).await?;
    let active = stream.next_where(|m| !notification(m).is_empty()).await?;
    assert_eq!(
        notification(&active),
        "notifications/events/active",
        "{active}"
    );
    assert_eq!(
        active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        1
    );
    let moves = ["In Progress", "Done", "Backlog"];
    let (status, _) = h
        .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":moves[0]}}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "move_item failed");
    let event = stream
        .next_where(|m| notification(m) == "notifications/events/event")
        .await?;
    assert_eq!(event["params"]["data"]["kind"], "item_moved", "{event}");
    let cursor = event["params"]["cursor"].clone();
    assert!(cursor.is_string(), "the event is not item_moved");
    let poll = mcp_events(
        2,
        "events/poll",
        &params(active["params"]["cursor"].clone()),
    );
    let reply = h.mcp(true, Some(&h.token), &poll).await?;
    assert_eq!(
        reply.rpc_ok()["events"][0]["data"]["seq"],
        event["params"]["data"]["seq"]
    );
    drop(stream);

    // Two more moves while no stream is open: a stream from the cursor gets
    // both, in seq order, and not the first one again.
    for status_name in &moves[1..] {
        let (status, _) = h
            .rpc(json!({"method":"move_item","params":{"item":item,"to":{"status":status_name}}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "move_item failed");
    }
    let mut resumed = h.open_stream(&h.token, &params(cursor.clone())).await?;
    let mut seqs = Vec::new();
    while seqs.len() < 2 {
        let event = resumed
            .next_where(|m| notification(m) == "notifications/events/event")
            .await?;
        seqs.push(event["params"]["data"]["seq"].as_u64().ok_or("seq")?);
    }
    assert!(seqs[0] < seqs[1], "the seqs do not increase");
    assert!(
        seqs[0] > event["params"]["data"]["seq"].as_u64().ok_or("seq")?,
        "the stream repeated an event"
    );
    drop(resumed);

    // A cursor from another store: `active`, then `active` with
    // `truncated: true` and the new head.
    h.finish().await?;
    let other = Harness::start_with_mcp_events().await?;
    create_item(&other, "st").await?;
    let mut gap = other.open_stream(&other.token, &params(cursor)).await?;
    let truncated = gap
        .next_where(|m| {
            notification(m) == "notifications/events/active" && m["params"]["truncated"] == true
        })
        .await?;
    assert!(
        truncated["params"]["cursor"].is_string(),
        "the truncated notification has no cursor"
    );
    drop(gap);
    other.finish().await
}

/// M2.2 (S9): a token revoked during a stream ends it with
/// `notifications/events/terminated` (`-32024`) and the final result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_stream_ends_when_its_token_is_revoked() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    create_item(&h, "rv").await?;
    // One board: the rotation's own event does not match, so the stream
    // stays idle, and only the revocation watch can end it at once (a read
    // with the revoked token would end it too, as a second guard).
    let params = json!({ "name": "fleet_board.board_event", "arguments": { "boards": ["rv"] }, "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    let terminated = stream
        .next_where(|m| notification(m) == "notifications/events/terminated")
        .await?;
    assert_eq!(
        terminated["params"]["error"]["code"], -32024,
        "the stream did not end with -32024"
    );
    let result = stream.next_where(|m| m["id"] == 1).await?;
    assert_eq!(
        result["result"],
        json!({ "_meta": {} }),
        "the call did not end with an empty result"
    );
    assert!(stream.next(Duration::from_secs(10)).await?.is_none());
    h.finish().await
}

/// The `/mcp` stream frames that the test hold keeps on the server, as
/// JSON-RPC messages.
struct StreamHold {
    queued: tokio::sync::mpsc::UnboundedReceiver<Bytes>,
    buffer: String,
    messages: Vec<Value>,
}

impl StreamHold {
    fn count(&self, method: &str) -> usize {
        self.messages
            .iter()
            .filter(|message| notification(message) == method)
            .count()
    }

    /// Waits until the server holds `at_least` frames of `method`; fails
    /// with `failure` after 10 s.
    async fn until(&mut self, method: &str, at_least: usize, failure: &str) -> TestResult {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.count(method) < at_least {
                let chunk = self.queued.recv().await.ok_or("the egress hold closed")?;
                self.push(&chunk)?;
            }
            TestResult::Ok(())
        })
        .await
        .map_err(|_| format!("{failure} (held: {} messages)", self.messages.len()))?
    }

    /// Reads every frame that the producer queued so far, with no wait.
    fn take_queued(&mut self) -> TestResult {
        while let Ok(chunk) = self.queued.try_recv() {
            self.push(&chunk)?;
        }
        Ok(())
    }

    fn push(&mut self, chunk: &[u8]) -> TestResult {
        self.buffer.push_str(&String::from_utf8_lossy(chunk));
        while let Some(end) = self.buffer.find("\n\n") {
            let event: String = self.buffer.drain(..end + 2).collect();
            let data: Vec<&str> = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect();
            if data.iter().any(|line| !line.is_empty()) {
                self.messages.push(serde_json::from_str(&data.join("\n"))?);
            }
        }
        Ok(())
    }

    /// Whether the producer queued an end of the stream: `terminated`, an
    /// `unauthorized` error, or a final response.
    fn ended(&self) -> bool {
        self.messages.iter().any(|message| {
            notification(message) == "notifications/events/terminated"
                || message["error"]["code"] == -32024
                || message.get("id").is_some()
        })
    }
}

/// #174 review run 2, R2-D03: after a revocation, the `/mcp` egress drops
/// the events that were queued before it; only `terminated` and the final
/// result leave. The test hold keeps every frame of the stream on the
/// server, so the backlog at the revocation does not depend on the
/// kernel's socket buffers (CI on Linux took a whole 900 KB backlog into
/// them).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_queued_events_do_not_leave_after_a_revocation() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    let item = create_item(&h, "rq").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    held.until("notifications/events/active", 1, "the stream did not start")
        .await?;
    for n in 0..3 {
        let (status, _) = h
            .rpc(
                json!({"method":"add_comment","params":{"item":item,"body":format!("queued {n}")}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
    }
    // The precondition: events wait on the server, not yet written.
    held.until(
        "notifications/events/event",
        3,
        "precondition: no backlog at revocation",
    )
    .await?;
    let backlog = held.count("notifications/events/event");
    let (status, _) = h
        .rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    // The stream saw the revocation, so the end is queued after the backlog.
    held.until(
        "notifications/events/terminated",
        1,
        "the stream did not end after the revocation",
    )
    .await?;
    gate.open();
    // Everything that leaves the server now.
    let mut left = Vec::new();
    while let Some(message) = stream.next(Duration::from_secs(10)).await? {
        left.push(message);
    }
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(
        events, 0,
        "{events} of the {backlog} queued events left after the revocation"
    );
    let terminated = left
        .iter()
        .find(|message| notification(message) == "notifications/events/terminated")
        .ok_or("no terminated notification left")?;
    assert_eq!(
        terminated["params"]["error"]["code"], -32024,
        "the stream did not end with -32024"
    );
    let result = left.last().ok_or("nothing left the server")?;
    assert_eq!(result["id"], 1, "the last message is not the call reply");
    assert_eq!(
        result["result"],
        json!({ "_meta": {} }),
        "the call did not end with an empty result"
    );
    h.finish().await
}

/// #174 review run 2, R2-D01: a delete or a purge ends an open stream's
/// response at its next frame, so no copy that rmcp holds leaves after the
/// delete commits; the client resumes from its cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_a_delete_ends_an_open_stream() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "rd").await?;
    let (status, comment) = h
        .rpc(json!({"method":"add_comment","params":{"item":item,"body":"a pasted secret"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "add_comment failed");
    let comment_id = comment["result"]["comment"]["id"].clone();
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    let (_, ended_before) = board_http::test_support::mcp_egress_counts();
    let (status, _) = h
        .rpc(json!({"method":"delete_comment","params":{"comment":comment_id}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_comment failed");
    // The next frame (the delete's own event) meets the gate: the response
    // ends there.
    let mut ended = false;
    for _ in 0..20 {
        if stream.next(Duration::from_secs(10)).await?.is_none() {
            ended = true;
            break;
        }
    }
    assert!(ended, "the stream went on after the delete");
    let (_, ended_after) = board_http::test_support::mcp_egress_counts();
    assert!(ended_after > ended_before);
    h.finish().await
}

/// #174 review run 2, R2-D02: a stream's wake check is a budgeted read, not
/// an unbudgeted hub replay: with every query permit held, a waiting stream
/// reports `query_busy` (retryable) instead of reading outside the budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_the_stream_wake_read_has_the_query_budget() -> TestResult {
    // A short heartbeat: each beat starts a new wake watch, whose check read
    // runs while the permits are held.
    let tuning = board_http::test_support::McpTuning {
        stream_timing: board_mcp::StreamTiming {
            heartbeat: Duration::from_millis(200),
            ..board_mcp::StreamTiming::default()
        },
        ..board_http::test_support::McpTuning::default()
    };
    let h = Harness::start_with_mcp_tuning(tuning).await?;
    create_item(&h, "rb").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    board_store_sqlite::test_support::set_query_budget(&h.sqlite, Duration::from_millis(50));
    let held = board_store_sqlite::test_support::hold_query_permits(&h.sqlite).await?;
    // No write: only the wake check reads the log, and it meets the permits.
    // Heartbeats keep arriving, so the wait itself needs a limit.
    let error = tokio::time::timeout(
        Duration::from_secs(30),
        stream.next_where(|m| notification(m) == "notifications/events/error"),
    )
    .await
    .map_err(|_| "no events/error within 30 s: the wake read is not budgeted")??;
    let error = &error["params"]["error"];
    assert_eq!(error["code"], -32025, "the wake error is not query_busy");
    assert_eq!(error["data"]["details"]["reason"], "query_busy", "{error}");
    drop(held);
    h.finish().await
}

/// #174 review run 3, R3-D01: the `/mcp` stream gate notes the redaction
/// generation when the request starts, before rmcp can queue frames. A
/// delete that commits after that and before the body is wrapped ends the
/// body: a frame queued before the delete does not leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_the_gate_notes_the_redaction_before_the_handler_runs() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "rg").await?;
    let (status, comment) = h
        .rpc(json!({"method":"add_comment","params":{"item":item,"body":"a pasted secret"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "add_comment failed");
    let comment_id = comment["result"]["comment"]["id"].clone();
    let (_revocation, revoked) = tokio::sync::watch::channel(false);
    let gate = board_http::test_support::McpStreamGate::new(Arc::clone(h.board.store()), revoked);
    // The handler read the comment and queued its frame; then the delete
    // commits, before the response body is wrapped.
    let frame = format!(
        "event: message\ndata: {}\n\n",
        json!({"jsonrpc":"2.0","method":"notifications/events/event","params":{"data":{"body":"a pasted secret"}}})
    );
    let (status, _) = h
        .rpc(json!({"method":"delete_comment","params":{"comment":comment_id}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_comment failed");
    let body = gate.wrap(axum::body::Body::from(frame));
    let left = body.collect().await?.to_bytes();
    assert!(
        left.is_empty(),
        "a frame queued before the delete left after it"
    );
    h.finish().await
}

/// #174 re-check, item 1 (the approved redaction boundary): a frame whose
/// credential and redaction checks pass may still reach the client after a
/// later commit, but there is no await between its last check and its
/// hand-off to Hyper. So with the lock free, one poll of the response body
/// runs the checks and returns the frame: an await after the checks (a
/// yield, a store read, a wait on the client) would return `Pending` here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_a_frame_goes_from_its_last_check_to_hyper_without_an_await() -> TestResult {
    use futures::FutureExt as _;
    let h = Harness::start_with_mcp_events().await?;
    let (_revocation, revoked) = tokio::sync::watch::channel(false);
    let gate = board_http::test_support::McpStreamGate::new(Arc::clone(h.board.store()), revoked);
    let frame = format!(
        "event: message\ndata: {}\n\n",
        json!({"jsonrpc":"2.0","method":"notifications/events/heartbeat","params":{}})
    );
    let mut body = gate.wrap(axum::body::Body::from(frame.clone()));
    let first = body
        .frame()
        .now_or_never()
        .ok_or("the frame did not reach Hyper in the poll that checked it")?
        .ok_or("the body ended before its frame")??;
    let data = first
        .into_data()
        .map_err(|_| "the first frame was not data")?;
    assert_eq!(data, Bytes::from(frame));
    h.finish().await
}

/// #174 review run 3, R3-D04 and R3-D03: the stream's wake is a signal from
/// the store feed. It holds no hub subscription, so no hub replay (after a
/// lag or a redaction) reads events outside the query budget, and the feed
/// is subscribed before the budgeted read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_the_stream_wake_holds_no_hub_subscription() -> TestResult {
    let tuning = board_http::test_support::McpTuning {
        stream_timing: board_mcp::StreamTiming {
            heartbeat: Duration::from_millis(100),
            ..board_mcp::StreamTiming::default()
        },
        ..board_http::test_support::McpTuning::default()
    };
    let h = Harness::start_with_mcp_tuning(tuning).await?;
    let item = create_item(&h, "rw").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    // Each heartbeat ends one wait and starts the next; sample across them.
    let mut most = 0;
    for _ in 0..3 {
        stream
            .next_where(|m| notification(m) == "notifications/events/heartbeat")
            .await?;
        for _ in 0..50 {
            most = most.max(h.board.hub().subscribers());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    assert_eq!(most, 0, "the stream wake held a hub subscription");
    // The wake still sees a write.
    let (status, _) = h
        .rpc(json!({"method":"add_comment","params":{"item":item,"body":"wake"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "add_comment failed");
    stream
        .next_where(|m| notification(m) == "notifications/events/event")
        .await?;
    h.finish().await
}

/// #174 gate, item 2: a token rotation commits before `revoke_stale` flips
/// the revocation signal. No frame queued on the server may leave in
/// between: the gate holds it while the change is pending, then drops it.
/// The store's commit probe pauses the writer right after the rotation
/// commits, before the rotation returns (so before the signal flips).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_no_frame_leaves_between_a_rotation_commit_and_its_signal() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    let item = create_item(&h, "rc").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    held.until("notifications/events/active", 1, "the stream did not start")
        .await?;
    for n in 0..3 {
        let (status, _) = h
            .rpc(
                json!({"method":"add_comment","params":{"item":item,"body":format!("queued {n}")}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
    }
    held.until(
        "notifications/events/event",
        3,
        "precondition: no backlog at the rotation",
    )
    .await?;
    // The next commit (the rotation) pauses the writer until released.
    let (committed, mut on_commit) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let armed = std::sync::atomic::AtomicBool::new(true);
    let probe: board_store_sqlite::test_support::CommitProbe = Arc::new(move |_, _| {
        if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = committed.send(());
            if let Ok(released) = released.lock() {
                let _ = released.recv_timeout(Duration::from_secs(30));
            }
        }
    });
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, Some(probe));
    {
        let rotate = h.rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}}),
        );
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the rotation returned before its commit probe: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), on_commit.recv()) => {
                signal?.ok_or("the commit probe closed")?;
            }
        }
        // The rotation has committed; its revocation signal has not flipped.
        gate.open();
        let early = stream.next(Duration::from_millis(500)).await;
        assert!(
            early.is_err(),
            "a frame left between the rotation commit and its signal"
        );
        release.send(())?;
        let (status, _) = rotate.await?;
        assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    }
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
    // Then only the end of the stream leaves.
    let mut left = Vec::new();
    while let Some(message) = stream.next(Duration::from_secs(10)).await? {
        left.push(message);
    }
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(events, 0, "{events} queued events left after the rotation");
    let terminated = left
        .iter()
        .find(|message| notification(message) == "notifications/events/terminated")
        .ok_or("no terminated notification left")?;
    assert_eq!(
        terminated["params"]["error"]["code"], -32024,
        "the stream did not end with -32024"
    );
    h.finish().await
}

/// A gated `/mcp` stream with a backlog of 3 events held on the server.
async fn held_backlog(
    h: &Harness,
    queued: tokio::sync::mpsc::UnboundedReceiver<Bytes>,
) -> TestResult<(SseStream, StreamHold)> {
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    let item = create_item(h, "rb").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let stream = h.open_stream(&h.token, &params).await?;
    held.until("notifications/events/active", 1, "the stream did not start")
        .await?;
    for n in 0..3 {
        let (status, _) = h
            .rpc(
                json!({"method":"add_comment","params":{"item":item,"body":format!("queued {n}")}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
    }
    held.until("notifications/events/event", 3, "precondition: no backlog")
        .await?;
    Ok((stream, held))
}

/// Pauses the store's writer once, right after its next commit (before the
/// job's result goes back, so before a credential change's signal). The
/// first end fires at that commit; the writer goes on when the second end
/// sends (or after 30 s).
fn pause_next_commit(
    store: &SqliteStore,
) -> (
    tokio::sync::mpsc::UnboundedReceiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (committed, on_commit) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = std::sync::Mutex::new(released);
    let armed = std::sync::atomic::AtomicBool::new(true);
    let probe: board_store_sqlite::test_support::CommitProbe = Arc::new(move |_, _| {
        if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = committed.send(());
            if let Ok(released) = released.lock() {
                let _ = released.recv_timeout(Duration::from_secs(30));
            }
        }
    });
    board_store_sqlite::test_support::set_commit_probe(store, Some(probe));
    (on_commit, release)
}

/// Every message until the response ends (each within 10 s).
async fn drain(stream: &mut SseStream) -> TestResult<Vec<Value>> {
    let mut left = Vec::new();
    while let Some(message) = stream.next(Duration::from_secs(10)).await? {
        left.push(message);
    }
    Ok(left)
}

fn rotate_test_agent() -> Value {
    json!({"method":"rotate_agent_token","params":{"agent":"test-agent"}})
}

/// A rotation reply for a failure message: its status and whether it is an
/// error, never the reply (a rotation reply holds the new token).
fn rotation_outcome(returned: &TestResult<(StatusCode, Value)>) -> String {
    match returned {
        Ok((status, reply)) => format!("status {status}, error {}", reply.get("error").is_some()),
        Err(_) => "no reply".to_owned(),
    }
}

/// #174 Table E, E1: releasing a frame and starting a credential change are
/// mutually exclusive. While a frame is at its credential decision, a
/// rotation does not commit; after it, the rotation commits and no later
/// frame leaves before its signal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_no_frame_leaves_while_a_credential_change_holds_the_lock() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let (mut stream, _held) = held_backlog(&h, queued).await?;
    let (reached, go) = gate.pause_next_decision();
    let (mut on_commit, release) = pause_next_commit(&h.sqlite);
    gate.open();
    tokio::time::timeout(Duration::from_secs(10), reached).await??;
    {
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        let committed = tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the rotation returned during a frame decision: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_millis(500), on_commit.recv()) => signal.is_ok(),
        };
        assert!(
            !committed,
            "the rotation committed while a frame was at its credential decision"
        );
        let _ = go.send(());
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the rotation returned before its commit: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), on_commit.recv()) => {
                signal?.ok_or("the commit probe closed")?;
            }
        }
        release.send(())?;
        let (status, _) = rotate.await?;
        assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    }
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
    let left = drain(&mut stream).await?;
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(events, 0, "{events} events left after the rotation");
    h.finish().await
}

/// #174 Table E, E2: the post-commit read of a rotation fails, so the
/// credential state is unknown. The gate stays closed: no queued event
/// leaves, and the response ends without its result (the client
/// reconnects).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_failed_revocation_read_keeps_the_gate_closed() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let (mut stream, _held) = held_backlog(&h, queued).await?;
    board_daemon::test_support::fail_next_revocation_read(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(status, StatusCode::OK, "the revocation read did not fail");
    gate.open();
    let left = drain(&mut stream).await?;
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(
        events, 0,
        "{events} events left with an unknown credential state"
    );
    assert!(
        !left
            .iter()
            .any(|message| message["id"] == 1 && message.get("result").is_some()),
        "a normal result left with an unknown credential state ({} messages left)",
        left.len()
    );
    h.finish().await
}

/// #174 re-check, item 2: an upload that spans a committed credential
/// change with a failed revocation read. The request authenticates, its
/// body is still uploading when the rotation commits and its revocation read
/// fails (the state is unknown, and the old token's signal never flips),
/// and the body arrives after that. The stream must not start: the gate's
/// unknown-count baseline is the one noted at authentication, not the one
/// at the end of the upload. The pre-commit revocation flag is off here so
/// the gate's own check is tested; the flag has its own test
/// (`a_reply_between_a_rotation_commit_and_its_revocation_read_is_refused`).
/// A resumed cursor makes the stream start without
/// a store read, so only the gate stands between it and `active`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_an_upload_across_an_unknown_change_does_not_start_the_stream() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    create_item(&h, "up").await?;
    let poll = mcp_events(
        1,
        "events/poll",
        &json!({ "name": "fleet_board.board_event", "cursor": null }),
    );
    let polled = h.mcp(true, Some(&h.token), &poll).await?;
    let cursor = polled.rpc_ok()["cursor"].clone();
    // Precondition: all sixteen uploads of the agent are past authentication
    // and inside the body read (a probe gets 429).
    let mut held = hold_uploads(&h, std::slice::from_ref(&h.bearer), 16, &h.token).await?;
    board_daemon::test_support::fail_next_revocation_read(&h.board);
    board_daemon::test_support::skip_precommit_revocation(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(
        status,
        StatusCode::OK,
        "precondition: the revocation read did not fail"
    );
    let (_, body, response) = held.swap_remove(0);
    let message = mcp_events(
        1,
        "events/stream",
        &json!({ "name": "fleet_board.board_event", "cursor": cursor }),
    );
    body.send(Ok(Frame::data(Bytes::from(serde_json::to_vec(&message)?))))
        .await
        .map_err(|_| "the upload ended before its body was sent")?;
    drop(body);
    drop(held);
    let response = tokio::time::timeout(Duration::from_secs(30), response).await???;
    let json = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    let mut stream = SseStream {
        body: response.into_body(),
        buffer: String::new(),
        json,
    };
    let left = drain(&mut stream).await?;
    assert!(
        !left
            .iter()
            .any(|message| notification(message) == "notifications/events/active"),
        "the stream started after an unknown credential change ({} messages left)",
        left.len()
    );
    assert!(
        !left
            .iter()
            .any(|message| message["id"] == 1 && message.get("result").is_some()),
        "a normal result left after an unknown credential change ({} messages left)",
        left.len()
    );
    h.finish().await
}

/// #174 r4, R4-D02: a credential change whose outcome is unknown (its
/// post-commit revocation read failed, so no revocation signal) ends the
/// agent's inbox stream, as a revocation does. `board mcp`'s revocation
/// watch follows that stream, so its event stream ends too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_sse_ends_after_a_credential_change_with_an_unknown_outcome() -> TestResult {
    let h = Harness::start().await?;
    let bearer = format!("Bearer {}", h.token);
    let response = h
        .tcp("/api/v1/inbox/events", &[("Authorization", &bearer)])
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    board_daemon::test_support::fail_next_revocation_read(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(
        status,
        StatusCode::OK,
        "precondition: the revocation read did not fail"
    );
    // Frames queued before the change may still come; the body must end
    // well before the 15 s heartbeat.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let ended = loop {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Ok(None) => break true,
            Ok(Some(frame)) => {
                frame?;
            }
            Err(_) => break false,
        }
    };
    assert!(
        ended,
        "the inbox stream stayed open after a credential change with an unknown outcome"
    );
    h.finish().await
}

/// #174 Table E, E2 (the refusal side): a credential change that the store
/// refuses before any commit leaves the credential state known. The gate
/// stays open: the queued events still leave, and the stream goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_refused_credential_change_keeps_the_gate_open() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let (mut stream, _held) = held_backlog(&h, queued).await?;
    board_daemon::test_support::refuse_next_credential_change(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(
        status,
        StatusCode::OK,
        "the store did not refuse the change"
    );
    gate.open();
    let mut events = 0;
    while events < 3 {
        let message = stream
            .next(Duration::from_secs(10))
            .await?
            .ok_or("the response ended after a refused credential change")?;
        if notification(&message) == "notifications/events/event" {
            events += 1;
        }
    }
    drop(stream);
    h.finish().await
}

/// #174 Table E, E3: the credential change panics after its commit and
/// before its signal. The gate stays closed, as in E2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_panic_before_the_signal_keeps_the_gate_closed() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let (mut stream, _held) = held_backlog(&h, queued).await?;
    board_daemon::test_support::panic_after_next_credential_commit(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(status, StatusCode::OK, "the change did not panic");
    gate.open();
    let left = drain(&mut stream).await?;
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(
        events, 0,
        "{events} events left after a panic before the signal"
    );
    assert!(
        !left
            .iter()
            .any(|message| message["id"] == 1 && message.get("result").is_some()),
        "a normal result left after a panic before the signal ({} messages left)",
        left.len()
    );
    h.finish().await
}

/// #174 Table E, E5: a credential change that stays pending past the wait
/// cap (here 300 ms) ends the response; no queued event leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_change_past_the_wait_cap_ends_the_response() -> TestResult {
    let tuning = board_http::test_support::McpTuning {
        credential_wait: Duration::from_millis(300),
        ..board_http::test_support::McpTuning::default()
    };
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_tuning_gated(tuning, Arc::clone(&gate)).await?;
    let (mut stream, _held) = held_backlog(&h, queued).await?;
    let (mut on_commit, release) = pause_next_commit(&h.sqlite);
    {
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the rotation returned before its commit: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), on_commit.recv()) => {
                signal?.ok_or("the commit probe closed")?;
            }
        }
        // The change holds; the frames wait past the cap.
        gate.open();
        let started = std::time::Instant::now();
        let left = tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the rotation returned while its commit was held: {}", rotation_outcome(&returned)).into());
            }
            left = drain(&mut stream) => left?,
        };
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the response did not end at the wait cap ({:?})",
            started.elapsed()
        );
        let events = left
            .iter()
            .filter(|message| notification(message) == "notifications/events/event")
            .count();
        assert_eq!(events, 0, "{events} events left while a change was pending");
        release.send(())?;
        let (status, _) = rotate.await?;
        assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    }
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
    h.finish().await
}

/// A pending credential change that the store then refuses: while it is
/// pending, the held frames wait at the credential lock and the stream does
/// not end; after the refusal every held frame leaves, and the stream goes
/// on (a later event leaves too).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_stream_goes_on_after_a_pending_change_is_refused() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let (mut stream, held) = held_backlog(&h, queued).await?;
    let before = held.count("notifications/events/event");
    board_daemon::test_support::refuse_next_credential_change(&h.board);
    let (pending, release) = board_daemon::test_support::hold_next_credential_change(&h.board);
    {
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned before it was pending: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), pending) => signal??,
        }
        gate.open();
        let early = stream.next(Duration::from_millis(500)).await;
        assert!(
            early.is_err(),
            "a frame or the end left while the change was pending (end: {})",
            matches!(early, Ok(None))
        );
        release
            .send(())
            .map_err(|()| "the change stopped waiting")?;
        let (status, _) = rotate.await?;
        assert_ne!(
            status,
            StatusCode::OK,
            "the store did not refuse the change"
        );
    }
    let mut events = 0;
    while events <= before {
        if events == before {
            create_item(&h, "rf").await?;
        }
        let message = stream.next(Duration::from_secs(10)).await?.ok_or_else(|| {
            format!("the response ended after a refused change ({events} events)")
        })?;
        assert!(
            notification(&message) != "notifications/events/terminated"
                && message.get("result").is_none(),
            "the stream ended after a refused change ({events} of {before} held events)"
        );
        if notification(&message) == "notifications/events/event" {
            events += 1;
        }
    }
    drop(stream);
    h.finish().await
}

/// A credential change that is pending before its store commit and then
/// commits: while it is pending, the held frames wait at the credential
/// lock and the stream does not end; the producer queues no end before the
/// change is released; after the confirmed revocation no held frame leaves, and
/// the stream ends with `terminated` (`unauthorized`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_no_frame_leaves_after_a_pending_change_is_confirmed() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let (mut stream, mut held) = held_backlog(&h, queued).await?;
    let before = held.count("notifications/events/event");
    let (pending, release) = board_daemon::test_support::hold_next_credential_change(&h.board);
    {
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned before it was pending: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), pending) => signal??,
        }
        gate.open();
        let early = stream.next(Duration::from_millis(500)).await;
        assert!(
            early.is_err(),
            "a frame or the end left while the change was pending (end: {})",
            matches!(early, Ok(None))
        );
        held.take_queued()?;
        assert!(
            !held.ended(),
            "the producer queued an end while the change was pending ({} held messages)",
            held.messages.len()
        );
        release
            .send(())
            .map_err(|()| "the change stopped waiting")?;
        let (status, rotated) = rotate.await?;
        assert_eq!(status, StatusCode::OK, "the rotation failed");
        drop(rotated);
    }
    let left = drain(&mut stream).await?;
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(
        events, 0,
        "{events} of {before} held events left after a confirmed revocation"
    );
    let unauthorized = left.iter().any(|message| {
        notification(message) == "notifications/events/terminated"
            && message["params"]["error"]["code"] == -32024
    });
    assert!(unauthorized, "no unauthorized terminated after the commit");
    h.finish().await
}

/// An `events/stream` during a credential change that stays pending past
/// the bound (here 2 s) ends retryable. The producer queues no `terminated`
/// and no `unauthorized` end; its final message is the retryable pending-change
/// JSON-RPC error. The change ends (refused) while that final frame waits at
/// the lock, so the frame leaves: the client gets that error as the last
/// message, and a bare EOF fails this row. The token, which the refused
/// change leaves valid, works again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_change_pending_past_the_bound_ends_the_stream_retryable() -> TestResult {
    let bound = Duration::from_secs(2);
    let tuning = board_http::test_support::McpTuning {
        credential_wait: bound,
        ..board_http::test_support::McpTuning::default()
    };
    let (gate, queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let h = Harness::start_with_mcp_tuning_gated(tuning, Arc::clone(&gate)).await?;
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    // As in the next row: the change starts only after the stream has sent
    // the event of a write made now, so no read of the stream adds a frame
    // at the lock during the change.
    create_item(&h, "pb").await?;
    stream
        .next_where(|m| {
            notification(m) == "notifications/events/event"
                && m["params"]["data"]["kind"] == "item_created"
        })
        .await?;
    let mut at_lock = gate.watch_lock();
    // The stream's bound starts only when it sees the change's flag, after
    // this instant, so the final message cannot be queued before this
    // instant plus the full bound.
    let before_change = std::time::Instant::now();
    board_daemon::test_support::refuse_next_credential_change(&h.board);
    let (pending, release) = board_daemon::test_support::hold_next_credential_change(&h.board);
    {
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned before it was pending: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), pending) => signal??,
        }
        // The producer queues its final message only at the bound.
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned while it was held: {}", rotation_outcome(&returned)).into());
            }
            queued = held.until("", 1, "the stream did not end at the bound") => queued?,
        }
        // The instant that the producer queued the final frame.
        let queued_at = gate
            .queued_at("a credential change is in progress")
            .ok_or("the final frame was not queued")?;
        let queued_after = queued_at.saturating_duration_since(before_change);
        assert!(
            queued_after >= bound,
            "the producer queued its final message {} ms after the change began, before the bound ({} ms)",
            queued_after.as_millis(),
            bound.as_millis()
        );
        // The bound ends the stream: its final frame waits at the lock.
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned while it was held: {}", rotation_outcome(&returned)).into());
            }
            waits = tokio::time::timeout(Duration::from_secs(10), at_lock.recv()) => {
                let ends = waits.map_err(|_| "the stream did not end at the bound")?;
                assert_eq!(ends, Some(true), "a frame other than the final one waited at the lock");
            }
        }
        held.take_queued()?;
        let early = held.messages.iter().any(|message| {
            notification(message) == "notifications/events/terminated"
                || message["params"]["error"]["code"] == -32024
                || message["error"]["code"] == -32024
        });
        assert!(!early, "the producer queued an unauthorized end");
        let last = held
            .messages
            .last()
            .filter(|message| message["id"] == 1)
            .ok_or("the producer queued no final response")?;
        assert!(
            last["error"] == pending_change_stream_error(),
            "the queued final message is not the exact pending-change error"
        );
        release
            .send(())
            .map_err(|()| "the change stopped waiting")?;
        let (status, _) = rotate.await?;
        assert_ne!(
            status,
            StatusCode::OK,
            "the store did not refuse the change"
        );
    }
    let left = tokio::time::timeout(Duration::from_secs(10), drain(&mut stream))
        .await
        .map_err(|_| "the stream did not end after the change")??;
    let terminated = left
        .iter()
        .any(|message| notification(message) == "notifications/events/terminated");
    assert!(!terminated, "a terminated end on a pending change");
    let unauthorized = left.iter().any(|message| {
        message["params"]["error"]["code"] == -32024 || message["error"]["code"] == -32024
    });
    assert!(!unauthorized, "an unauthorized end on a pending change");
    let last = left
        .last()
        .filter(|message| message["id"] == 1)
        .ok_or("the stream ended with a bare EOF, not the retryable error")?;
    assert!(
        last["error"] == pending_change_stream_error(),
        "the final message is not the exact pending-change error"
    );
    let again = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(2, "board_whoami", &json!({})),
        )
        .await?;
    assert_eq!(again.status, StatusCode::OK, "the token after the change");
    h.finish().await
}

/// An `events/stream` whose pending credential change outlasts the bound,
/// and whose lock opens while the stream's last frame waits for it: the
/// stream ends with the retryable `unavailable`, never with an ordinary
/// result and never with `unauthorized`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_bound_end_stays_retryable_when_the_lock_opens_late() -> TestResult {
    // One bound for the wait and for a frame's wait at the lock. The lock
    // opens when the last frame waits at it, so that frame has its whole
    // wait; no other frame may wait at the lock before it.
    let tuning = board_http::test_support::McpTuning {
        credential_wait: Duration::from_secs(2),
        ..board_http::test_support::McpTuning::default()
    };
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_tuning_gated(tuning, Arc::clone(&gate)).await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut stream = h.open_stream(&h.token, &params).await?;
    gate.open();
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    // The stream reads its log once after `active`. A read during the
    // change would add a frame at the lock, so the change starts only
    // after the stream has sent the event of a write made now.
    create_item(&h, "lo").await?;
    stream
        .next_where(|m| {
            notification(m) == "notifications/events/event"
                && m["params"]["data"]["kind"] == "item_created"
        })
        .await?;
    let mut at_lock = gate.watch_lock();
    board_daemon::test_support::refuse_next_credential_change(&h.board);
    let (pending, release) = board_daemon::test_support::hold_next_credential_change(&h.board);
    {
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned before it was pending: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), pending) => signal??,
        }
        // The bound ends the stream: its last frame now waits at the lock,
        // and it is the first frame there since the change began.
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned while it was held: {}", rotation_outcome(&returned)).into());
            }
            waits = tokio::time::timeout(Duration::from_secs(10), at_lock.recv()) => {
                let ends = waits.map_err(|_| "the stream did not end at the bound")?;
                assert_eq!(ends, Some(true), "a frame other than the last waited at the lock");
            }
        }
        release
            .send(())
            .map_err(|()| "the change stopped waiting")?;
        let (status, _) = rotate.await?;
        assert_ne!(
            status,
            StatusCode::OK,
            "the store did not refuse the change"
        );
    }
    let left = drain(&mut stream).await?;
    let last = left
        .iter()
        .find(|message| message["id"] == 1)
        .ok_or("the stream ended with no final response after the lock opened")?;
    assert!(
        last.get("result").is_none(),
        "an ordinary result after the bound (result: true)"
    );
    assert_eq!(
        last["error"]["data"]["retryable"], true,
        "the end after the bound is not retryable"
    );
    assert_eq!(
        last["error"]["data"]["reason"], "unavailable",
        "the end after the bound is not unavailable"
    );
    h.finish().await
}

/// #174 Table E, E6: a client that stops reading does not delay a rotation
/// of its agent's credential: a frame decision never holds the credential
/// lock while the frame waits for the client. Before the rotation, the
/// server has a write pending on this client's connection (re-check, 3b).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_stalled_client_does_not_delay_a_rotation() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let item = create_item(&h, "rs").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let (mut stream, client) = h.open_stream_from(&h.token, &params).await?;
    stream
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    // The client stops reading. Large events fill the transport until the
    // server has a write pending to this client. The kernel buffers differ
    // by OS (Linux tunes loopback send buffers up to megabytes), so the test
    // adds events until then, at most `max_events` of them.
    let max_events = 2000;
    let body = "x".repeat(15 * 1024);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut events = 0;
    while !board_http::test_support::write_pending_to(client) {
        if events >= max_events || tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "precondition: no server write to the client is pending after {events} events"
            )
            .into());
        }
        let (status, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":body}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
        events += 1;
    }
    let started = std::time::Instant::now();
    let (status, _) = tokio::time::timeout(
        Duration::from_secs(9),
        h.rpc_as(false, None, rotate_test_agent()),
    )
    .await
    .map_err(|_| "a stalled client delayed the rotation past 9 s")??;
    assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the rotation took {:?} behind a stalled client",
        started.elapsed()
    );
    drop(stream);
    h.finish().await
}

/// #174 gate re-check: a credential that expires by time ends an open
/// stream at once, without waiting for the expiry sweeper (no sweeper runs
/// in this harness). The events queued before the expiry do not leave; the
/// stream ends with `terminated` (-32024) and its result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_an_expired_credential_ends_the_stream_at_once() -> TestResult {
    let (gate, queued) = board_http::test_support::EgressGate::new();
    let h = Harness::start_with_mcp_events_gated(Arc::clone(&gate)).await?;
    let mut held = StreamHold {
        queued,
        buffer: String::new(),
        messages: Vec::new(),
    };
    let item = create_item(&h, "rx").await?;
    // The backlog is written before the credential gets its expiry, and the
    // stream starts from a cursor before it: a write or a log read after the
    // expiry is refused, so only the stream's start must happen before it.
    let start = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_events(
                1,
                "events/poll",
                &json!({ "name": "fleet_board.board_event", "cursor": null }),
            ),
        )
        .await?;
    let cursor = start.rpc_ok()["cursor"].clone();
    assert!(cursor.is_string(), "the poll gave no cursor");
    for n in 0..3 {
        let (status, _) = h
            .rpc(
                json!({"method":"add_comment","params":{"item":item,"body":format!("queued {n}")}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
    }
    // A short-lived credential: the agent expires a few seconds from now
    // (the store's column and its JSON copy).
    let expires_at = board_core::Timestamp::now().millis() + 3_000;
    let db = h.temp.path().join("board.db");
    tokio::task::spawn_blocking(move || -> TestResult {
        let connection = board_store_sqlite::test_support::Connection::open(db)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let changed = connection.execute(
            "UPDATE agents SET expires_at=?1, data=json_set(data,'$.expires_at',?1) WHERE name='test-agent'",
            [expires_at],
        )?;
        assert_eq!(changed, 1, "the test agent row");
        Ok(())
    })
    .await??;
    let params = json!({ "name": "fleet_board.board_event", "cursor": cursor });
    let mut stream = h.open_stream(&h.token, &params).await?;
    held.until("notifications/events/active", 1, "the stream did not start")
        .await?;
    held.until(
        "notifications/events/event",
        3,
        "precondition: no backlog at the expiry",
    )
    .await?;
    // Wait for the clock (not a fixed time) to pass the expiry.
    while board_core::Timestamp::now().millis() <= expires_at {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    gate.open();
    let mut left = Vec::new();
    while let Some(message) = stream.next(Duration::from_secs(10)).await? {
        left.push(message);
    }
    let events = left
        .iter()
        .filter(|message| notification(message) == "notifications/events/event")
        .count();
    assert_eq!(events, 0, "{events} queued events left after the expiry");
    let terminated = left
        .iter()
        .find(|message| notification(message) == "notifications/events/terminated")
        .ok_or("no terminated notification after the expiry")?;
    assert_eq!(
        terminated["params"]["error"]["code"], -32024,
        "the stream did not end with -32024"
    );
    h.finish().await
}

/// #174 gate, item 4: a store error of an `/mcp` stream's wake read never
/// carries the store's own text (a SQLite diagnostic) to the client, and
/// `Unavailable` stays retryable.
#[test]
fn mcp_events_wake_errors_carry_no_store_text() -> TestResult {
    let marker = "sqlite-diagnostic-marker-7f3a";
    for error in [
        board_store::StoreError::Unavailable(format!("database is locked: {marker}")),
        board_store::StoreError::Internal(format!("disk I/O error: {marker}")),
    ] {
        let retryable = matches!(error, board_store::StoreError::Unavailable(_));
        let api = board_http::test_support::mcp_wake_error(error);
        let wire = serde_json::to_string(&api)?;
        assert!(!wire.contains(marker), "the store's text reached the wire");
        assert_eq!(
            api.retryable, retryable,
            "the wake error has the wrong retryable flag"
        );
    }
    Ok(())
}

/// M2.2 (S10): a daemon shutdown ends every open stream with its final
/// result, and the daemon stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_streams_end_cleanly_on_shutdown() -> TestResult {
    let h = Harness::start_with_mcp_events().await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let mut streams = Vec::new();
    for _ in 0..2 {
        let mut stream = h.open_stream(&h.token, &params).await?;
        stream
            .next_where(|m| notification(m) == "notifications/events/active")
            .await?;
        streams.push(stream);
    }
    h.board.request_shutdown();
    for stream in &mut streams {
        let result = stream.next_where(|m| m["id"] == 1).await?;
        assert_eq!(
            result["result"],
            json!({ "_meta": {} }),
            "the call did not end with an empty result"
        );
        assert!(stream.next(Duration::from_secs(10)).await?.is_none());
    }
    h.finish().await
}

/// M2.2 (S8): a reader that stops reading never holds up the hub: every
/// write commits and a poll sees it, and the stalled stream ends at its
/// (shortened) send deadline, which frees its permit (the daemon cap is
/// one stream here, so the next stream opens only then).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_events_a_stalled_stream_never_blocks_writers() -> TestResult {
    let tuning = board_http::test_support::McpTuning {
        stream_timing: board_mcp::StreamTiming {
            send_deadline: Duration::from_millis(300),
            ..board_mcp::StreamTiming::default()
        },
        daemon_streams: 1,
        ..board_http::test_support::McpTuning::default()
    };
    let h = Harness::start_with_mcp_tuning(tuning).await?;
    let item = create_item(&h, "stall").await?;
    let params = json!({ "name": "fleet_board.board_event", "cursor": null });
    let start = h
        .mcp(true, Some(&h.token), &mcp_events(1, "events/poll", &params))
        .await?;
    let cursor = start.rpc_ok()["cursor"].clone();
    let mut stalled = h.open_stream(&h.token, &params).await?;
    stalled
        .next_where(|m| notification(m) == "notifications/events/active")
        .await?;
    // From here on the test never reads `stalled`. Each comment event is
    // about 15 KB, far more than the socket and the transport buffers.
    let body = "x".repeat(15 * 1024);
    for _ in 0..150 {
        let (status, _) = h
            .rpc(json!({"method":"add_comment","params":{"item":item,"body":body}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "add_comment failed");
    }
    let page = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_events(
                2,
                "events/poll",
                &json!({ "name": "fleet_board.board_event", "cursor": cursor, "maxEvents": 500 }),
            ),
        )
        .await?;
    let seen = page.rpc_ok()["events"].as_array().ok_or("events")?.len();
    assert!(seen >= 150, "a poll saw {seen} of 150 events");
    // The stalled stream ends at its deadline: then the one daemon stream
    // permit is free and a new stream opens (a condition, not a sleep).
    let mut opened = None;
    for _ in 0..100 {
        let mut next = h.open_stream(&h.token, &params).await?;
        let first = next
            .next(Duration::from_secs(10))
            .await?
            .ok_or("no reply")?;
        if notification(&first) == "notifications/events/active" {
            opened = Some(next);
            break;
        }
        assert_eq!(
            first["error"]["data"]["limit"], "daemon_streams",
            "{}",
            first["error"]
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(opened.is_some(), "the stalled stream never ended");
    drop((stalled, opened));
    h.finish().await
}

/// M2 (C5): without `--mcp-events`, `events/*` is "method not found" and no
/// events capability is announced; with it, `experimental.events` and the
/// extension are announced.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_events_are_absent_without_the_flag() -> TestResult {
    let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-11-25", "capabilities": {},
        "clientInfo": { "name": "t", "version": "1" } } });
    let off = Harness::start_with_mcp().await?;
    let listed = off
        .mcp(
            true,
            Some(&off.token),
            &mcp_events(2, "events/list", &json!({})),
        )
        .await?;
    assert_eq!(
        listed.body["error"]["code"], -32601,
        "events/list was not refused"
    );
    let caps = off.mcp(true, Some(&off.token), &init).await?;
    assert!(
        caps.rpc_ok()["capabilities"].get("experimental").is_none(),
        "the capabilities announce experimental events"
    );
    off.finish().await?;

    let on = Harness::start_with_mcp_events().await?;
    let caps = on.mcp(true, Some(&on.token), &init).await?;
    let caps = caps.rpc_ok()["capabilities"].clone();
    assert_eq!(
        caps["experimental"]["events"]["listChanged"], false,
        "the events capability is wrong"
    );
    assert!(
        caps["extensions"]["io.modelcontextprotocol/events"].is_object(),
        "the events capability is wrong"
    );
    on.finish().await
}

/// A daemon with attachments whose test gate can hold the next RPC reply or
/// download at its credential check. SSE is not held.
async fn start_reply_gated(
    attachment_max_bytes: u64,
) -> TestResult<(Harness, Arc<board_http::test_support::EgressGate>)> {
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let h = Harness::start_gated(
        Some(attachment_max_bytes),
        None,
        "127.0.0.1:0",
        McpMode::Off,
        Some(Arc::clone(&gate)),
        false,
    )
    .await?;
    Ok((h, gate))
}

/// Adds a comment to `item` and returns its id.
async fn add_comment(h: &Harness, item: &str, body: &str) -> TestResult<String> {
    let (status, added) = h
        .rpc(json!({"method":"add_comment","params":{"item":item,"body":body}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "add_comment failed");
    Ok(added["result"]["comment"]["id"]
        .as_str()
        .ok_or("missing comment id")?
        .to_owned())
}

/// Holds the next reply at its credential check while `comment` is deleted,
/// then lets it go.
async fn delete_while_held(
    h: &Harness,
    held: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
    comment: &str,
) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (status, _) = h
        .rpc(json!({"method":"delete_comment","params":{"comment":comment}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_comment failed");
    let _ = release.send(());
    Ok(())
}

/// G2: a read RPC's reply waits at its credential check
/// (an await after its result) while a comment delete commits. The reply
/// checks the redaction generation after that await and reads again: it
/// holds no deleted text. The test gate holds the check; no process stops.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_reply_after_a_delete_during_the_credential_check_is_redacted() -> TestResult {
    const SECRET: &str = "ghp_G2RpcReplySecret0123456789ab";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "rpc-reply").await?;
    let comment = add_comment(&h, &item, &format!("pasted {SECRET}")).await?;

    let (held, release) = gate.hold_next_reply();
    let read = h.rpc(json!({"method":"list_comments","params":{"item":item}}));
    let (reply, driven) = tokio::join!(read, delete_while_held(&h, held, release, &comment));
    driven?;
    let (status, reply) = reply?;
    assert_eq!(status, StatusCode::OK, "list_comments failed");
    assert!(
        !reply.to_string().contains(SECRET),
        "the reply holds the deleted text ({} bytes)",
        reply.to_string().len()
    );
    h.finish().await
}

/// G2b: a keyed mutation's replay waits at its credential
/// check while a delete rewrites the stored result. The reply checks the
/// generation after that await and replays the stored result again: it
/// holds no deleted text, and the mutation does not run a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_mutation_reply_is_not_run_again_after_a_delete() -> TestResult {
    const SECRET: &str = "ghp_G2bKeyedReplaySecret01234567";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "keyed-reply").await?;
    let keyed = json!({
        "method":"add_comment",
        "params":{"item":item,"body":format!("pasted {SECRET}")},
        "meta":{"idempotency_key":"g2b-keyed-comment"}
    });
    let (status, first) = h.rpc(keyed.clone()).await?;
    assert_eq!(status, StatusCode::OK, "add_comment failed");
    let comment = first["result"]["comment"]["id"]
        .as_str()
        .ok_or("missing comment id")?
        .to_owned();

    let (held, release) = gate.hold_next_reply();
    let (reply, driven) =
        tokio::join!(h.rpc(keyed), delete_while_held(&h, held, release, &comment));
    driven?;
    let (status, reply) = reply?;
    assert_eq!(status, StatusCode::OK, "the keyed replay failed");
    assert_eq!(reply["result"]["replayed"], true, "the keyed replay failed");
    assert_eq!(
        reply["result"]["comment"]["id"],
        comment.as_str(),
        "the keyed replay failed"
    );
    assert!(
        !reply.to_string().contains(SECRET),
        "the replay holds the deleted text ({} bytes)",
        reply.to_string().len()
    );
    let (_, listed) = h
        .rpc(json!({"method":"list_comments","params":{"item":item}}))
        .await?;
    let others = listed["result"]["items"]
        .as_array()
        .ok_or("missing comments")?
        .iter()
        .filter(|listed| listed["id"] != comment.as_str())
        .count();
    assert_eq!(others, 0, "the mutation ran again");
    h.finish().await
}

/// Uploads `bytes` as an attachment of `comment` on `item`; returns its id.
async fn upload_to_comment(
    h: &Harness,
    item: &str,
    comment: &str,
    name: &str,
    bytes: Bytes,
) -> TestResult<String> {
    let mut request = upload_request(
        item,
        name,
        "text/plain",
        Some(u64::try_from(bytes.len())?),
        Full::new(bytes),
    )?;
    request
        .headers_mut()
        .insert("X-Board-Comment", comment.parse()?);
    let response = h.uds(request).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let uploaded: Value =
        serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    Ok(uploaded["result"]["attachment"]["id"]
        .as_str()
        .ok_or("the upload reply has no attachment id")?
        .to_owned())
}

fn download_request(id: &str) -> TestResult<Request<Full<Bytes>>> {
    Ok(Request::builder()
        .method("GET")
        .uri(format!("/api/v1/attachments/{id}/content"))
        .header("Host", "localhost")
        .body(Full::new(Bytes::new()))?)
}

/// G3: a download opens its file, then waits at its
/// credential check while the comment delete removes the attachment and
/// erases the file. After that await the download checks the attachment row
/// and the generation: no headers with the file name and no file bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_after_an_erase_sends_no_headers_or_bytes() -> TestResult {
    const SECRET: &str = "ghp_G3DownloadSecret0123456789ab";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "download-erase").await?;
    let comment = add_comment(&h, &item, "a file follows").await?;
    let name = format!("{SECRET}.txt");
    let id = upload_to_comment(
        &h,
        &item,
        &comment,
        &name,
        Bytes::from(format!("contents {SECRET}")),
    )
    .await?;

    let (held, release) = gate.hold_next_reply();
    let (download, driven) = tokio::join!(
        h.uds(download_request(&id)?),
        delete_while_held(&h, held, release, &comment)
    );
    driven?;
    let download = download?;
    let status = download.status();
    let headers = format!("{:?}", download.headers());
    let body = download.into_body().collect().await?.to_bytes();
    assert_ne!(status, StatusCode::OK, "the erased file was sent");
    assert!(
        !headers.contains(SECRET),
        "the headers hold the file name ({} bytes)",
        headers.len()
    );
    assert!(
        !String::from_utf8_lossy(&body).contains(SECRET),
        "the body holds the file bytes"
    );
    h.finish().await
}

/// G3b: a comment delete commits while a large download
/// streams to a client that has stopped reading. Each chunk checks the
/// generation before it goes to hyper: the body ends short, and no chunk
/// read after the delete leaves boardd.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_ends_when_a_delete_commits_mid_body() -> TestResult {
    const SIZE: usize = 16 * 1024 * 1024;
    let (h, _gate) = start_reply_gated(32 * 1024 * 1024).await?;
    let item = create_item(&h, "download-mid-body").await?;
    let comment = add_comment(&h, &item, "a large file follows").await?;
    let id = upload_to_comment(
        &h,
        &item,
        &comment,
        "large.bin",
        Bytes::from(vec![b'x'; SIZE]),
    )
    .await?;

    let download = h.uds(download_request(&id)?).await?;
    assert_eq!(download.status(), StatusCode::OK);
    let mut body = download.into_body();
    let mut received = 0;
    if let Some(frame) = tokio::time::timeout(Duration::from_secs(10), body.frame()).await? {
        received += frame?.into_data().map_or(0, |data| data.len());
    }
    // The client stops reading: boardd's writes stall on the full socket.
    let (status, _) = h
        .rpc(json!({"method":"delete_comment","params":{"comment":comment}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_comment failed");
    while let Some(Ok(frame)) = tokio::time::timeout(Duration::from_secs(10), body.frame()).await? {
        received += frame.into_data().map_or(0, |data| data.len());
    }
    assert!(
        received < SIZE,
        "the body continued after the delete: {received} of {SIZE} bytes"
    );
    h.finish().await
}

/// H1: a read RPC's reply passed its checks in the
/// handler, then the request guard awaits the unread count while a comment
/// delete commits. The guard runs the last check after that await: the
/// reply holds no deleted text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rpc_reply_after_a_delete_during_the_request_guard_is_not_sent() -> TestResult {
    const SECRET: &str = "ghp_H1GuardReplySecret0123456789";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "guard-reply").await?;
    let comment = add_comment(&h, &item, &format!("pasted {SECRET}")).await?;

    let (held, release) = gate.hold_next_guard();
    let (reply, driven) = tokio::join!(
        h.rpc(json!({"method":"list_comments","params":{"item":item}})),
        delete_while_held(&h, held, release, &comment)
    );
    driven?;
    let (status, reply) = reply?;
    assert!(
        !reply.to_string().contains(SECRET),
        "the reply holds the deleted text: {status}"
    );
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "list_comments was not refused as unavailable"
    );
    assert_eq!(
        reply["error"]["retryable"], true,
        "the list_comments error is not retryable"
    );
    h.finish().await
}

/// What commits while a read's reply waits in the request guard.
#[derive(Clone, Copy)]
enum GuardRace {
    /// The marker's source is deleted: the comment for `events_after`,
    /// the item (whose title the mention notice copies) for `inbox_after`.
    Delete,
    /// The caller rotates its own token.
    Rotate,
}

/// H1 for the log reads: an `events_after` reply holds a comment with a
/// marker (its `comment_added` event), or an `inbox_after` reply holds the
/// caller's mention notice, whose subject copies an item title with the
/// marker (a mention notice copies no comment text). The reply waits in the
/// request guard (before the unread count) while `race` commits. The
/// guard's last check runs after that await: after the delete the reply
/// holds no marker, after a rotation the old token gets 401. Failure text
/// prints no reply body.
async fn log_read_in_the_request_guard(method: &str, race: GuardRace) -> TestResult {
    const MARKER: &str = "ghp_H1LogReadMarker0123456789abcd";
    let inbox_read = method == "inbox_after";
    let title = if inbox_read { MARKER } else { "t" };
    let body = if inbox_read {
        "@test-agent look".to_owned()
    } else {
        format!("@test-agent pasted {MARKER}")
    };
    let (h, gate) = start_reply_gated(1024).await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"log-read"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let (status, created) = h
        .rpc(json!({"method":"create_item","params":{"board":"log-read","kind":"task","title":title}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let item = created["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    let (status, inbox) = h.rpc(json!({"method":"list_inbox","params":{}})).await?;
    assert_eq!(status, StatusCode::OK, "list_inbox failed");
    let read = if inbox_read {
        json!({"method":"inbox_after","params":{"after":inbox["result"]["cursor"]}})
    } else {
        json!({"method":"events_after","params":{"after":created["result"]["cursor"],"boards":["log-read"]}})
    };
    // Another agent mentions the caller, so its inbox gets a notice.
    let other = h.register("log-read-author").await?;
    let (status, _) = h
        .rpc_as(
            false,
            Some(&other),
            json!({"method":"join_board","params":{"board":"log-read"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "join_board failed");
    let (status, added) = h
        .rpc_as(
            false,
            Some(&other),
            json!({"method":"add_comment","params":{"item":item,"body":body}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "add_comment failed");
    let comment = added["result"]["comment"]["id"]
        .as_str()
        .ok_or("missing comment id")?
        .to_owned();
    let (status, before) = h.rpc(read.clone()).await?;
    assert_eq!(status, StatusCode::OK, "{method} failed");
    assert!(
        before.to_string().contains(MARKER),
        "the {method} reply holds no marker before the race"
    );

    let (held, release) = gate.hold_next_guard();
    let commit = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = match race {
            GuardRace::Delete if inbox_read => {
                h.rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
                    .await?
            }
            GuardRace::Delete => {
                h.rpc(json!({"method":"delete_comment","params":{"comment":comment}}))
                    .await?
            }
            GuardRace::Rotate => {
                h.rpc(json!({"method":"rotate_agent_token","params":{}}))
                    .await?
            }
        };
        assert_eq!(status, StatusCode::OK, "the racing write failed");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(h.rpc(read), commit);
    driven?;
    let (status, reply) = reply?;
    let leaked = reply.to_string().contains(MARKER);
    match race {
        GuardRace::Delete => {
            assert!(
                !leaked,
                "the {method} reply holds the deleted marker: {status}"
            );
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{method}");
            assert_eq!(reply["error"]["retryable"], true, "{method}");
        }
        GuardRace::Rotate => {
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "{method} under a rotated token (marker in reply: {leaked})"
            );
            assert_eq!(reply["error"]["message"], "credential revoked", "{method}");
        }
    }
    h.finish().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_after_reply_after_a_delete_during_the_request_guard_is_not_sent() -> TestResult {
    log_read_in_the_request_guard("events_after", GuardRace::Delete).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_after_reply_after_a_rotation_during_the_request_guard_is_refused() -> TestResult {
    log_read_in_the_request_guard("events_after", GuardRace::Rotate).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_after_reply_after_a_delete_during_the_request_guard_is_not_sent() -> TestResult {
    log_read_in_the_request_guard("inbox_after", GuardRace::Delete).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_after_reply_after_a_rotation_during_the_request_guard_is_refused() -> TestResult {
    log_read_in_the_request_guard("inbox_after", GuardRace::Rotate).await
}

/// A read's reply leaves the request guard after a rotation committed and
/// before the rotation's post-commit revocation read (the commit probe holds
/// the writer there). The rotation set the old token's revocation flag
/// before its commit, so the guard's last check refuses the reply. The
/// revocation is not confirmed yet, so the refusal is the retryable
/// pending-change `unavailable`, not 401; after the revocation read, the old
/// token gets 401.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reply_between_a_rotation_commit_and_its_revocation_read_is_refused() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    let (held, release) = gate.hold_next_guard();
    let (status, reply) = {
        let reply = h.rpc(json!({"method":"whoami","params":{}}));
        tokio::pin!(reply);
        tokio::select! {
            returned = &mut reply => {
                return Err(format!("the reply left before the guard hold: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), held) => signal??,
        }
        // The next commit (the rotation) pauses the writer until released.
        let (committed, mut on_commit) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (release_writer, writer_released) = std::sync::mpsc::channel::<()>();
        let writer_released = std::sync::Mutex::new(writer_released);
        let armed = std::sync::atomic::AtomicBool::new(true);
        let probe: board_store_sqlite::test_support::CommitProbe = Arc::new(move |_, _| {
            if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let _ = committed.send(());
                if let Ok(released) = writer_released.lock() {
                    let _ = released.recv_timeout(Duration::from_secs(30));
                }
            }
        });
        board_store_sqlite::test_support::set_commit_probe(&h.sqlite, Some(probe));
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the rotation returned before its commit probe: {}", rotation_outcome(&returned)).into());
            }
            signal = tokio::time::timeout(Duration::from_secs(10), on_commit.recv()) => {
                signal?.ok_or("the commit probe closed")?;
            }
        }
        // The rotation has committed; its revocation read has not run.
        let _ = release.send(());
        let (status, reply) = tokio::time::timeout(Duration::from_secs(10), &mut reply).await??;
        release_writer.send(())?;
        let (rotated, _) = rotate.await?;
        board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
        assert_eq!(rotated, StatusCode::OK, "rotate_agent_token failed");
        (status, reply)
    };
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a reply under the rotated token left the guard"
    );
    assert!(
        reply == pending_change_reply(),
        "the guard did not give the pending-change answer"
    );
    let (status, _) = h.rpc(json!({"method":"whoami","params":{}})).await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "the old token after the change"
    );
    h.finish().await
}

/// The reply to a request whose credential has a pending change: the same
/// for every token.
fn pending_change_reply() -> Value {
    json!({"ok": false, "error": {
        "code": "unavailable",
        "message": "a credential change is in progress; send the request again",
        "retryable": true,
    }})
}

/// The token of a successful rotation reply; the failure message never
/// holds the reply.
fn rotated_token(returned: &TestResult<(StatusCode, Value)>) -> TestResult<String> {
    match returned {
        Ok((StatusCode::OK, reply)) => Ok(reply["result"]["token"]
            .as_str()
            .ok_or("the rotation returned no token")?
            .to_owned()),
        _ => Err(format!("the rotation failed: {}", rotation_outcome(returned)).into()),
    }
}

/// R5-D01: two credential changes are in flight and not committed (an
/// earlier commit holds the store writer). A request with a token of either
/// changing agent gets the retryable pending-change `unavailable`, never
/// 401, so a client keeps its token; the answer is the same for both tokens
/// and names neither. After the commits, only the revoked tokens get 401.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_during_a_pending_credential_change_is_unavailable_for_every_token() -> TestResult
{
    let h = Harness::start().await?;
    let second = h.register("pending-second").await?;
    let whoami = || json!({"method":"whoami","params":{}});
    // Each token is tracked, and its presence touched, before the hold.
    for token in [h.token.as_str(), second.as_str()] {
        let (status, _) = h.rpc_as(true, Some(token), whoami()).await?;
        assert_eq!(status, StatusCode::OK, "a token before the changes");
    }
    let (held, mut on_hold) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (release_writer, writer_released) = std::sync::mpsc::channel::<()>();
    let writer_released = std::sync::Mutex::new(writer_released);
    let armed = std::sync::atomic::AtomicBool::new(true);
    let probe: board_store_sqlite::test_support::CommitProbe = Arc::new(move |_, _| {
        if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = held.send(());
            if let Ok(released) = writer_released.lock() {
                let _ = released.recv_timeout(Duration::from_secs(30));
            }
        }
    });
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, Some(probe));
    {
        let holder = h.rpc(json!({"method":"create_board","params":{"slug":"pending-hold"}}));
        tokio::pin!(holder);
        tokio::select! {
            _ = &mut holder => return Err("the holding write returned before its probe".into()),
            signal = tokio::time::timeout(Duration::from_secs(10), on_hold.recv()) => {
                signal?.ok_or("the commit probe closed")?;
            }
        }
        // The writer is held: both changes wait for it, after their flags.
        let rotate_first = h.rpc_as(false, None, rotate_test_agent());
        let rotate_second = h.rpc_as(
            false,
            None,
            json!({"method":"rotate_agent_token","params":{"agent":"pending-second"}}),
        );
        tokio::pin!(rotate_first, rotate_second);
        let refused = async {
            let mut replies = Vec::new();
            for token in [h.token.as_str(), second.as_str()] {
                loop {
                    let (status, reply) = h.rpc_as(true, Some(token), whoami()).await?;
                    if status != StatusCode::OK {
                        replies.push((status, reply));
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
            TestResult::Ok(replies)
        };
        let replies = tokio::select! {
            returned = &mut rotate_first => {
                return Err(format!("a change returned while the writer was held: {}", rotation_outcome(&returned)).into());
            }
            returned = &mut rotate_second => {
                return Err(format!("a change returned while the writer was held: {}", rotation_outcome(&returned)).into());
            }
            replies = tokio::time::timeout(Duration::from_secs(10), refused) => replies??,
        };
        for (status, reply) in &replies {
            assert_eq!(*status, StatusCode::SERVICE_UNAVAILABLE, "a pending change");
            assert!(
                *reply == pending_change_reply(),
                "the pending-change answer"
            );
        }
        assert!(replies[0] == replies[1], "the same answer for both tokens");

        release_writer.send(())?;
        let (status, _) = tokio::time::timeout(Duration::from_secs(10), &mut holder).await??;
        assert_eq!(status, StatusCode::OK, "the holding write");
        let first = rotated_token(
            &tokio::time::timeout(Duration::from_secs(10), &mut rotate_first).await?,
        )?;
        let fresh = rotated_token(
            &tokio::time::timeout(Duration::from_secs(10), &mut rotate_second).await?,
        )?;
        board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
        for token in [h.token.as_str(), second.as_str()] {
            let (status, _) = h.rpc_as(true, Some(token), whoami()).await?;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "a revoked token after the change"
            );
        }
        for token in [first.as_str(), fresh.as_str()] {
            let (status, _) = h.rpc_as(true, Some(token), whoami()).await?;
            assert_eq!(status, StatusCode::OK, "a new token after the change");
        }
    }
    h.finish().await
}

/// The `/mcp` body read: a credential change that is in flight and not
/// committed (an earlier commit holds the store writer) ends the
/// agent's stalled uploads with the retryable pending-change answer and no
/// challenge, so a client keeps its token. After a confirmed revocation, the
/// stalled uploads of the revoked token get 401 with the challenge. The
/// uploads are inside their body read before each change ([`hold_uploads`]).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_body_read_during_a_pending_credential_change_is_unavailable() -> TestResult {
    let h = Harness::start_with_mcp_deadline(Duration::from_secs(3600)).await?;
    let held = hold_uploads(&h, std::slice::from_ref(&h.bearer), 16, &h.token).await?;
    let (on_hold, mut held_writer) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (release_writer, writer_released) = std::sync::mpsc::channel::<()>();
    let writer_released = std::sync::Mutex::new(writer_released);
    let armed = std::sync::atomic::AtomicBool::new(true);
    let probe: board_store_sqlite::test_support::CommitProbe = Arc::new(move |_, _| {
        if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = on_hold.send(());
            if let Ok(released) = writer_released.lock() {
                let _ = released.recv_timeout(Duration::from_secs(30));
            }
        }
    });
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, Some(probe));
    let fresh = {
        let holder = h.rpc(json!({"method":"create_board","params":{"slug":"mcp-pending-hold"}}));
        tokio::pin!(holder);
        tokio::select! {
            _ = &mut holder => return Err("the holding write returned before its probe".into()),
            signal = tokio::time::timeout(Duration::from_secs(10), held_writer.recv()) => {
                signal?.ok_or("the commit probe closed")?;
            }
        }
        // The writer is held: the rotation sets its flags, then waits.
        let rotate = h.rpc_as(false, None, rotate_test_agent());
        tokio::pin!(rotate);
        let refused = async {
            let mut replies = Vec::new();
            for (_, body, response) in held {
                let response = tokio::time::timeout(Duration::from_secs(10), response).await???;
                let challenged = response.headers().contains_key("www-authenticate");
                let status = response.status();
                let reply: Value =
                    serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
                drop(body);
                replies.push((status, challenged, reply == pending_change_reply()));
            }
            TestResult::Ok(replies)
        };
        let replies = tokio::select! {
            returned = &mut rotate => {
                return Err(format!("the change returned while the writer was held: {}", rotation_outcome(&returned)).into());
            }
            replies = refused => replies?,
        };
        assert_eq!(replies.len(), 16, "every stalled upload answered");
        for (status, challenged, pending) in replies {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "a pending change");
            assert!(!challenged, "a challenge on a pending change");
            assert!(pending, "the pending-change answer");
        }
        release_writer.send(())?;
        tokio::time::timeout(Duration::from_secs(10), &mut holder).await??;
        rotated_token(&tokio::time::timeout(Duration::from_secs(10), &mut rotate).await?)?
    };
    board_store_sqlite::test_support::set_commit_probe(&h.sqlite, None);
    // A confirmed revocation: 401 with the challenge. The change sets no
    // flag before its commit, so the first flag is the confirmed one.
    let bearer = format!("Bearer {fresh}");
    let held = hold_uploads(&h, std::slice::from_ref(&bearer), 16, &fresh).await?;
    board_daemon::test_support::skip_precommit_revocation(&h.board);
    let (status, rotated) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_eq!(status, StatusCode::OK, "the second rotation");
    drop(rotated);
    for (_, body, response) in held {
        let response = tokio::time::timeout(Duration::from_secs(10), response).await???;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "a confirmed revocation"
        );
        assert!(
            response.headers().contains_key("www-authenticate"),
            "no challenge on a confirmed revocation"
        );
        drop(body);
    }
    h.finish().await
}

/// The `/mcp` cancellation's credential check: a retryable error of its
/// store read is the retryable `unavailable` with no challenge, so a
/// client keeps its token, which cancels as usual afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_a_cancellation_whose_credential_check_fails_stays_retryable() -> TestResult {
    let h = Harness::start_with_mcp().await?;
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 77 } });
    board_daemon::test_support::fail_next_credential_check(
        &h.board,
        board_store::StoreError::Unavailable("test hook".to_owned()),
    );
    let reply = h.mcp(true, Some(&h.token), &cancel).await?;
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed credential check"
    );
    assert!(
        !reply.headers.contains_key("www-authenticate"),
        "a challenge on a retryable error"
    );
    assert!(
        reply.body["error"]["retryable"] == true,
        "a retryable error"
    );
    let again = h.mcp(true, Some(&h.token), &cancel).await?;
    assert_eq!(again.status, StatusCode::ACCEPTED, "the token afterwards");
    h.finish().await
}

/// R5-D01: a credential change that the store refuses before any commit
/// leaves no pending state: the agent's token, still valid, is served
/// again at once (never a 503 that sticks).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_credential_change_leaves_no_pending_state() -> TestResult {
    let h = Harness::start().await?;
    let whoami = json!({"method":"whoami","params":{}});
    let (status, _) = h.rpc(whoami.clone()).await?;
    assert_eq!(status, StatusCode::OK, "the token before the change");
    board_daemon::test_support::refuse_next_credential_change(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(
        status,
        StatusCode::OK,
        "the store did not refuse the change"
    );
    let (status, _) = h.rpc(whoami).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the still-valid token after a refused change"
    );
    h.finish().await
}

/// R5-D01: a credential change that panics after its commit (an unknown
/// outcome) leaves no pending state either: the agent's next change
/// commits normally and its new token is served, not a 503 that sticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_change_that_panics_leaves_no_pending_state() -> TestResult {
    let h = Harness::start().await?;
    let whoami = || json!({"method":"whoami","params":{}});
    let (status, _) = h.rpc(whoami()).await?;
    assert_eq!(status, StatusCode::OK, "the token before the change");
    board_daemon::test_support::panic_after_next_credential_commit(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(status, StatusCode::OK, "the change did not panic");
    let fresh = rotated_token(&h.rpc_as(false, None, rotate_test_agent()).await)?;
    let (status, _) = h.rpc_as(true, Some(&fresh), whoami()).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the new token after a panicked change"
    );
    let (status, _) = h.rpc(whoami()).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the replaced token");
    h.finish().await
}

/// H2: a download's headers wait in the request guard
/// (the unread count and the credential check) while the comment delete
/// removes the attachment. The guard checks the attachment row and the
/// generation after those awaits: no headers with the file name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_headers_after_a_delete_during_the_request_guard_are_not_sent() -> TestResult {
    const SECRET: &str = "ghp_H2GuardDownloadSecret0123456";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "guard-download").await?;
    let comment = add_comment(&h, &item, "a file follows").await?;
    let id = upload_to_comment(
        &h,
        &item,
        &comment,
        &format!("{SECRET}.txt"),
        Bytes::from(format!("contents {SECRET}")),
    )
    .await?;

    let (held, release) = gate.hold_next_guard();
    let (download, driven) = tokio::join!(
        h.uds(download_request(&id)?),
        delete_while_held(&h, held, release, &comment)
    );
    driven?;
    let download = download?;
    let status = download.status();
    let headers = format!("{:?}", download.headers());
    let body = download
        .into_body()
        .collect()
        .await
        .map(http_body_util::Collected::to_bytes);
    assert!(
        !headers.contains(SECRET),
        "the headers hold the file name: {status}"
    );
    assert_ne!(status, StatusCode::OK, "the download was sent");
    // R1-D03: the failed last check still gets the API's headers.
    assert!(
        headers.contains(r#""cache-control": "no-store""#),
        "no no-store on the refused download"
    );
    assert!(
        headers.contains(r#""referrer-policy": "no-referrer""#),
        "no no-referrer on the refused download"
    );
    if let Ok(body) = body {
        assert!(!String::from_utf8_lossy(&body).contains(SECRET));
    }
    h.finish().await
}

/// H5: a keyed upload's replay waits at its credential
/// check while the comment delete rewrites its stored result. The request
/// guard's last check runs after that await, and the reply holds no deleted
/// file name. R2-D02: the failed last check of a keyed replay tells the
/// client to read the current state first, never only to send it again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_replay_after_a_delete_during_the_credential_check_is_redacted() -> TestResult
{
    const SECRET: &str = "ghp_H5UploadReplaySecret01234567";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "upload-replay").await?;
    let comment = add_comment(&h, &item, "a file follows").await?;
    let keyed_upload = || -> TestResult<Request<Full<Bytes>>> {
        let mut request = upload_request(
            &item,
            &format!("{SECRET}.txt"),
            "text/plain",
            Some(5),
            Full::new(Bytes::from_static(b"bytes")),
        )?;
        request
            .headers_mut()
            .insert("X-Board-Comment", comment.parse()?);
        request
            .headers_mut()
            .insert("X-Board-Idempotency-Key", "h5-keyed-upload".parse()?);
        Ok(request)
    };
    let first = h.uds(keyed_upload()?).await?;
    assert_eq!(first.status(), StatusCode::OK);

    let (held, release) = gate.hold_next_reply();
    let (replay, driven) = tokio::join!(
        h.uds(keyed_upload()?),
        delete_while_held(&h, held, release, &comment)
    );
    driven?;
    let replay = replay?;
    let status = replay.status();
    let body = replay.into_body().collect().await?.to_bytes();
    let body = String::from_utf8_lossy(&body);
    assert!(
        !body.contains(SECRET),
        "the replay holds the deleted file name: {status}"
    );
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the keyed upload replay is refused"
    );
    assert!(
        body.contains("read the current state"),
        "a keyed replay is told to send the write again"
    );
    let reply: Value = serde_json::from_str(&body)?;
    assert_eq!(
        reply["error"]["retryable"], false,
        "the keyed upload replay is not retryable"
    );
    assert_eq!(
        reply["error"]["details"]["read_first"], true,
        "the keyed upload replay asks for a read first"
    );
    h.finish().await
}

/// R1-D01: a keyed `create_item` replay waits at its
/// credential check while the item is deleted, which removes its key. The
/// reply reads the stored result again and never runs the mutation: the key
/// no longer names the item, so the reply is the read-first `unavailable`
/// (`retryable: false`, `details.read_first: true`) that tells the client to
/// read the state first, and no new item is created.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_create_replay_after_its_item_is_deleted_creates_nothing() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"keyed-gone"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let keyed = json!({
        "method":"create_item",
        "params":{"board":"keyed-gone","kind":"task","title":"keyed","key":"gone"}
    });
    let (status, first) = h.rpc(keyed.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let item = first["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();

    let (held, release) = gate.hold_next_reply();
    let delete = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = h
            .rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "delete_item failed");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(h.rpc(keyed.clone()), delete);
    driven?;
    let (status, reply) = reply?;
    let (_, listed) = h
        .rpc(json!({"method":"list_items","params":{"board":"keyed-gone","kind":"task"}}))
        .await?;
    let items = listed["result"]["items"]
        .as_array()
        .ok_or("missing items")?
        .len();
    assert_eq!(items, 0, "the mutation ran again");
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the keyed replay is not refused (error code {}, result {})",
        reply["error"]["code"],
        reply.get("result").is_some()
    );
    structured_client_follows(&h, &reply, keyed).await?;
    // R3-D04: the read-first answer is structured: not retryable, and
    // `details.read_first`.
    assert_eq!(
        reply["error"]["retryable"], false,
        "the read-first answer is retryable"
    );
    assert_eq!(
        reply["error"]["details"]["read_first"], true,
        "the read-first answer has no details.read_first"
    );
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("read the current state")),
        "the read-first answer does not say to read the current state"
    );

    // R2-D02: the same delete while the request guard holds the replay. Its
    // last check fails, and the answer says to read the state first: a
    // resend of the create would create the deleted item again.
    let keyed = json!({
        "method":"create_item",
        "params":{"board":"keyed-gone","kind":"task","title":"keyed","key":"gone-guard"}
    });
    let (status, first) = h.rpc(keyed.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let item = first["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    let (held, release) = gate.hold_next_guard();
    let delete = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = h
            .rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "delete_item failed");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(h.rpc(keyed.clone()), delete);
    driven?;
    let (status, reply) = reply?;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the keyed replay is not refused (error code {}, result {})",
        reply["error"]["code"],
        reply.get("result").is_some()
    );
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("read the current state")),
        "the guard tells a keyed replay to send the write again"
    );
    assert_eq!(
        reply["error"]["retryable"], false,
        "the guard's keyed replay answer is not retryable"
    );
    assert_eq!(
        reply["error"]["details"]["read_first"], true,
        "the guard's keyed replay answer asks for a read first"
    );
    structured_client_follows(&h, &reply, keyed).await?;
    h.finish().await
}

/// R3-D04: a client that reads only the structured fields of an error
/// sends a keyed write again when the error is retryable and does not ask
/// for a read first. After a read-first answer it does not, so the deleted
/// item stays deleted. (With a retryable answer and no `read_first`, this
/// client sends the keyed `create_item` again and creates the item again.)
async fn structured_client_follows(h: &Harness, reply: &Value, keyed: Value) -> TestResult {
    let error = &reply["error"];
    if error["retryable"] == true && error["details"]["read_first"] != true {
        h.rpc(keyed).await?;
    }
    let (_, listed) = h
        .rpc(json!({"method":"list_items","params":{"board":"keyed-gone","kind":"task"}}))
        .await?;
    let items = listed["result"]["items"]
        .as_array()
        .ok_or("missing items")?
        .len();
    assert_eq!(
        items, 0,
        "a client that follows the structured fields created the deleted item again"
    );
    Ok(())
}

/// R1-D02: the request guard's last check reads the
/// attachment row, an await, while the caller's token is rotated. The
/// credential check follows that read, so the old token gets no file name
/// and no bytes, and the refusal carries the API's headers (R1-D03).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn download_after_a_rotation_during_the_last_row_read_is_refused() -> TestResult {
    const SECRET: &str = "ghp_D02RowReadSecret0123456789ab";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "row-read").await?;
    let comment = add_comment(&h, &item, "a file follows").await?;
    let id = upload_to_comment(
        &h,
        &item,
        &comment,
        &format!("{SECRET}.txt"),
        Bytes::from(format!("contents {SECRET}")),
    )
    .await?;

    let (held, release) = gate.hold_next_row();
    let rotate = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = h
            .rpc(json!({"method":"rotate_agent_token","params":{}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "rotate_agent_token failed");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (download, driven) = tokio::join!(h.uds(download_request(&id)?), rotate);
    driven?;
    let download = download?;
    let status = download.status();
    let headers = format!("{:?}", download.headers());
    let body = download.into_body().collect().await?.to_bytes();
    assert!(
        !headers.contains(SECRET),
        "the headers hold the file name: {status}"
    );
    assert!(
        !String::from_utf8_lossy(&body).contains(SECRET),
        "the body holds the file bytes"
    );
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the download is refused");
    assert!(
        headers.contains(r#""cache-control": "no-store""#),
        "no no-store on the refused download"
    );
    assert!(
        headers.contains(r#""referrer-policy": "no-referrer""#),
        "no no-referrer on the refused download"
    );
    h.finish().await
}

/// A daemon that serves `/mcp` with the credential wait `bound`, and an
/// open egress gate, for the holds on single `/mcp` replies.
async fn start_mcp_held(
    bound: Duration,
) -> TestResult<(Arc<Harness>, Arc<board_http::test_support::EgressGate>)> {
    let (gate, _queued) = board_http::test_support::EgressGate::new();
    gate.open();
    let tuning = board_http::test_support::McpTuning {
        credential_wait: bound,
        ..board_http::test_support::McpTuning::default()
    };
    let h = Harness::start_with_mcp_tuning_gated(tuning, Arc::clone(&gate)).await?;
    Ok((Arc::new(h), gate))
}

/// Stops a shared harness.
async fn finish_shared(h: Arc<Harness>) -> TestResult {
    Arc::try_unwrap(h)
        .map_err(|_| "harness still shared")?
        .finish()
        .await
}

fn spawn_rpc_reply(h: &Arc<Harness>, request: Value) -> JoinHandle<TestResult<Response<Incoming>>> {
    let h = Arc::clone(h);
    tokio::spawn(async move { h.rpc_response(true, Some(&h.token), request).await })
}

/// A `/mcp` call of `tool` with the harness's token, on its own task.
fn spawn_mcp_call(
    h: &Arc<Harness>,
    id: u64,
    tool: &'static str,
    arguments: Value,
) -> JoinHandle<TestResult<McpReply>> {
    let h = Arc::clone(h);
    tokio::spawn(async move {
        h.mcp(true, Some(&h.token), &mcp_call(id, tool, &arguments))
            .await
    })
}

/// A rotation of the harness agent's token by the local administrator, on
/// its own task.
fn spawn_rotation(h: &Arc<Harness>) -> JoinHandle<TestResult<(StatusCode, Value)>> {
    let h = Arc::clone(h);
    tokio::spawn(async move { h.rpc_as(false, None, rotate_test_agent()).await })
}

/// Holds a credential change of the harness agent pending (refused by the
/// store when it goes on, if `refuse`), and returns once it is pending.
async fn pending_change(
    h: &Arc<Harness>,
    refuse: bool,
) -> TestResult<(
    JoinHandle<TestResult<(StatusCode, Value)>>,
    tokio::sync::oneshot::Sender<()>,
)> {
    if refuse {
        board_daemon::test_support::refuse_next_credential_change(&h.board);
    }
    let (pending, release) = board_daemon::test_support::hold_next_credential_change(&h.board);
    let rotate = spawn_rotation(h);
    tokio::time::timeout(Duration::from_secs(10), pending).await??;
    Ok((rotate, release))
}

/// Lets a held change go on, and checks that the store refused it.
async fn refused_change(
    rotate: JoinHandle<TestResult<(StatusCode, Value)>>,
    release: tokio::sync::oneshot::Sender<()>,
) -> TestResult {
    release
        .send(())
        .map_err(|()| "the change stopped waiting")?;
    let (status, _) = rotate.await??;
    assert_ne!(
        status,
        StatusCode::OK,
        "the store did not refuse the change"
    );
    Ok(())
}

/// The status, the error code and the challenge of a `/mcp` reply, for
/// failure messages that hold no body.
fn reply_shape(reply: &McpReply) -> String {
    format!(
        "status {}, error {}, tool error {}, challenge {}",
        reply.status,
        reply.body["error"]["code"],
        reply.body["result"]["structuredContent"]["error"]["code"],
        reply.headers.contains_key("www-authenticate")
    )
}

/// Whether `reply` is the retryable pending-change answer at HTTP 503, with
/// no challenge.
fn is_pending_change(reply: &McpReply) -> bool {
    reply.status == StatusCode::SERVICE_UNAVAILABLE
        && !reply.headers.contains_key("www-authenticate")
        && reply.body == pending_change_reply()
}

/// A `/mcp` tool reply that waits in the request guard (after its result
/// and its redaction, before the unread count) while a comment delete
/// commits: its last check is a retryable `unavailable` at HTTP 503, and it
/// holds no deleted text.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_tool_reply_after_a_delete_during_the_request_guard_is_not_sent() -> TestResult {
    const SECRET: &str = "ghp_McpGuardDeleteSecret0123456";
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let item = create_item(&h, "mcp-guard-delete").await?;
    let comment = add_comment(&h, &item, &format!("pasted {SECRET}")).await?;
    let (held, release) = gate.hold_next_guard();
    let call = spawn_mcp_call(&h, 1, "board_comment_list", json!({ "item": item }));
    delete_while_held(&h, held, release, &comment).await?;
    let reply = call.await??;
    assert!(
        !reply.body.to_string().contains(SECRET),
        "the reply holds the deleted text ({})",
        reply_shape(&reply)
    );
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        reply_shape(&reply)
    );
    assert_eq!(reply.body["error"]["code"], "unavailable");
    assert_eq!(reply.body["error"]["retryable"], true);
    assert!(
        !reply.headers.contains_key("www-authenticate"),
        "a challenge on a redaction refusal"
    );
    finish_shared(h).await
}

/// A `/mcp` tool reply that waits in the request guard while a rotation of
/// its token commits: its last check is 401 with the challenge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_tool_reply_after_a_rotation_during_the_request_guard_is_refused() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let (held, release) = gate.hold_next_guard();
    let call = spawn_mcp_call(&h, 1, "board_whoami", json!({}));
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (status, rotated) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_eq!(status, StatusCode::OK, "the rotation failed");
    drop(rotated);
    release.send(()).map_err(|()| "the reply stopped waiting")?;
    let reply = call.await??;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        reply_shape(&reply)
    );
    assert!(
        reply.headers.contains_key("www-authenticate"),
        "no challenge on a confirmed revocation"
    );
    finish_shared(h).await
}

/// A `notifications/cancelled` whose token is rotated after rmcp accepted
/// it, before its effect: it answers 401 with the challenge and cancels
/// nothing. A wait of the new token with the id that it names goes on and
/// matches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_after_a_rotation_of_its_token_cancels_nothing() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let sender = h.register("cancel-sender").await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let (held, release) = gate.hold_next_cancel();
    let cancelling = {
        let h = Arc::clone(&h);
        tokio::spawn(async move {
            let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": { "requestId": 9 } });
            h.mcp(true, Some(&h.token), &cancel).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let fresh = rotated_token(&h.rpc_as(false, None, rotate_test_agent()).await)?;
    let wait = {
        let h = Arc::clone(&h);
        let fresh = fresh.clone();
        tokio::spawn(async move {
            let message = mcp_call(
                9,
                "board_inbox_wait",
                &json!({ "from": "cancel-sender", "timeout_secs": 30 }),
            );
            h.mcp(true, Some(&fresh), &message).await
        })
    };
    until("the wait of the new token is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    release
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let cancelled = cancelling.await??;
    assert_eq!(
        cancelled.status,
        StatusCode::UNAUTHORIZED,
        "the cancel of a rotated token"
    );
    assert!(
        cancelled.headers.contains_key("www-authenticate"),
        "no challenge on a confirmed revocation"
    );
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"go","body":"after the cancel"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the message was not sent");
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert_eq!(
        reply.body["result"]["structuredContent"]["matched"],
        true,
        "{}",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// An inbox wait over `/mcp` that waits on the inbox stream while a delete
/// of other text commits, and then gets a matching message: the reply is the
/// message (HTTP 200). The redaction generation that the last check compares
/// is the one of the read that found the message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_an_inbox_wait_across_an_unrelated_delete_gives_its_message() -> TestResult {
    let (h, _gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let other = h.register("delete-sender").await?;
    let as_other = |body: Value| {
        let h = Arc::clone(&h);
        let other = other.clone();
        async move { h.rpc_as(true, Some(&other), body).await }
    };
    // Text that the test agent never sees: its own board, item and comment.
    let (status, _) =
        as_other(json!({"method":"create_board","params":{"slug":"elsewhere"}})).await?;
    assert_eq!(status, StatusCode::OK, "the board was not created");
    let (status, item) = as_other(json!({"method":"create_item","params":{"board":"elsewhere","kind":"task","title":"Other text"}})).await?;
    assert_eq!(status, StatusCode::OK, "the item was not created");
    let item = item["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    let (status, comment) =
        as_other(json!({"method":"add_comment","params":{"item":item,"body":"text to delete"}}))
            .await?;
    assert_eq!(status, StatusCode::OK, "the comment was not added");
    let comment = comment["result"]["comment"]["id"]
        .as_str()
        .ok_or("missing comment id")?
        .to_owned();
    // A wait from the inbox head on: no filter, so it reads nothing before
    // it follows the inbox stream.
    let (status, listed) = h
        .rpc(json!({"method":"list_inbox","params":{"unread_only":true}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "the inbox was not listed");
    let after = listed["result"]["cursor"].clone();
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let wait = spawn_mcp_call(
        &h,
        6,
        "board_inbox_wait",
        json!({ "after": after, "timeout_secs": 30 }),
    );
    until("the inbox wait is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    let (status, _) =
        as_other(json!({"method":"delete_comment","params":{"comment":comment}})).await?;
    assert_eq!(status, StatusCode::OK, "the delete failed");
    let (status, _) = as_other(json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"after the delete","body":"a fresh message"}})).await?;
    assert_eq!(status, StatusCode::OK, "the message was not sent");
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply_shape(&reply));
    assert_eq!(
        reply.body["result"]["structuredContent"]["matched"],
        true,
        "{}",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// The JSON-RPC error that ends an `events/stream` for a credential change
/// that stays pending past the bound: the same for every token.
fn pending_change_stream_error() -> Value {
    json!({
        "code": -32603,
        "message": "a credential change is in progress; send the request again",
        "data": { "reason": "unavailable", "retryable": true },
    })
}

/// A comment by `other` on its own board `slug`: text that the test agent
/// never sees. Returns the comment id.
async fn unrelated_comment(h: &Harness, other: &str, slug: &str) -> TestResult<String> {
    let (status, _) = h
        .rpc_as(
            true,
            Some(other),
            json!({"method":"create_board","params":{"slug":slug}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the board was not created");
    let (status, item) = h
        .rpc_as(
            true,
            Some(other),
            json!({"method":"create_item","params":{"board":slug,"kind":"task","title":"Other text"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the item was not created");
    let item = item["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    let (status, comment) = h
        .rpc_as(
            true,
            Some(other),
            json!({"method":"add_comment","params":{"item":item,"body":"text to delete"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the comment was not added");
    Ok(comment["result"]["comment"]["id"]
        .as_str()
        .ok_or("missing comment id")?
        .to_owned())
}

/// An open `/mcp` wait (it has no result yet) during a credential change
/// that stays pending: it ends within the credential bound (here 4 s) plus
/// a margin of 2 s after the change began, with the exact retryable
/// pending-change answer at HTTP 503. Its own wait for the outcome reaches
/// the bound; the reply's last check then answers at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_an_open_wait_during_a_pending_change_answers_within_the_bound() -> TestResult {
    let bound = Duration::from_secs(4);
    let (h, _gate) = start_mcp_held(bound).await?;
    // A wait from the inbox head on, with no filter: it reads nothing and
    // waits on the inbox stream.
    let (status, listed) = h
        .rpc(json!({"method":"list_inbox","params":{"unread_only":true}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "the inbox was not listed");
    let after = listed["result"]["cursor"].clone();
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let wait = spawn_mcp_call(
        &h,
        10,
        "board_inbox_wait",
        json!({ "after": after, "timeout_secs": 60 }),
    );
    until("the inbox wait is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    let (rotate, release_change) = pending_change(&h, true).await?;
    let pending_at = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .map_err(|_| "the open wait did not answer within 30 s")???;
    let elapsed = pending_at.elapsed();
    let limit = bound + Duration::from_secs(2);
    assert!(
        elapsed <= limit,
        "the open wait answered {} ms after the change began, past the bound + margin ({} ms)",
        elapsed.as_millis(),
        limit.as_millis()
    );
    assert!(is_pending_change(&reply), "{}", reply_shape(&reply));
    refused_change(rotate, release_change).await?;
    finish_shared(h).await
}

/// A `/mcp` wait that times out (here after 1 s) while a delete of other
/// text commits: the reply is its timeout result (HTTP 200, `matched:
/// false`, `reason: "timeout"`). A timeout holds no
/// stored text, and the reads before the wait hold none of the reply's
/// data. The inbox wait and the task wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_wait_timeout_across_an_unrelated_delete_is_its_timeout_result() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let other = h.register("timeout-other").await?;
    let first = unrelated_comment(&h, &other, "elsewhere-a").await?;
    let second = unrelated_comment(&h, &other, "elsewhere-b").await?;
    let item = create_item(&h, "timeout-task").await?;
    let waits = [
        (
            11,
            "board_inbox_wait",
            json!({ "from": "timeout-other", "timeout_secs": 1 }),
            first,
        ),
        (
            12,
            "board_task_wait",
            json!({ "item": item, "status": "done", "timeout_secs": 1 }),
            second,
        ),
    ];
    for (id, tool, arguments, comment) in waits {
        let (held, release) = gate.hold_next_guard();
        let wait = spawn_mcp_call(&h, id, tool, arguments);
        // The timeout reply waits in the request guard; the delete commits.
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = h
            .rpc_as(
                true,
                Some(&other),
                json!({"method":"delete_comment","params":{"comment":comment}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "the delete failed");
        release.send(()).map_err(|()| "the reply stopped waiting")?;
        let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{tool}: {}",
            reply_shape(&reply)
        );
        assert!(
            reply.body["result"]["structuredContent"]["reason"] == "timeout",
            "{tool}: {}",
            reply_shape(&reply)
        );
    }
    finish_shared(h).await
}

/// Fails when `answered` came 2 s or more after `released` (the
/// credential bound is 10 s): the answer must come at once.
fn assert_at_once(what: &str, released: std::time::Instant) {
    let elapsed = released.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "{what} did not answer at once: {} ms after its check met the pending change",
        elapsed.as_millis()
    );
}

/// No `/mcp` path waits at the credential lock for a pending credential
/// change: while a change stays pending (held), a tool reply (at its last
/// check in the request guard), a poll reply (at the store-backed check of
/// its read), an ordinary wait's result (at its credential check) and a
/// cancellation (at its check before its effect) each answer at once with
/// the exact retryable pending-change answer at HTTP 503; the cancellation
/// takes no effect. The credential bound is the default 10 s; each answer
/// must come within 2 s of its check (a fair margin for a loaded machine).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_no_path_waits_at_the_credential_lock_for_a_pending_change() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let sender = h.register("no-wait-sender").await?;
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"ready","body":"a ready result"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the message was not sent");

    // A tool reply, held in the request guard before its last check.
    let (held, release) = gate.hold_next_guard();
    let call = spawn_mcp_call(&h, 1, "board_whoami", json!({}));
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    release.send(()).map_err(|()| "the reply stopped waiting")?;
    let released = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), call).await???;
    assert_at_once("a tool reply", released);
    assert!(
        is_pending_change(&reply),
        "tool reply: {}",
        reply_shape(&reply)
    );
    refused_change(rotate, release_change).await?;

    // A poll reply, held at the store-backed check of its read.
    let (held, release) = gate.hold_next_store_check();
    let poll = {
        let h = Arc::clone(&h);
        tokio::spawn(async move {
            let message = mcp_events(
                2,
                "events/poll",
                &json!({ "name": "fleet_board.board_event", "cursor": null }),
            );
            h.mcp(true, Some(&h.token), &message).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    release.send(()).map_err(|()| "the poll stopped waiting")?;
    let released = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), poll).await???;
    assert_at_once("a poll reply", released);
    assert!(
        is_pending_change(&reply),
        "poll reply: {}",
        reply_shape(&reply)
    );
    refused_change(rotate, release_change).await?;

    // An ordinary wait's result, held before its credential check.
    let (held, release) = gate.hold_next_wait_check();
    let wait = spawn_mcp_call(
        &h,
        3,
        "board_inbox_wait",
        json!({ "from": "no-wait-sender", "timeout_secs": 30 }),
    );
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    release.send(()).map_err(|()| "the wait stopped waiting")?;
    let released = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), wait).await???;
    assert_at_once("a wait result", released);
    assert!(
        is_pending_change(&reply),
        "wait result: {}",
        reply_shape(&reply)
    );
    assert!(
        reply.body.get("result").is_none(),
        "a wait result with a change pending"
    );
    refused_change(rotate, release_change).await?;

    // A cancellation of a live wait, held before its check and its effect:
    // during the pending change it answers the 503 and takes no effect.
    let (status, listed) = h
        .rpc(json!({"method":"list_inbox","params":{"unread_only":true}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "list_inbox failed");
    let after = listed["result"]["cursor"].clone();
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let live = spawn_mcp_call(
        &h,
        99,
        "board_inbox_wait",
        json!({ "after": after, "timeout_secs": 30 }),
    );
    until("the live wait is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    let (held, release) = gate.hold_next_cancel();
    let cancelling = {
        let h = Arc::clone(&h);
        tokio::spawn(async move {
            let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": { "requestId": 99 } });
            h.mcp(true, Some(&h.token), &cancel).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    release
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let released = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), cancelling).await???;
    assert_at_once("a cancellation", released);
    assert!(
        is_pending_change(&reply),
        "cancellation: {}",
        reply_shape(&reply)
    );
    refused_change(rotate, release_change).await?;
    // The wait is still live: a message arrives, and it matches.
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"later","body":"after the change"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let reply = tokio::time::timeout(Duration::from_secs(10), live).await???;
    assert!(
        reply.body["result"]["structuredContent"]["matched"] == true,
        "the live wait did not match after the change ({})",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// A `/mcp` wait whose tool deadline (here 1 s) passes during a read before
/// it waits (held at that read's credential check), while a delete of other
/// text then commits: the reply is its timeout result (HTTP 200,
/// `reason: "timeout"`). The dropped wait leaves no
/// read of the reply's data behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_wait_timeout_during_a_setup_read_is_its_timeout_result() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let other = h.register("setup-other").await?;
    let comment = unrelated_comment(&h, &other, "elsewhere-setup").await?;
    let item = create_item(&h, "setup-task").await?;
    // The task wait's first read (its item) holds at its credential check,
    // past the tool deadline (the hold is never let go).
    let (held_read, _stalled) = gate.hold_next_store_check();
    let (held_reply, release_reply) = gate.hold_next_guard();
    let wait = spawn_mcp_call(
        &h,
        15,
        "board_task_wait",
        json!({ "item": item, "status": "done", "timeout_secs": 1 }),
    );
    tokio::time::timeout(Duration::from_secs(10), held_read).await??;
    // The timeout reply waits in the request guard; the delete commits.
    tokio::time::timeout(Duration::from_secs(10), held_reply).await??;
    let (status, _) = h
        .rpc_as(
            true,
            Some(&other),
            json!({"method":"delete_comment","params":{"comment":comment}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the delete failed");
    release_reply
        .send(())
        .map_err(|()| "the reply stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply_shape(&reply));
    assert!(
        reply.body["result"]["structuredContent"]["reason"] == "timeout",
        "{}",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// An ordinary `/mcp` wait whose result is held before its credential check
/// while a rotation of its token commits: the reply is 401 with the
/// challenge, and holds no result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_wait_result_after_a_revocation_is_refused() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let sender = h.register("revoked-sender").await?;
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"ready","body":"a held result"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the message was not sent");
    let (held, release) = gate.hold_next_wait_check();
    let wait = spawn_mcp_call(
        &h,
        5,
        "board_inbox_wait",
        json!({ "from": "revoked-sender", "timeout_secs": 30 }),
    );
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (status, rotated) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_eq!(status, StatusCode::OK, "the rotation failed");
    drop(rotated);
    release.send(()).map_err(|()| "the wait stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert_eq!(
        reply.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        reply_shape(&reply)
    );
    assert!(
        reply.headers.contains_key("www-authenticate"),
        "no challenge on a confirmed revocation"
    );
    assert!(
        reply.body.get("result").is_none(),
        "a result after the revocation"
    );
    finish_shared(h).await
}

/// An ordinary `/mcp` wait that is open when a credential change starts,
/// and whose result (a matching message) arrives while the change stays
/// pending: the result goes through the wait's credential check, which
/// never waits, so the reply is the exact retryable pending-change answer
/// at HTTP 503 within 2 s of the message (the credential bound is 10 s),
/// and it holds no result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_an_open_wait_result_during_a_pending_change_is_the_503_at_once() -> TestResult {
    let (h, _gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let sender = h.register("open-sender").await?;
    // A wait from the inbox head on, with no filter: it reads nothing and
    // waits on the inbox stream.
    let (status, listed) = h
        .rpc(json!({"method":"list_inbox","params":{"unread_only":true}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "the inbox was not listed");
    let after = listed["result"]["cursor"].clone();
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let wait = spawn_mcp_call(
        &h,
        16,
        "board_inbox_wait",
        json!({ "after": after, "timeout_secs": 30 }),
    );
    until("the inbox wait is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    // The change starts and stays pending; then the wait's result arrives.
    let (rotate, release_change) = pending_change(&h, true).await?;
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"now","body":"a result during the change"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "the message was not sent");
    let sent = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), wait).await???;
    assert_at_once("an open wait's result", sent);
    assert!(is_pending_change(&reply), "{}", reply_shape(&reply));
    assert!(
        reply.body.get("result").is_none(),
        "a wait result with a change pending"
    );
    refused_change(rotate, release_change).await?;
    finish_shared(h).await
}

/// A wait result whose credential check meets a pending change (the backend
/// answers the retryable pending-change error), and the store then refuses
/// the change before the reply's last check: the reply stays the exact
/// retryable pending-change answer at HTTP 503.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_pending_refusal_stays_the_503_after_the_change_is_refused() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let sender = h.register("refusal-sender").await?;
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"ready","body":"a held result"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let (held_wait, release_wait) = gate.hold_next_wait_check();
    let wait = spawn_mcp_call(
        &h,
        18,
        "board_inbox_wait",
        json!({ "from": "refusal-sender", "timeout_secs": 30 }),
    );
    tokio::time::timeout(Duration::from_secs(10), held_wait).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    // The reply then waits in the request guard, before its last check.
    let (held_reply, release_reply) = gate.hold_next_guard();
    release_wait
        .send(())
        .map_err(|()| "the wait stopped waiting")?;
    tokio::time::timeout(Duration::from_secs(10), held_reply).await??;
    // The store refuses the change: the flag clears before the last check.
    refused_change(rotate, release_change).await?;
    release_reply
        .send(())
        .map_err(|()| "the reply stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert!(is_pending_change(&reply), "{}", reply_shape(&reply));
    finish_shared(h).await
}

/// A `notifications/cancelled` of the old token whose credential check
/// passed, and a rotation of that token around its effect: it never cancels
/// a call that the new token started with the same request id. The cancel
/// is held between its check and its effect. The cancel holds the
/// credential decision across both, so the rotation waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_across_a_rotation_does_not_reach_a_new_call() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let sender = h.register("rotation-sender").await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let (held, release) = gate.hold_next_cancel_effect();
    let mut release = Some(release);
    let cancelling = {
        let h = Arc::clone(&h);
        tokio::spawn(async move {
            let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": { "requestId": 19 } });
            h.mcp(true, Some(&h.token), &cancel).await
        })
    };
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let mut rotate = spawn_rotation(&h);
    let fresh = if let Ok(joined) = tokio::time::timeout(Duration::from_secs(2), &mut rotate).await
    {
        // The rotation ended while the cancel was held: the cancel must then
        // cancel nothing (checked below).
        rotated_token(&joined?)?
    } else {
        // The cancel holds the credential decision: the rotation waits for
        // it. Let the cancel take its effect first.
        if let Some(release) = release.take() {
            release
                .send(())
                .map_err(|()| "the cancel stopped waiting")?;
        }
        rotated_token(&tokio::time::timeout(Duration::from_secs(10), rotate).await??)?
    };
    // A wait of the new token with the request id that the cancel names.
    let wait = {
        let h = Arc::clone(&h);
        tokio::spawn(async move {
            let message = mcp_call(
                19,
                "board_inbox_wait",
                &json!({ "from": "rotation-sender", "timeout_secs": 30 }),
            );
            h.mcp(true, Some(&fresh), &message).await
        })
    };
    until("the wait of the new token is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    if let Some(release) = release.take() {
        release
            .send(())
            .map_err(|()| "the cancel stopped waiting")?;
    }
    let cancelled = tokio::time::timeout(Duration::from_secs(10), cancelling).await???;
    assert_eq!(cancelled.status, StatusCode::ACCEPTED, "the cancel reply");
    let (status, _) = h
        .rpc_as(
            true,
            Some(&sender),
            json!({"method":"send_message","params":{"recipients":["test-agent"],"subject":"go","body":"after the rotation"}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "send_message failed");
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert!(
        reply.body["result"]["structuredContent"]["matched"] == true,
        "the new call was cancelled ({})",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// A wait cancelled during a read before it waits (held at that read's
/// credential check), while a delete of other text committed after that
/// read: the reply is its cancel answer (HTTP 200, the retryable
/// `unavailable` tool error). A cancelled wait leaves no read of the reply's
/// data behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancelled_wait_across_an_unrelated_delete_is_its_cancel_answer() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let other = h.register("cancel-other").await?;
    let comment = unrelated_comment(&h, &other, "elsewhere-cancel").await?;
    let item = create_item(&h, "cancel-task").await?;
    // The task wait's first read holds at its credential check (never let
    // go: the cancel ends the wait).
    let (held_read, _stalled) = gate.hold_next_store_check();
    let wait = spawn_mcp_call(
        &h,
        20,
        "board_task_wait",
        json!({ "item": item, "status": "done", "timeout_secs": 30 }),
    );
    tokio::time::timeout(Duration::from_secs(10), held_read).await??;
    // The read noted its generation; the delete commits after it.
    let (status, _) = h
        .rpc_as(
            true,
            Some(&other),
            json!({"method":"delete_comment","params":{"comment":comment}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_comment failed");
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": { "requestId": 20 } });
    let cancelled = h.mcp(true, Some(&h.token), &cancel).await?;
    assert_eq!(cancelled.status, StatusCode::ACCEPTED, "the cancel reply");
    let reply = tokio::time::timeout(Duration::from_secs(10), wait).await???;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply_shape(&reply));
    assert!(
        reply.body["result"]["structuredContent"]["error"]["code"] == "unavailable",
        "not the cancel answer ({})",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// A live inbox wait of the harness agent with request `id`, which follows
/// the inbox stream from its head; returns once it is open.
async fn open_live_wait(h: &Arc<Harness>, id: u64) -> TestResult<JoinHandle<TestResult<McpReply>>> {
    let (status, listed) = h
        .rpc(json!({"method":"list_inbox","params":{"unread_only":true}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "list_inbox failed");
    let after = listed["result"]["cursor"].clone();
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let live = spawn_mcp_call(
        h,
        id,
        "board_inbox_wait",
        json!({ "after": after, "timeout_secs": 30 }),
    );
    until("the live wait is open", || async {
        Ok(board_http::test_support::mcp_open_waits(agent) == 1)
    })
    .await?;
    Ok(live)
}

/// A `notifications/cancelled` of request `id` with the harness's token, on
/// its own task.
fn spawn_cancel(h: &Arc<Harness>, id: u64) -> JoinHandle<TestResult<McpReply>> {
    let h = Arc::clone(h);
    tokio::spawn(async move {
        let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id } });
        h.mcp(true, Some(&h.token), &cancel).await
    })
}

/// Checks that `live` ends with its cancel answer (HTTP 200, the retryable
/// `unavailable` tool error) within 10 s.
async fn assert_cancelled(live: JoinHandle<TestResult<McpReply>>) -> TestResult {
    let reply = tokio::time::timeout(Duration::from_secs(10), live)
        .await
        .map_err(|_| "the cancelled wait did not end")???;
    assert!(
        reply.status == StatusCode::OK && reply.tool_error_code() == "unavailable",
        "not the cancel answer ({})",
        reply_shape(&reply)
    );
    Ok(())
}

/// A cancel during a credential change answers the exact retryable
/// pending-change answer at HTTP 503 at once and takes no effect: the call
/// that it names goes on. After the change ends, a cancel of that call takes
/// effect: it answers 202, and the call ends with its cancel answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_during_a_credential_change_answers_503_and_takes_no_effect() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let live = open_live_wait(&h, 30).await?;
    // The cancel is held before its decision while the change starts.
    let (held, release) = gate.hold_next_cancel();
    let cancelling = spawn_cancel(&h, 30);
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    release
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let released = std::time::Instant::now();
    let reply = tokio::time::timeout(Duration::from_secs(30), cancelling).await???;
    assert_at_once("a cancellation", released);
    assert!(
        is_pending_change(&reply),
        "the cancel during the change: {}",
        reply_shape(&reply)
    );
    assert!(!live.is_finished(), "the named call ended");
    refused_change(rotate, release_change).await?;
    let again = spawn_cancel(&h, 30).await??;
    assert_eq!(
        again.status,
        StatusCode::ACCEPTED,
        "the cancel after the change"
    );
    assert_cancelled(live).await?;
    finish_shared(h).await
}

/// A cancel whose decision lock another cancel of the agent holds for a
/// short time waits for it (at most the decision bound) and then takes
/// effect: it answers 202, and the call that it names ends with its cancel
/// answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_waits_briefly_for_another_decision_and_takes_effect() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let live = open_live_wait(&h, 31).await?;
    // Another cancel (of a request that does not run) holds the decision.
    let (holding, release_holder) = gate.hold_next_cancel_effect();
    let holder = spawn_cancel(&h, 51);
    tokio::time::timeout(Duration::from_secs(10), holding).await??;
    let (retrying, release_retry) = gate.hold_next_cancel_retry();
    let cancelling = spawn_cancel(&h, 31);
    tokio::time::timeout(Duration::from_secs(10), retrying).await??;
    // The holder lets go before the cancel tries again.
    release_holder
        .send(())
        .map_err(|()| "the holder stopped waiting")?;
    let held = tokio::time::timeout(Duration::from_secs(10), holder).await???;
    assert_eq!(held.status, StatusCode::ACCEPTED, "the holder's cancel");
    release_retry
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(10), cancelling).await???;
    assert_eq!(
        reply.status,
        StatusCode::ACCEPTED,
        "{}",
        reply_shape(&reply)
    );
    assert_cancelled(live).await?;
    finish_shared(h).await
}

/// A cancel whose decision lock another cancel of the agent holds past the
/// decision bound answers the retryable `unavailable` at HTTP 503 (not the
/// pending-change answer, no challenge) and takes no effect: the call that
/// it names goes on. After the holder ends, a cancel of that call takes
/// effect: it answers 202, and the call ends with its cancel answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_past_the_decision_bound_answers_503_and_takes_no_effect() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let live = open_live_wait(&h, 32).await?;
    // Another cancel (of a request that does not run) holds the decision.
    let (holding, release_holder) = gate.hold_next_cancel_effect();
    let holder = spawn_cancel(&h, 52);
    tokio::time::timeout(Duration::from_secs(10), holding).await??;
    let (retrying, release_retry) = gate.hold_next_cancel_retry();
    let cancelling = spawn_cancel(&h, 32);
    tokio::time::timeout(Duration::from_secs(10), retrying).await??;
    release_retry
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(10), cancelling).await???;
    assert!(
        reply.status == StatusCode::SERVICE_UNAVAILABLE
            && reply.body["error"]["code"] == "unavailable"
            && reply.body["error"]["retryable"] == true
            && !reply.headers.contains_key("www-authenticate")
            && !is_pending_change(&reply),
        "the cancel past the bound: {}",
        reply_shape(&reply)
    );
    assert!(!live.is_finished(), "the named call ended");
    release_holder
        .send(())
        .map_err(|()| "the holder stopped waiting")?;
    let held = tokio::time::timeout(Duration::from_secs(10), holder).await???;
    assert_eq!(held.status, StatusCode::ACCEPTED, "the holder's cancel");
    let again = spawn_cancel(&h, 32).await??;
    assert_eq!(
        again.status,
        StatusCode::ACCEPTED,
        "the cancel after the holder"
    );
    assert_cancelled(live).await?;
    finish_shared(h).await
}

/// Sets the harness agent's credential to expire `after_ms` from now (the
/// store's column and its JSON copy): a request that authenticates after
/// this carries the expiry. Returns the expiry in milliseconds.
async fn expire_test_agent_in(h: &Harness, after_ms: i64) -> TestResult<i64> {
    let expires_at = board_core::Timestamp::now().millis() + after_ms;
    let db = h.temp.path().join("board.db");
    tokio::task::spawn_blocking(move || -> TestResult {
        let connection = board_store_sqlite::test_support::Connection::open(db)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let changed = connection.execute(
            "UPDATE agents SET expires_at=?1, data=json_set(data,'$.expires_at',?1) WHERE name='test-agent'",
            [expires_at],
        )?;
        assert_eq!(changed, 1, "the test agent row");
        Ok(())
    })
    .await??;
    Ok(expires_at)
}

/// Sets the credential expiry of agent `name` to `after_ms` after the clock, or
/// clears it. Returns the expiry in milliseconds.
async fn set_agent_expiry(h: &Harness, name: &str, after_ms: Option<i64>) -> TestResult<i64> {
    let expires_at = after_ms.map(|after| board_core::Timestamp::now().millis() + after);
    let (db, name) = (h.temp.path().join("board.db"), name.to_owned());
    tokio::task::spawn_blocking(move || -> TestResult {
        let connection = board_store_sqlite::test_support::Connection::open(db)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let changed = connection.execute(
            "UPDATE agents SET expires_at=?1, data=json_set(data,'$.expires_at',?1) WHERE name=?2",
            (expires_at, name.as_str()),
        )?;
        assert_eq!(changed, 1, "the agent row");
        Ok(())
    })
    .await??;
    Ok(expires_at.unwrap_or_default())
}

/// Returns once the clock has passed `expires_at` (milliseconds).
async fn until_past(expires_at: i64) {
    while board_core::Timestamp::now().millis() <= expires_at {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Whether an answer is the read-first `unavailable` at HTTP 503
/// (`retryable: false`, `details.read_first`).
fn is_read_first(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::SERVICE_UNAVAILABLE
        && body["error"]["code"] == "unavailable"
        && body["error"]["retryable"] == false
        && body["error"]["details"]["read_first"] == true
}

/// The number of tasks on board `slug`.
async fn task_count(h: &Harness, slug: &str) -> TestResult<usize> {
    let (status, listed) = h
        .rpc(json!({"method":"list_items","params":{"board":slug,"kind":"task"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "list_items failed");
    Ok(listed["result"]["items"]
        .as_array()
        .ok_or("missing items")?
        .len())
}

/// A keyed `create_item` replay whose stored result a delete removed while
/// the request guard holds it, with a credential change of the caller
/// pending at the reply's last check: the answer is the read-first
/// `unavailable` (`retryable: false`, `details.read_first`), which comes
/// before the retryable pending-change answer, and the mutation does not run
/// again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keyed_replay_of_a_removed_result_is_read_first_during_a_credential_change() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"replay-pending"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let keyed = json!({
        "method":"create_item",
        "params":{"board":"replay-pending","kind":"task","title":"keyed","key":"pending"}
    });
    let (status, first) = h.rpc(keyed.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let item = first["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    // The replay waits in the request guard; the delete commits, and then a
    // credential change of the caller starts and stays pending.
    let (held, release) = gate.hold_next_guard();
    let replay = {
        let h = Arc::clone(&h);
        let keyed = keyed.clone();
        tokio::spawn(async move { h.rpc(keyed).await })
    };
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (status, _) = h
        .rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_item failed");
    let (rotate, release_change) = pending_change(&h, true).await?;
    release
        .send(())
        .map_err(|()| "the replay stopped waiting")?;
    let (status, reply) = tokio::time::timeout(Duration::from_secs(30), replay).await???;
    assert!(
        is_read_first(status, &reply),
        "the replay during the change: status {status}, error {}, retryable {}, read_first {}",
        reply["error"]["code"],
        reply["error"]["retryable"],
        reply["error"]["details"]["read_first"]
    );
    refused_change(rotate, release_change).await?;
    assert_eq!(
        task_count(&h, "replay-pending").await?,
        0,
        "the mutation ran again"
    );
    finish_shared(h).await
}

/// A keyed `create_item` replay in the default mode (not hosted): a delete
/// of the item commits while the reply waits after the dispatch, the read
/// again of its ledger row fails, and a credential change of the caller
/// starts while the reply waits at the request guard, so it is pending at
/// the reply's last check. The answer is the read-first
/// `unavailable` (`retryable: false`, `details.read_first`), which comes
/// before the retryable pending-change answer, and the mutation does not
/// run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_read_first_error_comes_before_a_pending_credential_change() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"read-first-pending"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let keyed = json!({
        "method":"create_item",
        "params":{"board":"read-first-pending","kind":"task","title":"keyed","key":"read-first"}
    });
    let (status, first) = h.rpc(keyed.clone()).await?;
    assert_eq!(status, StatusCode::OK, "create_item failed");
    let item = first["result"]["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    // The replay waits after its dispatch while the delete commits; its
    // read again of the ledger row fails. At the request guard, a
    // credential change of the caller starts and stays pending.
    board_daemon::test_support::fail_next_ledger_read(&h.board);
    let (held, release) = gate.hold_next_dispatched();
    let replay = {
        let h = Arc::clone(&h);
        tokio::spawn(async move { h.rpc(keyed).await })
    };
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (status, _) = h
        .rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_item failed");
    let (at_guard, release_guard) = gate.hold_next_guard();
    release
        .send(())
        .map_err(|()| "the replay stopped waiting")?;
    tokio::time::timeout(Duration::from_secs(10), at_guard).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    release_guard
        .send(())
        .map_err(|()| "the replay stopped waiting at the guard")?;
    let (status, reply) = tokio::time::timeout(Duration::from_secs(30), replay).await???;
    assert!(
        is_read_first(status, &reply),
        "the replay during the change: status {status}, error {}, retryable {}, read_first {}",
        reply["error"]["code"],
        reply["error"]["retryable"],
        reply["error"]["details"]["read_first"]
    );
    refused_change(rotate, release_change).await?;
    assert_eq!(
        task_count(&h, "read-first-pending").await?,
        0,
        "the mutation ran again"
    );
    finish_shared(h).await
}

/// A keyed `/mcp` `board_item_create` replay whose stored result a delete
/// removed while the request guard holds it, with a credential change of
/// the caller pending at the reply's last check: the answer is the
/// read-first `unavailable` at HTTP 503 (`retryable: false`,
/// `details.read_first`, no challenge), which comes before the retryable
/// pending-change answer, and the mutation does not run again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_keyed_replay_of_a_removed_result_is_read_first_during_a_credential_change()
-> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let (status, _) = h
        .rpc(json!({"method":"create_board","params":{"slug":"mcp-replay-pending"}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "create_board failed");
    let arguments = json!({
        "board": "mcp-replay-pending",
        "kind": "task",
        "title": "keyed",
        "key": "pending"
    });
    let first = h
        .mcp(
            true,
            Some(&h.token),
            &mcp_call(1, "board_item_create", &arguments),
        )
        .await?;
    let item = first.tool_ok()["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .to_owned();
    // The replay waits in the request guard; the delete commits, and then a
    // credential change of the caller starts and stays pending.
    let (held, release) = gate.hold_next_guard();
    let replay = spawn_mcp_call(&h, 2, "board_item_create", arguments);
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (status, _) = h
        .rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
        .await?;
    assert_eq!(status, StatusCode::OK, "delete_item failed");
    let (rotate, release_change) = pending_change(&h, true).await?;
    release
        .send(())
        .map_err(|()| "the replay stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(30), replay).await???;
    assert!(
        is_read_first(reply.status, &reply.body) && !reply.headers.contains_key("www-authenticate"),
        "the replay during the change: {}, retryable {}, read_first {}",
        reply_shape(&reply),
        reply.body["error"]["retryable"],
        reply.body["error"]["details"]["read_first"]
    );
    refused_change(rotate, release_change).await?;
    assert_eq!(
        task_count(&h, "mcp-replay-pending").await?,
        0,
        "the mutation ran again"
    );
    finish_shared(h).await
}

/// A `/mcp` tool reply that waits in the request guard while its credential
/// expires and a change of it ends with an unknown outcome: its last check
/// answers 401 with the challenge, which comes before the retryable
/// pending-change answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_reply_with_an_expired_credential_answers_401_during_an_unknown_change() -> TestResult
{
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let expires_at = expire_test_agent_in(&h, 2_000).await?;
    let (held, release) = gate.hold_next_guard();
    let call = spawn_mcp_call(&h, 1, "board_whoami", json!({}));
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    // The change commits and its revocation read fails: the outcome is
    // unknown.
    board_daemon::test_support::fail_next_revocation_read(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(status, StatusCode::OK, "the revocation read did not fail");
    until_past(expires_at).await;
    release.send(()).map_err(|()| "the reply stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(30), call).await???;
    assert!(
        reply.status == StatusCode::UNAUTHORIZED && reply.headers.contains_key("www-authenticate"),
        "the reply of an expired credential: {}",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

/// A cancel that must take no effect: the call that it names stays open.
async fn refused_cancel_answer(
    cancelling: JoinHandle<TestResult<McpReply>>,
    mut effect: tokio::sync::oneshot::Receiver<()>,
    agent: board_core::AgentId,
) -> TestResult<McpReply> {
    let reply = tokio::select! {
        reply = tokio::time::timeout(Duration::from_secs(30), cancelling) => reply???,
        _ = &mut effect => return Err("the cancel took effect".into()),
    };
    assert!(effect.try_recv().is_err(), "the cancel took effect");
    assert_eq!(
        board_http::test_support::mcp_open_waits(agent),
        1,
        "the named call ended"
    );
    Ok(reply)
}

async fn assert_rpc_unauthorized(reply: Response<Incoming>) -> TestResult {
    assert_eq!(reply.status(), StatusCode::UNAUTHORIZED);
    assert!(!reply.headers().contains_key("www-authenticate"));
    let body: Value = serde_json::from_slice(&reply.into_body().collect().await?.to_bytes())?;
    assert_eq!(body["error"]["code"], "unauthorized");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rpc_reply_with_an_expired_credential_answers_401() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let expires_at = expire_test_agent_in(&h, 2_000).await?;
    let (at_read, release_read) = gate.hold_next_credential_read();
    let call = spawn_rpc_reply(&h, json!({"method":"whoami","params":{}}));
    tokio::time::timeout(Duration::from_secs(10), at_read).await??;
    until_past(expires_at).await;
    release_read
        .send(())
        .map_err(|()| "the check did not wait")?;
    assert_rpc_unauthorized(tokio::time::timeout(Duration::from_secs(30), call).await???).await?;
    finish_shared(h).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rpc_probe_reply_after_revocation_answers_401() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let marker = h.temp.path().join("probe-count");
    let worker = h
        .board
        .start_delivery(board_daemon::delivery::DeliveryConfig {
            home: h.socket.parent().ok_or("socket directory")?.to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        })?;
    let (status, updated) = h
        .rpc_as(
            false,
            None,
            json!({"method":"update_agent","params":{"agent":"test-agent","delivery_channels":[
                {"kind":"exec","argv":["/bin/sh","-c","printf x >> \"$1\"","sh",marker]}
            ]}}),
        )
        .await?;
    assert_eq!(status, StatusCode::OK);
    let channel = updated["result"]["agent"]["delivery_channels"][0]["id"]
        .as_str()
        .ok_or("channel id")?;
    let (held, release) = gate.hold_next_guard();
    let probe = spawn_rpc_reply(
        &h,
        json!({"method":"test_delivery","params":{"channel":channel}}),
    );
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    rotated_token(&h.rpc_as(false, None, rotate_test_agent()).await)?;
    release.send(()).map_err(|()| "the reply stopped waiting")?;
    let reply = tokio::time::timeout(Duration::from_secs(30), probe).await???;
    assert_eq!(
        tokio::fs::read(marker).await?.as_slice(),
        b"x",
        "the probe runs once"
    );
    assert_rpc_unauthorized(reply).await?;
    h.board.request_shutdown();
    tokio::time::timeout(Duration::from_secs(30), worker).await??;
    finish_shared(h).await
}

/// A `/mcp` tool reply after a confirmed revocation answers 401 with the challenge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_reply_after_revocation_answers_401() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let (held, release) = gate.hold_next_guard();
    let call = spawn_mcp_call(&h, 1, "board_whoami", json!({}));
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let auth = h.board.authenticate(&h.token).await?;
    // Arrange: a revocation.
    let (rotate, release_change) = pending_change(&h, false).await?;
    let (at_read, release_read) = gate.hold_next_credential_read();
    release.send(()).map_err(|()| "the reply stopped waiting")?;
    tokio::time::timeout(Duration::from_secs(10), at_read).await??;
    release_change
        .send(())
        .map_err(|()| "the change stopped waiting")?;
    rotated_token(&tokio::time::timeout(Duration::from_secs(10), rotate).await??)?;
    let reads_before = board_daemon::test_support::refusal_reads(&auth);
    // Act: the reply reaches its last check.
    release_read
        .send(())
        .map_err(|()| "the check did not wait")?;
    let reply = tokio::time::timeout(Duration::from_secs(30), call).await???;
    assert_eq!(
        board_daemon::test_support::refusal_reads(&auth) - reads_before,
        1,
        "the last credential check reads the revocation flag once"
    );
    assert!(
        reply.status == StatusCode::UNAUTHORIZED && reply.headers.contains_key("www-authenticate"),
        "the reply after the confirmed revocation: {}",
        reply_shape(&reply)
    );
    finish_shared(h).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn successful_replies_check_the_credential_once() -> TestResult {
    for mcp in [false, true] {
        let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
        let auth = h.board.authenticate(&h.token).await?;
        let (at_read, release_read) = gate.hold_next_credential_read();
        let caller = Arc::clone(&h);
        let call = tokio::spawn(async move {
            let status = if mcp {
                let reply = caller
                    .mcp(
                        true,
                        Some(&caller.token),
                        &mcp_call(1, "board_whoami", &json!({})),
                    )
                    .await?;
                reply.tool_ok();
                reply.status
            } else {
                let (status, reply) = caller
                    .rpc_as(
                        true,
                        Some(&caller.token),
                        json!({"method":"whoami","params":{}}),
                    )
                    .await?;
                assert_eq!(reply["ok"], true);
                status
            };
            TestResult::Ok(status)
        });
        tokio::time::timeout(Duration::from_secs(10), at_read).await??;
        let reads_before = board_daemon::test_support::refusal_reads(&auth);
        release_read
            .send(())
            .map_err(|()| "the check did not wait")?;
        let status = tokio::time::timeout(Duration::from_secs(30), call).await???;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            board_daemon::test_support::refusal_reads(&auth) - reads_before,
            1,
            "the last credential check reads the revocation flag once"
        );
        rotated_token(&h.rpc_as(false, None, rotate_test_agent()).await)?;
        finish_shared(h).await?;
    }
    Ok(())
}

/// A cancel whose credential expires while a change of it is pending
/// answers 401 with the challenge, which comes before the retryable
/// pending-change answer, and takes no effect: the call that it names goes
/// on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_with_an_expired_credential_answers_401_during_a_credential_change()
-> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let live = open_live_wait(&h, 40).await?;
    let expires_at = expire_test_agent_in(&h, 2_000).await?;
    // The cancel is held before its decision while the change starts.
    let (held, release) = gate.hold_next_cancel();
    let (effect, _effect_release) = gate.hold_next_cancel_effect();
    let cancelling = spawn_cancel(&h, 40);
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    until_past(expires_at).await;
    release
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let reply = refused_cancel_answer(cancelling, effect, agent).await?;
    assert!(
        reply.status == StatusCode::UNAUTHORIZED && reply.headers.contains_key("www-authenticate"),
        "the cancel of an expired credential: {}",
        reply_shape(&reply)
    );
    refused_change(rotate, release_change).await?;
    live.abort();
    let _ = live.await;
    finish_shared(h).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_early_cancel_refusals_give_expiry_priority() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let live = open_live_wait(&h, 43).await?;
    let expires_at = expire_test_agent_in(&h, 2_000).await?;
    let (held, release) = gate.hold_next_store_check();
    let (effect, _effect_release) = gate.hold_next_cancel_effect();
    let parsed = spawn_cancel(&h, 43);
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    let (at_body, release_body) = gate.hold_next_body_read();
    let (body, reading) = stalled_upload(&h).await?;
    let notification = json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":43}});
    let bytes = Bytes::from(serde_json::to_vec(&notification)?);
    body.send(Ok(Frame::data(bytes))).await?;
    tokio::time::timeout(Duration::from_secs(10), at_body).await??;
    let (rotate, release_change) = pending_change(&h, true).await?;
    until_past(expires_at).await;
    release_body
        .send(())
        .map_err(|()| "the body read did not wait")?;
    release.send(()).map_err(|()| "the check did not wait")?;

    let body_reply = tokio::time::timeout(Duration::from_secs(10), reading).await???;
    assert_eq!(board_http::test_support::mcp_open_waits(agent), 1);
    drop(body);

    let reply = refused_cancel_answer(parsed, effect, agent).await?;
    assert_eq!(
        [body_reply.status(), reply.status],
        [StatusCode::UNAUTHORIZED; 2],
        "both early cancellation refusals answer 401"
    );
    assert!(body_reply.headers().contains_key("www-authenticate"));
    assert!(reply.headers.contains_key("www-authenticate"));
    refused_change(rotate, release_change).await?;
    live.abort();
    let _ = live.await;
    finish_shared(h).await
}

/// A cancel whose credential's change ends with an unknown outcome after the
/// cancel was accepted (the change sets no flag, so only the unknown count
/// tells) answers the retryable pending-change answer at HTTP 503 and takes
/// no effect: the call that it names goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_a_cancel_during_an_unknown_change_answers_503_and_takes_no_effect() -> TestResult {
    let (h, gate) = start_mcp_held(Duration::from_secs(10)).await?;
    let agent = h.board.authenticate(&h.token).await?.agent.id;
    let live = open_live_wait(&h, 41).await?;
    // The cancel is held before its decision while the change runs.
    let (held, release) = gate.hold_next_cancel();
    let (effect, _effect_release) = gate.hold_next_cancel_effect();
    let cancelling = spawn_cancel(&h, 41);
    tokio::time::timeout(Duration::from_secs(10), held).await??;
    board_daemon::test_support::skip_precommit_revocation(&h.board);
    board_daemon::test_support::fail_next_revocation_read(&h.board);
    let (status, _) = h.rpc_as(false, None, rotate_test_agent()).await?;
    assert_ne!(status, StatusCode::OK, "the revocation read did not fail");
    release
        .send(())
        .map_err(|()| "the cancel stopped waiting")?;
    let reply = refused_cancel_answer(cancelling, effect, agent).await?;
    assert!(
        is_pending_change(&reply),
        "the cancel during the unknown change: {}",
        reply_shape(&reply)
    );
    live.abort();
    let _ = live.await;
    finish_shared(h).await
}

/// The answer of a first-run reply that a delete overtook: the read-first
/// `unavailable` (`retryable: false`, `details.read_first`) that says the
/// change committed, with none of the removed text, and the row's own
/// server counted exactly this one withheld reply (`gate` belongs to the
/// row's harness only, so a row that runs in parallel cannot change it).
/// The messages name a check only: a reply can hold the removed text.
fn assert_first_run_withheld(
    status: StatusCode,
    reply: &Value,
    marker: &str,
    row: &str,
    gate: &board_http::test_support::EgressGate,
) {
    assert!(
        !reply.to_string().contains(marker),
        "{row}: the reply holds the removed text (status {status})"
    );
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{row}: the reply was sent (error code {}, result {})",
        reply["error"]["code"],
        reply.get("result").is_some()
    );
    assert_eq!(reply["error"]["code"], "unavailable", "{row}: error code");
    assert_eq!(reply["error"]["retryable"], false, "{row}: retryable");
    assert_eq!(
        reply["error"]["details"]["read_first"], true,
        "{row}: no details.read_first"
    );
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("the change committed")),
        "{row}: the message does not say that the change committed"
    );
    assert_eq!(
        gate.first_run_withheld_count(),
        1,
        "{row}: the server did not count exactly one withheld reply"
    );
}

/// A keyed first-run `add_comment` waits in the request guard while its
/// comment is deleted. The guard compares the redaction generation with the
/// one at the request's own commit: the reply is not sent, the answer is the
/// read-first `unavailable`, and the comment is not added again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_mutation_reply_after_a_delete_during_the_request_guard_is_not_sent() -> TestResult
{
    const SECRET: &str = "ghp_R1GuardMutationSecret0123456";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-guard").await?;

    let (held, release) = gate.hold_next_guard();
    let driver = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (_, listed) = h
            .rpc(json!({"method":"list_comments","params":{"item":item}}))
            .await?;
        let comment = listed["result"]["items"][0]["id"]
            .as_str()
            .ok_or("the comment did not commit")?
            .to_owned();
        let (status, _) = h
            .rpc(json!({"method":"delete_comment","params":{"comment":comment}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "the delete");
        let _ = release.send(());
        TestResult::Ok(comment)
    };
    let (reply, driven) = tokio::join!(
        h.rpc(json!({
            "method":"add_comment",
            "params":{"item":item,"body":format!("pasted {SECRET}")},
            "meta":{"idempotency_key":"r1-first-run-comment"}
        })),
        driver
    );
    let comment = driven?;
    let (status, reply) = reply?;
    assert_first_run_withheld(status, &reply, SECRET, "R1", &gate);
    let (_, listed) = h
        .rpc(json!({"method":"list_comments","params":{"item":item}}))
        .await?;
    let others = listed["result"]["items"]
        .as_array()
        .ok_or("missing comments")?
        .iter()
        .filter(|listed| listed["id"] != comment.as_str())
        .count();
    assert_eq!(others, 0, "the mutation ran again");
    h.finish().await
}

/// An unkeyed first-run `update_item` (a title, which its reply's card
/// holds) is held after its dispatch returns (the daemon's awaits after the
/// commit) while the item is deleted. The reply is not sent: the answer is
/// the read-first `unavailable`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_mutation_reply_after_a_delete_before_the_dispatch_returns_is_not_sent()
-> TestResult {
    const SECRET: &str = "ghp_R2DispatchMutationSecret0123";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-dispatch").await?;

    let (held, release) = gate.hold_next_dispatched();
    let driver = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = h
            .rpc(json!({"method":"delete_item","params":{"item":item,"cascade":false}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "the delete");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(
        h.rpc(json!({
            "method":"update_item",
            "params":{"item":item,"title":format!("pasted {SECRET}")}
        })),
        driver
    );
    driven?;
    let (status, reply) = reply?;
    assert_first_run_withheld(status, &reply, SECRET, "R2", &gate);
    h.finish().await
}

/// A first-run upload to a comment waits in the request guard while the
/// comment (and so the attachment) is deleted: the reply with the file name
/// is not sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_upload_reply_after_a_delete_is_not_sent() -> TestResult {
    const SECRET: &str = "ghp_R3FirstRunUploadSecret012345";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-upload").await?;
    let comment = add_comment(&h, &item, "a file follows").await?;
    let mut request = upload_request(
        &item,
        &format!("{SECRET}.txt"),
        "text/plain",
        Some(5),
        Full::new(Bytes::from_static(b"bytes")),
    )?;
    request
        .headers_mut()
        .insert("X-Board-Comment", comment.parse()?);

    let (held, release) = gate.hold_next_guard();
    let (upload, driven) = tokio::join!(
        h.uds(request),
        delete_while_held(&h, held, release, &comment)
    );
    driven?;
    let upload = upload?;
    let status = upload.status();
    let reply: Value = serde_json::from_slice(&upload.into_body().collect().await?.to_bytes())?;
    assert_first_run_withheld(status, &reply, SECRET, "R3", &gate);
    h.finish().await
}

/// A first-run `delete_comment` waits in the request guard, and no other
/// delete commits: its own raise of the generation does not withhold its
/// reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_delete_reply_is_sent_after_its_own_delete() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-own-delete").await?;
    let comment = add_comment(&h, &item, "to be deleted").await?;

    let (held, release) = gate.hold_next_guard();
    let driver = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(
        h.rpc(json!({"method":"delete_comment","params":{"comment":comment}})),
        driver
    );
    driven?;
    let (status, reply) = reply?;
    assert_eq!(
        status,
        StatusCode::OK,
        "R4: the delete's reply was withheld (error code {})",
        reply["error"]["code"]
    );
    assert!(reply.get("result").is_some(), "R4: no result");
    assert_eq!(
        gate.first_run_withheld_count(),
        0,
        "R4: a reply was withheld"
    );
    h.finish().await
}

/// D2 (A): the compare uses the store's one redaction generation. A delete
/// of other text (a comment on another item) that commits while a first-run
/// reply waits in the request guard also withholds that reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_mutation_reply_after_a_delete_of_other_text_is_withheld() -> TestResult {
    const SECRET: &str = "ghp_R5OtherTextSecret0123456789a";
    let (h, gate) = start_reply_gated(1024).await?;
    let item_a = create_item(&h, "first-run-other-a").await?;
    let item_b = create_item(&h, "first-run-other-b").await?;
    let other = add_comment(&h, &item_b, "other text").await?;

    let (held, release) = gate.hold_next_guard();
    let (reply, driven) = tokio::join!(
        h.rpc(json!({
            "method":"add_comment",
            "params":{"item":item_a,"body":format!("pasted {SECRET}")}
        })),
        delete_while_held(&h, held, release, &other)
    );
    driven?;
    let (status, reply) = reply?;
    assert_first_run_withheld(status, &reply, SECRET, "R5", &gate);
    h.finish().await
}

/// A self `rotate_agent_token` waits in the request guard while a comment
/// delete commits. A reply that carries a new token is never withheld: the
/// token is in no other place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn token_reply_is_sent_after_a_delete_during_the_request_guard() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-token").await?;
    let comment = add_comment(&h, &item, "to be deleted").await?;

    let (held, release) = gate.hold_next_guard();
    let driver = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        // The local administrator: the caller's own token is rotated.
        let (status, _) = h
            .rpc_as(
                false,
                None,
                json!({"method":"delete_comment","params":{"comment":comment}}),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "the delete");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(
        h.rpc(json!({"method":"rotate_agent_token","params":{}})),
        driver
    );
    driven?;
    let (status, reply) = reply?;
    assert_eq!(
        status,
        StatusCode::OK,
        "R6: the token reply was withheld (error code {})",
        reply["error"]["code"]
    );
    assert!(
        reply["result"]["token"].is_string(),
        "R6: the reply has no token"
    );
    assert_eq!(
        gate.first_run_withheld_count(),
        0,
        "R6: a reply was withheld"
    );
    h.finish().await
}

/// A first-run upload is held after its body is staged, before its commit,
/// while a delete of other text (a comment on another item) commits. The
/// guard compares with the generation at the upload's own commit, which
/// already holds that delete: the reply is sent, with its attachment id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_upload_reply_after_a_delete_before_its_commit_is_sent() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-upload-before").await?;
    let other_item = create_item(&h, "first-run-upload-other").await?;
    let other = add_comment(&h, &other_item, "other text").await?;
    let request = upload_request(
        &item,
        "notes.txt",
        "text/plain",
        Some(5),
        Full::new(Bytes::from_static(b"bytes")),
    )?;

    let (held, release) = h.hold_next_upload_admitted();
    let (upload, driven) =
        tokio::join!(h.uds(request), delete_while_held(&h, held, release, &other));
    driven?;
    let upload = upload?;
    let status = upload.status();
    let reply: Value = serde_json::from_slice(&upload.into_body().collect().await?.to_bytes())?;
    assert_eq!(
        status,
        StatusCode::OK,
        "R3b: the upload reply was withheld (error code {})",
        reply["error"]["code"]
    );
    assert!(
        reply["result"]["attachment"]["id"].is_string(),
        "R3b: the reply has no attachment id"
    );
    assert_eq!(
        gate.first_run_withheld_count(),
        0,
        "R3b: a reply was withheld"
    );
    h.finish().await
}

/// A first-run `add_comment` waits in the request guard while its comment
/// is deleted, and then the guard's unread-count read fails. The failed
/// read does not replace the last check: the answer is the read-first
/// `unavailable`, never a store error that a client could retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_reply_after_an_unread_count_failure_and_a_delete_is_read_first() -> TestResult {
    const SECRET: &str = "ghp_U1UnreadFailureSecret01234567";
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-unread-failure").await?;

    let (held, release) = gate.hold_next_guard();
    let driver = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (_, listed) = h
            .rpc(json!({"method":"list_comments","params":{"item":item}}))
            .await?;
        let comment = listed["result"]["items"][0]["id"]
            .as_str()
            .ok_or("the comment did not commit")?
            .to_owned();
        let (status, _) = h
            .rpc(json!({"method":"delete_comment","params":{"comment":comment}}))
            .await?;
        assert_eq!(status, StatusCode::OK, "the delete");
        // Armed last: no other request reads the unread count before the
        // held reply goes on.
        gate.fail_next_unread();
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, driven) = tokio::join!(
        h.rpc(json!({
            "method":"add_comment",
            "params":{"item":item,"body":format!("pasted {SECRET}")}
        })),
        driver
    );
    driven?;
    let (status, reply) = reply?;
    assert_first_run_withheld(status, &reply, SECRET, "U1", &gate);
    h.finish().await
}

/// A first-run `add_comment` whose unread-count read fails in the request
/// guard, with no delete: the change committed, so the reply is sent
/// (without the unread header), not a store error that a client could
/// retry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_reply_after_an_unread_count_failure_is_sent() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    let item = create_item(&h, "first-run-unread-sent").await?;

    let (held, release) = gate.hold_next_guard();
    let driver = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        gate.fail_next_unread();
        let _ = release.send(());
        TestResult::Ok(())
    };
    // A raw request: the reply's headers are checked too.
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/rpc")
        .header("Host", "localhost")
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(serde_json::to_vec(&json!({
            "method":"add_comment",
            "params":{"item":item,"body":"committed"}
        }))?)))?;
    let (response, driven) = tokio::join!(h.uds(request), driver);
    driven?;
    let response = response?;
    let status = response.status();
    let unread_header = response.headers().contains_key("x-board-unread");
    let reply: Value = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
    assert_eq!(
        status,
        StatusCode::OK,
        "U2: the committed reply was not sent (error code {}, retryable {})",
        reply["error"]["code"],
        reply["error"]["retryable"]
    );
    assert!(!unread_header, "U2: the reply has an X-Board-Unread header");
    assert!(
        reply["result"]["comment"]["id"].is_string(),
        "U2: the reply has no comment id"
    );
    assert_eq!(
        gate.first_run_withheld_count(),
        0,
        "U2: a reply was withheld"
    );
    let (_, listed) = h
        .rpc(json!({"method":"list_comments","params":{"item":item}}))
        .await?;
    let count = listed["result"]["items"]
        .as_array()
        .ok_or("missing comments")?
        .len();
    assert_eq!(count, 1, "U2: the comment count");
    h.finish().await
}

/// A token rotation and an agent update answer HTTP 200, and the rotation's new token works.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotation_and_update_reply_shape() -> TestResult {
    let (h, gate) = start_reply_gated(1024).await?;
    // The rotation comes last: it replaces the harness token.
    for request in [
        json!({"method":"update_agent","params":{"display_name":"Unread Failure"}}),
        json!({"method":"rotate_agent_token","params":{}}),
    ] {
        let method = request["method"].clone();
        gate.fail_next_unread();
        let response = h
            .uds(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/rpc")
                    .header("Host", "localhost")
                    .header("Content-Type", "application/json")
                    .body(Full::new(Bytes::from(serde_json::to_vec(&request)?)))?,
            )
            .await?;
        let status = response.status();
        let unread_header = response.headers().contains_key("x-board-unread");
        let reply: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(
            status,
            StatusCode::OK,
            "U3 {method}: the reply is not HTTP 200 (error code {}, retryable {})",
            reply["error"]["code"],
            reply["error"]["retryable"]
        );
        assert!(
            !unread_header,
            "U3 {method}: the reply has an unread header"
        );
        if method == "rotate_agent_token" {
            let rotated = reply["result"]["token"]
                .as_str()
                .ok_or("U3: the reply has no new token")?;
            let (new, _) = h
                .rpc_as(true, Some(rotated), json!({"method":"whoami","params":{}}))
                .await?;
            assert_eq!(new, StatusCode::OK, "U3: the new token does not work");
            let (old, _) = h
                .rpc_as(true, Some(&h.token), json!({"method":"whoami","params":{}}))
                .await?;
            assert_eq!(old, StatusCode::UNAUTHORIZED, "U3: the old token works");
        }
    }
    h.finish().await
}

/// The backoff after a stopped task-wait read never reaches the wait's
/// deadline, also with less than the 50 ms floor left, so one more read
/// always starts before the timeout (#234 review run 1, R1-D01).
#[test]
fn a_task_wait_backoff_never_reaches_its_deadline() {
    use board_http::test_support::{TASK_WAIT_BACKOFF, task_wait_backoff};
    let now = tokio::time::Instant::now();
    for left_ms in [1_u64, 20, 49, 60, 99, 400, 1_000, 3_000] {
        let left = Duration::from_millis(left_ms);
        let backoff = task_wait_backoff(now + left);
        assert!(
            backoff < left,
            "{left_ms} ms left: a {backoff:?} backoff reaches the deadline"
        );
        assert!(backoff <= TASK_WAIT_BACKOFF, "{left_ms} ms left");
    }
}

/// A count that completes after the time left of the request's unread
/// budget takes the timeout path, also when the timer let it through.
#[test]
fn a_late_unread_count_is_a_timeout() {
    use board_http::test_support::unread_count_in_time;
    let left = Duration::from_millis(250);
    assert_eq!(
        unread_count_in_time(7, Duration::from_millis(251), left),
        None,
        "a count after its time left was accepted"
    );
    assert_eq!(
        unread_count_in_time(7, Duration::from_millis(249), left),
        Some(7),
        "a count in time was not accepted"
    );
}

/// The once-a-second summary limit compares full-precision times: two
/// checks 999.2 ms apart are not a second apart, whatever the millisecond
/// digits say.
#[test]
fn the_unread_summary_limit_compares_full_precision() {
    use board_http::test_support::unread_log_due;
    assert!(unread_log_due(u64::MAX, 5), "the first line");
    assert!(
        !unread_log_due(1_000_900_000, 2_000_100_000),
        "a line 999.2 ms after the last one"
    );
    assert!(
        unread_log_due(1_000_900_000, 2_000_900_000),
        "a line a full second after the last one"
    );
}

/// Uploads a file to a comment on a new item. Returns the item and the
/// attachment id.
async fn placeholder_case(h: &Harness, slug: &str) -> TestResult<(String, String)> {
    let item = create_item(h, slug).await?;
    let comment = add_comment(h, &item, "with a file").await?;
    let bytes = Bytes::from_static(b"report bytes");
    let id = upload_to_comment(h, &item, &comment, "report.txt", bytes).await?;
    Ok((item, id))
}

/// A first-run attachment delete whose item is deleted between its commit
/// and its answer answers the placeholder metadata, which holds no
/// removable text: the reply goes out. A reply with the original
/// metadata, held in the request guard while the item is deleted, is
/// withheld.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_delete_releases_the_placeholder_reply_of_an_attachment_delete() -> TestResult {
    for keyed in [false, true] {
        let (h, _gate) = start_reply_gated(1024).await?;
        let (item, id) = placeholder_case(&h, "placeholder").await?;
        let mut remove = json!({"method":"delete_attachment","params":{"attachment":id}});
        if keyed {
            remove["meta"] = json!({"idempotency_key":"placeholder-reply"});
        }
        let (reached, release) = board_daemon::test_support::hold_next_erase_start(&h.board);
        let parent = json!({"method":"delete_item","params":{"item":item}});
        let step = async {
            tokio::time::timeout(Duration::from_secs(10), reached).await??;
            let (status, _) = h.rpc(parent).await?;
            assert_eq!(status, StatusCode::OK, "delete_item failed");
            let _ = release.send(());
            TestResult::Ok(())
        };
        let (reply, step) = tokio::join!(h.rpc(remove), step);
        step?;
        let (status, reply) = reply?;
        assert_eq!(status, StatusCode::OK, "keyed {keyed}: {reply}");
        assert_eq!(reply["result"]["replayed"], false);
        let attachment = &reply["result"]["attachment"];
        assert_eq!(attachment["id"], id.as_str());
        assert_eq!(attachment["name"], "deleted-attachment");
        assert_eq!(attachment["content_type"], "application/octet-stream");
        assert_eq!(attachment["sha256"], "0".repeat(64));
        h.finish().await?;
    }

    let (h, gate) = start_reply_gated(1024).await?;
    let (item, id) = placeholder_case(&h, "original").await?;
    let (held, release) = gate.hold_next_guard();
    let remove = json!({"method":"delete_attachment","params":{"attachment":id}});
    let parent = json!({"method":"delete_item","params":{"item":item}});
    let step = async {
        tokio::time::timeout(Duration::from_secs(10), held).await??;
        let (status, _) = h.rpc(parent).await?;
        assert_eq!(status, StatusCode::OK, "delete_item failed");
        let _ = release.send(());
        TestResult::Ok(())
    };
    let (reply, step) = tokio::join!(h.rpc(remove), step);
    step?;
    let (status, reply) = reply?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{reply}");
    assert_eq!(reply["error"]["details"]["read_first"], true);
    h.finish().await
}

/// Builds a keyed hosted delete of `case` on board `granted`, sent by
/// event-reader as a board admin: a comment, an item, or the board by id
/// or by slug.
async fn hosted_delete_case(h: &Harness, case: &str) -> TestResult<Value> {
    let admin = json!({"method":"set_member_role","params":{"board":"granted","agent":"event-reader","role":"admin"}});
    h.fixture_admin(admin).await?;
    let task = json!({"kind":"task","board":"granted","title":"Hosted delete"});
    let item = h.fixture_rpc("create_item", task).await?["result"]["item"]["id"].clone();
    let (method, params) = match case {
        "comment" => {
            let body = json!({"item":item,"body":"hosted"});
            let added = h.fixture_rpc("add_comment", body).await?;
            (
                "delete_comment",
                json!({"comment":added["result"]["comment"]["id"]}),
            )
        }
        "item" => ("delete_item", json!({"item":item})),
        "board-id" => {
            let board = h
                .fixture_rpc("get_board", json!({"board":"granted"}))
                .await?;
            (
                "delete_board",
                json!({"board":board["result"]["board"]["id"]}),
            )
        }
        _ => ("delete_board", json!({"board":"granted"})),
    };
    let key = format!("hosted-{case}");
    Ok(json!({"method":method,"params":params,"meta":{"idempotency_key":key}}))
}

/// A hosted keyed delete of a comment, an item or a board answers its own
/// result after the erase. A board delete works by id and by slug.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_keyed_delete_answers_its_own_result() -> TestResult {
    for case in ["comment", "item", "board-id", "board-slug"] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let request = hosted_delete_case(&h, case).await?;
        let (status, reply) = h.rpc_as(true, Some(&token), request).await?;
        assert_eq!(status, StatusCode::OK, "{case}: {reply}");
        assert_eq!(reply["result"]["replayed"], false, "{case}");
        h.finish().await?;
    }
    Ok(())
}

/// When the read of its ledger row fails after the commit, a hosted keyed
/// delete answers the read-first `unavailable`: the release keeps it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hosted_delete_keeps_its_read_first_answer_through_the_release() -> TestResult {
    for case in ["comment", "item", "board-slug"] {
        let (h, _gate, token) = start_hosted_guard().await?;
        let request = hosted_delete_case(&h, case).await?;
        board_daemon::test_support::fail_next_ledger_read(&h.board);
        let (status, reply) = h.rpc_as(true, Some(&token), request).await?;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}: {reply}");
        assert_eq!(reply["error"]["retryable"], false, "{case}: {reply}");
        assert_eq!(
            reply["error"]["details"]["read_first"], true,
            "{case}: {reply}"
        );
        h.finish().await?;
    }
    Ok(())
}

/// Hosted placeholder replies. A hosted member deletes an attachment, and
/// its item or comment is deleted between the commit and the answer: the
/// answer is 200 with the placeholder metadata, keyed and unkeyed, also
/// when only the comment is gone and the item stays readable. A member
/// who loses access before the hand-off gets the read-first answer with
/// no attachment metadata. A move of the item to a board the member
/// cannot see is not a grant change: the answer is the placeholder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_placeholder_replies_keep_the_hosted_release() -> TestResult {
    let cases = [
        (false, "item", "none"),
        (true, "item", "none"),
        (false, "comment", "none"),
        (false, "item", "revoke"),
        (false, "comment", "move"),
    ];
    for (keyed, parent, after) in cases {
        let case = format!("keyed {keyed}, {parent}, then {after}");
        let revoke = after == "revoke";
        let (h, gate, token) = start_hosted_guard().await?;
        h.create_fixture_board("elsewhere").await?;
        let admin = json!({"method":"set_member_role","params":{"board":"granted","agent":"event-reader","role":"admin"}});
        h.fixture_admin(admin).await?;
        let task = json!({"kind":"task","board":"granted","title":"Placeholder"});
        let created = h.fixture_rpc("create_item", task).await?;
        let item = created["result"]["item"]["id"]
            .as_str()
            .ok_or("item id")?
            .to_owned();
        let comment = add_comment(&h, &item, "with a file").await?;
        let bytes = Bytes::from_static(b"report bytes");
        let id = upload_to_comment(&h, &item, &comment, "report.txt", bytes).await?;
        let mut remove = json!({"method":"delete_attachment","params":{"attachment":id}});
        if keyed {
            remove["meta"] = json!({"idempotency_key":"hosted-placeholder"});
        }
        let parent_delete = if parent == "item" {
            json!({"method":"delete_item","params":{"item":item}})
        } else {
            json!({"method":"delete_comment","params":{"comment":comment}})
        };
        let (reached, release) = board_daemon::test_support::hold_next_erase_start(&h.board);
        let step = async {
            tokio::time::timeout(Duration::from_secs(10), reached).await??;
            h.fixture_ok(None, parent_delete).await?;
            // Armed after the parent delete, so only the remove's reply is held.
            let guard = (after != "none").then(|| gate.hold_next_guard());
            let _ = release.send(());
            if let Some((held, release_guard)) = guard {
                tokio::time::timeout(Duration::from_secs(10), held).await??;
                if revoke {
                    h.fixture_membership("remove_member", "granted", "event-reader")
                        .await?;
                } else {
                    let to = json!({"item":item,"to_board":"elsewhere"});
                    h.fixture_rpc("move_item_board", to).await?;
                }
                let _ = release_guard.send(());
            }
            TestResult::Ok(())
        };
        let (reply, step) = tokio::join!(h.rpc_as(true, Some(&token), remove), step);
        step?;
        let (status, reply) = reply?;
        if revoke {
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{case}: {reply}");
            assert_eq!(reply["error"]["details"]["read_first"], true, "{case}");
            assert!(reply.get("result").is_none(), "{case}: {reply}");
            assert!(!reply.to_string().contains("report.txt"), "{case}");
        } else {
            assert_eq!(status, StatusCode::OK, "{case}: {reply}");
            let attachment = &reply["result"]["attachment"];
            assert_eq!(attachment["name"], "deleted-attachment", "{case}");
            assert_eq!(attachment["sha256"], "0".repeat(64), "{case}");
            assert!(!reply.to_string().contains("report.txt"), "{case}");
            assert!(!reply.to_string().contains("elsewhere"), "{case}");
        }
        h.finish().await?;
    }
    Ok(())
}
