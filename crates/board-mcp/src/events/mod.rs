//! Experimental MCP Events (ADR 0002, M2): `events/list` and `events/poll`
//! from the Events WG draft (pinned at `47d95c979faa`), projected from the
//! board log and the caller's private inbox log.
//!
//! Served only when the daemon announces `mcp.events` (`boardd
//! --mcp-events`). Every read goes through [`Backend::call`] as the caller,
//! so the daemon's access checks decide what a poll sees, and stdio and HTTP
//! share this code. No tool depends on these methods.

mod catalog;
mod cursor;
pub(crate) mod stream;

#[cfg(feature = "test-support")]
pub use stream::ManualHeartbeat;
pub use stream::StreamTiming;
mod time;

use board_core::{AgentId, AgentLookup, BoardId, BoardRef, ItemId, ItemRef};
use board_protocol::inbox::{InboxAfterParams, InboxEventBatch, InboxEventEnvelope};
use board_protocol::rpc::{
    DaemonStatusMethod, DaemonStatusParams, EventBatch, EventsAfterMethod, EventsAfterParams,
    GetAgentMethod, GetAgentParams, GetBoardMethod, GetBoardParams, GetItemMethod, GetItemParams,
    InboxAfterMethod, ListInboxMethod, Method, WhoamiMethod, WhoamiParams,
};
use board_protocol::{ApiError, ErrorCode as ApiCode, EventEnvelope, Manifest};
use rmcp::ErrorData;
use rmcp::model::ErrorCode;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::{Backend, LogWatch};
use crate::tools::{absent_required, schema_for, schema_path};
use catalog::{InboxFilter, Parsed, Subscription};
pub(crate) use cursor::EventCursor;
use cursor::{Stream, Targets};

/// The event type names (`fleet_board.…`) that `events/list` lists.
pub fn event_type_names() -> [&'static str; 3] {
    catalog::NAMES
}

/// The draft commit these methods follow.
pub const EVENTS_DRAFT: &str = "47d95c979faa";
/// The capability key announced under `experimental` and `extensions`.
pub(crate) const CAPABILITY: &str = "events";
/// The extension id announced under `extensions`.
pub(crate) const EXTENSION: &str = "io.modelcontextprotocol/events";
/// `nextPollMs` in every poll result.
pub(crate) const NEXT_POLL_MS: u64 = 2_000;
/// `events/poll` `maxEvents`: the default and the most (ADR 0002, "Limits").
pub(crate) const DEFAULT_MAX_EVENTS: u32 = 100;
/// See [`DEFAULT_MAX_EVENTS`].
pub(crate) const MAX_EVENTS: u32 = 500;

/// Whether the daemon behind `manifest` serves MCP Events.
pub(crate) fn enabled(manifest: &Manifest) -> bool {
    manifest.has_feature(board_protocol::feature::MCP_EVENTS)
        && manifest.has_method(EventsAfterMethod::NAME)
        && manifest.has_method(InboxAfterMethod::NAME)
}

/// The draft's error codes (provisional until SEP-3415; pinned with the draft).
pub(crate) mod code {
    pub(crate) const NOT_FOUND: i32 = -32023;
    pub(crate) const FORBIDDEN: i32 = -32024;
    pub(crate) const RESOURCE_EXHAUSTED: i32 = -32025;
}

/// The longest one `events/poll` may take, from admission to its result
/// (ADR 0002, "Limits"). Each board-log read also has the store's query
/// budget, which stops the query itself.
pub(crate) const POLL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

fn invalid(message: impl Into<String>) -> ErrorData {
    ErrorData::invalid_params(message.into(), None)
}

/// `-32602` for params or arguments that do not decode: the fixed message
/// and `data` of `malformed_request`, never the decoder's text.
pub(crate) fn malformed(field: Option<&str>) -> ErrorData {
    let error = ApiError::malformed_request(field);
    ErrorData::invalid_params(error.message, error.details)
}

