//! A pull-based fan-out over the store's durable event log and bounded feed.

use std::{
    collections::{HashSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use board_core::{BoardId, Cursor, Event, Seq, StoreId};
use board_store::{EventFeed, EventFilter, FeedError, Store, StoreError, replay_read};
use futures::{Stream, StreamExt, stream};

const REPLAY_PAGE_SIZE: u32 = 500;

/// One event stream item.
#[derive(Debug)]
pub enum HubItem {
    /// A committed event matching the subscription filter.
    Event(Arc<Event>),
    /// The client's cursor is no longer valid and it must take a fresh snapshot.
    Reset(Cursor),
}

/// Relays durable and live events to HTTP subscribers.
#[derive(Debug)]
pub struct EventHub {
    store: Arc<dyn Store>,
    subscribers: Arc<AtomicU64>,
}

impl EventHub {
    /// Creates a hub over the shared store.
    pub fn new(store: Arc<dyn Store>) -> Self {
        Self {
            store,
            subscribers: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Subscribes to matching events after `resume`, or from the live head
    /// when no resume cursor is supplied.
    ///
    /// The store feed is subscribed synchronously before any cursor validation
    /// or asynchronous reads. Replay uses pages of at most 500 events; the
    /// returned stream adds no channel or unbounded queue of its own.
    pub fn subscribe(
        &self,
        filter: EventFilter,
        resume: Option<Cursor>,
    ) -> impl Stream<Item = HubItem> + Send + 'static + use<> {
        self.subscribe_tagged(filter, resume).map(|(_, item)| item)
    }

    /// [`Self::subscribe`], with each item paired with the redaction
    /// generation that the hub checked when it handed the item off.
    /// A consumer that queues the item (the HTTP egress queue) compares it
    /// with [`Store::redaction_generation`]`().started` when the copy leaves
    /// the queue: a different value means that a comment delete or purge
    /// began after the check, so the queued copy can hold removed text.
    pub fn subscribe_tagged(
        &self,
        mut filter: EventFilter,
        resume: Option<Cursor>,
    ) -> impl Stream<Item = (u64, HubItem)> + Send + 'static + use<> {
        // Noted before the feed subscription: every event that the feed queue
        // holds was copied after it.
        let generation = self.store.redaction_generation().finished;
        let feed = self.store.feed();
        let store_id = self.store.store_id();
        filter.boards.sort_unstable();
        filter.boards.dedup();

        self.subscribers.fetch_add(1, Ordering::Relaxed);
        let subscription = Subscription {
            store: Arc::clone(&self.store),
            store_id,
            feed,
            filter,
            grants: None,
            resume,
            cursor: Cursor::start(store_id),
            replay_until: None,
            replay: VecDeque::new(),
            replay_page_start: None,
            recovery_deadline: None,
            generation,
            initialized: false,
            done: false,
            _subscriber: SubscriberGuard(Arc::clone(&self.subscribers)),
        };

        stream::unfold(subscription, |mut subscription| async move {
            subscription
                .next_item()
                .await
                .map(|item| ((subscription.generation, item), subscription))
        })
    }

    /// Returns the number of live subscription streams, including unpolled streams.
    pub fn subscribers(&self) -> u64 {
        self.subscribers.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct SubscriberGuard(Arc<AtomicU64>);

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Subscription {
    store: Arc<dyn Store>,
    store_id: StoreId,
    feed: EventFeed,
    filter: EventFilter,
    grants: Option<HashSet<BoardId>>,
    resume: Option<Cursor>,
    cursor: Cursor,
    replay_until: Option<Cursor>,
    replay: VecDeque<Arc<Event>>,
    replay_page_start: Option<Seq>,
    recovery_deadline: Option<tokio::time::Instant>,
    /// The store's finished redaction generation, noted before the oldest
    /// copy that this subscription may still hand off: the first read, or
    /// the last reload. The replay page and the feed queue share it.
    generation: u64,
    initialized: bool,
    done: bool,
    _subscriber: SubscriberGuard,
}

impl Subscription {
    async fn next_item(&mut self) -> Option<HubItem> {
        if self.done {
            return None;
        }

        if !self.initialized {
            self.initialized = true;
            if let Some(item) = self.initialize().await {
                return Some(item);
            }
            if self.done {
                return None;
            }
        }

        loop {
            if let Some(event) = self.replay.pop_front() {
                let Some(target) = self.replay_until else {
                    continue;
                };
                if event.seq <= self.cursor.seq {
                    continue;
                }
                if event.seq > target.seq {
                    self.cursor = target;
                    self.replay.clear();
                    self.replay_until = None;
                    self.replay_page_start = None;
                    continue;
                }
                if self.redacted_since_read() {
                    if let Some(item) = self.reload_after_redaction().await {
                        return Some(item);
                    }
                    if self.done {
                        return None;
                    }
                    continue;
                }

                self.cursor = Cursor {
                    store_id: self.store_id,
                    seq: event.seq,
                    tag: event.tag,
                };
                if matches_filter(&self.filter, &event) {
                    return Some(HubItem::Event(event));
                }
                continue;
            }

            if let Some(target) = self.replay_until {
                if self.cursor.seq >= target.seq {
                    self.replay_until = None;
                    self.replay_page_start = None;
                    continue;
                }

                if let Some(page_start) = self.replay_page_start.take()
                    && self.cursor.seq <= page_start
                {
                    tracing::error!(
                        operation = "events_after",
                        cursor = %self.cursor,
                        target = %target,
                        "event replay page made no progress"
                    );
                    self.done = true;
                    return None;
                }

                self.replay_page_start = Some(self.cursor.seq);
                // The generation is not noted again here: the feed queue can
                // hold events copied before a delete that commits before this
                // read, and they are checked against this same generation.
                // Only a reload, which drops every buffered copy, notes it.
                match replay_read(
                    self.recovery_deadline,
                    self.store
                        .events_after(&self.cursor, &self.filter, REPLAY_PAGE_SIZE),
                )
                .await
                {
                    Ok(events) if events.is_empty() => {
                        // No matching events remain before the captured head.
                        // Advance across filtered-out events before switching
                        // to the feed, which was subscribed before this read.
                        self.cursor = target;
                        self.replay_until = None;
                        self.replay_page_start = None;
                    }
                    Ok(events) => {
                        let page_size = usize::try_from(REPLAY_PAGE_SIZE).unwrap_or(usize::MAX);
                        self.replay.extend(events.into_iter().take(page_size));
                    }
                    Err(
                        StoreError::SnapshotRequired
                        | StoreError::QueryBudget(_)
                        | StoreError::QueryBusy(_),
                    ) => {
                        return self.reset_to_head("head_after_replay_reset").await;
                    }
                    Err(error) => {
                        self.fail("events_after", &error);
                        return None;
                    }
                }
                continue;
            }

            self.recovery_deadline = None;
            match self.feed.recv().await {
                Ok(event) => {
                    if event.seq <= self.cursor.seq {
                        continue;
                    }
                    if self.redacted_since_read() {
                        if let Some(item) = self.reload_after_redaction().await {
                            return Some(item);
                        }
                        if self.done {
                            return None;
                        }
                        continue;
                    }
                    self.cursor = Cursor {
                        store_id: self.store_id,
                        seq: event.seq,
                        tag: event.tag,
                    };
                    if self.filter.matches_access_loss(&event) {
                        self.done = true;
                        return Some(HubItem::Reset(self.cursor));
                    }
                    if let Some(grants) = &mut self.grants {
                        self.filter.update_grants(grants, &event);
                        if event.board.is_none_or(|board| !grants.contains(&board)) {
                            continue;
                        }
                    }
                    if matches_filter(&self.filter, &event) {
                        return Some(HubItem::Event(event));
                    }
                }
                Err(FeedError::Lagged(_)) => {
                    // This synchronous handoff must precede all reads so writes
                    // during recovery are either replayed or buffered here.
                    self.feed = self.store.feed();
                    self.recovery_deadline = self.store.recovery_deadline();
                    self.replay.clear();
                    self.replay_until = None;
                    self.replay_page_start = None;
                    match replay_read(
                        self.recovery_deadline,
                        self.store.check_cursor(&self.cursor),
                    )
                    .await
                    {
                        Ok(()) => {}
                        Err(StoreError::SnapshotRequired) => {
                            return self.reset_to_head("head_after_lag_reset").await;
                        }
                        Err(error) => {
                            self.fail("check_cursor_after_lag", &error);
                            return None;
                        }
                    }
                    match self.scoped_head("head_after_lag").await {
                        Ok(head) => {
                            if head.seq > self.cursor.seq {
                                self.replay_until = Some(head);
                            }
                        }
                        Err(reset) => return reset,
                    }
                }
                Err(FeedError::Closed) => {
                    self.done = true;
                    return None;
                }
            }
        }
    }

    /// Whether a comment delete or purge began to commit since the read
    /// whose copies this subscription holds.
    fn redacted_since_read(&self) -> bool {
        self.store.redaction_generation().started != self.generation
    }

    /// Drops every buffered copy and replays from the last event handed
    /// off, once the redaction settles: the store now holds only redacted
    /// payloads, and the feed events already queued are deduped by `seq`.
    async fn reload_after_redaction(&mut self) -> Option<HubItem> {
        self.generation = settled_generation(self.store.as_ref()).await;
        self.replay.clear();
        self.replay_page_start = None;
        match self.scoped_head("head_after_redaction").await {
            Ok(head) => {
                self.replay_until = (head.seq > self.cursor.seq).then_some(head);
                None
            }
            Err(reset) => reset,
        }
    }

    async fn initialize(&mut self) -> Option<HubItem> {
        if let Some(resume) = self.resume {
            self.recovery_deadline = self.store.recovery_deadline();
            match replay_read(self.recovery_deadline, self.store.check_cursor(&resume)).await {
                Ok(()) => self.cursor = resume,
                Err(StoreError::SnapshotRequired) => {
                    return self.reset_to_head("head_after_invalid_cursor").await;
                }
                Err(error) => {
                    self.fail("check_cursor", &error);
                    return None;
                }
            }
        }

        match self.scoped_head("head").await {
            Ok(head) => {
                if self.resume.is_some() {
                    if head.seq > self.cursor.seq {
                        self.replay_until = Some(head);
                    }
                } else {
                    // A missing cursor means live-only: the feed was already
                    // subscribed, so anything at or before this head is either
                    // represented here or buffered in the feed for deduping.
                    self.cursor = head;
                }
                None
            }
            Err(reset) => reset,
        }
    }

    async fn scoped_head(&mut self, operation: &'static str) -> Result<Cursor, Option<HubItem>> {
        let read = replay_read(self.recovery_deadline, async {
            let head = self.store.head().await?;
            let allowed = if let Some(member) = self.filter.member {
                let grants = self
                    .store
                    .board_memberships(member, &self.filter.boards)
                    .await?;
                if self.filter.boards.is_empty() {
                    self.grants = Some(grants);
                    true
                } else {
                    grants.len() == self.filter.boards.len()
                }
            } else {
                true
            };
            Ok((head, allowed))
        })
        .await;
        match read {
            Ok((head, true)) => Ok(head),
            Ok((head, false)) => {
                self.done = true;
                Err(Some(HubItem::Reset(head)))
            }
            Err(error) => {
                self.fail(operation, &error);
                Err(None)
            }
        }
    }

    async fn reset_to_head(&mut self, operation: &'static str) -> Option<HubItem> {
        match replay_read(self.recovery_deadline, self.store.head()).await {
            Ok(head) => {
                self.done = true;
                Some(HubItem::Reset(head))
            }
            Err(error) => {
                self.fail(operation, &error);
                None
            }
        }
    }

    fn fail(&mut self, operation: &'static str, error: &StoreError) {
        tracing::error!(
            operation,
            error_class = crate::store_error_class(error),
            "event hub store read failed"
        );
        self.done = true;
    }
}

/// Waits until no comment delete or purge is between its start and its
/// commit (at most 10 s), and returns the finished generation to note
/// before a reload.
pub async fn settled_generation(store: &dyn Store) -> u64 {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let generation = store.redaction_generation();
        if generation.settled() || tokio::time::Instant::now() >= deadline {
            return generation.finished;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

fn matches_filter(filter: &EventFilter, event: &Event) -> bool {
    if let Some(item) = filter.item
        && event.item != Some(item)
    {
        return false;
    }

    filter.boards.is_empty()
        || event
            .board
            .is_some_and(|board| filter.boards.binary_search(&board).is_ok())
}

#[cfg(test)]
mod tests {
    use board_core::input::{LabelPatch, NewLabel};
    use board_core::{AgentId, ItemKind, Label, LabelId, LabelRef, StatusMessage};
    use std::{
        collections::VecDeque,
        fmt,
        future::{Future, poll_fn},
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;
    use board_core::{
        Board, BoardId, BoardRef, Comment, CommentBody, CommentId, Cursor, Event, EventBody,
        EventTag, Fingerprint, IdempotencyKey, ItemCard, ItemDetail, ItemId, ItemRef, Page,
        PageRequest, Seq, Status, StatusId, StatusRef, StoreId, Timestamp,
        input::{
            BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, MoveTo, NewBoard, NewItem,
            NewStatus, Precondition, ReleaseItem, SetOwner, StatusPatch,
        },
    };
    use board_store::{
        BoardView, BoardWithStatuses, CommentAdded, EventFeed, EventFilter, FeedMessage,
        ItemCreated, Snapshot, Store, StoreError, StoredResult, WriteCtx, Written,
    };
    use futures::StreamExt;
    use tokio::sync::{Notify, broadcast};

    use super::{EventHub, HubItem};

    type StoreResult<T> = std::result::Result<T, StoreError>;

    struct ReplayGate {
        entered: Notify,
        release: Notify,
    }

    struct HeadGate {
        captured: Notify,
        release: Notify,
    }

    impl ReplayGate {
        fn new() -> Self {
            Self {
                entered: Notify::new(),
                release: Notify::new(),
            }
        }
    }

    impl HeadGate {
        fn new() -> Self {
            Self {
                captured: Notify::new(),
                release: Notify::new(),
            }
        }
    }

    struct TestStore {
        store_id: StoreId,
        feed: broadcast::Sender<FeedMessage<Event>>,
        events: Mutex<Vec<Arc<Event>>>,
        replay_gates: Mutex<VecDeque<Arc<ReplayGate>>>,
        head_gates: Mutex<VecDeque<Arc<HeadGate>>>,
        replay_errors: Mutex<VecDeque<StoreError>>,
        recovery_limit: Option<std::time::Duration>,
        gaps: board_store::StoreGaps,
        grants_only: bool,
    }

    impl fmt::Debug for TestStore {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("TestStore")
                .field("store_id", &self.store_id)
                .finish_non_exhaustive()
        }
    }

    impl TestStore {
        fn new() -> Self {
            let (feed, _receiver) = broadcast::channel(2);
            Self {
                store_id: StoreId::new(),
                feed,
                events: Mutex::new(Vec::new()),
                replay_gates: Mutex::new(VecDeque::new()),
                head_gates: Mutex::new(VecDeque::new()),
                replay_errors: Mutex::new(VecDeque::new()),
                recovery_limit: None,
                gaps: board_store::StoreGaps::default(),
                grants_only: false,
            }
        }

        fn with_gaps(mut self, gaps: board_store::StoreGaps, grants_only: bool) -> Self {
            self.gaps = gaps;
            self.grants_only = grants_only;
            self
        }

        fn fail_replay(&self, error: StoreError) {
            self.replay_errors
                .lock()
                .expect("replay error lock is not poisoned")
                .push_back(error);
        }

        fn arm_replay(&self, gate: Arc<ReplayGate>) {
            self.replay_gates
                .lock()
                .expect("replay gate lock is not poisoned")
                .push_back(gate);
        }

        fn arm_head(&self, gate: Arc<HeadGate>) {
            self.head_gates
                .lock()
                .expect("head gate lock is not poisoned")
                .push_back(gate);
        }

        fn append(&self, board: Option<BoardId>, item: Option<ItemId>) -> Arc<Event> {
            let event = self.record(board, item);
            let _ = self.feed.send(FeedMessage::Event(Arc::clone(&event)));
            event
        }

        fn record(&self, board: Option<BoardId>, item: Option<ItemId>) -> Arc<Event> {
            let mut events = self.events.lock().expect("event log lock is not poisoned");
            let seq = Seq(u64::try_from(events.len()).expect("test event count fits u64") + 1);
            let board_id = board.unwrap_or_default();
            let event = Arc::new(Event {
                seq,
                tag: EventTag(u32::try_from(seq.0).expect("test sequence fits u32")),
                at: Timestamp(i64::try_from(seq.0).expect("test sequence fits i64")),
                actor: None,
                actor_name: "local-admin".into(),
                actor_parent: None,
                via: None,
                board,
                item,
                body: EventBody::BoardDeleted { board_id },
                surface: None,
                client_session: None,
                redacted: false,
            });
            events.push(Arc::clone(&event));
            event
        }

        fn current_head(&self) -> Cursor {
            let events = self.events.lock().expect("event log lock is not poisoned");
            events.last().map_or_else(
                || Cursor::start(self.store_id),
                |event| Cursor {
                    store_id: self.store_id,
                    seq: event.seq,
                    tag: event.tag,
                },
            )
        }
    }

    #[async_trait]
    impl Store for TestStore {
        fn gaps(&self) -> board_store::StoreGaps {
            self.gaps
        }
        fn admin_grants_only(&self) -> bool {
            self.grants_only
        }
        async fn claim_delivery(
            &self,
            _now: board_core::Timestamp,
            _excluded: &board_store::ChannelExclusion,
        ) -> Result<Option<board_store::DeliveryBatch>, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn finish_delivery_with_failure(
            &self,
            _batch: &board_store::DeliveryBatch,
            _outcome: board_store::DeliveryOutcome,
            _failure: Option<board_core::DeliveryFailure>,
            _now: board_core::Timestamp,
        ) -> Result<(), board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn renew_delivery(
            &self,
            _batch: &board_store::DeliveryBatch,
            _now: Timestamp,
        ) -> Result<bool, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn delivery_is_current(
            &self,
            _batch: &board_store::DeliveryBatch,
        ) -> Result<bool, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn delivery_counts(
            &self,
        ) -> Result<std::collections::BTreeMap<String, u64>, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn next_delivery_due(
            &self,
            _excluded: &board_store::ChannelExclusion,
        ) -> Result<Option<board_core::Timestamp>, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn maintain_deliveries(
            &self,
            _now: board_core::Timestamp,
        ) -> Result<(), board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn claim_channel_probes(
            &self,
            _now: board_core::Timestamp,
            _agent: Option<board_core::AgentId>,
            _limit: u32,
        ) -> Result<Vec<board_store::ChannelProbe>, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn test_delivery_succeeded(
            &self,
            _agent: board_core::AgentId,
            _channel: &str,
            _now: board_core::Timestamp,
        ) -> Result<(), board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn delivery_probe_failed(
            &self,
            _agent: board_core::AgentId,
            _channel: &str,
            _failure: board_core::DeliveryFailure,
            _now: board_core::Timestamp,
        ) -> Result<(), board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn inbox_hook(
            &self,
            _agent: board_core::AgentId,
            _session: &str,
            _limit: u32,
        ) -> Result<board_store::HookMessages, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn ack_inbox_hook(
            &self,
            _ctx: &board_store::WriteCtx,
            _session: String,
            _through: board_core::Seq,
        ) -> Result<board_store::Written<board_core::Seq>, board_store::StoreError> {
            unimplemented!("not used by EventHub tests")
        }

        /// Subscribes before replaying the private inbox log.
        fn inbox_feed(&self) -> board_store::InboxFeed {
            board_store::InboxFeed::new(tokio::sync::broadcast::channel(1).1)
        }
        /// Reads this agent's latest private cursor, retained after event pruning.
        async fn inbox_head(&self, _agent: AgentId) -> Result<Cursor, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Sends a direct message atomically to the resolved active recipients.
        async fn send_message(
            &self,
            _ctx: &WriteCtx,
            _message: board_store::SendMessage,
        ) -> Result<Written<board_store::MessageSent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Lists only the specified agent's inbox, newest first, in one snapshot.
        async fn list_inbox(
            &self,
            _agent: AgentId,
            _filter: board_store::InboxFilter,
            _page: PageRequest,
        ) -> Result<board_store::InboxPage, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Returns full messages and atomically marks previously unread rows read.
        async fn read_messages(
            &self,
            _ctx: &WriteCtx,
            _ids: Vec<board_core::MessageId>,
        ) -> Result<Written<Vec<board_core::Message>>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Marks the caller's ids, or every unread row when ids is None.
        async fn mark_read(
            &self,
            _ctx: &WriteCtx,
            _ids: Option<Vec<board_core::MessageId>>,
        ) -> Result<Written<Vec<board_core::MessageId>>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Reads the transactionally maintained total without scanning messages.
        async fn unread_count(&self, _agent: AgentId) -> Result<u64, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Reads the maintained unread total and grouped topic counts.
        async fn inbox_counts(
            &self,
            _agent: AgentId,
        ) -> Result<board_store::InboxCounts, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Replays this recipient's log only, validating the cursor and horizon.
        async fn inbox_after(
            &self,
            _agent: AgentId,
            _cursor: &Cursor,
            _limit: u32,
        ) -> Result<Vec<Arc<board_core::InboxEvent>>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        /// Reads daemon-wide settings.
        async fn get_settings(&self) -> Result<Snapshot<board_core::Settings>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn set_settings(
            &self,
            _ctx: &WriteCtx,
            _patch: board_core::SettingsPatch,
        ) -> Result<Written<board_core::Settings>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }

        async fn register_agent(
            &self,
            _ctx: &WriteCtx,
            _new: board_core::NewAgent,
            _digest: board_core::TokenDigest,
        ) -> Result<Written<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn agent_by_token(
            &self,
            _digest: &board_core::TokenDigest,
        ) -> Result<Option<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn get_agent(
            &self,
            _agent: &board_core::AgentLookup,
        ) -> Result<board_core::Agent, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_agents(
            &self,
            _page: PageRequest,
        ) -> Result<Page<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_agents_filtered(
            &self,
            _query: board_store::AgentListQuery,
        ) -> Result<Page<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn update_agent(
            &self,
            _ctx: &WriteCtx,
            _agent: board_core::AgentId,
            _patch: board_core::AgentPatch,
        ) -> Result<Written<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn rotate_agent_token(
            &self,
            _ctx: &WriteCtx,
            _agent: board_core::AgentId,
            _digest: board_core::TokenDigest,
        ) -> Result<Written<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn disable_agent(
            &self,
            _ctx: &WriteCtx,
            _agent: board_core::AgentId,
        ) -> Result<Written<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn expire_agents(
            &self,
            _ctx: &WriteCtx,
            _limit: u32,
        ) -> Result<Written<Vec<board_core::AgentId>>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn next_agent_expiry(&self) -> Result<Option<Timestamp>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn repoint_fleet_channel(
            &self,
            _ctx: &WriteCtx,
            _agent: board_core::AgentId,
            _channel: String,
            _session: String,
        ) -> Result<Written<board_core::Agent>, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn accept_fleet_repoint(
            &self,
            _agent: board_core::AgentId,
            _channel: String,
            _pending_session: String,
            _now: Timestamp,
        ) -> Result<bool, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn refuse_fleet_repoint(
            &self,
            _agent: board_core::AgentId,
            _channel: String,
            _pending_session: String,
            _reason: board_core::RepointRefusedReason,
            _now: Timestamp,
        ) -> Result<bool, StoreError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn touch_agent(
            &self,
            _agent: board_core::AgentId,
            _now: Timestamp,
        ) -> Result<(), StoreError> {
            unimplemented!("not used by EventHub tests")
        }

        fn store_id(&self) -> StoreId {
            self.store_id
        }

        fn feed(&self) -> EventFeed {
            EventFeed::from_messages(self.feed.subscribe())
        }

        fn recovery_deadline(&self) -> Option<tokio::time::Instant> {
            self.recovery_limit
                .map(|limit| tokio::time::Instant::now() + limit)
        }

        async fn head(&self) -> StoreResult<Cursor> {
            let gate = self
                .head_gates
                .lock()
                .expect("head gate lock is not poisoned")
                .pop_front();
            let head = self.current_head();
            if let Some(gate) = gate {
                gate.captured.notify_one();
                gate.release.notified().await;
            }
            Ok(head)
        }

        async fn check_cursor(&self, cursor: &Cursor) -> StoreResult<()> {
            if cursor.store_id != self.store_id {
                return Err(StoreError::SnapshotRequired);
            }
            if cursor.is_start() {
                return (cursor.tag == EventTag(0))
                    .then_some(())
                    .ok_or(StoreError::SnapshotRequired);
            }

            let Some(index) = usize::try_from(cursor.seq.0 - 1).ok() else {
                return Err(StoreError::SnapshotRequired);
            };
            let events = self.events.lock().expect("event log lock is not poisoned");
            match events.get(index) {
                Some(event) if event.tag == cursor.tag => Ok(()),
                _ => Err(StoreError::SnapshotRequired),
            }
        }

        async fn lookup_idempotency(
            &self,
            _agent: board_core::AgentId,
            _key: &IdempotencyKey,
            _method: &str,
            _fingerprint: &Fingerprint,
            _now: Timestamp,
        ) -> StoreResult<Option<StoredResult>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn idempotency_method(
            &self,
            _agent: board_core::AgentId,
            _key: &IdempotencyKey,
            _now: Timestamp,
        ) -> StoreResult<Option<String>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn resolve_board(&self, _board: &BoardRef) -> StoreResult<BoardId> {
            unimplemented!("not used by EventHub tests")
        }

        async fn resolve_status(
            &self,
            _board: BoardId,
            _kind: ItemKind,
            _status: &StatusRef,
        ) -> StoreResult<StatusId> {
            unimplemented!("not used by EventHub tests")
        }

        async fn resolve_item(&self, _item: &ItemRef) -> StoreResult<ItemId> {
            unimplemented!("not used by EventHub tests")
        }

        async fn resolve_items(
            &self,
            _refs: &[String],
            _member: Option<AgentId>,
        ) -> StoreResult<Snapshot<Vec<board_core::ResolvedRef>>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn get_board(&self, _board: BoardId) -> StoreResult<Snapshot<BoardWithStatuses>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn list_boards(
            &self,
            _page: PageRequest,
            _member: Option<AgentId>,
        ) -> StoreResult<Page<Board>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn create_board(
            &self,
            _ctx: &WriteCtx,
            _board: NewBoard,
        ) -> StoreResult<Written<BoardWithStatuses>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn update_board(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _patch: BoardPatch,
        ) -> StoreResult<Written<BoardWithStatuses>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn release_board_alias(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _alias: board_core::BoardSlug,
        ) -> StoreResult<Written<BoardWithStatuses>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn delete_board(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
        ) -> StoreResult<Written<u64>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn join_board(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
        ) -> StoreResult<Written<BoardWithStatuses>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn leave_board(&self, _ctx: &WriteCtx, _board: BoardId) -> StoreResult<Written<()>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn add_member(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _agent: board_core::AgentLookup,
            _role: Option<board_core::BoardRole>,
        ) -> StoreResult<Written<board_core::BoardMember>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn remove_member(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _agent: board_core::AgentLookup,
            _release: bool,
        ) -> StoreResult<Written<()>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn watch_board(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _level: board_core::BoardWatchLevel,
        ) -> StoreResult<Written<board_core::BoardWatch>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn unwatch_board(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
        ) -> StoreResult<Written<()>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_board_watches(
            &self,
            _agent: AgentId,
            _page: PageRequest,
        ) -> StoreResult<Page<board_core::BoardWatch>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_members(
            &self,
            _board: BoardId,
            _page: PageRequest,
        ) -> StoreResult<Page<board_core::BoardMember>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn agents_sharing_a_board(
            &self,
            _caller: AgentId,
            _targets: &[AgentId],
        ) -> StoreResult<std::collections::HashSet<AgentId>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_members_with_presence(
            &self,
            _query: board_store::MemberListQuery,
        ) -> StoreResult<Page<board_core::BoardMember>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn set_member_role(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _agent: board_core::AgentLookup,
            _role: board_core::BoardRole,
        ) -> StoreResult<Written<board_core::BoardMember>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn resolve_label(&self, _board: BoardId, _label: &LabelRef) -> StoreResult<LabelId> {
            unimplemented!("not used by EventHub tests")
        }
        async fn create_label(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _label: NewLabel,
        ) -> StoreResult<Written<Label>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_labels(
            &self,
            _board: BoardId,
            _page: PageRequest,
        ) -> StoreResult<Page<Label>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn update_label(
            &self,
            _ctx: &WriteCtx,
            _label: LabelId,
            _patch: LabelPatch,
        ) -> StoreResult<Written<Label>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn delete_label(&self, _ctx: &WriteCtx, _label: LabelId) -> StoreResult<Written<()>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn set_owner(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _owner: SetOwner,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn add_subscribers(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _agents: Vec<AgentId>,
            _level: Option<board_core::SubscriptionLevel>,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn set_subscription_level(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _agent: AgentId,
            _level: board_core::SubscriptionLevel,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn set_waiting_single(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _waiting: board_core::SetWaiting,
            _replace: bool,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn clear_waiting(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _expected: Option<board_core::WaitId>,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn reactivate_wait(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _expected: Option<board_core::WaitId>,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn get_wait(&self, _item: ItemId) -> StoreResult<board_core::WaitRead> {
            unimplemented!("not used by EventHub tests")
        }
        async fn answer_wait(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _answer: board_core::AnswerWait,
            _pre: Precondition,
        ) -> StoreResult<Written<board_store::WaitAnswered>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn remove_subscribers(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _agents: Vec<AgentId>,
            _pre: Precondition,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_statuses(
            &self,
            _board: BoardId,
            _kind: ItemKind,
        ) -> StoreResult<Snapshot<Vec<Status>>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn create_status(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _kind: ItemKind,
            _status: NewStatus,
            _after: Option<StatusId>,
        ) -> StoreResult<Written<Status>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn update_status(
            &self,
            _ctx: &WriteCtx,
            _status: StatusId,
            _patch: StatusPatch,
        ) -> StoreResult<Written<Status>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn reorder_statuses(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _kind: ItemKind,
            _statuses: Vec<StatusId>,
        ) -> StoreResult<Written<Vec<Status>>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn delete_status(
            &self,
            _ctx: &WriteCtx,
            _status: StatusId,
            _move_to: Option<StatusId>,
        ) -> StoreResult<Written<u64>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn get_item(&self, _item: ItemId) -> StoreResult<Snapshot<ItemDetail>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn find_items(
            &self,
            _query: board_store::FindItemsQuery,
            _page: PageRequest,
        ) -> StoreResult<Page<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn query_items(
            &self,
            _query: board_store::FilterQuery,
            _page: PageRequest,
        ) -> StoreResult<Page<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn query_groups(
            &self,
            _query: board_store::GroupQuery,
            _page: PageRequest,
        ) -> StoreResult<board_core::filter::GroupedPage> {
            unimplemented!("not used by EventHub tests")
        }
        async fn facet_counts(
            &self,
            _query: board_store::FilterQuery,
            _property: board_core::filter::Grouping,
        ) -> StoreResult<board_core::filter::FacetCounts> {
            unimplemented!("not used by EventHub tests")
        }
        async fn stats(&self, _query: board_store::StatsQuery) -> StoreResult<board_core::Stats> {
            unimplemented!("not used by EventHub tests")
        }
        async fn query_items_in_scope(
            &self,
            _scope: board_store::CatalogQuery,
            _resolve: board_store::ScopeResolver,
            _page: PageRequest,
        ) -> Result<Page<ItemCard>, board_store::ScopedQueryError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn query_groups_in_scope(
            &self,
            _scope: board_store::CatalogQuery,
            _resolve: board_store::GroupResolver,
            _page: PageRequest,
        ) -> Result<board_core::filter::GroupedPage, board_store::ScopedQueryError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn facet_counts_in_scope(
            &self,
            _scope: board_store::CatalogQuery,
            _resolve: board_store::FacetResolver,
        ) -> Result<board_core::filter::FacetCounts, board_store::ScopedQueryError> {
            unimplemented!("not used by EventHub tests")
        }
        async fn filter_catalog(
            &self,
            _query: board_store::CatalogQuery,
        ) -> StoreResult<board_store::ScopeCatalog> {
            unimplemented!("not used by EventHub tests")
        }
        async fn mentions_of(
            &self,
            _agent: board_core::AgentId,
            _page: PageRequest,
        ) -> StoreResult<board_core::Page<board_core::MentionListItem>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn list_items(
            &self,
            _query: ItemQuery,
            _page: PageRequest,
        ) -> StoreResult<Page<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn get_board_view(
            &self,
            _board: BoardId,
            _kind: ItemKind,
            _per_status: u32,
            _viewer: Option<AgentId>,
        ) -> StoreResult<BoardView> {
            unimplemented!("not used by EventHub tests")
        }

        async fn create_item(
            &self,
            _ctx: &WriteCtx,
            _item: NewItem,
            _key_fingerprint: Option<Fingerprint>,
        ) -> StoreResult<Written<ItemCreated>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn replay_item_key(
            &self,
            _ctx: &WriteCtx,
            _board: BoardId,
            _key: board_core::ItemKey,
            _fingerprint: Fingerprint,
        ) -> StoreResult<Written<ItemCreated>> {
            unimplemented!("not used by EventHub tests")
        }
        async fn update_item(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _patch: ItemPatch,
            _precondition: Precondition,
        ) -> StoreResult<Written<board_store::ItemUpdated>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn move_item(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _to: MoveTo,
            _message: Option<StatusMessage>,
            _precondition: Precondition,
        ) -> StoreResult<Written<board_store::ItemTransition>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn move_item_board(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _to_board: BoardId,
            _status: Option<board_core::StatusRef>,
            _project: Option<board_core::ProjectId>,
            _message: Option<StatusMessage>,
            _precondition: Precondition,
            _attachment_quota_bytes: u64,
        ) -> StoreResult<Written<board_core::ItemBoardMoved>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn claim_item(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _claim: ClaimItem,
            _precondition: Precondition,
        ) -> StoreResult<Written<board_store::ItemTransition>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn claim_next_task(
            &self,
            _ctx: &WriteCtx,
            _claim: ClaimNext,
        ) -> StoreResult<Written<Option<board_store::ItemTransition>>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn release_item(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _release: ReleaseItem,
            _precondition: Precondition,
        ) -> StoreResult<Written<board_store::ItemTransition>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn mark_duplicate(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _of: ItemId,
            _options: board_core::input::MarkDuplicate,
        ) -> StoreResult<Written<board_store::MarkDuplicateResult>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn relate_items(
            &self,
            _ctx: &WriteCtx,
            _a: ItemId,
            _b: ItemId,
        ) -> StoreResult<Written<board_core::RelationRecord>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn unrelate_items(
            &self,
            _ctx: &WriteCtx,
            _a: ItemId,
            _b: ItemId,
        ) -> StoreResult<Written<Option<board_core::RelationRecord>>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn heartbeat_item(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
        ) -> StoreResult<Written<ItemCard>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn delete_item(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _cascade: bool,
            _detach: bool,
            _precondition: Precondition,
        ) -> StoreResult<Written<u64>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn item_history(
            &self,
            _item: ItemId,
            _page: PageRequest,
        ) -> StoreResult<Page<Event>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn item_history_since(
            &self,
            _item: ItemId,
            _since: Option<board_core::ActivitySince>,
            _page: PageRequest,
        ) -> StoreResult<Page<Event>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn item_history_newest_first(
            &self,
            _item: ItemId,
            _since: Option<board_core::ActivitySince>,
            _page: PageRequest,
        ) -> StoreResult<Page<Event>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn activity(
            &self,
            _query: board_core::ActivityQuery,
            _page: PageRequest,
        ) -> StoreResult<Page<Event>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn get_description_revision(
            &self,
            _item: ItemId,
            _revision: u64,
        ) -> StoreResult<Snapshot<board_core::DescriptionRevision>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn purge_description_revisions(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
        ) -> StoreResult<Written<()>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn add_comment_with_options(
            &self,
            _ctx: &WriteCtx,
            _item: ItemId,
            _body: CommentBody,
            _options: board_store::CommentOptions,
        ) -> StoreResult<Written<CommentAdded>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn get_comment(&self, _comment: CommentId) -> StoreResult<Comment> {
            unimplemented!("not used by EventHub tests")
        }

        async fn get_live_comment_body(
            &self,
            _comment: CommentId,
        ) -> StoreResult<Option<CommentBody>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn list_comments(
            &self,
            _item: ItemId,
            _page: PageRequest,
        ) -> StoreResult<Page<Comment>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn list_comments_newest_first(
            &self,
            _item: ItemId,
            _page: PageRequest,
        ) -> StoreResult<Page<Comment>> {
            unimplemented!("not used by EventHub tests")
        }

        async fn add_attachment(
            &self,
            _ctx: &WriteCtx,
            _new: board_store::NewAttachment,
        ) -> StoreResult<Written<board_core::Attachment>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn delete_attachment(
            &self,
            _ctx: &WriteCtx,
            _attachment: board_core::AttachmentId,
            _if_owner: Option<Option<AgentId>>,
        ) -> StoreResult<Written<board_core::Attachment>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn list_attachments(
            &self,
            _item: ItemId,
            _comment: Option<board_core::CommentId>,
            _page: PageRequest,
        ) -> StoreResult<Page<board_core::Attachment>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn get_attachment(
            &self,
            _attachment: board_core::AttachmentId,
        ) -> StoreResult<Snapshot<board_core::Attachment>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn attachment_blob(
            &self,
            _attachment: board_core::AttachmentId,
        ) -> StoreResult<Snapshot<(board_core::Attachment, String)>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn attachment_keys_referenced(
            &self,
            _keys: &[String],
        ) -> StoreResult<std::collections::BTreeSet<String>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn recorded_blob_erasures(
            &self,
            keys: &[String],
        ) -> StoreResult<std::collections::BTreeSet<String>> {
            self.attachment_keys_referenced(keys).await
        }

        async fn attachment_parent_deleted(
            &self,
            _item: ItemId,
            _comment: Option<board_core::CommentId>,
        ) -> StoreResult<bool> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn attachment_admission(
            &self,
            _item: ItemId,
            _comment: Option<board_core::CommentId>,
            _agent: AgentId,
        ) -> StoreResult<board_store::AttachmentAdmission> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn attachment_bytes_total(&self) -> StoreResult<u64> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn backup(
            &self,
            _dest: &std::path::Path,
        ) -> StoreResult<Vec<board_core::BlobDigest>> {
            Err(StoreError::Unavailable(
                "attachments are unused in EventHub tests".into(),
            ))
        }

        async fn events_after(
            &self,
            cursor: &Cursor,
            filter: &EventFilter,
            limit: u32,
        ) -> StoreResult<Vec<Arc<Event>>> {
            let gate = self
                .replay_gates
                .lock()
                .expect("replay gate lock is not poisoned")
                .pop_front();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }

            self.check_cursor(cursor).await?;
            if let Some(error) = self
                .replay_errors
                .lock()
                .expect("replay error lock is not poisoned")
                .pop_front()
            {
                return Err(error);
            }
            let limit = usize::try_from(limit).expect("u32 fits usize on supported targets");
            Ok(self
                .events
                .lock()
                .expect("event log lock is not poisoned")
                .iter()
                .filter(|event| event.seq > cursor.seq && super::matches_filter(filter, event))
                .take(limit)
                .cloned()
                .collect())
        }

        async fn events_after_budgeted(
            &self,
            _cursor: &Cursor,
            _filter: &EventFilter,
            _limit: u32,
        ) -> StoreResult<Vec<Arc<Event>>> {
            unimplemented!("not used by EventHub tests")
        }
    }

    fn event_seq(item: Option<HubItem>) -> u64 {
        match item {
            Some(HubItem::Event(event)) => event.seq.0,
            Some(HubItem::Reset(cursor)) => panic!("unexpected reset at {cursor}"),
            None => panic!("event stream ended unexpectedly"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_resume_samples_head_after_feed_subscription() {
        let store = Arc::new(TestStore::new());
        store.append(None, None);
        let head_gate = Arc::new(HeadGate::new());
        store.arm_head(Arc::clone(&head_gate));
        let hub = EventHub::new(store.clone());
        let subscription = hub.subscribe(EventFilter::default(), None);
        let pending = tokio::spawn(async move {
            let mut subscription = Box::pin(subscription);
            let item = subscription.next().await;
            (item, subscription)
        });

        head_gate.captured.notified().await;
        store.append(None, None);
        head_gate.release.notify_one();
        let (item, subscription) = pending.await.expect("subscription item completes");
        assert_eq!(event_seq(item), 2);
        drop(subscription);
        assert_eq!(hub.subscribers(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_handoff_delivers_write_during_replay_once() {
        let store = Arc::new(TestStore::new());
        store.append(None, None);
        let replay_gate = Arc::new(ReplayGate::new());
        store.arm_replay(Arc::clone(&replay_gate));
        let hub = EventHub::new(store.clone());
        let subscription =
            hub.subscribe(EventFilter::default(), Some(Cursor::start(store.store_id)));
        let first_item = tokio::spawn(async move {
            let mut subscription = Box::pin(subscription);
            let item = subscription.next().await;
            (item, subscription)
        });

        replay_gate.entered.notified().await;
        store.append(None, None);
        replay_gate.release.notify_one();
        let (first, mut subscription) = first_item.await.expect("subscription item completes");
        assert_eq!(event_seq(first), 1);
        assert_eq!(event_seq(subscription.next().await), 2);
        drop(subscription);
        assert_eq!(hub.subscribers(), 0);
    }

    #[tokio::test]
    async fn recovery_delivers_durable_rows_in_order_or_ends_the_stream() {
        let store = Arc::new(TestStore::new());
        let hub = EventHub::new(store.clone());
        let mut live = Box::pin(hub.subscribe(EventFilter::default(), None));
        assert!(futures::poll!(live.next()).is_pending());
        let limit = std::time::Duration::from_secs(3);
        for _ in 0..2 {
            store.record(None, None);
            store.feed.send(FeedMessage::Resync).unwrap();
        }
        for seq in 1..=2 {
            let item = tokio::time::timeout(limit, live.next()).await.unwrap();
            assert_eq!(event_seq(item), seq);
        }
        let cursor = store.current_head();
        store.fail_replay(StoreError::Unavailable(String::new()));
        store.record(None, None);
        store.feed.send(FeedMessage::Resync).unwrap();
        store.append(None, None);
        assert!(
            tokio::time::timeout(limit, live.next())
                .await
                .unwrap()
                .is_none()
        );
        let mut resumed = Box::pin(hub.subscribe(EventFilter::default(), Some(cursor)));
        for seq in 3..=4 {
            let item = tokio::time::timeout(limit, resumed.next()).await.unwrap();
            assert_eq!(event_seq(item), seq);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_without_a_deadline_keeps_the_stream_open() {
        let store = Arc::new(TestStore::new());
        let hub = EventHub::new(store.clone());
        let mut live = Box::pin(hub.subscribe(EventFilter::default(), None));
        assert!(futures::poll!(live.next()).is_pending());

        let gate = Arc::new(ReplayGate::new());
        store.arm_replay(Arc::clone(&gate));
        store.record(None, None);
        store.feed.send(FeedMessage::Resync).unwrap();

        let mut next = Box::pin(live.next());
        assert!(futures::poll!(&mut next).is_pending());
        gate.entered.notified().await;
        tokio::time::advance(std::time::Duration::from_secs(6)).await;
        assert!(futures::poll!(&mut next).is_pending());
        gate.release.notify_one();
        assert_eq!(event_seq(next.await), 1);

        store.append(None, None);
        assert_eq!(event_seq(live.next().await), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_deadline_ends_the_stream_at_the_client_cursor() {
        for resync in [true, false] {
            let store = Arc::new(TestStore {
                recovery_limit: Some(std::time::Duration::from_secs(5)),
                ..TestStore::new()
            });
            let hub = EventHub::new(store.clone());
            let mut live = Box::pin(hub.subscribe(EventFilter::default(), None));
            assert!(futures::poll!(live.next()).is_pending());
            let first = store.append(None, None);
            assert_eq!(event_seq(live.next().await), 1);
            let cursor = Cursor {
                store_id: store.store_id,
                seq: first.seq,
                tag: first.tag,
            };
            let gate = Arc::new(ReplayGate::new());
            store.arm_replay(Arc::clone(&gate));
            if resync {
                store.record(None, None);
                store.feed.send(FeedMessage::Resync).unwrap();
            } else {
                for _ in 0..3 {
                    store.append(None, None);
                }
            }
            let mut next = Box::pin(live.next());
            assert!(futures::poll!(&mut next).is_pending());
            gate.entered.notified().await;
            assert!(matches!(
                tokio::time::timeout(std::time::Duration::from_secs(6), next).await,
                Ok(None)
            ));
            let mut resumed = Box::pin(hub.subscribe(EventFilter::default(), Some(cursor)));
            assert_eq!(event_seq(resumed.next().await), 2);
        }
    }

    // A current-thread runtime makes the lag deterministic: the subscriber
    // cannot run while this item appends synchronously, so the four appends
    // overflow the two-slot feed. On a multi-thread runtime the subscriber
    // could drain the feed between appends, never lag, and leave this test
    // waiting forever for a replay that correctly never happens.
    #[tokio::test(flavor = "current_thread")]
    async fn lag_recovery_replays_with_writes_during_replay() {
        let store = Arc::new(TestStore::new());
        let first = store.append(None, None);
        let replay_gate = Arc::new(ReplayGate::new());
        store.arm_replay(Arc::clone(&replay_gate));
        let hub = EventHub::new(store.clone());
        let subscription = hub.subscribe(
            EventFilter::default(),
            Some(Cursor {
                store_id: store.store_id,
                seq: first.seq,
                tag: first.tag,
            }),
        );
        let first_pending = Arc::new(Notify::new());
        let first_pending_waiter = Arc::clone(&first_pending);
        let subscriber = tokio::spawn(async move {
            let mut subscription = Box::pin(subscription);
            let mut sequences = Vec::new();
            let first_pending_signal = Arc::clone(&first_pending);
            let mut first = Box::pin(subscription.next());
            let first_item = poll_fn(|context| {
                let result = first.as_mut().poll(context);
                if result.is_pending() {
                    first_pending_signal.notify_one();
                }
                result
            })
            .await;
            drop(first);
            sequences.push(event_seq(first_item));
            for _ in 0..4 {
                sequences.push(event_seq(subscription.next().await));
            }
            (sequences, subscription)
        });

        let limit = std::time::Duration::from_secs(3);
        tokio::time::timeout(limit, first_pending_waiter.notified())
            .await
            .unwrap();
        store.record(None, None);
        store.feed.send(FeedMessage::Resync).unwrap();
        for _ in 0..3 {
            store.append(None, None);
        }
        tokio::time::timeout(limit, replay_gate.entered.notified())
            .await
            .unwrap();
        store.append(None, None);
        replay_gate.release.notify_one();

        let (sequences, subscription) = tokio::time::timeout(limit, subscriber)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sequences, vec![2, 3, 4, 5, 6]);
        drop(subscription);
        assert_eq!(hub.subscribers(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_cursor_emits_one_reset_then_closes() {
        let store = Arc::new(TestStore::new());
        store.append(None, None);
        let hub = EventHub::new(store.clone());
        let mut subscription =
            Box::pin(hub.subscribe(EventFilter::default(), Some(Cursor::start(StoreId::new()))));

        match subscription.next().await {
            Some(HubItem::Reset(cursor)) => assert_eq!(cursor, store.current_head()),
            other => panic!("expected one reset, got {other:?}"),
        }
        assert!(subscription.next().await.is_none());
        assert_eq!(hub.subscribers(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_read_limits_emit_one_reset_then_close() {
        for error in [
            StoreError::QueryBusy("no query permit".into()),
            StoreError::QueryBudget("query budget used".into()),
        ] {
            let store = Arc::new(TestStore::new());
            store.append(None, None);
            store.fail_replay(error);
            let hub = EventHub::new(store.clone());
            let mut subscription = Box::pin(
                hub.subscribe(EventFilter::default(), Some(Cursor::start(store.store_id))),
            );

            match subscription.next().await {
                Some(HubItem::Reset(cursor)) => assert_eq!(cursor, store.current_head()),
                other => panic!("expected one reset, got {other:?}"),
            }
            assert!(subscription.next().await.is_none());
            assert_eq!(hub.subscribers(), 0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn board_and_item_filters_apply_to_replay_and_live_events() {
        let store = Arc::new(TestStore::new());
        let board_a = BoardId::new();
        let board_b = BoardId::new();
        let item_a = ItemId::Task(board_core::TaskId::new());
        let item_b = ItemId::Task(board_core::TaskId::new());
        store.append(Some(board_a), Some(item_a));
        store.append(Some(BoardId::new()), Some(item_a));
        store.append(Some(board_a), Some(item_b));
        store.append(Some(board_b), Some(item_b));
        let hub = EventHub::new(store.clone());
        let mut subscription = Box::pin(hub.subscribe(
            EventFilter {
                boards: vec![board_b, board_a, board_b],
                item: Some(item_a),
                member: None,
            },
            Some(Cursor::start(store.store_id)),
        ));

        assert_eq!(event_seq(subscription.next().await), 1);
        store.append(Some(board_a), Some(item_a));
        assert_eq!(event_seq(subscription.next().await), 5);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_unpolled_stream_decrements_subscriber_count() {
        let store = Arc::new(TestStore::new());
        let hub = EventHub::new(store);
        let subscription = hub.subscribe(EventFilter::default(), None);

        assert_eq!(hub.subscribers(), 1);
        drop(subscription);
        assert_eq!(hub.subscribers(), 0);
    }

    #[tokio::test]
    async fn a_store_without_resolve_items_omits_the_feature() {
        use board_core::{ActorRef, AgentId, AgentName, AgentRef, TokenDigest};
        use board_protocol::{
            ErrorCode, feature,
            rpc::{Request, RequestBody, RequestMeta, ResolveItemsParams},
        };
        let meta = || crate::DaemonMeta {
            version: "0.1.0".into(),
            build: "test".into(),
            pid: 1,
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        };
        let stub = crate::Board::new(Arc::new(TestStore::new()), meta());
        assert!(!stub.manifest().has_feature(feature::ITEM_RESOLVE_REFS));
        assert!(!stub.manifest().has_method("resolve_items"));
        let req = Request {
            body: RequestBody::ResolveItems(ResolveItemsParams {
                refs: vec!["ops#1".into()],
            }),
            meta: RequestMeta::default(),
        };
        let caller = ActorRef::Agent {
            agent: AgentRef {
                id: AgentId::new(),
                name: AgentName::parse("caller").expect("name"),
                presence: None,
            },
            token_digest: TokenDigest::new([1; 32]),
        };
        let err = stub.dispatch(req, &caller).await.expect_err("unsupported");
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(
            err.message,
            "item reference resolution is not supported by this store"
        );
        assert!(!err.retryable);
        assert_eq!(
            err.details,
            Some(serde_json::json!({"reason": "store_unsupported"}))
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let db = board_store_sqlite::SqliteStore::open(&dir.path().join("board.db")).expect("db");
        let full = crate::Board::new(Arc::new(db), meta());
        assert!(full.manifest().has_feature(feature::ITEM_RESOLVE_REFS));
        assert!(full.manifest().has_method("resolve_items"));
        let supported = full.manifest();
        let unsupported = stub.manifest();
        for (manifest, enabled) in [(&supported, true), (&unsupported, false)] {
            assert_eq!(manifest.has_feature(feature::FAVORITES), enabled);
            assert_eq!(
                manifest
                    .events
                    .iter()
                    .any(|kind| kind == "favorites_changed"),
                enabled
            );
        }
        for method in ["favorite", "unfavorite", "list_favorites"] {
            assert!(supported.has_method(method));
            assert!(!unsupported.has_method(method));
            let params = if method == "list_favorites" {
                serde_json::json!({})
            } else {
                serde_json::json!({"item":"ops#1"})
            };
            let request =
                serde_json::from_value(serde_json::json!({"method":method,"params":params}))
                    .expect("request");
            let error = stub
                .dispatch(request, &caller)
                .await
                .expect_err("unsupported");
            assert_eq!(error.code, ErrorCode::Unsupported);
        }
        for request in [
            serde_json::json!({"method":"parse_filter","params":{"text":"favorite:me"}}),
            serde_json::json!({"method":"query_items","params":{
                "all_boards":true,"kind":"task","filter":"(favorite:me OR priority:high)"
            }}),
            serde_json::json!({"method":"facet_counts","params":{
                "all_boards":true,"kind":"project","property":"priority",
                "filter_expr":{"all":[{"field":"favorite","op":"is","values":["me"]}]}
            }}),
        ] {
            let request = serde_json::from_value(request).expect("filter request");
            let error = stub
                .dispatch(request, &caller)
                .await
                .expect_err("unsupported filter");
            assert_eq!(error.code, ErrorCode::Unsupported);
        }
    }

    fn gap_meta() -> crate::DaemonMeta {
        crate::DaemonMeta {
            version: "0.1.0".into(),
            build: "test".into(),
            pid: 1,
            started_at: Timestamp(1),
            http_url: None,
            fleet_bin: None,
        }
    }

    fn gap_caller() -> board_core::ActorRef {
        board_core::ActorRef::Agent {
            agent: board_core::AgentRef {
                id: AgentId::new(),
                name: board_core::AgentName::parse("caller").expect("name"),
                presence: None,
            },
            token_digest: board_core::TokenDigest::new([1; 32]),
        }
    }

    fn delete_board_request(
        meta: board_protocol::rpc::RequestMeta,
    ) -> board_protocol::rpc::Request {
        board_protocol::rpc::Request {
            body: board_protocol::rpc::RequestBody::DeleteBoard(
                board_protocol::rpc::DeleteBoardParams {
                    board: BoardRef::Id(BoardId::new()),
                },
            ),
            meta,
        }
    }

    #[tokio::test]
    async fn store_gaps_leave_the_manifest_and_gate_the_methods() {
        use board_protocol::{ErrorCode, feature, rpc::RequestMeta};
        let gaps = board_store::StoreGaps {
            methods: &["delete_board", "stats", "find_items"],
            features: &[
                "attachments",
                "stats",
                "item.title_search",
                "wait.target_expired",
            ],
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let blobs = board_blob::LocalBlobStore::open(dir.path().join("blobs"))
            .await
            .expect("blob store");
        let limits = crate::attachments::AttachmentLimits::new(1024, 4096).expect("limits");
        let gapped = crate::Board::new(
            Arc::new(TestStore::new().with_gaps(gaps, false)),
            gap_meta(),
        )
        .with_attachments(Arc::new(blobs), board_blob::BlobLock::default(), limits);
        let manifest = gapped.manifest();
        assert!(!manifest.has_method("delete_board") && !manifest.has_method("stats"));
        assert!(!manifest.has_method("find_items"));
        assert!(!manifest.has_feature(feature::ITEM_TITLE_SEARCH));
        assert!(!manifest.has_feature(feature::WAIT_TARGET_EXPIRED));
        assert!(
            !manifest.has_feature(feature::ATTACHMENTS) && !manifest.has_feature(feature::STATS)
        );
        assert!(manifest.has_method("create_board") && manifest.has_feature(feature::QUERY));
        assert!(!manifest.has_feature(feature::ATTACHMENT_PATHS));
        let limits = manifest.limits.expect("limits stay");
        assert!(limits.attachment_max_bytes.is_none());
        assert!(limits.attachment_board_quota_bytes.is_none());
        assert!(limits.attachment_total_bytes.is_none());
        assert!(limits.wait_questions_max.is_some() && limits.filter_max_conditions.is_some());

        let err = gapped
            .dispatch(delete_board_request(RequestMeta::default()), &gap_caller())
            .await
            .expect_err("gated");
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(err.message, "board deletion is not supported by this store");
        assert!(!err.retryable);
        assert_eq!(
            err.details,
            Some(serde_json::json!({"reason": "store_unsupported"}))
        );

        assert_ne!(manifest.reactions, Vec::<String>::new());

        let no_reactions = board_store::StoreGaps {
            methods: &["react", "unreact", "list_reactions"],
            features: &["comment.reactions"],
        };
        let manifest = crate::Board::new(
            Arc::new(TestStore::new().with_gaps(no_reactions, false)),
            gap_meta(),
        )
        .manifest();
        assert_eq!(manifest.reactions, Vec::<String>::new());
        assert!(!manifest.has_feature(feature::COMMENT_REACTIONS));
        assert!(
            !manifest.has_method("react")
                && !manifest.has_method("unreact")
                && !manifest.has_method("list_reactions")
        );

        let open = crate::Board::new(Arc::new(TestStore::new()), gap_meta()).manifest();
        assert!(open.has_method("delete_board") && open.has_method("stats"));
        assert!(open.has_feature(feature::STATS));
        assert!(open.has_feature(feature::COMMENT_REACTIONS) && !open.reactions.is_empty());
        let dir = tempfile::tempdir().expect("tempdir");
        let db = board_store_sqlite::SqliteStore::open(&dir.path().join("board.db")).expect("db");
        assert_eq!(db.gaps(), board_store::StoreGaps::default());
    }

    #[tokio::test]
    async fn a_gated_write_answers_before_any_check_or_write() {
        use board_protocol::{ErrorCode, rpc::RequestMeta};
        let gaps = board_store::StoreGaps {
            methods: &["delete_board"],
            features: &[],
        };
        let store = Arc::new(TestStore::new().with_gaps(gaps, true));
        store.append(None, None);
        let head = store.current_head();
        let board = crate::Board::new(store.clone(), gap_meta());
        // A caller that is not the local administrator and names another
        // agent fails the checked dispatch with `forbidden`. The gate runs
        // ahead of that dispatch and of any hosted write scope.
        let meta = RequestMeta {
            on_behalf_of: Some(AgentId::new()),
            ..RequestMeta::default()
        };
        let err = board
            .dispatch(delete_board_request(meta), &gap_caller())
            .await
            .expect_err("gated");
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(store.current_head(), head);
    }

    #[tokio::test]
    async fn the_delivery_worker_stays_off_for_a_store_without_delivery() {
        let gaps = board_store::StoreGaps {
            methods: &[],
            features: &["inbox.delivery"],
        };
        let board = crate::Board::new(
            Arc::new(TestStore::new().with_gaps(gaps, false)),
            gap_meta(),
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let config = crate::delivery::DeliveryConfig {
            home: dir.path().to_path_buf(),
            allow_remote_https: false,
            fleet_bin: None,
        };
        let worker = board.start_delivery(config).expect("start");
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), worker).await;
        assert!(
            matches!(ended, Ok(Ok(()))),
            "the worker task ends immediately"
        );
        assert!(board.delivery.get().is_none());
    }
}
