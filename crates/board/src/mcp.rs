//! `board mcp`: the stdio MCP server (ARCHITECTURE §8.3, ADR 0002).
//!
//! It always acts as one registered agent: it refuses to start without an
//! identity (exit 7) and never sends a tokenless request, so it can never be
//! the local administrator. stdout carries MCP frames only.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use board_client::{Client, ClientError, ConnectOptions, Credential, ReplyUnread, UnreadCount};
use board_client::{ClientEvent, ClientInboxEvent};
use board_core::{Agent, AgentId};
use board_core::BoardRef;
use board_core::limits::{IDEMPOTENCY_KEY_RETENTION_MS, MAX_REQUEST_TIMEOUT_MS};
use board_core::{AgentName, IdempotencyKey, ItemRef};
use board_mcp::{
    Backend, InboxWaitFilter, InboxWaitMatch, LogWatch, McpServer, MissedFlag, StdioEnd,
    TaskCondition, TaskWaitEnd, TaskWaitTarget, Toolsets,
};
use board_protocol::inbox::ListInboxParams;
use board_protocol::rpc::{
    DaemonStatusMethod, DaemonStatusParams, EventBatch, EventsAfterMethod, EventsAfterParams,
    GetItemMethod, GetItemParams, ListInboxMethod, WhoamiMethod, WhoamiParams,
};
use board_protocol::{ApiError, ErrorCode, Manifest, RequestBody};
use futures::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::args::McpClient;
use crate::{identity, inbox, wait};

/// Runs the stdio server until the client disconnects.
pub(crate) async fn serve(
    home: PathBuf,
    agent: Option<AgentName>,
    toolsets: Toolsets,
    request_timeout: Option<std::time::Duration>,
) -> anyhow::Result<u8> {
    let backend = StdioBackend::connect(home, agent, request_timeout).await?;
    // The server future holds rmcp's service state: keep it off the stack.
    let end = Box::pin(McpServer::new(backend, toolsets).serve_stdio()).await?;
    if end == StdioEnd::OutputClosed {
        // The client can no longer read replies. tokio reads stdin with a
        // blocking read that cannot be cancelled, and the runtime's shutdown
        // would wait for it while the client keeps stdin open: exit now.
        std::process::exit(0);
    }
    Ok(0)
}

/// Prints a client configuration that names the identity, never the token.
pub(crate) fn config(
    home: &Path,
    home_given: bool,
    agent: Option<&AgentName>,
    toolsets: Toolsets,
    client: McpClient,
) -> anyhow::Result<u8> {
    let agent = agent.ok_or(identity::MissingIdentity)?;
    let command = std::env::current_exe()
        .context("locate the board executable")?
        .to_string_lossy()
        .into_owned();
    let mut args = vec!["mcp".to_owned()];
    if toolsets != Toolsets::default() {
        args.push("--toolsets".to_owned());
        args.push(toolsets.to_string());
    }
    let mut env = serde_json::Map::new();
    env.insert("BOARD_AGENT".to_owned(), Value::String(agent.to_string()));
    if home_given {
        env.insert(
            "BOARD_HOME".to_owned(),
            Value::String(home.to_string_lossy().into_owned()),
        );
    }
    let text = match client {
        McpClient::ClaudeCode => serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "fleet-board": { "command": command, "args": args, "env": env }
            }
        }))?,
        McpClient::Codex => {
            let quote = |value: &str| serde_json::to_string(value).unwrap_or_default();
            let args: Vec<String> = args.iter().map(|arg| quote(arg)).collect();
            let env: Vec<String> = env
                .iter()
                .map(|(key, value)| {
                    format!("{key} = {}", quote(value.as_str().unwrap_or_default()))
                })
                .collect();
            format!(
                "[mcp_servers.fleet-board]\ncommand = {}\nargs = [{}]\nenv = {{ {} }}",
                quote(&command),
                args.join(", "),
                env.join(", ")
            )
        }
    };
    #[expect(
        clippy::print_stdout,
        reason = "the configuration is the command's output"
    )]
    {
        println!("{text}");
    }
    Ok(0)
}

/// The daemon over the Unix socket, as one agent.
struct StdioBackend {
    home: PathBuf,
    /// The agent whose token file a re-read reads (`BOARD_AGENT_TOKEN`, when
    /// set, still wins in `identity::resolve`).
    agent: AgentName,
    /// The agent this server started as. Every new connection (a reconnect,
    /// a re-read token) must still be this agent, or the call is refused.
    agent_id: AgentId,
    identity_selected: bool,
    request_timeout: Option<std::time::Duration>,
    unread: UnreadCount,
    /// Fixed at startup: it gates the tool arguments and the calls.
    /// `tools/list` also reads the manifest of the connection held now.
    manifest: Manifest,
    state: Mutex<Connection>,
    /// Counts credential changes (a re-read token): an open events stream
    /// is bound to the one it started with.
    credential_epoch: std::sync::atomic::AtomicU64,
}

struct Connection {
    credential: Credential,
    client: Client,
    /// The last call failed in transport; reconnect (and autostart) first.
    stale: bool,
    /// When this connection's credential expires by time (`whoami` at the
    /// connect), if it does (#174 Table S, S5).
    expires_at: Option<board_core::Timestamp>,
}