/// Removes credentials from an events error before it reaches the client
/// (ADR 0002): serde diagnostics can quote a rejected value, and that value
/// can be an agent token. The server sends every events error through this.
pub(crate) fn redact_error(mut error: ErrorData) -> ErrorData {
    error.message = crate::result::redact_text(&error.message).into();
    if let Some(data) = error.data.as_mut() {
        crate::result::redact_value(data);
    }
    error
}

/// An unknown event name: `-32023` with `data.kind: "event"`. The message
/// does not repeat the name the client sent.
fn unknown_event() -> ErrorData {
    ErrorData::new(
        ErrorCode(code::NOT_FOUND),
        "unknown event type",
        Some(json!({ "kind": "event" })),
    )
}

/// A daemon error as the JSON-RPC error of an events request (redacted).
/// `data` keeps the daemon's code (`reason`), `retryable` and `details`, so
/// a client can tell capacity pressure from a fault:
/// - `forbidden`, `unauthorized`: `-32024` (Forbidden)
/// - `invalid_request`, `not_found`: `-32602`
/// - `rate_limited`, and `unavailable` for `query_busy` or `query_budget`:
///   `-32025` (`ResourceExhausted`, retryable)
/// - others: `-32603`.
pub(crate) fn daemon_error(error: ApiError) -> ErrorData {
    let error = crate::result::redact(error);
    // `query_busy` and `query_budget` are `unavailable` with that reason.
    let capacity = error
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .is_some_and(|reason| matches!(reason, "query_busy" | "query_budget"));
    let code = match error.code {
        ApiCode::Forbidden | ApiCode::Unauthorized => ErrorCode(code::FORBIDDEN),
        ApiCode::InvalidRequest | ApiCode::NotFound => ErrorCode::INVALID_PARAMS,
        ApiCode::RateLimited => ErrorCode(code::RESOURCE_EXHAUSTED),
        ApiCode::Unavailable if capacity => ErrorCode(code::RESOURCE_EXHAUSTED),
        _ => ErrorCode::INTERNAL_ERROR,
    };
    let mut data = json!({ "reason": error.code, "retryable": error.retryable });
    if let Some(details) = error.details {
        data["details"] = details;
    }
    ErrorData::new(code, error.message, Some(data))
}

/// Whether a read belongs to an open stream (bound to its credential).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bound {
    /// A poll, or the start of a stream.
    No,
    /// A read of an open stream ([`Backend::bound_call`]), bound to the
    /// credential epoch that the stream noted when it started.
    To(u64),
}

async fn read_as<B: Backend, M: Method>(
    backend: &B,
    params: M::Params,
    bound: Bound,
) -> Result<M::Result, ApiError> {
    let body = serde_json::from_value(json!({ "method": M::NAME, "params": params }))
        .map_err(|error| ApiError::internal(format!("encode {}: {error}", M::NAME)))?;
    // Events reads run on the client's timer: never autostart the daemon.
    let value = match bound {
        Bound::No => backend.background_call(body).await?,
        Bound::To(epoch) => backend.bound_call(body, epoch).await?,
    };
    serde_json::from_value(value)
        .map_err(|error| ApiError::internal(format!("decode {}: {error}", M::NAME)))
}

/// `events/list`: every event type, in one page.
pub(crate) fn list() -> Value {
    json!({ "events": catalog::descriptors() })
}

/// `events/poll` and `events/stream` params (the draft's shape; unknown
/// fields are ignored).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct PollParams {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    max_age_ms: Option<u64>,
    #[serde(default)]
    max_events: Option<u32>,
}

/// A checked `events/poll` or `events/stream` request.
#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) parsed: Parsed,
    cursor: Option<String>,
    /// The page size.
    limit: u32,
    /// The oldest event time a page reports (`maxAgeMs`), fixed when the
    /// request arrives: a stream's live events never expire while it is
    /// open (#174 review run 1, R1-D03).
    floor: Option<i64>,
}

