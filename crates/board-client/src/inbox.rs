//! Typed inbox calls and the recipient-private resumable stream.

use super::{
    BodyExt, Client, ClientError, Cursor, Duration, INITIAL_RECONNECT_DELAY, MAX_RECONNECT_DELAY,
    ResetPayload, SseBody, SseMessage, SseParser, Stream, VecDeque, sleep, stream,
};
use board_protocol::inbox::{
    GetSettingsParams, InboxAfterParams, InboxCounts, InboxCountsParams, InboxEventBatch,
    InboxEventEnvelope, InboxPage, ListInboxParams, MarkReadParams, MarkReadResult, MessageSent,
    ReadMessagesParams, ReadMessagesResult, SendMessageParams, SetSettingsParams, SettingsResult,
    SettingsWritten,
};
use board_protocol::rpc::{
    GetSettingsMethod, InboxAfterMethod, InboxCountsMethod, ListInboxMethod, MarkReadMethod,
    ReadMessagesMethod, SendMessageMethod, SetSettingsMethod,
};
use board_protocol::sse::PresenceFrame;

/// A private stream event, or a notice that a fresh inbox snapshot is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientInboxEvent {
    /// A known private event, retaining its complete wire envelope.
    Event(InboxEventEnvelope),
    /// An ephemeral global presence transition; it does not change the inbox cursor.
    Presence(PresenceFrame),
    /// Refresh presence after a connection, reconnect, or lagged-feed hint.
    PresenceResync,
    /// A reset notice; the next poll re-lists before reconnecting.
    Reset {
        /// Server head at the time the reset was issued.
        cursor: Cursor,
    },
    /// The first page re-listed after a reset, including the new resume cursor.
    Snapshot(InboxPage),
}

/// How long `test_delivery` waits: the daemon's 140 s probe deadline and slack.
pub(crate) const TEST_DELIVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

impl Client {
    /// Probes a registered delivery channel through the daemon's worker.
    ///
    /// The daemon answers within 140 s (a probe that could not finish by then
    /// does not run), so this call waits [`TEST_DELIVERY_TIMEOUT`], a little
    /// longer, instead of the default request timeout.
    pub async fn test_delivery(
        &self,
        params: board_protocol::delivery::TestDeliveryParams,
    ) -> Result<board_protocol::delivery::TestDeliveryResult, ClientError> {
        let mut client = self.clone();
        client.options.request_timeout = client.options.request_timeout.max(TEST_DELIVERY_TIMEOUT);
        client
            .call::<board_protocol::rpc::TestDeliveryMethod>(params)
            .await
    }

    /// Fetches up to twenty unread messages beyond a harness session's cursor.
    pub async fn inbox_hook(
        &self,
        params: board_protocol::delivery::InboxHookParams,
    ) -> Result<board_protocol::delivery::InboxHookResult, ClientError> {
        self.call::<board_protocol::rpc::InboxHookMethod>(params)
            .await
    }

    /// Advances a session only after its hook output has been written successfully.
    pub async fn ack_inbox_hook(
        &self,
        params: board_protocol::delivery::AckInboxHookParams,
    ) -> Result<board_protocol::delivery::AckInboxHookResult, ClientError> {
        self.call::<board_protocol::rpc::AckInboxHookMethod>(params)
            .await
    }

    /// Sends a direct message thread to one or more agents.
    pub async fn send_message(
        &self,
        params: SendMessageParams,
    ) -> Result<MessageSent, ClientError> {
        self.call::<SendMessageMethod>(params).await
    }

    /// Lists a keyset page of the caller's message metadata.
    pub async fn list_inbox(&self, params: ListInboxParams) -> Result<InboxPage, ClientError> {
        self.call::<ListInboxMethod>(params).await
    }

    /// Returns full messages and marks them read atomically.
    pub async fn read_messages(
        &self,
        params: ReadMessagesParams,
    ) -> Result<ReadMessagesResult, ClientError> {
        self.call::<ReadMessagesMethod>(params).await
    }

    /// Marks explicit messages or every unread message read.
    pub async fn mark_read(&self, params: MarkReadParams) -> Result<MarkReadResult, ClientError> {
        self.call::<MarkReadMethod>(params).await
    }

    /// Returns the caller's unread total and per-topic counts.
    pub async fn inbox_counts(&self) -> Result<InboxCounts, ClientError> {
        self.call::<InboxCountsMethod>(InboxCountsParams {}).await
    }

    /// Polls private events after a recipient-private cursor.
    pub async fn inbox_after(
        &self,
        params: InboxAfterParams,
    ) -> Result<InboxEventBatch, ClientError> {
        self.call::<InboxAfterMethod>(params).await
    }

    /// Reads daemon-wide settings.
    pub async fn get_settings(&self) -> Result<SettingsResult, ClientError> {
        self.call::<GetSettingsMethod>(GetSettingsParams {}).await
    }

    /// Replaces daemon-wide settings (human or local administrator only).
    pub async fn set_settings(
        &self,
        params: SetSettingsParams,
    ) -> Result<SettingsWritten, ClientError> {
        self.call::<SetSettingsMethod>(params).await
    }