impl StdioBackend {
    /// Resolves the identity and checks it with `whoami` before serving.
    async fn connect(
        home: PathBuf,
        agent: Option<AgentName>,
        request_timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<Self> {
        let identity_selected = agent.is_some() || std::env::var_os("BOARD_AGENT_TOKEN").is_some();
        let credential = identity::resolve(&home, agent.as_ref()).await?;
        if credential == Credential::LocalAdmin {
            return Err(identity::MissingIdentity.into());
        }
        let unread = UnreadCount::default();
        let mut opts = options(&home, credential.clone(), &unread, request_timeout);
        opts.identity_selected = identity_selected;
        let client = Client::connect(opts).await?;
        identity::verify_selected_identity(&client, agent.as_ref())?;
        let whoami = client.call::<WhoamiMethod>(WhoamiParams {}).await?;
        Ok(Self {
            manifest: client.welcome().manifest.clone(),
            home,
            // Pin the identity startup resolved, also when it was found as the
            // sole credential: a re-read after a rotation must read this
            // agent's token file, never fail on (or switch to) another one
            // registered later.
            agent: agent.unwrap_or(whoami.agent.name),
            agent_id: whoami.agent.id,
            identity_selected,
            request_timeout,
            unread,
            credential_epoch: std::sync::atomic::AtomicU64::new(0),
            state: Mutex::new(Connection {
                credential,
                client,
                stale: false,
                expires_at: whoami.agent.expires_at,
            }),
        })
    }

    /// The current client, reconnecting first after a transport failure.
    async fn client(&self) -> Result<Client, ApiError> {
        let mut state = self.state.lock().await;
        if state.stale {
            let (client, expires_at) =
                match self.connect_pinned(state.credential.clone(), true).await {
                    Ok(connected) => connected,
                    // The token may have rotated while the connection was stale:
                    // use the shared bounded credential re-read (ADR 0002).
                    Err(error)
                        if error.code == ErrorCode::Unauthorized
                            && !is_identity_changed(&error) =>
                    {
                        drop(state);
                        self.refresh_credential(true, None).await?;
                        return Ok(self.state.lock().await.client.clone());
                    }
                    Err(error) => return Err(error),
                };
            state.client = client;
            state.expires_at = expires_at;
            state.stale = false;
        }
        Ok(state.client.clone())
    }

    /// Connects with `credential` and checks with `whoami` that it is still
    /// the agent this server started as: a token file can come to hold
    /// another agent's token (a store reset and a new registration under the
    /// same name, or a write by another process).
    async fn connect_pinned(
        &self,
        credential: Credential,
        autostart: bool,
    ) -> Result<(Client, Option<board_core::Timestamp>), ApiError> {
        let mut options = options(&self.home, credential, &self.unread, self.request_timeout);
        options.identity_selected = self.identity_selected;
        options.autostart = autostart;
        let client = Client::connect(options)
            .await
            .map_err(|error| api_error(&error))?;
        let whoami =
            client
                .call::<WhoamiMethod>(WhoamiParams {})
                .await
                .map_err(|error| match error {
                    // The tool's own request has not gone out yet: not sent.
                    ClientError::Timeout { .. } => api_error(&ClientError::NotSent(
                        std::io::Error::new(std::io::ErrorKind::TimedOut, error.to_string()),
                    )),
                    error => api_error(&error),
                })?;
        check_pinned(&self.agent, self.agent_id, Some(&whoami.agent))?;
        Ok((client, whoami.agent.expires_at))
    }

    /// After `unauthorized`, runs the shared bounded local re-read and
    /// reconnects once. For waits (`reuse_from` is `Some`), reuses a client
    /// another call refreshed for the same pinned agent.
    async fn refresh_credential(
        &self,
        autostart: bool,
        reuse_from: Option<&Credential>,
    ) -> Result<(), ApiError> {
        let mut state = self.state.lock().await;
        if peer_reusable(
            (&self.agent, self.agent_id),
            reuse_from,
            &state.credential,
            state.client.welcome().agent.as_ref(),
        )? {
            return Ok(());
        }
        let credential =
            reread_with(&state.credential, &REREAD_OFFSETS_MS, REREAD_BUDGET, || async {
                let from_file = std::env::var_os("BOARD_AGENT_TOKEN").is_none();
                let cred = identity::resolve(&self.home, Some(&self.agent)).await.ok()?;
                (cred != Credential::LocalAdmin).then_some((cred, from_file))
            })
            .await?;
        let (client, expires_at) = self.connect_pinned(credential.clone(), autostart).await?;
        state.credential = credential;
        self.credential_epoch
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        state.client = client;
        state.expires_at = expires_at;
        state.stale = false;
        Ok(())
    }

    /// Runs a wait until it ends or the daemon it talks to stops. The client
    /// streams would quietly reconnect to a restarted daemon; a wait instead
    /// ends at once with a retryable `unavailable` (ADR 0002: waits end on
    /// daemon shutdown), and the next call reconnects.
    async fn while_daemon_runs<T>(
        &self,
        wait: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let run_file = self.home.join("run").join("daemon.json");
        // Arm the watcher with the daemon running now. A restart while this
        // server was idle leaves the client's connect-time record stale (each
        // request opens a fresh socket connection), so reconnect first.
        let cached = self.client().await?.daemon_info().pid;
        if read_daemon_info(&run_file)
            .await
            .is_some_and(|info| info.pid != cached)
        {
            self.state.lock().await.stale = true;
        }
        let pid = self.client().await?.daemon_info().pid;
        tokio::select! {
            result = wait => result,
            () = daemon_stopped(run_file, pid) => {
                self.state.lock().await.stale = true;
                Err(ApiError::unavailable(
                    "the board daemon stopped during the wait; call again to resume (that starts it)",
                    true,
                ))
            }
        }
    }

    async fn mark_stale(&self, error: &ClientError) {
        if is_transport(error) {
            self.state.lock().await.stale = true;
        }
    }

    /// Runs `call` once, and again after a refreshed credential.
    async fn with_retry<T, F, Fut>(&self, call: F) -> Result<T, ApiError>
    where
        F: Fn(Client) -> Fut + Send + Sync,
        Fut: Future<Output = anyhow::Result<T>> + Send,
        T: Send,
    {
        let client = self.client().await?;
        let first = call(client.clone()).await;
        let error = match first {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        // An unauthorized request was refused before it ran, so a retry with
        // a refreshed token cannot apply a change twice.
        if is_unauthorized(&error) {
            self.refresh_credential(true, Some(client.credential()))
                .await?;
            return match call(self.client().await?).await {
                Ok(value) => Ok(value),
                Err(error) => Err(self.fail(error).await),
            };
        }
        Err(self.fail(error).await)
    }

    async fn fail(&self, error: anyhow::Error) -> ApiError {
        if let Some(client) = error.downcast_ref::<ClientError>() {
            self.mark_stale(client).await;
        }
        anyhow_api_error(&error)
    }
}

impl Backend for StdioBackend {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// The manifest of the installed client, read from the connection state:
    /// it changes only when a reconnect installs a new client, and reading it
    /// never connects.
    async fn current_manifest(&self) -> Manifest {
        self.state.lock().await.client.welcome().manifest.clone()
    }

    async fn call(
        &self,
        body: RequestBody,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<Value, ApiError> {
        let started = SystemTime::now();
        let client = self.client().await?;
        let (first, _) = call_body(&client, body.clone(), idempotency_key.clone()).await;
        let error = match first {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        let method = body.name();
        let change = Change::of(&body, idempotency_key.as_ref());
        // An unauthorized request was refused before it ran. A daemon that is
        // gone (stopped, restarted) is retried after reconnecting, which
        // autostarts it, when a retry cannot apply a change twice: a read, or
        // a change carrying an idempotency key the daemon replays (also after
        // a stalled reply: `BOARD_REQUEST_TIMEOUT` is capped well inside the
        // key retention, `args::parse_request_timeout`), or a change that was
        // not sent.
        let retry = if matches!(error, ClientError::Unauthorized) {
            self.refresh_credential(true, None).await?;
            true
        } else if is_transport(&error) {
            self.mark_stale(&error).await;
            change != Change::Unkeyed || matches!(error, ClientError::NotSent(_))
        } else {
            change == Change::Keyed && matches!(error, ClientError::Timeout { .. })
        };
        if !retry {
            return Err(call_error(&error, method, change));
        }
        // The first attempt may have applied the change. Only a reply from
        // the daemon resolves that; a failed reconnect or a second attempt
        // that is not sent keeps the outcome unknown.
        let unknown = change != Change::Read && may_have_applied(&error);
        let client = match self.client().await {
            Ok(client) => client,
            Err(_) if unknown => return Err(lost_change(method)),
            Err(error) => return Err(error),
        };
        // A retry must reach the daemon before it prunes the first attempt's key.
        if unknown
            && let Some(expired) = past_retry_window(&error, method, started, SystemTime::now())
        {
            return Err(expired);
        }
        let (second, posted) = call_body(&client, body, idempotency_key).await;
        match second {
            Ok(value) => Ok(value),
            Err(error) => {
                self.mark_stale(&error).await;
                // Only a keyed change is retried after it may have applied,
                // and only a success or a replay resolves that. An error code
                // does not tell whether the daemon refused the retry before it
                // ran or after a replay (a 401 after a revoked replay, a 409
                // for a reused key or a failed precondition), so an error
                // reply keeps the outcome unknown, with its own class. A
                // failure before the retry's request (its welcome, a 401
                // there, its feature check) is no reply to the change.
                Err(if !unknown || may_have_applied(&error) {
                    call_error(&error, method, change)
                } else if posted && is_reply(&error) {
                    unknown_after_reply(&error, method)
                } else {
                    lost_change(method)
                })
            }
        }
    }

    /// The current connection only: a reconnect would start a stopped daemon
    /// again behind `board daemon stop` (an Events poll runs on the client's
    /// timer, with no action by the agent).
    async fn background_call(&self, body: RequestBody) -> Result<Value, ApiError> {
        let down = || {
            ApiError::unavailable(
                "the board daemon is not running; a tool call starts it",
                true,
            )
        };
        let client = {
            let state = self.state.lock().await;
            if state.stale {
                return Err(down());
            }
            state.client.clone()
        };
        let method = body.name();
        match client.call_body(body.clone(), None).await {
            Ok(value) => Ok(value),
            // A rotated token: re-read it once, as a call does, but never
            // start a daemon that stopped in the meantime.
            Err(ClientError::Unauthorized) => {
                self.refresh_credential(false, None).await?;
                let client = self.state.lock().await.client.clone();
                client
                    .call_body(body, None)
                    .await
                    .map_err(|error| call_error(&error, method, Change::Read))
            }
            Err(error) if is_transport(&error) => {
                self.mark_stale(&error).await;
                Err(down())
            }
            Err(error) => Err(call_error(&error, method, Change::Read)),
        }
    }

    /// A read of an open stream: the current connection only (as
    /// `background_call`) and never a credential re-read, so a revoked
    /// token ends the stream (#174 review run 2, R2-D04). The epoch check and
    /// the client clone hold the state lock, under which every credential
    /// change sets the client and the epoch together, so a stream never
    /// reads with a replacement credential (R3-D02).
    async fn bound_call(&self, body: RequestBody, epoch: u64) -> Result<Value, ApiError> {
        let client = {
            let state = self.state.lock().await;
            if self.credential_epoch() != epoch {
                return Err(ApiError::unauthorized(
                    "the agent credential changed during the stream",
                ));
            }
            if state.stale {
                return Err(ApiError::unavailable(
                    "the board daemon is not running; a tool call starts it",
                    true,
                ));
            }
            state.client.clone()
        };
        let method = body.name();
        client.call_body(body, None).await.map_err(|error| {
            if is_transport(&error) {
                ApiError::unavailable("the board daemon connection is down", true)
            } else {
                call_error(&error, method, Change::Read)
            }
        })
    }

    fn credential_epoch(&self) -> u64 {
        self.credential_epoch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn unread_count(&self) -> impl Future<Output = Option<u64>> + Send {
        std::future::ready(self.unread.latest())
    }

    /// The count of the call's own replies, not the shared observer: a
    /// reply to a concurrent call can change that between this call's reply
    /// and the read (#221 review run 3, R3-D02). A call that got no reply
    /// (refused before it sent a request) shows the latest count, as before.
    async fn counted<T: Send>(&self, call: impl Future<Output = T> + Send) -> (T, Option<u64>) {
        let (output, reply) = board_client::with_reply_unread(call).await;
        let unread = match reply {
            ReplyUnread::Count(count) => Some(count),
            ReplyUnread::Unknown => None,
            ReplyUnread::NoReply => self.unread.latest(),
        };
        (output, unread)
    }

    /// One cheap call whose response carries the current unread header. It
    /// never reconnects: after a wait that a daemon stop ended, reconnecting
    /// would start the daemon again behind `board daemon stop`.
    async fn refresh_unread(&self) {
        let client = {
            let state = self.state.lock().await;
            if state.stale {
                return;
            }
            state.client.clone()
        };
        let _ = client.inbox_counts().await;
    }

    async fn inbox_wait(&self, filter: InboxWaitFilter) -> Result<InboxWaitMatch, ApiError> {
        self.while_daemon_runs(Box::pin(self.with_retry(|client| {
            let filter = filter.clone();
            async move {
                let filters = inbox::resolve_wait_filters(
                    &client,
                    filter.topic,
                    filter.board,
                    filter.from,
                    filter.about,
                )
                .await?;
                let found = inbox::find_match(&client, &filters, filter.after).await?;
                Ok(InboxWaitMatch {
                    message: found.message,
                    cursor: found.cursor,
                })
            }
        })))
        .await
    }

    async fn task_wait(
        &self,
        target: TaskWaitTarget,
        missed: MissedFlag,
    ) -> Result<TaskWaitEnd, ApiError> {
        // A watch round after an earlier one (a credential retry, or a
        // resume after the task left a deleted board) takes a new snapshot
        // and skips the events in between, so a timeout says so.
        let watching = std::sync::atomic::AtomicBool::new(false);
        let watching = &watching;
        self.while_daemon_runs(Box::pin(self.with_retry(|client| {
            let target = target.clone();
            let missed = missed.clone();
            async move {
                let condition = match target.condition {
                    TaskCondition::Status(status) => wait::Condition::Status(status),
                    TaskCondition::Category(category) => wait::Condition::Category(category),
                };
                // Follow the task by its stable id: a reference such as
                // `web#3` stops naming it once it moves to another board.
                let id = client
                    .call::<GetItemMethod>(GetItemParams { item: target.item })
                    .await?
                    .item
                    .card
                    .id;
                let (client, condition, missed) = (&client, &condition, &missed);
                let end = follow_task(
                    move || async move {
                        if watching.swap(true, std::sync::atomic::Ordering::AcqRel) {
                            missed.set();
                        }
                        wait::watch(client, ItemRef::Id(id), condition, missed).await?;
                        Ok(client
                            .call::<GetItemMethod>(GetItemParams {
                                item: ItemRef::Id(id),
                            })
                            .await?)
                    },
                    move || async move {
                        client
                            .call::<GetItemMethod>(GetItemParams {
                                item: ItemRef::Id(id),
                            })
                            .await
                            .map(drop)
                    },
                )
                .await?;
                Ok(match end {
                    Followed::Matched(info) => TaskWaitEnd::Matched {
                        cursor: info.cursor,
                        item: serde_json::to_value(&info)?,
                    },
                    Followed::Deleted => TaskWaitEnd::Deleted,
                })
            }
        })))
        .await
    }

    /// The daemon this server talks to stopped (or the connection is down):
    /// a shutdown for every poll and stream, which end with their final
    /// result, not as transient errors. It never reconnects.
    async fn ended(&self) -> ApiError {
        let shutdown = || ApiError::unavailable("the board daemon stopped", true);
        let (client, expires_at) = {
            let state = self.state.lock().await;
            if state.stale {
                return shutdown();
            }
            (state.client.clone(), state.expires_at)
        };
        let run_file = self.home.join("run").join("daemon.json");
        let pid = running_pid(&run_file, &client).await;
        tokio::select! {
            () = daemon_stopped(run_file, pid) => {
                self.state.lock().await.stale = true;
                shutdown()
            }
            // The credential's expiry, read once at the connect: the
            // stream ends at that time, without waiting for the daemon's
            // sweep (#174 Table S, S5).
            () = wait_expiry(expires_at) => {
                ApiError::unauthorized("the agent credential expired during the stream")
            }
        }
    }

    /// A revocation of this connection's token, while a stream runs (also
    /// while it sends a page): the daemon ends the inbox stream of a revoked
    /// token (#174 review run 3, R3-D02). It follows the inbox from its
    /// head on ONE connection ([`Client::inbox_events_once`]), so it reads
    /// no message text and never reconnects (#174 r4, R4-D01). It fails
    /// closed (#174 gate, item 3): when that connection ends for any reason
    /// (an end of the body, a transport error, a reset), or the head read
    /// fails, the stream ends. A bounded `whoami` read then says why (asked
    /// again while it answers a retryable `unavailable`, as during a
    /// credential change that is not confirmed yet): a
    /// 401 ends it as `unauthorized`; anything else (also no answer within
    /// [`WATCH_CLASSIFY_DEADLINE`]) as a retryable `unavailable`, and the
    /// client reconnects with its cursor. It never starts a daemon.
    async fn revoked(&self, closed: tokio::sync::watch::Sender<bool>) -> ApiError {
        let revoked = || ApiError::unauthorized("the agent token was revoked during the stream");
        let blind = || {
            ApiError::unavailable(
                "the stream cannot watch its credential; reconnect with the cursor",
                true,
            )
        };
        let client = {
            let state = self.state.lock().await;
            if state.stale {
                return blind();
            }
            state.client.clone()
        };
        let head = client
            .call::<ListInboxMethod>(ListInboxParams {
                unread_only: false,
                topic: None,
                board: None,
                sender: None,
                limit: Some(1),
                after: None,
            })
            .await;
        let head = match head {
            Ok(page) => page.cursor,
            Err(ClientError::Unauthorized) => return revoked(),
            Err(_) => return blind(),
        };
        let stream = client.inbox_events_once(Some(head));
        futures::pin_mut!(stream);
        while let Some(next) = stream.next().await {
            match next {
                Ok(_) => {}
                Err(ClientError::Unauthorized) => return revoked(),
                // The stream ends on any other error.
                Err(_) => break,
            }
        }
        // The one connection ended: a revoked token, or a lost connection.
        // The stream sends nothing more from here on (#174 re-check 3, D01);
        // the read below only says how it ends.
        closed.send_replace(true);
        let classify = tokio::time::timeout(WATCH_CLASSIFY_DEADLINE, async {
            loop {
                match client.call::<WhoamiMethod>(WhoamiParams {}).await {
                    // A credential change still in progress (the daemon
                    // confirms a revocation only after its commit): ask again.
                    Err(ClientError::Api(error))
                        if error.code == ErrorCode::Unavailable && error.retryable =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    answer => return answer,
                }
            }
        })
        .await;
        match classify {
            Ok(Err(ClientError::Unauthorized)) => revoked(),
            _ => blind(),
        }
    }

    /// The current connection only, as [`Backend::background_call`]: a
    /// stream follows the log on the client's timer, so it never starts a
    /// stopped daemon. A daemon that stops ends the wait at once.
    async fn log_moved(&self, watch: LogWatch) -> Result<(), ApiError> {
        let down = || {
            ApiError::unavailable(
                "the board daemon is not running; a tool call starts it",
                true,
            )
        };
        let client = {
            let state = self.state.lock().await;
            if state.stale {
                return Err(down());
            }
            state.client.clone()
        };
        let run_file = self.home.join("run").join("daemon.json");
        let pid = running_pid(&run_file, &client).await;
        let moved = async {
            // The first durable item after the cursor, or a reset; presence
            // frames are not log entries.
            match watch {
                LogWatch::Board {
                    after,
                    boards,
                    item,
                } => {
                    // No long replay outside the query budget (#174 review
                    // run 2, R2-D02): note the head, then one budgeted read
                    // from the cursor (it covers everything up to now), then
                    // follow from the head (its replay is only the events
                    // since the head was read).
                    let head = client
                        .call::<DaemonStatusMethod>(DaemonStatusParams {})
                        .await
                        .map_err(|error| api_error(&error))?
                        .cursor;
                    let refs: Vec<BoardRef> = boards.iter().copied().map(BoardRef::Id).collect();
                    let waiting = client
                        .call::<EventsAfterMethod>(EventsAfterParams {
                            after,
                            boards: refs.clone(),
                            item: item.map(ItemRef::Id),
                            limit: Some(1),
                            budgeted: true,
                        })
                        .await;
                    match waiting {
                        Ok(batch) if !board_page_moved(&batch, after) => {}
                        // An entry waits, or the page read reports the gap
                        // or the budget stop (the daemon logs the stop).
                        Ok(_) => return Ok(()),
                        Err(ClientError::Api(error))
                            if matches!(
                                error.code,
                                ErrorCode::SnapshotRequired | ErrorCode::Unavailable
                            ) =>
                        {
                            return Ok(());
                        }
                        Err(error) => return Err(api_error(&error)),
                    }
                    let stream = client.events(refs, item.map(ItemRef::Id), Some(head));
                    futures::pin_mut!(stream);
                    while let Some(next) = stream.next().await {
                        match next.map_err(|error| api_error(&error))? {
                            ClientEvent::Event(_) | ClientEvent::Reset { .. } => return Ok(()),
                            ClientEvent::Presence(_) | ClientEvent::PresenceResync => {}
                        }
                    }
                }
                LogWatch::Inbox { after } => {
                    let stream = client.inbox_events(Some(after));
                    futures::pin_mut!(stream);
                    while let Some(next) = stream.next().await {
                        match next.map_err(|error| api_error(&error))? {
                            ClientInboxEvent::Event(_)
                            | ClientInboxEvent::Reset { .. }
                            | ClientInboxEvent::Snapshot(_) => return Ok(()),
                            ClientInboxEvent::Presence(_) | ClientInboxEvent::PresenceResync => {}
                        }
                    }
                }
            }
            Err(ApiError::unavailable("the event stream ended", true))
        };
        tokio::select! {
            result = moved => result,
            () = daemon_stopped(run_file, pid) => {
                self.state.lock().await.stale = true;
                Err(down())
            }
        }
    }
}

/// How [`follow_task`] ended.
enum Followed<T> {
    /// A watch round matched; `T` is the task as read after the match.
    Matched(T),
    /// The confirming read found no task.
    Deleted,
}

/// Runs watch rounds on a task, followed by its stable id, until one
/// matches. A round that ends in `not_found` or [`wait::TaskDeleted`] may
/// mean the task is gone, or only that a read on a board it left failed (the
/// task moved, then its old board was deleted). `confirm` reads the task by
/// id to tell them apart: it is `Deleted` only when that read finds no task,
/// and the watch resumes while the task exists, at most
/// [`MAX_WAIT_RESUMES`] times. A failed confirming read is reported as it
/// is, never as an unconfirmed deletion.
async fn follow_task<T, W, WatchFut, C, ConfirmFut>(
    mut watch: W,
    mut confirm: C,
) -> anyhow::Result<Followed<T>>
where
    W: FnMut() -> WatchFut,
    WatchFut: Future<Output = anyhow::Result<T>>,
    C: FnMut() -> ConfirmFut,
    ConfirmFut: Future<Output = Result<(), ClientError>>,
{
    let mut resumes = 0;
    loop {
        let error = match watch().await {
            Ok(matched) => return Ok(Followed::Matched(matched)),
            Err(error) => error,
        };
        if error.downcast_ref::<wait::TaskDeleted>().is_none() && !is_not_found(&error) {
            return Err(error);
        }
        match confirm().await {
            Err(ClientError::Api(gone)) if gone.code == ErrorCode::NotFound => {
                return Ok(Followed::Deleted);
            }
            Ok(()) if resumes < MAX_WAIT_RESUMES => resumes += 1,
            // The task exists but kept leaving the boards the watch followed:
            // never report it as deleted.
            Ok(()) => {
                return Err(ApiError::unavailable(
                    "the task moved between boards several times during the wait; call again to resume",
                    true,
                )
                .into());
            }
            Err(other) => return Err(other.into()),
        }
    }
}

fn board_page_moved(batch: &EventBatch, after: board_core::Cursor) -> bool {
    !batch.events.is_empty()
        || batch.has_more == Some(true)
        || batch.snapshot_required == Some(true)
        || batch.cursor != after
}

fn options(
    home: &Path,
    credential: Credential,
    unread: &UnreadCount,
    request_timeout: Option<std::time::Duration>,
) -> ConnectOptions {
    let mut options = ConnectOptions {
        credential,
        unread: unread.clone(),
        surface: Some(board_core::Surface::Mcp),
        client_session: identity::env_client_session(),
        in_session: identity::in_agent_session(),
        ..ConnectOptions::new(home.to_path_buf())
    };
    if let Some(timeout) = request_timeout {
        options.request_timeout = timeout;
    }
    options
}

/// Resolves once the daemon with `pid` is gone: its discovery file is
/// missing (a clean stop removes it) or names another daemon, or its socket
/// refuses connections (a killed daemon leaves both files behind).
async fn daemon_stopped(run_file: PathBuf, pid: u32) {
    loop {
        tokio::time::sleep(DAEMON_CHECK_INTERVAL).await;
        let Some(info) = read_daemon_info(&run_file)
            .await
            .filter(|info| info.pid == pid)
        else {
            return;
        };
        // Accepting is enough: the probe connection closes at once.
        if tokio::net::UnixStream::connect(&info.socket).await.is_err() {
            return;
        }
    }
}

/// Ends when a credential that expires at `expires_at` has expired (the
/// daemon's test: active while `expires_at > now`); never without one.
async fn wait_expiry(expires_at: Option<board_core::Timestamp>) {
    let Some(at) = expires_at else {
        return std::future::pending().await;
    };
    while board_core::Timestamp::now().millis() < at.millis() {
        let left = at
            .millis()
            .saturating_sub(board_core::Timestamp::now().millis());
        let left = u64::try_from(left).unwrap_or(0).max(1);
        tokio::time::sleep(std::time::Duration::from_millis(left)).await;
    }
}

/// The pid of the daemon that runs now (its run file), or, with no run
/// file, the one `client` connected to. A daemon restarted while this
/// server was idle is the one to watch: each request opens a fresh socket
/// connection, so reads reach it (#174 review run 1, R1-D01).
async fn running_pid(run_file: &Path, client: &Client) -> u32 {
    read_daemon_info(run_file)
        .await
        .map_or(client.daemon_info().pid, |info| info.pid)
}

/// The discovery record of the daemon that runs now, if any.
async fn read_daemon_info(run_file: &Path) -> Option<board_protocol::DaemonInfo> {
    let bytes = tokio::fs::read(run_file).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// How often a wait checks that its daemon is still the running one.
const DAEMON_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

/// The daemon could not be reached (stopped, restarting, socket gone).
fn is_transport(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Io(_)
            | ClientError::NotSent(_)
            | ClientError::ResponseLost { .. }
            | ClientError::NotRunning
            | ClientError::Spawn(_)
    )
}

/// How often a task wait resumes after a `not_found` read while the task
/// still exists, before it reports the error.
const MAX_WAIT_RESUMES: u32 = 3;

/// A daemon `not_found`, however the client reports it.
fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ApiError>()
        .is_some_and(|api| api.code == ErrorCode::NotFound)
        || matches!(
            error.downcast_ref::<ClientError>(),
            Some(ClientError::Api(api)) if api.code == ErrorCode::NotFound
        )
}

fn is_unauthorized(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Unauthorized)
    )
}

/// What a tool call does, for its retry and its error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    /// A read: a retry cannot apply anything.
    Read,
    /// A change with an `idempotency_key`: the daemon replays a retry.
    Keyed,
    /// A change without a key: a retry after it was sent could apply it twice.
    Unkeyed,
}

impl Change {
    fn of(body: &RequestBody, key: Option<&IdempotencyKey>) -> Self {
        match (body.mutates(), key) {
            (false, _) => Self::Read,
            (true, Some(_)) => Self::Keyed,
            (true, None) => Self::Unkeyed,
        }
    }
}

/// The transport took the request, then failed: the daemon may have applied
/// it. A raw `Io` has no known stage, so it takes the safe side. `NotSent`
/// and a refused or missing daemon never carried it.
fn may_have_applied(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Io(_) | ClientError::ResponseLost { .. } | ClientError::Timeout { .. }
    )
}