impl Request {
    pub(crate) fn parse(params: Option<Value>) -> Result<Self, ErrorData> {
        // Omitted params are read as an empty object.
        let params = params.unwrap_or_else(|| json!({}));
        let schema = schema_for::<PollParams>();
        if params.is_object()
            && let Some(field) = absent_required(&params, schema.as_value(), "")
        {
            return Err(malformed(Some(&field)));
        }
        let params: PollParams = serde_path_to_error::deserialize(params).map_err(|error| {
            let field = schema_path(error.path(), schema.as_value());
            malformed(field.as_deref())
        })?;
        let parsed =
            Subscription::parse(&params.name, params.arguments)?.ok_or_else(unknown_event)?;
        let limit = match params.max_events {
            None => DEFAULT_MAX_EVENTS,
            Some(0) => return Err(invalid("maxEvents must be at least 1")),
            Some(n) if n > MAX_EVENTS => {
                return Err(invalid(format!("maxEvents must be at most {MAX_EVENTS}")));
            }
            Some(n) => n,
        };
        Ok(Self {
            parsed,
            cursor: params.cursor,
            limit,
            floor: params.max_age_ms.map(|age| {
                board_core::Timestamp::now().millis() - i64::try_from(age).unwrap_or(i64::MAX)
            }),
        })
    }

    /// The oldest event time a page reports (`maxAgeMs`), as of the request.
    pub(crate) fn floor(&self) -> Option<i64> {
        self.floor
    }
}

/// A started subscription: its cursor, and the caller for an inbox.
#[derive(Debug)]
pub(crate) struct Opened {
    pub(crate) cursor: EventCursor,
    agent: Option<AgentId>,
    /// The cursor is new (`cursor: null`): there is nothing to read yet.
    pub(crate) minted: bool,
}

/// One page of occurrences after a cursor.
#[derive(Debug)]
pub(crate) struct Page {
    pub(crate) events: Vec<Value>,
    pub(crate) next: EventCursor,
    pub(crate) truncated: bool,
    /// Each gap, in order: the index in `events` it comes before, and the
    /// cursor of its last skipped entry. A stream reports a gap there, so a
    /// client that reconnects from the gap's cursor still gets the events
    /// after it (#174 review run 1, R1-D02).
    pub(crate) gaps: Vec<(usize, EventCursor)>,
    /// The log position of each event in `events`: a stream that drops the
    /// rest of a page reads again from the last one it sent.
    pub(crate) positions: Vec<board_core::Cursor>,
    pub(crate) has_more: bool,
}

/// Collects a page's events and the gaps that `maxAgeMs` makes.
struct Collect<'a> {
    cursor: &'a EventCursor,
    events: Vec<Value>,
    gaps: Vec<(usize, EventCursor)>,
    positions: Vec<board_core::Cursor>,
    skipped: Option<board_core::Cursor>,
}

impl<'a> Collect<'a> {
    fn new(cursor: &'a EventCursor) -> Self {
        Self {
            cursor,
            events: Vec::new(),
            gaps: Vec::new(),
            positions: Vec::new(),
            skipped: None,
        }
    }

    /// An entry older than the floor.
    fn skip(&mut self, at: board_core::Cursor) {
        self.skipped = Some(at);
    }

    /// An entry that is reported.
    fn push(&mut self, event: Value, at: board_core::Cursor) {
        self.close_gap();
        self.events.push(event);
        self.positions.push(at);
    }

    fn close_gap(&mut self) {
        if let Some(at) = self.skipped.take() {
            self.gaps.push((self.events.len(), self.cursor.at(at)));
        }
    }

    fn page(mut self, next: board_core::Cursor, has_more: bool) -> Page {
        self.close_gap();
        Page {
            truncated: !self.gaps.is_empty(),
            events: self.events,
            gaps: self.gaps,
            positions: self.positions,
            next: self.cursor.at(next),
            has_more,
        }
    }
}