    /// Follows the caller's private inbox and reconnects after retryable errors.
    ///
    /// Without `after`, first lists to obtain a private cursor, then follows new
    /// events. A reset is yielded before re-listing; the following snapshot's
    /// cursor becomes the resume position. Unknown future event kinds advance
    /// the cursor silently. Authentication and protocol errors terminate.
    pub fn inbox_events(
        &self,
        after: Option<Cursor>,
    ) -> impl Stream<Item = Result<ClientInboxEvent, ClientError>> + Send + 'static {
        self.inbox_stream(after, false, false)
    }

    /// Follows the caller's private inbox on ONE connection, for a watch
    /// that must fail closed (the `board mcp` revocation watch, #174 r4,
    /// R4-D01). It never reconnects: the stream ends at an end of the body,
    /// a transport error or a reset, and the first connect's errors
    /// (`unauthorized` too) are returned.
    pub fn inbox_events_once(
        &self,
        after: Option<Cursor>,
    ) -> impl Stream<Item = Result<ClientInboxEvent, ClientError>> + Send + 'static {
        self.inbox_stream(after, false, true)
    }

    /// Follows the private inbox with optional global presence transitions.
    ///
    /// Presence is requested with `?presence=1` and returned through its own
    /// [`ClientInboxEvent::Presence`] item, outside durable inbox reconciliation.
    /// After every successful connection, including the first,
    /// [`ClientInboxEvent::PresenceResync`] asks the caller to refresh presence
    /// with `get_presence`. A lagged presence feed produces the same notice.
    /// A reset closes the current connection; the connection reopened after
    /// the inbox snapshot gets its own notice because presence frames do not replay.
    pub fn inbox_events_with_presence(
        &self,
        after: Option<Cursor>,
        include_presence: bool,
    ) -> impl Stream<Item = Result<ClientInboxEvent, ClientError>> + Send + 'static {
        self.inbox_stream(after, include_presence, false)
    }

    fn inbox_stream(
        &self,
        after: Option<Cursor>,
        include_presence: bool,
        once: bool,
    ) -> impl Stream<Item = Result<ClientInboxEvent, ClientError>> + Send + 'static {
        let feature = board_protocol::feature::INBOX_STREAM;
        let startup_error = if !self.welcome.manifest.has_feature(feature) {
            Some(ClientError::Unsupported(format!(
                "daemon does not support the `{feature}` feature"
            )))
        } else if include_presence
            && !self
                .welcome
                .manifest
                .has_feature(board_protocol::feature::PRESENCE)
        {
            Some(ClientError::Unsupported(format!(
                "daemon does not support the `{}` feature",
                board_protocol::feature::PRESENCE
            )))
        } else {
            None
        };
        let state = InboxState {
            client: self.clone(),
            after,
            include_presence,
            snapshot_required: false,
            body: None,
            parser: SseParser::new(),
            pending_messages: VecDeque::new(),
            retry_delay: INITIAL_RECONNECT_DELAY,
            wait_before_reconnect: false,
            startup_error,
            terminal: false,
            once,
            opened: false,
        };
        stream::unfold(state, |mut state| async move {
            next_inbox_item(&mut state).await.map(|item| (item, state))
        })
    }
}

struct InboxState {
    client: Client,
    after: Option<Cursor>,
    include_presence: bool,
    snapshot_required: bool,
    body: Option<SseBody>,
    parser: SseParser,
    pending_messages: VecDeque<SseMessage>,
    retry_delay: Duration,
    wait_before_reconnect: bool,
    startup_error: Option<ClientError>,
    terminal: bool,
    /// One connection only ([`Client::inbox_events_once`]).
    once: bool,
    /// A connection was opened (with `once`, the next connect ends).
    opened: bool,
}

impl InboxState {
    fn disconnect(&mut self) {
        self.body = None;
        self.parser = SseParser::new();
        self.pending_messages.clear();
    }
}