/// The daemon answered the request (with an error).
fn is_reply(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Api(_) | ClientError::Unauthorized | ClientError::Forbidden
    )
}

/// The error for a failed call. A change whose request the transport took
/// (the connection broke after it, or the call timed out) has an unknown
/// outcome: without an `idempotency_key` it is not retryable; with one, a
/// retry with the same key replays it. A failure before the request was
/// taken (`NotSent`, a refused connect) never carried it: retryable.
fn call_error(error: &ClientError, method: &str, change: Change) -> ApiError {
    if !may_have_applied(error) {
        return api_error(error);
    }
    match (change, error) {
        (Change::Unkeyed, _) => board_mcp::unknown_outcome(method),
        // The timeout error includes recovery guidance.
        (Change::Keyed, ClientError::Timeout { .. }) | (Change::Read, _) => api_error(error),
        (Change::Keyed, _) => lost_change(method),
    }
}

/// The longest the revocation watch waits for its one `whoami` read after
/// its inbox connection ends ([`StdioBackend::revoked`]).
const WATCH_CLASSIFY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long after a change's first attempt `board mcp` may still retry it:
/// the key retention less a margin of the longest request timeout
/// ([`MAX_REQUEST_TIMEOUT_MS`]), which the retry itself can take. So the
/// retry reaches the daemon before it prunes the key, and never applies a
/// change twice.
const RETRY_WINDOW: std::time::Duration = std::time::Duration::from_millis(
    IDEMPOTENCY_KEY_RETENTION_MS.unsigned_abs() - MAX_REQUEST_TIMEOUT_MS,
);