impl Page {
    fn into_json(self) -> Value {
        page(
            self.events,
            self.next.encode(),
            self.truncated,
            self.has_more,
        )
    }
}

/// [`poll`] within [`POLL_DEADLINE`], ended at once by a cancellation, a
/// revoked credential or a daemon shutdown. Each end is a typed error.
pub(crate) async fn poll_bounded<B: Backend>(
    backend: &B,
    params: Option<Value>,
    context: &rmcp::service::RequestContext<rmcp::RoleServer>,
) -> Result<Value, ErrorData> {
    tokio::select! {
        biased;
        error = backend.ended() => Err(daemon_error(error)),
        () = context.ct.cancelled() => Err(daemon_error(ApiError::unavailable(
            "the client cancelled the poll",
            true,
        ))),
        polled = tokio::time::timeout(POLL_DEADLINE, poll(backend, params)) => match polled {
            Ok(result) => result,
            // `timeout` is retryable.
            Err(_) => Err(daemon_error(ApiError::new(
                ApiCode::Timeout,
                format!("the poll did not finish in {} s; poll again", POLL_DEADLINE.as_secs()),
            ))),
        },
    }
}

/// `events/poll`: one subscription's occurrences after its cursor.
pub(crate) async fn poll<B: Backend>(
    backend: &B,
    params: Option<Value>,
) -> Result<Value, ErrorData> {
    let request = Request::parse(params)?;
    let opened = open(backend, &request, Bound::No).await?;
    if opened.minted {
        return Ok(page(Vec::new(), opened.cursor.encode(), false, false));
    }
    read_page(backend, &request, &opened, &opened.cursor, Bound::No)
        .await
        .map(Page::into_json)
        .map_err(daemon_error)
}

/// The result shape of every poll.
fn page(events: Vec<Value>, cursor: String, truncated: bool, has_more: bool) -> Value {
    json!({
        "events": Value::Array(events),
        "cursor": Value::String(cursor),
        "truncated": truncated,
        "hasMore": has_more,
        "nextPollMs": NEXT_POLL_MS,
    })
}

/// Starts a subscription. `cursor: null` is "start from now": the head,
/// with the targets resolved to ids once, for every later read. Any other
/// cursor must belong to this subscription and caller.
/// `bound` is `Bound::No` for a poll, and the stream's noted epoch for a
/// stream, so a stream's startup reads are bound to its credential (#174
/// Table S, S2).
pub(crate) async fn open<B: Backend>(
    backend: &B,
    request: &Request,
    bound: Bound,
) -> Result<Opened, ErrorData> {
    let parsed = &request.parsed;
    match &parsed.subscription {
        Subscription::Board(filter) => {
            let Some(cursor) = &request.cursor else {
                let targets = Targets {
                    boards: board_ids(backend, &filter.boards, bound).await?,
                    item: match &filter.item {
                        Some(item) => Some(item_id(backend, item, bound).await?),
                        None => None,
                    },
                    ..Targets::default()
                };
                let head = board_head(backend, bound).await.map_err(daemon_error)?;
                return Ok(Opened {
                    cursor: EventCursor::new(Stream::Board, None, parsed, targets, head),
                    agent: None,
                    minted: true,
                });
            };
            Ok(Opened {
                cursor: EventCursor::decode(cursor, Stream::Board, None, parsed)?,
                agent: None,
                minted: false,
            })
        }
        Subscription::Inbox(filter) => {
            // The inbox is private: the cursor is bound to the caller.
            let agent = read_as::<_, WhoamiMethod>(backend, WhoamiParams {}, bound)
                .await
                .map_err(daemon_error)?
                .agent
                .id;
            let Some(cursor) = &request.cursor else {
                let targets = Targets {
                    from: match &filter.from {
                        Some(sender) => Some(agent_id(backend, sender, bound).await?),
                        None => None,
                    },
                    about: match &filter.about {
                        Some(item) => Some(item_id(backend, item, bound).await?),
                        None => None,
                    },
                    ..Targets::default()
                };
                let head = inbox_head(backend, bound).await.map_err(daemon_error)?;
                return Ok(Opened {
                    cursor: EventCursor::new(Stream::Inbox, Some(agent), parsed, targets, head),
                    agent: Some(agent),
                    minted: true,
                });
            };
            Ok(Opened {
                cursor: EventCursor::decode(cursor, Stream::Inbox, Some(agent), parsed)?,
                agent: Some(agent),
                minted: false,
            })
        }
    }
}