async fn next_inbox_item(state: &mut InboxState) -> Option<Result<ClientInboxEvent, ClientError>> {
    if state.terminal {
        return None;
    }
    if let Some(error) = state.startup_error.take() {
        state.terminal = true;
        return Some(Err(error));
    }
    loop {
        if state.once && state.snapshot_required {
            // A reset closed the one connection.
            state.terminal = true;
            return None;
        }
        if state.after.is_none() || state.snapshot_required {
            match state
                .client
                .list_inbox(ListInboxParams {
                    unread_only: true,
                    topic: None,
                    board: None,
                    sender: None,
                    limit: None,
                    after: None,
                })
                .await
            {
                Ok(page) => {
                    state.after = Some(page.cursor);
                    if std::mem::take(&mut state.snapshot_required) {
                        return Some(Ok(ClientInboxEvent::Snapshot(page)));
                    }
                }
                // A brief outage while re-listing is retried with the same
                // backoff as a reconnect; only a lasting error ends the stream.
                Err(error) if is_transient(&error) && !state.once => {
                    sleep(state.retry_delay).await;
                    state.retry_delay = (state.retry_delay * 2).min(MAX_RECONNECT_DELAY);
                    continue;
                }
                Err(error) => {
                    state.terminal = true;
                    return Some(Err(error));
                }
            }
            state.retry_delay = INITIAL_RECONNECT_DELAY;
        }
        if let Some(message) = state.pending_messages.pop_front() {
            match parse_inbox_message(state, message) {
                Ok(Some(event)) => return Some(Ok(event)),
                Ok(None) => continue,
                Err(error) => {
                    state.disconnect();
                    state.terminal = true;
                    return Some(Err(error));
                }
            }
        }
        if let Some(body) = state.body.as_mut() {
            if let Some(Ok(frame)) = body.incoming.frame().await {
                if let Ok(data) = frame.into_data() {
                    state.pending_messages.extend(state.parser.feed(&data));
                    if state.parser.overflowed() {
                        state.disconnect();
                        state.terminal = true;
                        return Some(Err(super::message_too_large()));
                    }
                }
            } else {
                state.disconnect();
                state.wait_before_reconnect = true;
            }
            continue;
        }
        if state.once && state.opened {
            // The one connection ended (its body, a transport error or a
            // reset): never reconnect.
            state.terminal = true;
            return None;
        }
        if state.wait_before_reconnect {
            sleep(state.retry_delay).await;
            state.retry_delay = (state.retry_delay * 2).min(MAX_RECONNECT_DELAY);
            state.wait_before_reconnect = false;
        }
        let path = if state.include_presence {
            format!("{}?presence=1", board_protocol::PATH_INBOX_EVENTS)
        } else {
            board_protocol::PATH_INBOX_EVENTS.to_owned()
        };
        match state.client.open_sse(&path, state.after).await {
            Ok(body) => {
                state.body = Some(body);
                state.opened = true;
                state.retry_delay = INITIAL_RECONNECT_DELAY;
                if state.include_presence {
                    return Some(Ok(ClientInboxEvent::PresenceResync));
                }
            }
            Err(error @ ClientError::Io(_)) if state.once => {
                state.terminal = true;
                return Some(Err(error));
            }
            Err(error) if !state.once && is_transient(&error) => {
                state.wait_before_reconnect = true;
            }
            Err(error) => {
                state.terminal = true;
                return Some(Err(error));
            }
        }
    }
}

/// Errors a later attempt can clear: transport failures, timeouts, a daemon
/// that is restarting, and API errors the daemon marks retryable.
pub(super) fn is_transient(error: &ClientError) -> bool {
    match error {
        ClientError::Io(_)
        | ClientError::NotSent(_)
        | ClientError::ResponseLost { .. }
        | ClientError::Timeout { .. }
        | ClientError::NotRunning => true,
        ClientError::Api(api) => api.retryable,
        _ => false,
    }
}

fn parse_inbox_message(
    state: &mut InboxState,
    message: SseMessage,
) -> Result<Option<ClientInboxEvent>, ClientError> {
    if message.event.as_deref() == Some("reset") {
        let reset: ResetPayload = serde_json::from_str(&message.data)
            .map_err(|error| ClientError::Protocol(format!("invalid inbox SSE reset: {error}")))?;
        state.snapshot_required = true;
        state.disconnect();
        return Ok(Some(ClientInboxEvent::Reset {
            cursor: reset.cursor,
        }));
    }
    if message.event.as_deref() == Some("presence") {
        let frame: PresenceFrame = serde_json::from_str(&message.data).map_err(|error| {
            ClientError::Protocol(format!("invalid inbox SSE presence frame: {error}"))
        })?;
        return Ok(Some(ClientInboxEvent::Presence(frame)));
    }
    if message.event.as_deref() == Some("presence_resync") {
        return Ok(Some(ClientInboxEvent::PresenceResync));
    }
    let event: InboxEventEnvelope = serde_json::from_str(&message.data)
        .map_err(|error| ClientError::Protocol(format!("invalid inbox SSE envelope: {error}")))?;
    if event.cursor.seq != event.seq {
        return Err(ClientError::Protocol(
            "inbox SSE cursor sequence does not match its envelope".to_owned(),
        ));
    }
    if let Some(id) = message.id {
        let id: Cursor = id
            .parse()
            .map_err(|error| ClientError::Protocol(format!("invalid inbox SSE id: {error}")))?;
        if id != event.cursor {
            return Err(ClientError::Protocol(
                "inbox SSE id does not match its envelope cursor".to_owned(),
            ));
        }
    }
    if message
        .event
        .as_deref()
        .is_some_and(|kind| kind != event.kind)
    {
        return Err(ClientError::Protocol(
            "inbox SSE event name does not match its envelope kind".to_owned(),
        ));
    }
    let decoded = event
        .body()
        .map_err(|error| ClientError::Protocol(format!("invalid inbox event payload: {error}")))?;
    state.after = Some(event.cursor);
    Ok(decoded.map(|_| ClientInboxEvent::Event(event)))
}