/// The wall clock, as the store prunes keys by it. A clock set back counts
/// as no time: the store sees the key as younger too.
fn in_retry_window(started: SystemTime, now: SystemTime) -> bool {
    now.duration_since(started).unwrap_or_default() < RETRY_WINDOW
}

/// The error for a keyed change that may have applied, when a retry at
/// `now` could reach the daemon after it prunes the key; `None` inside the
/// retry window.
fn past_retry_window(
    error: &ClientError,
    method: &str,
    started: SystemTime,
    now: SystemTime,
) -> Option<ApiError> {
    (!in_retry_window(started, now)).then(|| {
        let mut expired = call_error(error, method, Change::Keyed);
        expired.retryable = false;
        expired.message = "the change may have applied, and its idempotency_key may have expired, so a retry with it could apply the change twice. Do not retry with the same key: check the state first (read the item or the inbox), and send the change again only if it did not apply.".into();
        expired
    })
}

/// An error reply to the retry of a keyed change that may have applied: the
/// reply's code, message and class, with the outcome kept unknown.
fn unknown_after_reply(error: &ClientError, method: &str) -> ApiError {
    let mut reply = api_error(error);
    // MCP shows these codes as JSON-RPC errors, which drop the details.
    if matches!(
        reply.code,
        ErrorCode::Internal | ErrorCode::Unsupported | ErrorCode::Unknown
    ) {
        reply.code = ErrorCode::Unavailable;
    }
    let mut details = match reply.details.take() {
        Some(Value::Object(details)) => details,
        _ => serde_json::Map::new(),
    };
    details.insert("outcome".to_owned(), json!("unknown"));
    details.insert("method".to_owned(), json!(method));
    reply.details = Some(Value::Object(details));
    reply.message = format!(
        "{} The first write may have committed. Read the current state first. If you retry after you address the error, use the original key and arguments.",
        reply.message
    );
    reply
}

