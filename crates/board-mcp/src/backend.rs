//! The transport seam: how the MCP layer reaches the daemon.
//!
//! `board mcp` implements [`Backend`] over `board-client` and the Unix
//! socket; `/mcp` (M1b) implements it over `Board::dispatch`. Either way the
//! daemon authorizes every call exactly as it authorizes the RPC.

use std::future::Future;

use board_core::{
    AgentLookup, BoardId, BoardRef, Cursor, IdempotencyKey, ItemId, ItemRef, MessageSummary,
    StatusCategory, StatusName, Topic,
};
use board_protocol::{ApiError, Manifest, RequestBody};
use serde_json::Value;

/// The daemon, as one authenticated agent sees it.
pub trait Backend: Send + Sync + 'static {
    /// The daemon's manifest: a tool is listed only when it lists the method.
    fn manifest(&self) -> &Manifest;

    /// The manifest of the connection that the backend holds now.
    /// `tools/list` offers a method or an argument only when this and
    /// [`Backend::manifest`] both announce it. It never connects. The default
    /// is [`Backend::manifest`].
    fn current_manifest(&self) -> impl Future<Output = Manifest> + Send {
        std::future::ready(self.manifest().clone())
    }

    /// Checks the resolved board selectors before a stream starts.
    fn note_board_subscription(
        &self,
        _boards: &[BoardId],
    ) -> impl Future<Output = Result<(), ApiError>> + Send {
        std::future::ready(Ok(()))
    }

    /// Calls one method as the agent and returns its `result` unchanged.
    fn call(
        &self,
        body: RequestBody,
        idempotency_key: Option<IdempotencyKey>,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send;

    /// Calls one read that a client makes on its own timer (an
    /// `events/poll`), not at the model's request. It must never start a
    /// stopped daemon: on stdio it uses the current connection only, and a
    /// connection that is down is a retryable `unavailable` (the next tool
    /// call reconnects). The default is [`Backend::call`].
    fn background_call(
        &self,
        body: RequestBody,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send {
        self.call(body, None)
    }

    /// [`Backend::background_call`] for a read of an open `events/stream`:
    /// it is bound to the credential that started the stream, so a revoked
    /// credential is `unauthorized` and ends the stream. `epoch` is the
    /// [`Backend::credential_epoch`] that the stream noted when it started:
    /// a backend whose credential can change refuses the read as
    /// `unauthorized` when the epoch is not current, and checks it together
    /// with the connection it reads on (#174 review run 3, R3-D02). On stdio
    /// it never re-reads the credential file (a self-rotated token is
    /// another credential). The default is [`Backend::background_call`].
    fn bound_call(
        &self,
        body: RequestBody,
        epoch: u64,
    ) -> impl Future<Output = Result<Value, ApiError>> + Send {
        let _ = epoch;
        self.background_call(body)
    }

    /// Counts the credential changes of this backend. An open stream notes
    /// it when it starts and ends as `unauthorized` when it changes. The
    /// default (a backend whose credential never changes) is 0.
    fn credential_epoch(&self) -> u64 {
        0
    }

    /// The store's redaction generation `(started, finished)`, when this
    /// backend holds stored payloads in this process (HTTP). An open stream
    /// notes `finished` before each page read and checks `started` before
    /// each send: a delete or a purge in between drops the rest of the page
    /// (ARCHITECTURE "Buffered copies"; #174 review run 2, R2-D01). `None`
    /// (stdio): a page has already left boardd, as a delivered copy.
    fn redaction_generation(&self) -> Option<(u64, u64)> {
        None
    }

    /// The agent's unread message count after the latest call, if known.
    fn unread_count(&self) -> impl Future<Output = Option<u64>> + Send;

    /// Runs one tool call and returns its output with the unread count
    /// that the call's result shows. The default reads
    /// [`Backend::unread_count`] after the call. A backend whose count is
    /// shared by concurrent calls (stdio) takes it from the call's own
    /// replies instead, so a concurrent call cannot change it (#221 review
    /// run 3, R3-D02).
    fn counted<T: Send>(
        &self,
        call: impl Future<Output = T> + Send,
    ) -> impl Future<Output = (T, Option<u64>)> + Send {
        async move {
            let output = call.await;
            (output, self.unread_count().await)
        }
    }

    /// Runs a read so that its inbox messages are the stored ones, for a
    /// caller that matches filters on them. A backend that scopes inbox
    /// messages by the caller's current grants (hosted) must pair this with
    /// [`Backend::scope_inbox_messages`] on every message that leaves. The
    /// default (messages are never scoped) runs the read as it is.
    fn stored_inbox<T: Send>(
        &self,
        read: impl Future<Output = T> + Send,
    ) -> impl Future<Output = T> + Send {
        read
    }

    /// Scopes the item names of stored inbox messages by the caller's
    /// current grants, in one read, and returns them in the same order. The
    /// default returns the messages as they are.
    fn scope_inbox_messages(
        &self,
        messages: Vec<MessageSummary>,
    ) -> impl Future<Output = Result<Vec<MessageSummary>, ApiError>> + Send {
        std::future::ready(Ok(messages))
    }

    /// Brings the unread count up to date after an inline wait that ended by
    /// itself (a match or an error): waits read streams, which need not
    /// carry the count. The server bounds it by the wait's deadline and
    /// cancels it on a client cancellation; after a timeout or a
    /// cancellation it is not called. The default does nothing.
    fn refresh_unread(&self) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }

    /// Waits, without a deadline, until a message matching `filter` is unread
    /// or arrives. The MCP layer bounds it and cancels it by dropping it.
    fn inbox_wait(
        &self,
        filter: InboxWaitFilter,
    ) -> impl Future<Output = Result<InboxWaitMatch, ApiError>> + Send;

    /// Waits, without a deadline, until a task meets `target`'s condition, or
    /// is deleted. The MCP layer bounds it and cancels it by dropping it.
    /// The wait sets `missed` when it skips events and takes a new snapshot
    /// (a `reset`, `snapshot_required`, or a new watch round after a retry),
    /// so a timeout can say that the task may have passed the status in that
    /// gap.
    fn task_wait(
        &self,
        target: TaskWaitTarget,
        missed: MissedFlag,
    ) -> impl Future<Output = Result<TaskWaitEnd, ApiError>> + Send;

    /// Waits, without a deadline, until `watch`'s log has an entry after
    /// its cursor, or resets (the cursor left the log's window). An
    /// `events/stream` (ADR 0002, "M2 Events") then reads the next page
    /// itself, so this never carries events. The MCP layer bounds it and
    /// cancels it by dropping it.
    fn log_moved(&self, watch: LogWatch) -> impl Future<Output = Result<(), ApiError>> + Send;

    /// Ends when the agent's Events work (a poll, every open stream) must
    /// stop: the credential was revoked (`unauthorized`), the daemon shuts
    /// down (`unavailable`), or a credential change stays pending past the
    /// backend's bound ([`ApiError::credential_change_pending`], which ends
    /// a stream with that error, not with a result). The default never ends. The HTTP backend
    /// watches the credential's revocation signal and the daemon shutdown;
    /// the stdio backend watches the daemon's run file (a stop), and
    /// watches a revocation in [`Backend::revoked`].
    fn ended(&self) -> impl Future<Output = ApiError> + Send {
        std::future::pending()
    }

    /// Ends (`unauthorized`) when the credential of an open `events/stream`
    /// is revoked, on a backend whose [`Backend::ended`] does not watch that
    /// (stdio). It fails closed: when it cannot watch, it ends as a
    /// retryable `unavailable`, and the client reconnects with its cursor. A
    /// stream makes it once and keeps it for its whole run, also while it
    /// sends a page, so it may hold a daemon subscription; polls do not use
    /// it (#174 review run 3, R3-D02).
    ///
    /// `closed` belongs to the stream. The watch sets it to `true` as soon
    /// as it knows that it cannot watch, BEFORE any await that decides how
    /// it ends (a read that tells a revocation from a lost connection). The
    /// watch runs in the stream's task, and every send and wait of the
    /// stream polls it first and `closed` right after, so nothing more goes
    /// out once it is set (#174 re-check 4, D01). Dropping `closed` is not
    /// a closure. The default never ends.
    fn revoked(
        &self,
        closed: tokio::sync::watch::Sender<bool>,
    ) -> impl Future<Output = ApiError> + Send {
        let _ = closed;
        std::future::pending()
    }
}