async fn board_head<B: Backend>(backend: &B, bound: Bound) -> Result<board_core::Cursor, ApiError> {
    read_as::<_, DaemonStatusMethod>(backend, DaemonStatusParams {}, bound)
        .await
        .map(|status| status.cursor)
}

async fn inbox_head<B: Backend>(backend: &B, bound: Bound) -> Result<board_core::Cursor, ApiError> {
    read_as::<_, ListInboxMethod>(
        backend,
        board_protocol::inbox::ListInboxParams {
            unread_only: false,
            topic: None,
            board: None,
            sender: None,
            limit: Some(1),
            after: None,
        },
        bound,
    )
    .await
    .map(|page| page.cursor)
}

/// The log that `cursor` reads, from its position: what a push stream
/// waits on when it has read everything.
pub(crate) fn watch(cursor: &EventCursor) -> LogWatch {
    match cursor.stream() {
        Stream::Board => LogWatch::Board {
            after: cursor.pos,
            boards: cursor.targets.boards.clone(),
            item: cursor.targets.item,
        },
        Stream::Inbox => LogWatch::Inbox { after: cursor.pos },
    }
}

/// Reads one page after `cursor`, as the caller. A cursor from a restored,
/// rewound or other database is a gap: no events, `truncated`, and the
/// head, never a silent skip. The page's cursor is the last event it
/// examined, so an empty page keeps its cursor.
pub(crate) async fn read_page<B: Backend>(
    backend: &B,
    request: &Request,
    opened: &Opened,
    cursor: &EventCursor,
    bound: Bound,
) -> Result<Page, ApiError> {
    let floor = request.floor();
    let name = request.parsed.event.name();
    let limit = request.limit;
    let full = |count: usize| count >= usize::try_from(limit).unwrap_or(usize::MAX);
    match &request.parsed.subscription {
        Subscription::Board(filter) => {
            // A head read before the scan: where an open gap ends when its
            // continuation finds no event up to the end of the log.
            let before = if cursor.gap_open() {
                Some(board_head(backend, bound).await?)
            } else {
                None
            };
            let batch = read_as::<_, EventsAfterMethod>(
                backend,
                EventsAfterParams {
                    after: cursor.pos,
                    // Ids, never refs: a deleted item or a renamed board
                    // still matches its events.
                    boards: cursor
                        .targets
                        .boards
                        .iter()
                        .copied()
                        .map(BoardRef::Id)
                        .collect(),
                    item: cursor.targets.item.map(ItemRef::Id),
                    limit: Some(limit),
                    // Reads run on the client's timer: the query budget.
                    budgeted: true,
                },
                bound,
            )
            .await;
            let batch: EventBatch = match batch {
                Ok(batch) => batch,
                Err(error) if error.code == ApiCode::SnapshotRequired => {
                    return Ok(gap(cursor, board_head(backend, bound).await?));
                }
                Err(error) => return Err(error),
            };
            if batch.snapshot_required == Some(true) {
                if batch.has_more == Some(true) {
                    // The continuation can fall back to the last delivered
                    // position, before the withheld event: the gap stays
                    // open until a later page delivers an event.
                    return Ok(Page {
                        has_more: true,
                        gaps: vec![(0, cursor.in_gap(batch.cursor))],
                        next: cursor.in_gap(batch.cursor),
                        ..gap(cursor, batch.cursor)
                    });
                }
                // The scan reached the end of the log. Its cursor stays at the
                // last delivered position, before the withheld event, so the
                // gap ends at a head read after the scan.
                return Ok(gap(cursor, board_head(backend, bound).await?));
            }
            if batch.events.is_empty()
                && let Some(before) = before
            {
                let has_more = batch.has_more == Some(true);
                let mut page = Collect::new(cursor).page(before, has_more);
                if has_more {
                    page.next = cursor.in_gap(batch.cursor);
                }
                return Ok(page);
            }
            let mut page = Collect::new(cursor);
            for envelope in &batch.events {
                if floor.is_some_and(|floor| envelope.at.millis() < floor) {
                    page.skip(envelope.cursor);
                    continue;
                }
                if filter.matches(envelope) {
                    let after = cursor.at(envelope.cursor).encode();
                    page.push(board_occurrence(name, envelope, &after), envelope.cursor);
                }
            }
            Ok(page.page(
                batch.cursor,
                batch.has_more.unwrap_or_else(|| full(batch.events.len())),
            ))
        }
        Subscription::Inbox(filter) => {
            let agent = opened
                .agent
                .ok_or_else(|| ApiError::internal("an inbox subscription has no caller"))?;
            // The filters match the stored messages; each match is scoped
            // below.
            let batch = backend
                .stored_inbox(read_as::<_, InboxAfterMethod>(
                    backend,
                    InboxAfterParams {
                        after: cursor.pos,
                        limit: Some(limit),
                    },
                    bound,
                ))
                .await;
            let batch: InboxEventBatch = match batch {
                Ok(batch) => batch,
                Err(error) if error.code == ApiCode::SnapshotRequired => {
                    return Ok(gap(cursor, inbox_head(backend, bound).await?));
                }
                Err(error) => return Err(error),
            };
            // The matches of the page are scoped in one read.
            let floored = |envelope: &InboxEventEnvelope| {
                floor.is_some_and(|floor| envelope.at.millis() < floor)
            };
            let mut matched = batch
                .events
                .iter()
                .map(|envelope| {
                    let keep = !floored(envelope);
                    keep.then(|| inbox_match(filter, &cursor.targets, envelope))
                        .flatten()
                })
                .collect::<Vec<_>>();
            let hits = matched.iter().map(Option::is_some).collect::<Vec<_>>();
            let found = matched.iter_mut().filter_map(Option::take).collect();
            let mut scoped = backend.scope_inbox_messages(found).await?.into_iter();
            let mut page = Collect::new(cursor);
            for (envelope, hit) in batch.events.iter().zip(hits) {
                if floored(envelope) {
                    page.skip(envelope.cursor);
                    continue;
                }
                if hit {
                    let message = scoped.next().ok_or_else(|| {
                        ApiError::internal(
                            "inbox scoping returned fewer messages than it was given",
                        )
                    })?;
                    let after = cursor.at(envelope.cursor).encode();
                    page.push(
                        inbox_occurrence(name, agent, envelope, &message, &after),
                        envelope.cursor,
                    );
                }
            }
            // `more`: the daemon skipped unknown rows or hit its scan cap
            // (feature `inbox.more`); an older daemon sends a full page.
            Ok(page.page(batch.cursor, batch.more || full(batch.events.len())))
        }
    }
}