/// A keyed change that may have applied, and whose retry got no reply.
fn lost_change(method: &str) -> ApiError {
    ApiError::with_details(
        ErrorCode::Unavailable,
        "The write may have committed. Read the current state first. If you retry, use the original key and arguments.",
        Some(json!({ "outcome": "unknown", "method": method })),
        true,
    )
}

/// Sends the request with any required feature checked on its own connection.
/// The startup manifest gates the tool arguments, but each request
/// opens a new socket, and an older daemon that replaced the running one would
/// ignore the field and report success. So such a request reads the welcome on
/// the connection that then carries it. Every other request keeps its one
/// round trip. The flag is false when a checked request failed before it was
/// built (its welcome or feature check): that error is no reply to the request.
async fn call_body(
    client: &Client,
    body: RequestBody,
    idempotency_key: Option<IdempotencyKey>,
) -> (Result<Value, ClientError>, bool) {
    let Some((feature, argument)) = needed_feature(&body) else {
        return (client.call_body(body, idempotency_key).await, true);
    };
    let mut checked = false;
    let result = client
        .call_body_checked(body, idempotency_key, |manifest| {
            feature_supported(manifest, feature, argument).map_err(ClientError::from)?;
            checked = true;
            Ok(())
        })
        .await;
    (result, checked)
}