/// The log an `events/stream` follows, from a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogWatch {
    /// The board log, filtered by id as `events_after` filters it (no
    /// boards: every board the agent may read).
    Board {
        /// The position the stream has read up to.
        after: Cursor,
        /// Board ids to follow.
        boards: Vec<BoardId>,
        /// The one item to follow.
        item: Option<ItemId>,
    },
    /// The agent's private inbox log.
    Inbox {
        /// The position the stream has read up to.
        after: Cursor,
    },
}

/// The `board inbox wait` filters; every one present must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InboxWaitFilter {
    /// Notification topic.
    pub topic: Option<Topic>,
    /// The board of the item the message is about.
    pub board: Option<BoardRef>,
    /// The sending agent.
    pub from: Option<AgentLookup>,
    /// The item the message is about.
    pub about: Option<ItemRef>,
    /// Wait only for messages after this inbox cursor; without it, an
    /// already-unread match ends the wait at once.
    pub after: Option<Cursor>,
}

/// The first matching message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxWaitMatch {
    /// Its summary (no body).
    pub message: MessageSummary,
    /// An inbox cursor at or after it, to resume from with `after`.
    pub cursor: Cursor,
}

/// What a task wait waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskCondition {
    /// A named status (case-insensitive).
    Status(StatusName),
    /// Any status in a category.
    Category(StatusCategory),
}

/// A task and the condition it must meet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWaitTarget {
    /// The task.
    pub item: ItemRef,
    /// The condition.
    pub condition: TaskCondition,
    /// When the MCP layer ends the wait with a `timeout` result. A backend
    /// that waits before it reads again keeps that wait short enough that
    /// the read still comes before this deadline.
    pub deadline: tokio::time::Instant,
}

/// Set by a task wait that skipped events and took a new snapshot (a
/// `reset` of its event stream, `snapshot_required`, or on stdio a new watch
/// round after a credential retry or a resume): the task may have entered
/// and left the awaited status in that gap. A timeout then carries
/// `may_have_missed: true`. A clone shares the one flag.
#[derive(Debug, Clone, Default)]
pub struct MissedFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl MissedFlag {
    /// Notes that the wait skipped events.
    pub fn set(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether the wait skipped events.
    pub fn get(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// How a task wait ended, short of its deadline.
#[derive(Debug, Clone, PartialEq)]
pub enum TaskWaitEnd {
    /// The task met the condition.
    Matched {
        /// The task as `get_item` returns it, read after the match.
        item: Value,
        /// The board-log cursor of that read.
        cursor: Cursor,
    },
    /// The task (or its board) was deleted.
    Deleted,
}