/// An explicit gap: no events, `truncated`, and the head.
fn gap(cursor: &EventCursor, head: board_core::Cursor) -> Page {
    Page {
        events: Vec::new(),
        next: cursor.at(head),
        truncated: true,
        gaps: vec![(0, cursor.at(head))],
        positions: Vec::new(),
        has_more: false,
    }
}

fn board_occurrence(name: &str, envelope: &EventEnvelope, cursor: &str) -> Value {
    json!({
        "eventId": format!("fb:b:{}:{}", envelope.cursor.store_id, envelope.seq.0),
        "name": name,
        "timestamp": time::iso8601(envelope.at),
        "data": envelope,
        "cursor": cursor,
    })
}

/// The message summary of a matching `message_received` event; never the
/// body (summaries carry none). `from` and `about` match by the ids the
/// subscription resolved when it started.
fn inbox_match(
    filter: &InboxFilter,
    targets: &Targets,
    envelope: &InboxEventEnvelope,
) -> Option<board_core::MessageSummary> {
    let Ok(Some(board_core::InboxEventBody::MessageReceived { message })) = envelope.body() else {
        return None;
    };
    let reference = message.reference.as_ref();
    let keep = (filter.topics.is_empty()
        || message
            .topic
            .is_some_and(|topic| filter.topics.contains(&topic)))
        && targets.from.is_none_or(|from| message.sender == Some(from))
        && targets
            .about
            .is_none_or(|item| reference.and_then(|r| r.item) == Some(item));
    keep.then_some(message)
}