/// The daemon feature that `body` needs on its own connection, and the tool
/// argument that needs it.
fn needed_feature(body: &RequestBody) -> Option<(&'static str, &'static str)> {
    match body {
        RequestBody::SendMessage(params) if params.urgent => Some((
            board_protocol::feature::DELIVERY_URGENCY,
            "argument `urgent` for board_inbox_send",
        )),
        RequestBody::UpdateAgent(params) if params.delivery_prefs.is_some() => Some((
            board_protocol::feature::DELIVERY_LANES,
            "argument `delivery_prefs` for board_agent_update",
        )),
        RequestBody::AddComment(params) if params.if_version.is_some() => Some((
            board_protocol::feature::COMMENT_IF_VERSION,
            "argument `if_version` for board_comment_add",
        )),
        RequestBody::ClearWaiting(params) if params.wait.is_some() => Some((
            board_protocol::feature::WAIT_IDENTITY,
            "argument `wait` for board_item_clear_waiting",
        )),
        RequestBody::CreateBoard(params) if params.icon.is_some() || params.color.is_some() => {
            Some((
                board_protocol::feature::BOARD_APPEARANCE,
                "the `icon` or `color` argument for board_create",
            ))
        }
        RequestBody::UpdateBoard(params) if params.icon.is_some() || params.color.is_some() => {
            Some((
                board_protocol::feature::BOARD_APPEARANCE,
                "the `icon` or `color` argument for board_update",
            ))
        }
        _ => None,
    }
}

/// `unsupported` from a daemon that does not announce `feature`.
fn feature_supported(manifest: &Manifest, feature: &str, argument: &str) -> Result<(), ApiError> {
    if manifest.has_feature(feature) {
        Ok(())
    } else {
        Err(ApiError::unsupported(format!(
            "{argument} needs the daemon feature `{feature}`"
        )))
    }
}

const REREAD_OFFSETS_MS: [u64; 3] = [10, 30, 80];
const REREAD_BUDGET: Duration = Duration::from_millis(100);

fn check_pinned(name: &AgentName, id: AgentId, agent: Option<&Agent>) -> Result<(), ApiError> {
    agent
        .is_some_and(|a| a.id == id && a.name == *name)
        .then_some(())
        .ok_or_else(|| identity_changed(name))
}

fn peer_reusable(
    (name, id): (&AgentName, AgentId),
    reuse_from: Option<&Credential>,
    current: &Credential,
    agent: Option<&Agent>,
) -> Result<bool, ApiError> {
    if reuse_from.is_some_and(|f| current != f) && *current != Credential::LocalAdmin {
        check_pinned(name, id, agent)?;
        return Ok(true);
    }
    Ok(false)
}

async fn reread_with<RF: Future<Output = Option<(Credential, bool)>>>(
    current: &Credential,
    offsets_ms: &[u64],
    budget: Duration,
    mut resolve: impl FnMut() -> RF,
) -> Result<Credential, ApiError> {
    let start = tokio::time::Instant::now();
    let deadline = start + budget;
    for attempt in 0..=offsets_ms.len() {
        match resolve().await {
            Some((fresh, _)) if fresh != *current => return Ok(fresh),
            Some((_, true)) => {}
            _ => return Err(api_error(&ClientError::Unauthorized)),
        }
        let now = tokio::time::Instant::now();
        let Some(&ms) = offsets_ms.get(attempt).filter(|_| now < deadline) else {
            break;
        };
        let wait = (start + Duration::from_millis(ms))
            .min(deadline)
            .saturating_duration_since(now);
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }
    let mut err = api_error(&ClientError::Unauthorized);
    err.message
        .push_str(". Run the command again when the token was just changed.");
    Err(err)
}

/// Marks the refusal of a credential that authenticates another agent.
const IDENTITY_CHANGED: &str = "identity_changed";

fn identity_changed(agent: &AgentName) -> ApiError {
    ApiError::with_details(
        ErrorCode::Unauthorized,
        format!(
            "the credential file of {agent} now authenticates a different agent; refusing to act as another agent. Restart board mcp with the intended identity."
        ),
        Some(json!({ "reason": IDENTITY_CHANGED })),
        false,
    )
}

fn is_identity_changed(error: &ApiError) -> bool {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .is_some_and(|reason| reason == IDENTITY_CHANGED)
}

fn api_error(error: &ClientError) -> ApiError {
    match error {
        ClientError::Api(api) => api.clone(),
        ClientError::Unauthorized if identity::in_agent_session() => ApiError::unauthorized(
            "only a registered agent with a valid token may act; ask your lead",
        ),
        ClientError::Unauthorized => ApiError::unauthorized(
            "the agent token is no longer valid (rotated, disabled or expired); restart board mcp with a current identity",
        ),
        ClientError::Forbidden => ApiError::new(
            ErrorCode::Forbidden,
            "this operation needs a permission this agent does not have",
        ),
        ClientError::Unsupported(message) => ApiError::new(ErrorCode::Unsupported, message.clone()),
        ClientError::Timeout { method, .. } => ApiError::with_details(
            ErrorCode::Timeout,
            "The request timed out. Its outcome is unknown. Read the current state first. If you retry a keyed write, use the original key and arguments.",
            Some(json!({ "outcome": "unknown", "method": method })),
            true,
        ),
        ClientError::NotRunning
        | ClientError::Spawn(_)
        | ClientError::Io(_)
        | ClientError::NotSent(_)
        | ClientError::ResponseLost { .. } => {
            ApiError::unavailable(format!("the board daemon is unavailable: {error}"), true)
        }
        ClientError::Protocol(message) => {
            ApiError::unavailable(format!("protocol error: {message}"), false)
        }
    }
}