/// A subscription target that does not exist when the subscription starts:
/// `-32023` with `data.kind` (`board`, `item` or `agent`).
fn missing_target(kind: &'static str) -> ErrorData {
    ErrorData::new(
        ErrorCode(code::NOT_FOUND),
        format!("the subscription's {kind} does not exist"),
        Some(json!({ "kind": kind })),
    )
}

/// The error of a target lookup: a missing target, or the daemon's error.
fn lookup_error(kind: &'static str) -> impl FnOnce(ApiError) -> ErrorData {
    move |error| {
        if error.code == ApiCode::NotFound {
            missing_target(kind)
        } else {
            daemon_error(error)
        }
    }
}

/// Each target is looked up when the subscription starts, also one given
/// as an id: a target that does not exist is `-32023`, never a cursor that
/// polls empty for ever.
async fn board_ids<B: Backend>(
    backend: &B,
    boards: &[BoardRef],
    bound: Bound,
) -> Result<Vec<BoardId>, ErrorData> {
    let mut ids = Vec::with_capacity(boards.len());
    for board in boards {
        let info = read_as::<_, GetBoardMethod>(
            backend,
            GetBoardParams {
                board: board.clone(),
            },
            bound,
        )
        .await
        .map_err(lookup_error("board"))?;
        ids.push(info.board.id);
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

async fn item_id<B: Backend>(
    backend: &B,
    item: &ItemRef,
    bound: Bound,
) -> Result<ItemId, ErrorData> {
    Ok(
        read_as::<_, GetItemMethod>(backend, GetItemParams { item: item.clone() }, bound)
            .await
            .map_err(lookup_error("item"))?
            .item
            .card
            .id,
    )
}

async fn agent_id<B: Backend>(
    backend: &B,
    agent: &AgentLookup,
    bound: Bound,
) -> Result<AgentId, ErrorData> {
    Ok(read_as::<_, GetAgentMethod>(
        backend,
        GetAgentParams {
            agent: agent.clone(),
        },
        bound,
    )
    .await
    .map_err(lookup_error("agent"))?
    .agent
    .id)
}

fn inbox_occurrence(
    name: &str,
    agent: AgentId,
    envelope: &InboxEventEnvelope,
    message: &board_core::MessageSummary,
    cursor: &str,
) -> Value {
    json!({
        "eventId": format!("fb:i:{agent}:{}:{}", envelope.cursor.store_id, envelope.seq.0),
        "name": name,
        "timestamp": time::iso8601(envelope.at),
        "data": message,
        "cursor": cursor,
    })
}

#[cfg(test)]
pub(crate) use catalog::descriptors;
#[cfg(test)]
pub(crate) use cursor::test_support as cursor_test_support;
#[cfg(test)]
pub(crate) use time::iso8601;