fn anyhow_api_error(error: &anyhow::Error) -> ApiError {
    if let Some(api) = error.downcast_ref::<ApiError>() {
        return api.clone();
    }
    if let Some(client) = error.downcast_ref::<ClientError>() {
        return api_error(client);
    }
    if error.downcast_ref::<board_core::CoreError>().is_some() {
        return ApiError::invalid_request(format!("{error:#}"));
    }
    ApiError::unavailable(format!("{error:#}"), true)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    use board_client::{ClientError, Credential};
    use board_core::limits::{IDEMPOTENCY_KEY_RETENTION_MS, MAX_REQUEST_TIMEOUT_MS};
    use board_core::{Agent, AgentId, AgentKind, AgentName, AgentState, DeliveryPrefs, Timestamp};
    use board_protocol::ErrorCode;

    use super::{
        Change, Followed, MAX_WAIT_RESUMES, REREAD_BUDGET, REREAD_OFFSETS_MS, RETRY_WINDOW,
        call_error, check_pinned, follow_task, in_retry_window, is_identity_changed,
        past_retry_window, peer_reusable, reread_with, unknown_after_reply,
    };
    use crate::wait::TaskDeleted;

    fn test_agent(name: &str, id: AgentId) -> Agent {
        Agent {
            id,
            parent: None,
            expires_at: None,
            name: AgentName::parse(name).unwrap(),
            kind: AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            delivery_channels: Vec::new(),
            state: AgentState::Active,
            created_at: Timestamp(1),
            last_seen_at: None,
            delivery: None,
            delivery_prefs: DeliveryPrefs::default(),
        }
    }

    const ZERO_OFFSETS: [u64; 3] = [0, 0, 0];
    const HINT: &str = "Run the command again when the token was just changed.";

    fn lost() -> ClientError {
        ClientError::ResponseLost {
            method: "add_comment",
            retryable: true,
            source: io::Error::other("connection closed before message completed"),
        }
    }

    #[test]
    fn filtered_board_pages_wake_stdio() {
        let after = board_core::Cursor::start(board_core::StoreId::new());
        let mut batch = board_protocol::rpc::EventBatch {
            events: Vec::new(),
            cursor: after,
            has_more: None,
            snapshot_required: None,
        };
        assert!(!super::board_page_moved(&batch, after));
        batch.has_more = Some(true);
        assert!(super::board_page_moved(&batch, after));
        batch.has_more = Some(false);
        batch.cursor.seq = board_core::Seq(1);
        assert!(super::board_page_moved(&batch, after));
        batch.cursor = after;
        batch.snapshot_required = Some(true);
        assert!(super::board_page_moved(&batch, after));
    }

    fn timeout() -> ClientError {
        ClientError::Timeout {
            method: "add_comment",
            retryable: true,
            timeout: Duration::from_secs(30),
            log: "boardd.log".into(),
        }
    }

    /// A change whose request the transport took may have applied: without
    /// a key, `unavailable`, outcome unknown, not retryable; with a key, the
    /// outcome is unknown too, but a retry with the key is safe. A failure
    /// before the request was taken (`NotSent`, whatever the socket error)
    /// never carried it. A read is never an unknown outcome.
    #[test]
    fn a_lost_change_has_an_unknown_outcome() {
        for error in [lost(), timeout()] {
            let mapped = call_error(&error, "add_comment", Change::Unkeyed);
            assert_eq!(mapped.code, ErrorCode::Unavailable, "{error}");
            assert!(!mapped.retryable, "{error}");
            let details = mapped.details.expect("details");
            assert_eq!(details["outcome"], "unknown");
            assert_eq!(details["method"], "add_comment");

            let keyed = call_error(&error, "add_comment", Change::Keyed);
            assert!(keyed.retryable, "{error}");
            assert_eq!(keyed.details.expect("details")["outcome"], "unknown");

            let read = call_error(&error, "add_comment", Change::Read);
            assert!(read.details.is_none() || read.code == ErrorCode::Timeout);
        }
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
        ] {
            for change in [Change::Unkeyed, Change::Keyed] {
                let refused = call_error(&ClientError::NotSent(kind.into()), "add_comment", change);
                assert_eq!(refused.code, ErrorCode::Unavailable);
                assert!(refused.retryable, "{kind:?} never sent the change");
                assert!(refused.details.is_none(), "{kind:?}");
            }
        }
    }

    /// Gate re-check 3, item 3: `board mcp` retries a change that may have
    /// applied only while the retry, which can take the longest request
    /// timeout, still reaches the daemon inside the key retention. A clock
    /// set back counts as no time (the store prunes by the same clock).
    #[test]
    fn a_retry_reaches_the_daemon_inside_the_key_retention() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let (ms, day) = (Duration::from_millis(1), Duration::from_hours(24));
        assert!(in_retry_window(start, start));
        assert!(in_retry_window(start, start + 6 * day - ms));
        assert!(!in_retry_window(start, start + 6 * day));
        assert!(in_retry_window(start + 6 * day, start));
        let retention = Duration::from_millis(IDEMPOTENCY_KEY_RETENTION_MS.unsigned_abs());
        let cap = Duration::from_millis(MAX_REQUEST_TIMEOUT_MS);
        assert_eq!(RETRY_WINDOW + cap, retention);
    }

    /// Gate re-check 4, item 2: past the retry window the key may be gone,
    /// so a retry with it could apply the change twice. The outcome stays
    /// unknown, but the error is not retryable and says to check the state.
    #[test]
    fn a_change_past_the_retry_window_is_not_retryable() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_hours(500_000);
        let inside = start + RETRY_WINDOW - Duration::from_millis(1);
        for error in [lost(), timeout()] {
            assert!(past_retry_window(&error, "add_comment", start, inside).is_none());
            let expired = past_retry_window(&error, "add_comment", start, start + RETRY_WINDOW)
                .expect("past the window");
            assert!(!expired.retryable, "{error}: {expired:?}");
            assert!(expired.message.contains("check the state"), "{expired:?}");
            let details = expired.details.expect("details");
            assert_eq!(details["outcome"], "unknown");
            assert_eq!(details["method"], "add_comment");
        }
    }

    /// Gate re-check 4, item 1: an error reply to the retry keeps the
    /// outcome unknown with the reply's own class and details; a code that
    /// MCP shows as a JSON-RPC error becomes `unavailable`, so they reach
    /// the caller.
    #[test]
    fn an_error_reply_to_a_retry_keeps_the_outcome_unknown() {
        let conflict = unknown_after_reply(
            &ClientError::Api(board_protocol::ApiError::conflict(
                board_core::ConflictReason::IdempotencyKeyReused,
            )),
            "send_message",
        );
        assert_eq!(conflict.code, ErrorCode::Conflict);
        assert!(!conflict.retryable);
        let details = conflict.details.expect("details");
        assert_eq!(details["outcome"], "unknown");
        assert_eq!(details["method"], "send_message");
        assert_eq!(details["reason"], "idempotency_key_reused");

        let internal = unknown_after_reply(
            &ClientError::Api(board_protocol::ApiError::internal("store failed")),
            "send_message",
        );
        assert_eq!(internal.code, ErrorCode::Unavailable);
        assert_eq!(internal.details.expect("details")["outcome"], "unknown");
    }

    fn not_found() -> ClientError {
        ClientError::Api(board_protocol::ApiError::not_found("no such board"))
    }

    /// A watch round that ends in `not_found` or `TaskDeleted` while the
    /// confirming read still finds the task resumes the watch: the task
    /// moved, and its old board was deleted. It is `Deleted` only when the
    /// confirming read finds no task.
    #[tokio::test]
    async fn a_task_wait_resumes_while_the_confirming_read_finds_the_task() {
        for first in ["task_deleted", "not_found"] {
            let mut rounds = 0;
            let mut confirms = 0;
            let end = follow_task(
                || {
                    rounds += 1;
                    let round = rounds;
                    async move {
                        match (round, first) {
                            (1, "task_deleted") => {
                                Err(TaskDeleted("the board of the task was deleted".into()).into())
                            }
                            (1, _) => Err(not_found().into()),
                            _ => Ok("matched"),
                        }
                    }
                },
                || {
                    confirms += 1;
                    async { Ok(()) }
                },
            )
            .await
            .unwrap();
            assert!(matches!(end, Followed::Matched("matched")), "{first}");
            assert_eq!((rounds, confirms), (2, 1), "{first}");
        }

        let gone = follow_task(
            || async { Err::<(), _>(TaskDeleted("deleted".into()).into()) },
            || async { Err(not_found()) },
        )
        .await
        .unwrap();
        assert!(matches!(gone, Followed::Deleted));

        let mut rounds = 0;
        let moving = follow_task(
            || {
                rounds += 1;
                async { Err::<(), _>(not_found().into()) }
            },
            || async { Ok(()) },
        )
        .await;
        let error = moving
            .err()
            .expect("a task that keeps moving is not deleted");
        assert!(
            format!("{error:#}").contains("moved between boards"),
            "{error:#}"
        );
        assert_eq!(rounds, MAX_WAIT_RESUMES + 1);

        let failed = follow_task(
            || async { Err::<(), _>(TaskDeleted("deleted".into()).into()) },
            || async { Err(ClientError::Unauthorized) },
        )
        .await;
        assert!(
            failed.is_err(),
            "a failed confirming read is an error, not an unconfirmed deletion"
        );
    }

    #[tokio::test]
    async fn bounded_reread_picks_up_delayed_save_and_handles_exhaustion_and_refusals() {
        assert_eq!(REREAD_OFFSETS_MS, [10, 30, 80]);
        assert_eq!(REREAD_BUDGET, Duration::from_millis(100));

        let old = Credential::Agent("synthetic-old".into());
        let new = Credential::Agent("synthetic-new".into());

        // Unchanged then changed: succeeds on the second local read.
        let reads = AtomicUsize::new(0);
        let mut scripted = VecDeque::from([Some((old.clone(), true)), Some((new.clone(), true))]);
        let found = reread_with(&old, &ZERO_OFFSETS, Duration::from_secs(1), || {
            reads.fetch_add(1, Ordering::Relaxed);
            let next = scripted.pop_front().flatten();
            async move { next }
        })
        .await
        .unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        assert!(found == new);

        // Four unchanged file reads exhaust the schedule with the retry hint.
        let reads = AtomicUsize::new(0);
        let err = reread_with(&old, &ZERO_OFFSETS, Duration::from_secs(1), || {
            reads.fetch_add(1, Ordering::Relaxed);
            let same = Some((old.clone(), true));
            async move { same }
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(!err.retryable);
        assert!(err.message.contains(HINT), "{}", err.message);
        assert_eq!(reads.load(Ordering::Relaxed), 4);

        // Monotonic zero budget stops after the immediate read without retrying.
        let reads = AtomicUsize::new(0);
        let mut scripted = VecDeque::from([Some((old.clone(), true)), Some((new.clone(), true))]);
        let err = reread_with(&old, &ZERO_OFFSETS, Duration::ZERO, || {
            reads.fetch_add(1, Ordering::Relaxed);
            let next = scripted.pop_front().flatten();
            async move { next }
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(err.message.contains(HINT), "{}", err.message);
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        // Unchanged environment credential and missing/error refuse immediately.
        for reply in [Some((old.clone(), false)), None] {
            let reads = AtomicUsize::new(0);
            let err = reread_with(&old, &ZERO_OFFSETS, Duration::from_secs(1), || {
                reads.fetch_add(1, Ordering::Relaxed);
                let reply = reply.clone();
                async move { reply }
            })
            .await
            .unwrap_err();
            assert_eq!(err.code, ErrorCode::Unauthorized);
            assert_eq!(reads.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn wait_reuses_peer_refreshed_client_only_for_same_pinned_identity() {
        let name = AgentName::parse("alice").unwrap();
        let id = AgentId::new();
        let other_id = AgentId::new();
        let old = Credential::Agent("synthetic-old".into());
        let new = Credential::Agent("synthetic-new".into());
        let alice = test_agent("alice", id);

        // Single pinned check enforces both agent name and id.
        assert!(check_pinned(&name, id, Some(&alice)).is_ok());
        assert!(is_identity_changed(
            &check_pinned(&name, id, Some(&test_agent("alice", other_id))).unwrap_err()
        ));
        assert!(is_identity_changed(
            &check_pinned(&name, id, Some(&test_agent("bob", id))).unwrap_err()
        ));
        assert!(is_identity_changed(
            &check_pinned(&name, id, None).unwrap_err()
        ));

        // Wait reuses a peer-installed client for the same pinned name and id.
        assert!(peer_reusable((&name, id), Some(&old), &new, Some(&alice)).unwrap());
        // Same credential as the failed client means no peer refreshed yet.
        assert!(!peer_reusable((&name, id), Some(&old), &old, Some(&alice)).unwrap());
        // LocalAdmin is never reused.
        assert!(
            !peer_reusable((&name, id), Some(&old), &Credential::LocalAdmin, Some(&alice)).unwrap()
        );
        // Non-wait calls (`reuse_from = None`) never reuse a peer refresh.
        assert!(!peer_reusable((&name, id), None, &new, Some(&alice)).unwrap());

        // Peer with wrong id, wrong name, or missing agent is refused as identity_changed.
        for bad_agent in [
            Some(test_agent("alice", other_id)),
            Some(test_agent("bob", id)),
            None,
        ] {
            let err = peer_reusable((&name, id), Some(&old), &new, bad_agent.as_ref()).unwrap_err();
            assert_eq!(err.code, ErrorCode::Unauthorized);
            assert!(is_identity_changed(&err));
        }
    }
}
