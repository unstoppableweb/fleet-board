//! Durable RPC retry behavior, including a deterministic reference-resolution race.
use board_core::input::{
    BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, MoveTo, NewBoard, NewItem, NewStatus,
    Precondition, ReleaseItem, SetOwner, StatusPatch,
};
use board_core::input::{LabelPatch, NewLabel};
use board_core::{
    ActorRef, Board as DomainBoard, BoardId, BoardRef, Comment, CommentBody, CommentId, Cursor,
    Event, Fingerprint, IdempotencyKey, ItemCard, ItemDetail, ItemId, ItemRef, Page, PageRequest,
    Status, StatusId, StatusRef, StoreId, Timestamp,
};
use board_core::{AgentId, ItemKind, Label, LabelId, LabelRef, StatusMessage};
use board_daemon::{Board, DaemonMeta};
use board_protocol::{ErrorCode, Request};
use board_store::{
    AgentListQuery, BoardView, BoardWithStatuses, CommentAdded, EventFeed, EventFilter,
    ItemCreated, MemberListQuery, Snapshot, Store, StoreError, StoredResult, WriteCtx, Written,
};
use board_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::sync::Notify;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug)]
pub(super) struct GateStore {
    inner: Arc<dyn Store>,
    pub(super) missed: Notify,
    pub(super) committed: Notify,
    lookups: AtomicUsize,
    auth_lookup_gate: AtomicBool,
    harness_update_gate: AtomicBool,
    credential_gate: AtomicBool,
    before_credential_gate: AtomicBool,
    delete_before_create: Option<ItemId>,
    report_unknown_create: bool,
    report_unknown_touch: AtomicBool,
    report_unknown_upload: bool,
    key_miss_gate: AtomicBool,
    ledger: LedgerGate,
}

/// Pauses or fails one later idempotency lookup of a test.
#[derive(Debug, Default)]
pub(super) struct LedgerGate {
    /// Pauses the second lookup before it reads, as the first after its miss.
    pause_second: bool,
    /// Fails the lookup with this number (0 is the first) once.
    fail: Option<usize>,
    failed: AtomicBool,
    /// Fails the next attachment parent read once.
    fail_parent: AtomicBool,
    fail_probe_cursor: AtomicBool,
}

impl GateStore {
    /// A gate whose first idempotency lookup waits after its miss, and no
    /// other gate (the attachment tests' writer-level replay race).
    pub(super) fn around(inner: Arc<dyn Store>) -> Self {
        Self {
            inner,
            missed: Notify::new(),
            committed: Notify::new(),
            lookups: AtomicUsize::new(0),
            auth_lookup_gate: AtomicBool::new(false),
            harness_update_gate: AtomicBool::new(false),
            credential_gate: AtomicBool::new(false),
            before_credential_gate: AtomicBool::new(false),
            delete_before_create: None,
            report_unknown_create: false,
            report_unknown_touch: AtomicBool::new(false),
            report_unknown_upload: false,
            key_miss_gate: AtomicBool::new(false),
            ledger: LedgerGate::default(),
        }
    }

    /// Pauses the second idempotency lookup before it reads.
    pub(super) fn pause_second_lookup(mut self) -> Self {
        self.ledger.pause_second = true;
        self
    }

    /// Fails idempotency lookup `number` (0 is the first) once.
    pub(super) fn fail_lookup(mut self, number: usize) -> Self {
        self.ledger.fail = Some(number);
        self
    }

    pub(super) fn report_unknown_upload(mut self) -> Self {
        self.report_unknown_upload = true;
        self.committed.notify_one();
        self
    }

    /// Fails the next attachment parent read once.
    pub(super) fn fail_parent_read(self) -> Self {
        self.ledger.fail_parent.store(true, Ordering::Release);
        self
    }

    pub(super) fn hold_next_token_lookup(&self, armed: bool) -> bool {
        self.auth_lookup_gate.swap(armed, Ordering::AcqRel)
    }
}

#[async_trait::async_trait]
impl Store for GateStore {
    async fn pending_blob_erasures(&self) -> Result<Vec<String>, StoreError> {
        self.inner.pending_blob_erasures().await
    }
    async fn checked_blob_erasures(&self) -> Result<Vec<(String, bool)>, StoreError> {
        self.inner.checked_blob_erasures().await
    }
    async fn checked_blob_erasures_with_generation(
        &self,
    ) -> Result<Vec<(String, bool, Option<i64>)>, StoreError> {
        self.inner.checked_blob_erasures_with_generation().await
    }
    async fn comment_blob_erasures(&self, comment: CommentId) -> Result<Vec<String>, StoreError> {
        self.inner.comment_blob_erasures(comment).await
    }
    async fn delete_blob_erasures(
        &self,
        source: board_store::ErasureSource,
    ) -> Result<Vec<String>, StoreError> {
        self.inner.delete_blob_erasures(source).await
    }
    async fn deleted_at(
        &self,
        cursor: &Cursor,
        kind: board_store::DeletedKind,
    ) -> Result<Option<board_store::ErasureSource>, StoreError> {
        self.inner.deleted_at(cursor, kind).await
    }
    async fn finish_blob_erasures(
        &self,
        done: Vec<board_store::BlobErasure>,
    ) -> Result<(), StoreError> {
        self.inner.finish_blob_erasures(done).await
    }
    async fn record_blob_erasure(&self, key: String) -> Result<(), StoreError> {
        self.inner.record_blob_erasure(key).await
    }
    async fn claim_delivery(
        &self,
        now: board_core::Timestamp,
        excluded: &board_store::ChannelExclusion,
    ) -> Result<Option<board_store::DeliveryBatch>, board_store::StoreError> {
        self.inner.claim_delivery(now, excluded).await
    }
    async fn finish_delivery_with_failure(
        &self,
        batch: &board_store::DeliveryBatch,
        outcome: board_store::DeliveryOutcome,
        failure: Option<board_core::DeliveryFailure>,
        now: board_core::Timestamp,
    ) -> Result<(), board_store::StoreError> {
        self.inner
            .finish_delivery_with_failure(batch, outcome, failure, now)
            .await
    }
    async fn renew_delivery(
        &self,
        batch: &board_store::DeliveryBatch,
        now: Timestamp,
    ) -> Result<bool, board_store::StoreError> {
        self.inner.renew_delivery(batch, now).await
    }
    async fn delivery_is_current(
        &self,
        batch: &board_store::DeliveryBatch,
    ) -> Result<bool, board_store::StoreError> {
        self.inner.delivery_is_current(batch).await
    }
    async fn delivery_counts(
        &self,
    ) -> Result<std::collections::BTreeMap<String, u64>, board_store::StoreError> {
        self.inner.delivery_counts().await
    }
    async fn next_delivery_due(
        &self,
        excluded: &board_store::ChannelExclusion,
    ) -> Result<Option<board_core::Timestamp>, board_store::StoreError> {
        self.inner.next_delivery_due(excluded).await
    }
    async fn maintain_deliveries(
        &self,
        now: board_core::Timestamp,
    ) -> Result<(), board_store::StoreError> {
        self.inner.maintain_deliveries(now).await
    }
    async fn claim_channel_probes(
        &self,
        now: board_core::Timestamp,
        agent: Option<board_core::AgentId>,
        limit: u32,
    ) -> Result<Vec<board_store::ChannelProbe>, board_store::StoreError> {
        self.inner.claim_channel_probes(now, agent, limit).await
    }
    async fn test_delivery_succeeded(
        &self,
        agent: board_core::AgentId,
        channel: &str,
        now: board_core::Timestamp,
    ) -> Result<(), board_store::StoreError> {
        self.inner
            .test_delivery_succeeded(agent, channel, now)
            .await
    }
    async fn delivery_probe_failed(
        &self,
        agent: board_core::AgentId,
        channel: &str,
        failure: board_core::DeliveryFailure,
        now: board_core::Timestamp,
    ) -> Result<(), board_store::StoreError> {
        self.inner
            .delivery_probe_failed(agent, channel, failure, now)
            .await
    }
    async fn inbox_hook(
        &self,
        agent: board_core::AgentId,
        session: &str,
        limit: u32,
    ) -> Result<board_store::HookMessages, board_store::StoreError> {
        self.inner.inbox_hook(agent, session, limit).await
    }
    async fn ack_inbox_hook(
        &self,
        ctx: &board_store::WriteCtx,
        session: String,
        through: board_core::Seq,
    ) -> Result<board_store::Written<board_core::Seq>, board_store::StoreError> {
        self.inner.ack_inbox_hook(ctx, session, through).await
    }

    /// Subscribes before replaying the private inbox log.
    fn inbox_feed(&self) -> board_store::InboxFeed {
        self.inner.inbox_feed()
    }
    /// Reads this agent's latest private cursor, retained after event pruning.
    async fn inbox_head(&self, agent: AgentId) -> Result<Cursor, StoreError> {
        self.inner.inbox_head(agent).await
    }
    /// Sends a direct message atomically to the resolved active recipients.
    async fn send_message(
        &self,
        ctx: &WriteCtx,
        message: board_store::SendMessage,
    ) -> Result<Written<board_store::MessageSent>, StoreError> {
        self.inner.send_message(ctx, message).await
    }
    /// Lists only the specified agent's inbox, newest first, in one snapshot.
    async fn list_inbox(
        &self,
        agent: AgentId,
        filter: board_store::InboxFilter,
        page: PageRequest,
    ) -> Result<board_store::InboxPage, StoreError> {
        self.inner.list_inbox(agent, filter, page).await
    }
    /// Returns full messages and atomically marks previously unread rows read.
    async fn read_messages(
        &self,
        ctx: &WriteCtx,
        ids: Vec<board_core::MessageId>,
    ) -> Result<Written<Vec<board_core::Message>>, StoreError> {
        self.inner.read_messages(ctx, ids).await
    }
    /// Marks the caller's ids, or every unread row when ids is None.
    async fn mark_read(
        &self,
        ctx: &WriteCtx,
        ids: Option<Vec<board_core::MessageId>>,
    ) -> Result<Written<Vec<board_core::MessageId>>, StoreError> {
        self.inner.mark_read(ctx, ids).await
    }
    /// Reads the transactionally maintained total without scanning messages.
    async fn unread_count(&self, agent: AgentId) -> Result<u64, StoreError> {
        self.inner.unread_count(agent).await
    }
    /// Reads the maintained unread total and grouped topic counts.
    async fn inbox_counts(&self, agent: AgentId) -> Result<board_store::InboxCounts, StoreError> {
        self.inner.inbox_counts(agent).await
    }
    /// Replays this recipient's log only, validating the cursor and horizon.
    async fn inbox_after(
        &self,
        agent: AgentId,
        cursor: &Cursor,
        limit: u32,
    ) -> Result<Vec<Arc<board_core::InboxEvent>>, StoreError> {
        self.inner.inbox_after(agent, cursor, limit).await
    }
    /// Reads daemon-wide settings.
    async fn get_settings(&self) -> Result<Snapshot<board_core::Settings>, StoreError> {
        self.inner.get_settings().await
    }
    async fn set_settings(
        &self,
        ctx: &WriteCtx,
        patch: board_core::SettingsPatch,
    ) -> Result<Written<board_core::Settings>, StoreError> {
        self.inner.set_settings(ctx, patch).await
    }

    async fn register_agent(
        &self,
        ctx: &WriteCtx,
        new: board_core::NewAgent,
        digest: board_core::TokenDigest,
    ) -> Result<Written<board_core::Agent>, StoreError> {
        self.inner.register_agent(ctx, new, digest).await
    }
    async fn agent_by_token(
        &self,
        digest: &board_core::TokenDigest,
    ) -> Result<Option<board_core::Agent>, StoreError> {
        let result = self.inner.agent_by_token(digest).await?;
        if self.auth_lookup_gate.swap(false, Ordering::Relaxed) {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        Ok(result)
    }
    async fn get_agent(
        &self,
        agent: &board_core::AgentLookup,
    ) -> Result<board_core::Agent, StoreError> {
        self.inner.get_agent(agent).await
    }
    async fn list_agents(&self, page: PageRequest) -> Result<Page<board_core::Agent>, StoreError> {
        self.inner.list_agents(page).await
    }
    async fn list_agents_filtered(
        &self,
        query: AgentListQuery,
    ) -> Result<Page<board_core::Agent>, StoreError> {
        self.inner.list_agents_filtered(query).await
    }
    async fn update_agent(
        &self,
        ctx: &WriteCtx,
        agent: board_core::AgentId,
        patch: board_core::AgentPatch,
    ) -> Result<Written<board_core::Agent>, StoreError> {
        if patch.harness_ref.is_some()
            && matches!(&ctx.actor, ActorRef::Agent { .. })
            && self.harness_update_gate.swap(false, Ordering::Relaxed)
        {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        self.inner.update_agent(ctx, agent, patch).await
    }
    async fn rotate_agent_token(
        &self,
        ctx: &WriteCtx,
        agent: board_core::AgentId,
        digest: board_core::TokenDigest,
    ) -> Result<Written<board_core::Agent>, StoreError> {
        if self.before_credential_gate.swap(false, Ordering::Relaxed) {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        let written = self.inner.rotate_agent_token(ctx, agent, digest).await?;
        if self.credential_gate.swap(false, Ordering::Relaxed) {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        Ok(written)
    }
    async fn disable_agent(
        &self,
        ctx: &WriteCtx,
        agent: board_core::AgentId,
    ) -> Result<Written<board_core::Agent>, StoreError> {
        let written = self.inner.disable_agent(ctx, agent).await?;
        if self.credential_gate.swap(false, Ordering::Relaxed) {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        Ok(written)
    }
    async fn expire_agents(
        &self,
        ctx: &WriteCtx,
        limit: u32,
    ) -> Result<Written<Vec<board_core::AgentId>>, StoreError> {
        self.inner.expire_agents(ctx, limit).await
    }
    async fn next_agent_expiry(&self) -> Result<Option<Timestamp>, StoreError> {
        self.inner.next_agent_expiry().await
    }
    async fn repoint_fleet_channel(
        &self,
        ctx: &WriteCtx,
        agent: board_core::AgentId,
        channel: String,
        session: String,
    ) -> Result<Written<board_core::Agent>, StoreError> {
        self.inner
            .repoint_fleet_channel(ctx, agent, channel, session)
            .await
    }
    async fn accept_fleet_repoint(
        &self,
        agent: board_core::AgentId,
        channel: String,
        pending_session: String,
        now: Timestamp,
    ) -> Result<bool, StoreError> {
        self.inner
            .accept_fleet_repoint(agent, channel, pending_session, now)
            .await
    }
    async fn refuse_fleet_repoint(
        &self,
        agent: board_core::AgentId,
        channel: String,
        pending_session: String,
        reason: board_core::RepointRefusedReason,
        now: Timestamp,
    ) -> Result<bool, StoreError> {
        self.inner
            .refuse_fleet_repoint(agent, channel, pending_session, reason, now)
            .await
    }
    async fn touch_agent(
        &self,
        agent: board_core::AgentId,
        now: Timestamp,
    ) -> Result<(), StoreError> {
        if self.report_unknown_touch.swap(false, Ordering::Relaxed) {
            return Err(StoreError::WriteOutcomeUnknown);
        }
        self.inner.touch_agent(agent, now).await
    }

    fn store_id(&self) -> StoreId {
        self.inner.store_id()
    }
    fn feed(&self) -> EventFeed {
        self.inner.feed()
    }
    async fn lookup_idempotency(
        &self,
        agent: board_core::AgentId,
        key: &IdempotencyKey,
        method: &str,
        fingerprint: &Fingerprint,
        now: Timestamp,
    ) -> Result<Option<StoredResult>, StoreError> {
        let number = self.lookups.load(Ordering::Relaxed);
        if self.ledger.fail == Some(number) && !self.ledger.failed.swap(true, Ordering::AcqRel) {
            return Err(StoreError::Unavailable(
                "scripted ledger read failure".to_owned(),
            ));
        }
        if self.ledger.pause_second && number == 1 {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        let result = self
            .inner
            .lookup_idempotency(agent, key, method, fingerprint, now)
            .await?;
        if self.lookups.fetch_add(1, Ordering::Relaxed) == 0 {
            assert!(result.is_none());
            self.missed.notify_one();
            self.committed.notified().await;
        }
        Ok(result)
    }
    async fn idempotency_method(
        &self,
        agent: board_core::AgentId,
        key: &IdempotencyKey,
        now: Timestamp,
    ) -> Result<Option<String>, StoreError> {
        self.inner.idempotency_method(agent, key, now).await
    }
    async fn head(&self) -> Result<Cursor, StoreError> {
        if self.ledger.fail_probe_cursor.swap(false, Ordering::AcqRel) {
            return Err(StoreError::Unavailable("test hook".to_owned()));
        }
        self.inner.head().await
    }
    async fn check_cursor(&self, cursor: &Cursor) -> Result<(), StoreError> {
        self.inner.check_cursor(cursor).await
    }
    async fn resolve_board(&self, board: &BoardRef) -> Result<BoardId, StoreError> {
        self.inner.resolve_board(board).await
    }
    async fn resolve_status(
        &self,
        board: BoardId,
        kind: ItemKind,
        status: &StatusRef,
    ) -> Result<StatusId, StoreError> {
        self.inner.resolve_status(board, kind, status).await
    }
    async fn resolve_item(&self, item: &ItemRef) -> Result<ItemId, StoreError> {
        let result = self.inner.resolve_item(item).await;
        if matches!(item, ItemRef::Key(..))
            && result
                .as_ref()
                .is_err_and(|e| matches!(e, StoreError::NotFound { .. }))
            && self.key_miss_gate.swap(false, Ordering::Relaxed)
        {
            self.missed.notify_one();
            self.committed.notified().await;
        }
        result
    }
    async fn resolve_items(
        &self,
        refs: &[String],
        member: Option<AgentId>,
    ) -> Result<Snapshot<Vec<board_core::ResolvedRef>>, StoreError> {
        self.inner.resolve_items(refs, member).await
    }
    async fn get_board(&self, board: BoardId) -> Result<Snapshot<BoardWithStatuses>, StoreError> {
        self.inner.get_board(board).await
    }
    async fn list_boards(
        &self,
        page: PageRequest,
        member: Option<AgentId>,
    ) -> Result<Page<DomainBoard>, StoreError> {
        self.inner.list_boards(page, member).await
    }
    async fn create_board(
        &self,
        ctx: &WriteCtx,
        board: NewBoard,
    ) -> Result<Written<BoardWithStatuses>, StoreError> {
        self.inner.create_board(ctx, board).await
    }
    async fn update_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        patch: BoardPatch,
    ) -> Result<Written<BoardWithStatuses>, StoreError> {
        self.inner.update_board(ctx, board, patch).await
    }
    async fn release_board_alias(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        alias: board_core::BoardSlug,
    ) -> Result<Written<BoardWithStatuses>, StoreError> {
        self.inner.release_board_alias(ctx, board, alias).await
    }
    async fn delete_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<u64>, StoreError> {
        self.inner.delete_board(ctx, board).await
    }
    async fn join_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<BoardWithStatuses>, StoreError> {
        self.inner.join_board(ctx, board).await
    }
    async fn leave_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<()>, StoreError> {
        self.inner.leave_board(ctx, board).await
    }
    async fn add_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: board_core::AgentLookup,
        role: Option<board_core::BoardRole>,
    ) -> Result<Written<board_core::BoardMember>, StoreError> {
        self.inner.add_member(ctx, board, agent, role).await
    }
    async fn remove_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: board_core::AgentLookup,
        release: bool,
    ) -> Result<Written<()>, StoreError> {
        self.inner.remove_member(ctx, board, agent, release).await
    }
    async fn watch_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        level: board_core::BoardWatchLevel,
    ) -> Result<Written<board_core::BoardWatch>, StoreError> {
        self.inner.watch_board(ctx, board, level).await
    }
    async fn unwatch_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<()>, StoreError> {
        self.inner.unwatch_board(ctx, board).await
    }
    async fn list_board_watches(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<Page<board_core::BoardWatch>, StoreError> {
        self.inner.list_board_watches(agent, page).await
    }
    async fn list_members(
        &self,
        board: BoardId,
        page: PageRequest,
    ) -> Result<Page<board_core::BoardMember>, StoreError> {
        self.inner.list_members(board, page).await
    }
    async fn agents_sharing_a_board(
        &self,
        caller: AgentId,
        targets: &[AgentId],
    ) -> Result<std::collections::HashSet<AgentId>, StoreError> {
        self.inner.agents_sharing_a_board(caller, targets).await
    }
    async fn list_members_with_presence(
        &self,
        query: MemberListQuery,
    ) -> Result<Page<board_core::BoardMember>, StoreError> {
        self.inner.list_members_with_presence(query).await
    }
    async fn set_member_role(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: board_core::AgentLookup,
        role: board_core::BoardRole,
    ) -> Result<Written<board_core::BoardMember>, StoreError> {
        self.inner.set_member_role(ctx, board, agent, role).await
    }
    async fn resolve_label(&self, board: BoardId, label: &LabelRef) -> Result<LabelId, StoreError> {
        self.inner.resolve_label(board, label).await
    }
    async fn create_label(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        label: NewLabel,
    ) -> Result<Written<Label>, StoreError> {
        self.inner.create_label(ctx, board, label).await
    }
    async fn list_labels(
        &self,
        board: BoardId,
        page: PageRequest,
    ) -> Result<Page<Label>, StoreError> {
        self.inner.list_labels(board, page).await
    }
    async fn update_label(
        &self,
        ctx: &WriteCtx,
        label: LabelId,
        patch: LabelPatch,
    ) -> Result<Written<Label>, StoreError> {
        self.inner.update_label(ctx, label, patch).await
    }
    async fn delete_label(
        &self,
        ctx: &WriteCtx,
        label: LabelId,
    ) -> Result<Written<()>, StoreError> {
        self.inner.delete_label(ctx, label).await
    }
    async fn set_owner(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        owner: SetOwner,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner.set_owner(ctx, item, owner, pre).await
    }
    async fn add_subscribers(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        agents: Vec<AgentId>,
        level: Option<board_core::SubscriptionLevel>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner
            .add_subscribers(ctx, item, agents, level, pre)
            .await
    }
    async fn set_subscription_level(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        agent: AgentId,
        level: board_core::SubscriptionLevel,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner
            .set_subscription_level(ctx, item, agent, level, pre)
            .await
    }
    async fn ask(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        waiting: board_core::SetWaiting,
        replace: bool,
        pre: Precondition,
    ) -> Result<Written<board_store::WaitSet>, StoreError> {
        self.inner.ask(ctx, item, waiting, replace, pre).await
    }
    async fn set_waiting_single(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        waiting: board_core::SetWaiting,
        replace: bool,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner
            .set_waiting_single(ctx, item, waiting, replace, pre)
            .await
    }
    async fn clear_waiting(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        expected: Option<board_core::WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner.clear_waiting(ctx, item, expected, pre).await
    }
    async fn reactivate_wait(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        expected: Option<board_core::WaitId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner.reactivate_wait(ctx, item, expected, pre).await
    }
    async fn get_wait(&self, item: ItemId) -> Result<board_core::WaitRead, StoreError> {
        self.inner.get_wait(item).await
    }
    async fn answer_wait(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        answer: board_core::AnswerWait,
        pre: Precondition,
    ) -> Result<Written<board_store::WaitAnswered>, StoreError> {
        self.inner.answer_wait(ctx, item, answer, pre).await
    }
    async fn remove_subscribers(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        agents: Vec<AgentId>,
        pre: Precondition,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner.remove_subscribers(ctx, item, agents, pre).await
    }
    async fn list_statuses(
        &self,
        board: BoardId,
        kind: ItemKind,
    ) -> Result<Snapshot<Vec<Status>>, StoreError> {
        self.inner.list_statuses(board, kind).await
    }
    async fn create_status(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        kind: ItemKind,
        status: NewStatus,
        after: Option<StatusId>,
    ) -> Result<Written<Status>, StoreError> {
        self.inner
            .create_status(ctx, board, kind, status, after)
            .await
    }
    async fn update_status(
        &self,
        ctx: &WriteCtx,
        status: StatusId,
        patch: StatusPatch,
    ) -> Result<Written<Status>, StoreError> {
        self.inner.update_status(ctx, status, patch).await
    }
    async fn reorder_statuses(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        kind: ItemKind,
        statuses: Vec<StatusId>,
    ) -> Result<Written<Vec<Status>>, StoreError> {
        self.inner
            .reorder_statuses(ctx, board, kind, statuses)
            .await
    }
    async fn delete_status(
        &self,
        ctx: &WriteCtx,
        status: StatusId,
        move_to: Option<StatusId>,
    ) -> Result<Written<u64>, StoreError> {
        self.inner.delete_status(ctx, status, move_to).await
    }
    async fn get_item(&self, item: ItemId) -> Result<Snapshot<ItemDetail>, StoreError> {
        self.inner.get_item(item).await
    }
    async fn find_items(
        &self,
        query: board_store::FindItemsQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError> {
        self.inner.find_items(query, page).await
    }
    async fn unified_column(
        &self,
        query: board_store::UnifiedColumnQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError> {
        self.inner.unified_column(query, page).await
    }
    async fn query_items(
        &self,
        query: board_store::FilterQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError> {
        self.inner.query_items(query, page).await
    }
    async fn query_groups(
        &self,
        query: board_store::GroupQuery,
        page: PageRequest,
    ) -> Result<board_core::filter::GroupedPage, StoreError> {
        self.inner.query_groups(query, page).await
    }
    async fn facet_counts(
        &self,
        query: board_store::FilterQuery,
        property: board_core::filter::Grouping,
    ) -> Result<board_core::filter::FacetCounts, StoreError> {
        self.inner.facet_counts(query, property).await
    }
    async fn stats(&self, query: board_store::StatsQuery) -> Result<board_core::Stats, StoreError> {
        self.inner.stats(query).await
    }
    async fn query_items_in_scope(
        &self,
        scope: board_store::CatalogQuery,
        resolve: board_store::ScopeResolver,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, board_store::ScopedQueryError> {
        self.inner.query_items_in_scope(scope, resolve, page).await
    }
    async fn query_groups_in_scope(
        &self,
        scope: board_store::CatalogQuery,
        resolve: board_store::GroupResolver,
        page: PageRequest,
    ) -> Result<board_core::filter::GroupedPage, board_store::ScopedQueryError> {
        self.inner.query_groups_in_scope(scope, resolve, page).await
    }
    async fn facet_counts_in_scope(
        &self,
        scope: board_store::CatalogQuery,
        resolve: board_store::FacetResolver,
    ) -> Result<board_core::filter::FacetCounts, board_store::ScopedQueryError> {
        self.inner.facet_counts_in_scope(scope, resolve).await
    }
    async fn filter_catalog(
        &self,
        query: board_store::CatalogQuery,
    ) -> Result<board_store::ScopeCatalog, StoreError> {
        self.inner.filter_catalog(query).await
    }
    async fn mentions_of(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<Page<board_core::MentionListItem>, StoreError> {
        self.inner.mentions_of(agent, page).await
    }
    async fn list_items(
        &self,
        query: ItemQuery,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, StoreError> {
        self.inner.list_items(query, page).await
    }
    async fn get_board_view(
        &self,
        board: BoardId,
        kind: ItemKind,
        per_status: u32,
        viewer: Option<AgentId>,
    ) -> Result<BoardView, StoreError> {
        self.inner
            .get_board_view(board, kind, per_status, viewer)
            .await
    }
    async fn create_item(
        &self,
        ctx: &WriteCtx,
        item: NewItem,
        key_fingerprint: Option<Fingerprint>,
    ) -> Result<Written<ItemCreated>, StoreError> {
        if let Some(id) = self.delete_before_create {
            let deletion = WriteCtx {
                idempotency: None,
                ..ctx.clone()
            };
            self.inner
                .delete_item(&deletion, id, false, false, Precondition::default())
                .await?;
        }
        let written = self.inner.create_item(ctx, item, key_fingerprint).await?;
        if self.report_unknown_create {
            Err(StoreError::WriteOutcomeUnknown)
        } else {
            Ok(written)
        }
    }
    async fn replay_item_key(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        key: board_core::ItemKey,
        fingerprint: Fingerprint,
    ) -> Result<Written<ItemCreated>, StoreError> {
        self.inner
            .replay_item_key(ctx, board, key, fingerprint)
            .await
    }
    async fn update_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        patch: ItemPatch,
        precondition: Precondition,
    ) -> Result<Written<board_store::ItemUpdated>, StoreError> {
        self.inner.update_item(ctx, item, patch, precondition).await
    }
    async fn move_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        to: MoveTo,
        message: Option<StatusMessage>,
        precondition: Precondition,
    ) -> Result<Written<board_store::ItemTransition>, StoreError> {
        self.inner
            .move_item(ctx, item, to, message, precondition)
            .await
    }
    async fn move_item_board(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        to_board: BoardId,
        status: Option<board_core::StatusRef>,
        project: Option<board_core::ProjectId>,
        message: Option<StatusMessage>,
        precondition: Precondition,
        attachment_quota_bytes: u64,
    ) -> Result<Written<board_core::ItemBoardMoved>, StoreError> {
        self.inner
            .move_item_board(
                ctx,
                item,
                to_board,
                status,
                project,
                message,
                precondition,
                attachment_quota_bytes,
            )
            .await
    }
    async fn claim_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        claim: ClaimItem,
        precondition: Precondition,
    ) -> Result<Written<board_store::ItemTransition>, StoreError> {
        self.inner.claim_item(ctx, item, claim, precondition).await
    }
    async fn claim_next_task(
        &self,
        ctx: &WriteCtx,
        claim: ClaimNext,
    ) -> Result<Written<Option<board_store::ItemTransition>>, StoreError> {
        self.inner.claim_next_task(ctx, claim).await
    }
    async fn release_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        release: ReleaseItem,
        precondition: Precondition,
    ) -> Result<Written<board_store::ItemTransition>, StoreError> {
        self.inner
            .release_item(ctx, item, release, precondition)
            .await
    }
    async fn mark_duplicate(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        of: ItemId,
        options: board_core::input::MarkDuplicate,
    ) -> Result<Written<board_store::MarkDuplicateResult>, StoreError> {
        self.inner.mark_duplicate(ctx, item, of, options).await
    }
    async fn relate_items(
        &self,
        ctx: &WriteCtx,
        a: ItemId,
        b: ItemId,
    ) -> Result<Written<board_core::RelationRecord>, StoreError> {
        self.inner.relate_items(ctx, a, b).await
    }
    async fn unrelate_items(
        &self,
        ctx: &WriteCtx,
        a: ItemId,
        b: ItemId,
    ) -> Result<Written<Option<board_core::RelationRecord>>, StoreError> {
        self.inner.unrelate_items(ctx, a, b).await
    }
    async fn heartbeat_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
    ) -> Result<Written<ItemCard>, StoreError> {
        self.inner.heartbeat_item(ctx, item).await
    }
    async fn delete_item(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        cascade: bool,
        detach: bool,
        precondition: Precondition,
    ) -> Result<Written<u64>, StoreError> {
        self.inner
            .delete_item(ctx, item, cascade, detach, precondition)
            .await
    }
    async fn item_history(
        &self,
        item: ItemId,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError> {
        self.inner.item_history(item, page).await
    }
    async fn item_history_since(
        &self,
        item: ItemId,
        since: Option<board_core::ActivitySince>,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError> {
        self.inner.item_history_since(item, since, page).await
    }
    async fn item_history_newest_first(
        &self,
        item: ItemId,
        since: Option<board_core::ActivitySince>,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError> {
        self.inner
            .item_history_newest_first(item, since, page)
            .await
    }
    async fn activity(
        &self,
        query: board_core::ActivityQuery,
        page: PageRequest,
    ) -> Result<Page<Event>, StoreError> {
        self.inner.activity(query, page).await
    }
    async fn get_description_revision(
        &self,
        item: ItemId,
        revision: u64,
    ) -> Result<board_store::Snapshot<board_core::DescriptionRevision>, StoreError> {
        self.inner.get_description_revision(item, revision).await
    }
    async fn purge_description_revisions(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
    ) -> Result<Written<()>, StoreError> {
        self.inner.purge_description_revisions(ctx, item).await
    }
    async fn add_comment_with_options(
        &self,
        ctx: &WriteCtx,
        item: ItemId,
        body: CommentBody,
        options: board_store::CommentOptions,
    ) -> Result<Written<CommentAdded>, StoreError> {
        self.inner
            .add_comment_with_options(ctx, item, body, options)
            .await
    }
    async fn get_comment(&self, comment: CommentId) -> Result<Comment, StoreError> {
        self.inner.get_comment(comment).await
    }
    async fn get_live_comment_body(
        &self,
        comment: CommentId,
    ) -> Result<Option<CommentBody>, StoreError> {
        self.inner.get_live_comment_body(comment).await
    }
    async fn list_comments(
        &self,
        item: ItemId,
        page: PageRequest,
    ) -> Result<Page<Comment>, StoreError> {
        self.inner.list_comments(item, page).await
    }
    async fn list_comments_newest_first(
        &self,
        item: ItemId,
        page: PageRequest,
    ) -> Result<Page<Comment>, StoreError> {
        self.inner.list_comments_newest_first(item, page).await
    }
    async fn add_attachment(
        &self,
        ctx: &WriteCtx,
        new: board_store::NewAttachment,
    ) -> Result<Written<board_core::Attachment>, StoreError> {
        let written = self.inner.add_attachment(ctx, new).await?;
        if self.report_unknown_upload {
            return Err(StoreError::WriteOutcomeUnknown);
        }
        Ok(written)
    }
    async fn delete_attachment(
        &self,
        ctx: &WriteCtx,
        attachment: board_core::AttachmentId,
        if_owner: Option<Option<AgentId>>,
    ) -> Result<Written<board_core::Attachment>, StoreError> {
        self.inner
            .delete_attachment(ctx, attachment, if_owner)
            .await
    }
    async fn list_attachments(
        &self,
        item: ItemId,
        comment: Option<board_core::CommentId>,
        page: PageRequest,
    ) -> Result<Page<board_core::Attachment>, StoreError> {
        self.inner.list_attachments(item, comment, page).await
    }
    async fn get_attachment(
        &self,
        attachment: board_core::AttachmentId,
    ) -> Result<Snapshot<board_core::Attachment>, StoreError> {
        self.inner.get_attachment(attachment).await
    }
    async fn attachment_blob(
        &self,
        attachment: board_core::AttachmentId,
    ) -> Result<Snapshot<(board_core::Attachment, String)>, StoreError> {
        self.inner.attachment_blob(attachment).await
    }
    async fn attachment_keys_referenced(
        &self,
        keys: &[String],
    ) -> Result<std::collections::BTreeSet<String>, StoreError> {
        self.inner.attachment_keys_referenced(keys).await
    }
    async fn recorded_blob_erasures(
        &self,
        keys: &[String],
    ) -> Result<std::collections::BTreeSet<String>, StoreError> {
        self.inner.recorded_blob_erasures(keys).await
    }
    async fn attachment_parent_deleted(
        &self,
        item: board_core::ItemId,
        comment: Option<board_core::CommentId>,
    ) -> Result<bool, StoreError> {
        if self.ledger.fail_parent.swap(false, Ordering::AcqRel) {
            return Err(StoreError::Unavailable(
                "scripted parent read failure".to_owned(),
            ));
        }
        self.inner.attachment_parent_deleted(item, comment).await
    }
    async fn attachment_admission(
        &self,
        item: board_core::ItemId,
        comment: Option<board_core::CommentId>,
        agent: board_core::AgentId,
    ) -> Result<board_store::AttachmentAdmission, StoreError> {
        self.inner.attachment_admission(item, comment, agent).await
    }
    async fn attachment_bytes_total(&self) -> Result<u64, StoreError> {
        self.inner.attachment_bytes_total().await
    }
    async fn backup(
        &self,
        dest: &std::path::Path,
    ) -> Result<Vec<board_core::BlobDigest>, StoreError> {
        self.inner.backup(dest).await
    }
    async fn events_after(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>, StoreError> {
        self.inner.events_after(cursor, filter, limit).await
    }

    async fn events_after_budgeted(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>, StoreError> {
        self.inner
            .events_after_budgeted(cursor, filter, limit)
            .await
    }
}

fn meta() -> DaemonMeta {
    DaemonMeta {
        version: "test".into(),
        build: "test".into(),
        pid: 1,
        started_at: Timestamp(1),
        http_url: None,
        fleet_bin: None,
    }
}
fn request(value: Value) -> TestResult<Request> {
    Ok(serde_json::from_value(value)?)
}

#[tokio::test]
async fn sign_in_timestamp_preserves_list_and_keyed_claim_replies() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let store: Arc<dyn Store> =
        Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let normal = Board::new(Arc::clone(&store), meta());
    let registered = normal
        .dispatch(
            request(json!({"method":"register_agent","params":{"name":"reader"}}))?,
            &ActorRef::LocalAdmin,
        )
        .await?;
    let token = registered["token"].as_str().ok_or("expected a token")?;
    let actor = normal.authenticate(token).await?.actor();
    normal
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"work"}}))?,
            &actor,
        )
        .await?;
    let created = normal
        .dispatch(
            request(json!({
                "method":"create_item","params":{"board":"work","kind":"task","title":"Task"}
            }))?,
            &actor,
        )
        .await?;
    let item = &created["item"]["id"];
    let mut ok = Vec::new();
    for (rpc, item_pointer) in [
        (
            json!({"method":"list_items","params":{"board":"work","kind":"task"}}),
            "/result/items/0/id",
        ),
        (
            json!({
                "method":"claim_item","params":{"item":item},
                "meta":{"idempotency_key":"claim"}
            }),
            "/result/item/id",
        ),
    ] {
        let gate = GateStore::around(Arc::clone(&store));
        gate.report_unknown_touch.store(true, Ordering::Relaxed);
        gate.committed.notify_one();
        let gate = Arc::new(gate);
        let board = Board::new(gate.clone(), meta());
        let result = match board.authenticate(token).await {
            Ok(auth) => board.dispatch(request(rpc)?, &auth.actor()).await,
            Err(error) => Err(error),
        };
        assert!(!gate.report_unknown_touch.load(Ordering::Relaxed));
        let response = match result {
            Ok(value) => board_protocol::Response::Ok(value),
            Err(error) => board_protocol::Response::Err(error),
        };
        let reply = serde_json::to_value(response)?;
        let success = reply["ok"].as_bool();
        ok.push(success);
        if success == Some(true) {
            let item_matches = reply.pointer(item_pointer) == Some(item);
            assert!(item_matches, "expected the requested item");
            if item_pointer == "/result/item/id" {
                assert_eq!(reply["result"]["item"]["owner"]["name"], "reader");
            }
        }
    }
    assert_eq!(ok, [Some(true), Some(true)]);
    Ok(())
}

#[tokio::test]
async fn sqlite_commit_reply_permits_retry_by_outcome() -> TestResult {
    use board_store_sqlite::test_support::{CommitFault, set_commit_fault};

    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let store = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let actor = test_actor(store.as_ref()).await?;
    let board = Board::new(store.clone(), meta());
    board
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"work"}}))?,
            &actor,
        )
        .await?;
    let baseline = store.head().await?;

    for (fault, keyed, unknown) in [
        (CommitFault::Busy, false, false),
        (CommitFault::Corrupt, false, true),
        (CommitFault::Corrupt, true, true),
    ] {
        let mut write =
            json!({"method":"create_item","params":{"board":"work","kind":"task","title":"Task"}});
        if keyed {
            write["meta"] = json!({"idempotency_key":"create"});
        }
        set_commit_fault(&store, fault);
        let Err(error) = board.dispatch(request(write)?, &actor).await else {
            return Err("expected an error reply".into());
        };
        let reply = serde_json::to_value(board_protocol::Response::Err(error))?;
        assert_eq!(reply["error"]["code"], "unavailable");
        assert_eq!(reply["error"]["details"]["outcome"] == "unknown", unknown);
        assert_eq!(reply["error"]["retryable"], keyed || !unknown);
        assert_eq!(store.head().await?, baseline);
    }
    Ok(())
}

#[tokio::test]
async fn unknown_create_reply_permits_retry_only_with_an_idempotency_key() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let store = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let actor = test_actor(store.as_ref()).await?;
    let mut gate = GateStore::around(store);
    gate.report_unknown_create = true;
    gate.committed.notify_one();
    let board = Board::new(Arc::new(gate), meta());
    board
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"work"}}))?,
            &actor,
        )
        .await?;

    for keyed in [false, true] {
        let mut write =
            json!({"method":"create_item","params":{"board":"work","kind":"task","title":"Task"}});
        if keyed {
            write["meta"] = json!({"idempotency_key":"create"});
        }
        let write = request(write)?;
        let reply = tokio::time::timeout(
            Duration::from_secs(5),
            board.dispatch(write.clone(), &actor),
        )
        .await?;
        let Err(error) = reply else {
            return Err("expected an error reply".into());
        };
        let reply = serde_json::to_value(board_protocol::Response::Err(error))?;
        assert_eq!(reply["error"]["code"], "unavailable");
        let outcome_is_unknown = reply["error"]["details"]["outcome"] == "unknown";
        assert!(outcome_is_unknown, "expected unknown outcome");
        assert_eq!(reply["error"]["retryable"], keyed);
        let message_matches =
            reply["error"]["message"] == "This may have been stored. Read first, then decide.";
        assert!(message_matches, "expected the read-first message");

        if keyed {
            let replay =
                tokio::time::timeout(Duration::from_secs(5), board.dispatch(write, &actor))
                    .await??;
            assert_eq!(replay["replayed"], true);
        }
    }
    Ok(())
}

#[tokio::test]
async fn sent_probe_reply_without_a_cursor_has_unknown_outcome() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let store = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let gate = Arc::new(GateStore::around(store));
    let board = Board::new(gate.clone(), meta());
    let marker = temp.path().join("probe-count");
    let registered = board
        .dispatch(
            request(json!({"method":"register_agent","params":{
                "name":"probe-agent","delivery_channels":[
                    {"kind":"exec","argv":["sh","-c","printf x >> \"$1\"","sh",marker]}
                ]
            }}))?,
            &ActorRef::LocalAdmin,
        )
        .await?;
    let channel = registered["agent"]["delivery_channels"][0]["id"]
        .as_str()
        .ok_or("channel id")?;
    let worker = board.start_delivery(board_daemon::delivery::DeliveryConfig {
        home: temp.path().to_path_buf(),
        allow_remote_https: false,
        fleet_bin: None,
    })?;
    gate.ledger.fail_probe_cursor.store(true, Ordering::Release);
    let reply = tokio::time::timeout(
        Duration::from_secs(10),
        board.dispatch(
            request(json!({"method":"test_delivery","params":{
                "agent":"probe-agent","channel":channel
            }}))?,
            &ActorRef::LocalAdmin,
        ),
    )
    .await?;
    board.request_shutdown();
    tokio::time::timeout(Duration::from_secs(10), worker).await??;
    assert_eq!(tokio::fs::read(marker).await?.as_slice(), b"x");
    let error = reply.err().ok_or("expected an error reply")?;
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(!error.retryable);
    assert!(error.outcome_is_unknown());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_lookup_again_when_a_concurrent_delete_removes_the_reference() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let normal = Board::new(Arc::clone(&store), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    normal
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"race"}}))?,
            &actor,
        )
        .await?;
    let gate = Arc::new(GateStore {
        inner: store,
        missed: Notify::new(),
        committed: Notify::new(),
        lookups: AtomicUsize::new(0),
        auth_lookup_gate: AtomicBool::new(false),
        harness_update_gate: AtomicBool::new(false),
        credential_gate: AtomicBool::new(false),
        before_credential_gate: AtomicBool::new(false),
        delete_before_create: None,
        report_unknown_create: false,
        report_unknown_touch: AtomicBool::new(false),
        report_unknown_upload: false,
        key_miss_gate: AtomicBool::new(false),
        ledger: LedgerGate::default(),
    });
    let board = Board::new(gate.clone(), meta());
    let delete = request(
        json!({"method":"delete_board","params":{"board":"race"},"meta":{"idempotency_key":"delete-race"}}),
    )?;
    let raced = delete.clone();
    let waiter_actor = actor.clone();
    let waiter = tokio::spawn(async move { board.dispatch(raced, &waiter_actor).await });
    tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
    let first = normal.dispatch(delete, &actor).await?;
    gate.committed.notify_one();
    let replay = tokio::time::timeout(Duration::from_secs(5), waiter).await???;
    assert_eq!(replay["cursor"], first["cursor"]);
    assert_eq!(replay["deleted"], first["deleted"]);
    assert_eq!(replay["replayed"], true);
    assert_eq!(gate.lookups.load(Ordering::Relaxed), 2);

    // Pause a token update after authorization, install a session-templated
    // exec route as the local admin, then verify the write rechecks it.
    gate.harness_update_gate.store(true, Ordering::Relaxed);
    let agent_id = actor.id().ok_or("agent identity missing")?;
    let update = request(json!({
        "method":"update_agent",
        "params":{"harness_ref":"self-selected"}
    }))?;
    let token_board = Board::new(gate.clone(), meta());
    let pending = tokio::spawn(async move { token_board.dispatch(update, &actor).await });
    tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
    normal
        .dispatch(
            request(json!({
                "method":"update_agent",
                "params":{"agent":"retry-test","delivery_channels":[{
                    "kind":"exec","argv":["/bin/echo","{session}"]
                }]}
            }))?,
            &ActorRef::LocalAdmin,
        )
        .await?;
    gate.committed.notify_one();
    let response = pending.await?;
    let error = response.expect_err("token update must be refused");
    assert_eq!(error.code, ErrorCode::Forbidden);
    assert_eq!(
        error
            .details
            .as_ref()
            .and_then(|details| details.get("reason")),
        Some(&json!("admin_required"))
    );
    let current = concrete
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?;
    assert_eq!(current.harness_ref, None);
    assert_eq!(current.delivery_channels.len(), 1);
    drop(gate);
    drop(normal);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

/// The ids that an item or board delete removed, for [`redacted_by_delete`].
#[derive(Default)]
struct Deleted {
    boards: Vec<String>,
    items: Vec<String>,
    comments: Vec<String>,
}

impl Deleted {
    fn has(list: &[String], value: Option<&Value>) -> bool {
        value
            .and_then(Value::as_str)
            .is_some_and(|id| list.iter().any(|known| known == id))
    }
}

/// What an item or board delete leaves of a stored keyed result,
/// from the rules in ARCHITECTURE §5 ("What an item or
/// board delete clears"), written apart from the store's code: the oracle
/// for a replay after the delete. It covers the shapes that these tests
/// store (boards, item cards and details, comments, change entries).
/// Stands for the time of the delete in an expected comment tombstone: the
/// daemon's clock sets it, so the replay's value fills it once it is a number.
const DELETE_TIME: &str = "$delete-time";
/// Stands for the deleting agent in an expected comment tombstone.
const DELETE_ACTOR: &str = "$delete-actor";

/// Fills the delete time and actor of `expected` from `replay` (the same
/// shape), after it checks that each one is there with its type.
fn fill_delete_marks(expected: &mut Value, replay: &Value) {
    match (expected, replay) {
        (Value::Object(map), Value::Object(actual)) => {
            for (key, value) in map.iter_mut() {
                let Some(found) = actual.get(key) else {
                    continue;
                };
                if *value == json!(DELETE_TIME) {
                    assert!(found.is_i64(), "{key} of a tombstone: {found}");
                    found.clone_into(value);
                } else if *value == json!(DELETE_ACTOR) {
                    assert!(found.get("id").is_some(), "{key} of a tombstone: {found}");
                    found.clone_into(value);
                } else {
                    fill_delete_marks(value, found);
                }
            }
        }
        (Value::Array(values), Value::Array(actual)) => {
            for (value, found) in values.iter_mut().zip(actual) {
                fill_delete_marks(value, found);
            }
        }
        _ => {}
    }
}

fn redacted_by_delete(value: &mut Value, deleted: &Deleted) {
    const TEXT_SIBLINGS: [&str; 5] = [
        "mentioned",
        "unresolved_mentions",
        "unresolved_omitted",
        "not_subscribed",
        "mention_notices",
    ];
    let set = |map: &mut serde_json::Map<String, Value>, key: &str, text: &str| {
        if map.get(key).is_some_and(Value::is_string) {
            map.insert(key.to_owned(), json!(text));
        }
    };
    match value {
        Value::Object(map) => {
            let is_comment = |map: &serde_json::Map<String, Value>| {
                Deleted::has(&deleted.comments, map.get("id"))
                    && map.get("body").is_some_and(Value::is_string)
            };
            let is_item = |map: &serde_json::Map<String, Value>| {
                Deleted::has(&deleted.items, map.get("id"))
                    && map.get("title").is_some_and(Value::is_string)
            };
            if is_comment(map) && map.get("redacted") != Some(&json!(true)) {
                map.insert("body".to_owned(), json!("(deleted comment)"));
                for key in ["mentions", "structured", "attachments"] {
                    map.remove(key);
                }
                map.insert("redacted".to_owned(), json!(true));
            }
            // A keyed comment copy is a tombstone, with the delete's time and
            // actor.
            if is_comment(map) && !map.contains_key("deleted_at") {
                map.insert("deleted_at".to_owned(), json!(DELETE_TIME));
                map.insert("deleted_by".to_owned(), json!(DELETE_ACTOR));
            }
            if is_item(map) {
                // A keyed card or detail is a tombstone (R2-D04).
                if map.contains_key("status_id") {
                    map.insert("deleted".to_owned(), json!(true));
                }
                set(map, "title", "(deleted item)");
                set(map, "description", "");
                if map
                    .get("fields")
                    .and_then(Value::as_object)
                    .is_some_and(|fields| !fields.is_empty())
                {
                    map.insert("fields".to_owned(), json!({}));
                }
                if let Some(Value::Array(links)) = map.get_mut("links") {
                    for link in links.iter_mut().filter_map(Value::as_object_mut) {
                        link.remove("title");
                    }
                }
                for key in [
                    "waiting_question",
                    "waiting_questions",
                    "waits",
                    "active_waits",
                    "mentions",
                ] {
                    map.remove(key);
                }
            }
            if Deleted::has(&deleted.boards, map.get("id")) && map.contains_key("slug") {
                set(map, "name", "(deleted board)");
                set(map, "description", "");
                set(map, "instructions", "");
                // The full board is a tombstone, never its summary, which
                // holds no instructions (R4-D05).
                if map.contains_key("instructions") {
                    map.insert("deleted".to_owned(), json!(true));
                }
            }
            if Deleted::has(&deleted.comments, map.get("comment")) {
                map.remove("answers");
            }
            let (mut item_child, mut comment_child) = (false, false);
            let field_change = map.get("field") == Some(&json!("fields"));
            for (key, child) in map.iter_mut() {
                // A map whose keys a user chose holds no record (R4-D02).
                if key == "fields" || (field_change && (key == "set" || key == "unset")) {
                    continue;
                }
                if let Value::Object(child_map) = child {
                    item_child |= is_item(child_map);
                    comment_child |= is_comment(child_map);
                }
                redacted_by_delete(child, deleted);
            }
            if item_child || comment_child {
                for key in TEXT_SIBLINGS {
                    map.remove(key);
                }
            }
            if comment_child {
                map.remove("changes");
            }
            if item_child {
                set(map, "message", "(deleted item)");
                if let Some(Value::Array(changes)) = map.get_mut("changes") {
                    changes.retain(|change| change["field"] != "mentions");
                    for change in changes.iter_mut().filter_map(Value::as_object_mut) {
                        match change.get("field").and_then(Value::as_str) {
                            Some("title") => {
                                set(change, "from", "(deleted item)");
                                set(change, "to", "(deleted item)");
                            }
                            Some("fields") => {
                                change.remove("set");
                                change.remove("unset");
                            }
                            Some("links") => {
                                for key in ["added", "removed"] {
                                    if change.contains_key(key) {
                                        change.insert(key.to_owned(), json!([]));
                                    }
                                }
                            }
                            Some("waiting_on") => {
                                change.remove("answers");
                                for key in ["from", "to"] {
                                    if let Some(Value::Object(waiting)) = change.get_mut(key) {
                                        set(waiting, "question", "(deleted item)");
                                        waiting.remove("questions");
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Value::Array(values) => {
            for child in values {
                redacted_by_delete(child, deleted);
            }
        }
        _ => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletes_and_renames_replay_before_resolving_old_references() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let board = Board::new(concrete.clone(), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    let created_board = board
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"retry"}}))?,
            &actor,
        )
        .await?;
    let created_item = board
        .dispatch(
            request(json!({"method":"create_item","params":{"kind":"task","board":"retry","title":"one"}}))?,
            &actor,
        )
        .await?;
    let deleted = Deleted {
        boards: vec![
            created_board["board"]["id"]
                .as_str()
                .ok_or("board id")?
                .to_owned(),
        ],
        items: vec![
            created_item["item"]["id"]
                .as_str()
                .ok_or("item id")?
                .to_owned(),
        ],
        comments: Vec::new(),
    };
    let mut saved = Vec::new();
    for value in [
        json!({"method":"delete_item","params":{"item":"retry#1","cascade":false},"meta":{"idempotency_key":"delete-item"}}),
        json!({"method":"update_status","params":{"kind":"task","board":"retry","status":"Queued","name":"Ready"},"meta":{"idempotency_key":"rename-status"}}),
        json!({"method":"delete_status","params":{"kind":"task","board":"retry","status":"Ready"},"meta":{"idempotency_key":"delete-status"}}),
        json!({"method":"update_board","params":{"board":"retry","slug":"renamed"},"meta":{"idempotency_key":"rename-board"}}),
        json!({"method":"delete_board","params":{"board":"renamed"},"meta":{"idempotency_key":"delete-board"}}),
    ] {
        let req = request(value)?;
        let first = board.dispatch(req.clone(), &actor).await?;
        let mut expected = first.clone();
        expected["replayed"] = json!(true);
        assert_eq!(board.dispatch(req.clone(), &actor).await?, expected);
        if req.body.name() == "update_board" {
            assert_eq!(
                expected["task_statuses"]
                    .as_array()
                    .ok_or("missing statuses")?
                    .len(),
                5
            );
        }
        saved.push((req.clone(), expected));
        let mut changed = serde_json::to_value(req)?;
        changed["params"]["board"] = json!("does-not-exist");
        if changed["method"] == "delete_item" {
            changed["params"]["item"] = json!("does-not-exist#1");
        }
        let error = board
            .dispatch(request(changed)?, &actor)
            .await
            .err()
            .ok_or("different fingerprint replayed")?;
        assert_eq!(error.code, ErrorCode::Conflict);
    }
    // Even after the board and all of its statuses are gone, every earlier
    // retry must return its complete value, including statuses, with the
    // deleted board's text redacted.
    for (req, mut expected) in saved {
        redacted_by_delete(&mut expected, &deleted);
        let replay = board.dispatch(req, &actor).await?;
        assert!(!replay.to_string().contains("\"name\":\"retry\""));
        assert_eq!(replay, expected);
    }
    drop(board);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_mutation_decodes_its_stored_result_after_the_board_is_deleted() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let board = Board::new(concrete.clone(), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    let mut saved = Vec::new();
    let create = request(
        json!({"method":"create_board","params":{"slug":"all"},"meta":{"idempotency_key":"all-0"}}),
    )?;
    let mut create_expected = board.dispatch(create.clone(), &actor).await?;
    create_expected["replayed"] = json!(true);
    saved.push((create, create_expected, actor.clone()));

    let token_digest = board_core::TokenDigest::new([2; 32]);
    let second = concrete
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(2),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_core::NewAgent {
                name: board_core::AgentName::parse("retry-other")?,
                kind: board_core::AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: None,
            },
            token_digest,
        )
        .await?
        .value;
    let second_actor = ActorRef::Agent {
        agent: board_core::AgentRef::from(&second),
        token_digest,
    };
    let removable_digest = board_core::TokenDigest::new([3; 32]);
    concrete
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(2),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_core::NewAgent {
                name: board_core::AgentName::parse("retry-removable")?,
                kind: board_core::AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: None,
            },
            removable_digest,
        )
        .await?;
    let board_id = concrete
        .resolve_board(&BoardRef::Slug(board_core::BoardSlug::parse("all")?))
        .await?;
    concrete
        .join_board(
            &WriteCtx {
                actor: second_actor.clone(),
                now: Timestamp(3),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_id,
        )
        .await?;

    let agent_id = actor.id().ok_or("agent identity missing")?;
    concrete
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            agent_id,
            board_core::AgentPatch {
                delivery_channels: Some(serde_json::from_value(json!([
                    {"kind":"fleet","session":"ses_current"}
                ]))?),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    let agent = concrete
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?;
    let channel = agent
        .delivery_channels
        .first()
        .ok_or("fleet channel missing")?
        .id
        .clone();
    let repoint = request(json!({
        "method":"repoint_fleet_channel",
        "params":{"channel":channel,"session":"ses_next"},
        "meta":{"idempotency_key":"all-repoint"}
    }))?;
    let mut expected = board.dispatch(repoint.clone(), &actor).await?;
    expected["replayed"] = json!(true);
    saved.push((repoint, expected, actor.clone()));
    let mut root_comment: Option<String> = None;
    let mut comments = std::collections::HashMap::<String, String>::new();
    for (index, (method, params)) in [
        ("set_member_role", json!({"board":"all","agent":"retry-other","role":"admin"})),
        ("add_member", json!({"board":"all","agent":"retry-removable","role":"member"})),
        ("join_board", json!({"board":"all"})),
        ("create_label", json!({"board":"all","name":"Bug"})),
        ("update_label", json!({"board":"all","label":"Bug","name":"Defect"})),
        ("create_status", json!({"kind":"task","board":"all","name":"Extra","category":"blocked"})),
        ("update_board", json!({"board":"all","name":"All methods"})),
        ("update_board", json!({"board":"all","slug":"all-temp"})),
        ("update_board", json!({"board":"all-temp","slug":"all"})),
        ("release_board_alias", json!({"board":"all","alias":"all-temp"})),
        ("update_status", json!({"kind":"task","board":"all","status":"Extra","name":"Hold"})),
        ("reorder_statuses", json!({"kind":"task","board":"all","order":["Hold","Done","Blocked","In Review","In Progress","Queued","Backlog"]})),
        ("create_item", json!({"kind":"task","board":"all","title":"one","status":"Queued"})),
        ("update_item", json!({"item":"all#1","title":"edited","add_labels":["Defect"]})),
        ("add_subscribers", json!({"item":"all#1","agents":["retry-test"]})),
        ("set_subscription_level", json!({"item":"all#1","level":"all"})),
        ("remove_subscribers", json!({"item":"all#1","agents":["retry-test"]})),
        ("set_owner", json!({"item":"all#1","owner":"retry-test"})),
        ("set_owner", json!({"item":"all#1","owner":null})),
        ("set_waiting", json!({"item":"all#1","agent":"retry-other","question":"q?"})),
        ("clear_waiting", json!({"item":"all#1"})),
        ("move_item", json!({"item":"all#1","to":{"status":"Queued","position":"top"}})),
        ("claim_item", json!({"item":"all#1","steal":false})),
        ("heartbeat_item", json!({"item":"all#1"})),
        ("release_item", json!({"item":"all#1","to_status":"Queued"})),
        ("claim_next_task", json!({"board":"all"})),
        ("move_item", json!({"item":"all#1","to":{"status":"Backlog"}})),
        ("claim_next_owned_task", json!({"board":"all","from":["Backlog"]})),
        ("add_comment", json!({"item":"all#1","body":"a note"})),
        ("resolve_thread", json!({"root":"$root"})),
        ("reopen_thread", json!({"root":"$root"})),
        ("react", json!({"item":"all#1","comment":"$root","name":"+1"})),
        ("unreact", json!({"item":"all#1","comment":"$root","name":"+1"})),
        // A purge and a delete rewrite the keyed results of their own
        // comment, so they act on comments added without a key.
        ("add_comment", json!({"item":"all#1","body":"$second"})),
        ("edit_comment", json!({"comment":"$second","body":"an edited note"})),
        ("purge_comment_revisions", json!({"comment":"$second"})),
        ("add_comment", json!({"item":"all#1","body":"$third"})),
        ("delete_comment", json!({"comment":"$third"})),
        ("delete_label", json!({"board":"all","label":"Defect"})),
        ("delete_item", json!({"item":"all#1","cascade":false})),
        ("delete_status", json!({"kind":"task","board":"all","status":"Hold"})),
        ("leave_board", json!({"board":"all"})),
        ("join_board", json!({"board":"all"})),
        ("remove_member", json!({"board":"all","agent":"retry-removable"})),
        ("delete_board", json!({"board":"all"})),
    ].into_iter().enumerate() {
        let mut params = params;
        if params["root"] == "$root" {
            params["root"] = json!(root_comment.as_deref().ok_or("root comment missing")?);
        }
        if let Some(placeholder) = params["comment"].as_str().map(str::to_owned) {
            params["comment"] = json!(comments.get(&placeholder).ok_or("comment missing")?);
        }
        if let Some(placeholder) = params["body"].as_str().filter(|body| body.starts_with('$')).map(str::to_owned) {
            params["body"] = json!(format!("a {} note", &placeholder[1..]));
            let added = board
                .dispatch(request(json!({"method":method,"params":params}))?, &actor)
                .await?;
            let id = added["comment"]["id"].as_str().ok_or("comment id missing")?;
            comments.insert(placeholder, id.to_owned());
            continue;
        }
        let req = request(json!({"method":method,"params":params,"meta":{"idempotency_key":format!("all-{}", index + 1)}}))?;
        let request_actor = if method == "leave_board" {
            &second_actor
        } else {
            &actor
        };
        let mut expected = board.dispatch(req.clone(), request_actor).await?;
        if method == "claim_next_owned_task" {
            assert_eq!(expected["task"]["number"], 1);
        }
        if method == "add_comment" {
            root_comment = expected["comment"]["id"].as_str().map(str::to_owned);
            if let Some(root) = &root_comment {
                comments.insert("$root".to_owned(), root.clone());
            }
        }
        expected["replayed"] = json!(true);
        saved.push((req, expected, request_actor.clone()));
    }
    // The item and board deletes redacted the text of every earlier result:
    // each replay is its first value with that text gone.
    let item_id = saved
        .iter()
        .find(|(req, _, _)| req.body.name() == "create_item")
        .and_then(|(_, value, _)| value["item"]["id"].as_str())
        .ok_or("item id")?
        .to_owned();
    let deleted = Deleted {
        boards: vec![board_id.to_string()],
        items: vec![item_id],
        comments: comments.into_values().collect(),
    };
    let head = concrete.head().await?;
    for (req, mut expected, replay_actor) in saved {
        let method = req.body.name();
        redacted_by_delete(&mut expected, &deleted);
        let replay = board.dispatch(req, &replay_actor).await?;
        fill_delete_marks(&mut expected, &replay);
        let text = replay.to_string();
        for removed in [
            "\"one\"",
            "\"edited\"",
            "\"All methods\"",
            "\"q?\"",
            "a note",
            "an edited note",
        ] {
            assert!(
                !text.contains(removed),
                "replay of {method} holds {removed}"
            );
        }
        assert_eq!(replay, expected, "replay of {method}");
    }
    assert_eq!(concrete.head().await?, head, "replays must not emit events");
    drop(board);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_deleted_between_lookup_and_create_cannot_insert_with_unresolved_defaults() -> TestResult
{
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let normal = Board::new(concrete.clone(), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    normal
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"key-race"}}))?,
            &actor,
        )
        .await?;
    let create = request(
        json!({"method":"create_item","params":{"kind":"task","board":"key-race","title":"one","key":"one","status":"Queued"}}),
    )?;
    let first = normal.dispatch(create.clone(), &actor).await?;
    let id: ItemId = first["item"]["id"]
        .as_str()
        .ok_or("missing item id")?
        .parse()?;
    let gate = Arc::new(GateStore {
        inner: concrete.clone(),
        missed: Notify::new(),
        committed: Notify::new(),
        lookups: AtomicUsize::new(0),
        auth_lookup_gate: AtomicBool::new(false),
        harness_update_gate: AtomicBool::new(false),
        credential_gate: AtomicBool::new(false),
        before_credential_gate: AtomicBool::new(false),
        delete_before_create: Some(id),
        report_unknown_create: false,
        report_unknown_touch: AtomicBool::new(false),
        report_unknown_upload: false,
        key_miss_gate: AtomicBool::new(false),
        ledger: LedgerGate::default(),
    });
    let board = Board::new(gate.clone(), meta());
    // The fake commits the concurrent deletion after resolve_item(Key) but
    // immediately before the real store's create transaction begins.
    let error = board
        .dispatch(create, &actor)
        .await
        .err()
        .ok_or("inserted after the key vanished")?;
    assert_eq!(error.code, ErrorCode::NotFound);
    let items = normal
        .dispatch(
            request(
                json!({"method":"list_items","params":{"kind":"task","board":"key-race","unassigned":false}}),
            )?,
            &actor,
        )
        .await?;
    assert_eq!(items["items"].as_array().ok_or("missing items")?.len(), 0);
    drop(board);
    drop(gate);
    drop(normal);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

async fn test_actor(store: &dyn Store) -> TestResult<ActorRef> {
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(0),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let agent = store
        .register_agent(
            &admin,
            board_core::NewAgent {
                name: board_core::AgentName::parse("retry-test")?,
                parent: None,
                ttl_secs: None,
                kind: board_core::AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            board_core::TokenDigest::new([1; 32]),
        )
        .await?
        .value;
    Ok(ActorRef::Agent {
        agent: board_core::AgentRef::from(&agent),
        token_digest: board_core::TokenDigest::new([1; 32]),
    })
}

#[tokio::test]
async fn favorites_report_an_unsupported_store() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("board.db");
    let store = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let actor = test_actor(store.as_ref()).await?;
    let store = GateStore::around(store);
    assert!(!store.supports_favorites());
    let board = Board::new(Arc::new(store), meta());
    for (method, params) in [
        ("favorite", json!({"item":"web#1"})),
        ("unfavorite", json!({"item":"web#1"})),
        ("list_favorites", json!({})),
        ("parse_filter", json!({"text":"favorite:me"})),
    ] {
        let error = board
            .dispatch(request(json!({"method":method,"params":params}))?, &actor)
            .await
            .expect_err(method);
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(error.code.http_status(), 501);
        assert!(!error.retryable);
        assert_eq!(
            error.details,
            Some(json!({"reason":board_protocol::STORE_UNSUPPORTED})),
            "{method}"
        );
        assert_eq!(
            error.message,
            "the favorites API is not supported by this store"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rotation_between_token_lookup_and_revocation_subscription_refuses_old_token() -> TestResult
{
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let gate = Arc::new(GateStore {
        inner: concrete.clone(),
        missed: Notify::new(),
        committed: Notify::new(),
        lookups: AtomicUsize::new(0),
        auth_lookup_gate: AtomicBool::new(true),
        harness_update_gate: AtomicBool::new(false),
        credential_gate: AtomicBool::new(false),
        before_credential_gate: AtomicBool::new(false),
        delete_before_create: None,
        report_unknown_create: false,
        report_unknown_touch: AtomicBool::new(false),
        report_unknown_upload: false,
        key_miss_gate: AtomicBool::new(false),
        ledger: LedgerGate::default(),
    });
    let board = Arc::new(Board::new(gate.clone(), meta()));
    let registration = board
        .dispatch(
            request(json!({"method":"register_agent","params":{"name":"auth-race"}}))?,
            &ActorRef::LocalAdmin,
        )
        .await?;
    let token = registration["token"]
        .as_str()
        .ok_or("token missing")?
        .to_owned();
    let auth_board = board.clone();
    let pending = tokio::spawn(async move { auth_board.authenticate(&token).await });
    tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
    board
        .dispatch(
            request(json!({"method":"rotate_agent_token","params":{"agent":"auth-race"}}))?,
            &ActorRef::LocalAdmin,
        )
        .await?;
    gate.committed.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(5), pending).await??;
    assert!(result.is_err_and(|e| e.code == ErrorCode::Unauthorized));

    let now = Timestamp::now();
    let token = "bat_delegate-expiry-race";
    let digest = board_core::TokenDigest::new(Sha256::digest(token.as_bytes()).into());
    let registered = concrete
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(now.0 - 59_000),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_core::NewAgent {
                name: "expiry-race".parse()?,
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
    let expires_at = registered
        .expires_at
        .ok_or("registration omitted its expiry")?;
    let actor = board.authenticate(token).await?.actor();
    let wait_ms = u64::try_from(
        expires_at
            .0
            .saturating_sub(Timestamp::now().0)
            .saturating_add(1),
    )
    .unwrap_or(1);
    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    assert!(
        board
            .authenticate(token)
            .await
            .is_err_and(|error| error.code == ErrorCode::Unauthorized)
    );

    let write = request(json!({
        "method":"create_board",
        "params":{"slug":"expired-write"}
    }))?;
    let sweep_ctx = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: expires_at,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let (write_result, sweep_result) = tokio::join!(
        board.dispatch(write, &actor),
        concrete.expire_agents(&sweep_ctx, 1),
    );
    assert!(write_result.is_err_and(|error| error.code == ErrorCode::Unauthorized));
    assert!(sweep_result?.value.contains(&registered.id));
    assert!(matches!(
        concrete
            .resolve_board(&BoardRef::Slug("expired-write".parse()?))
            .await,
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(
        concrete
            .get_agent(&board_core::AgentLookup::Id(registered.id))
            .await?
            .state,
        board_core::AgentState::Disabled
    );
    drop(board);
    drop(gate);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_credential_requests_still_revoke_after_commit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("cancel.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let gate = Arc::new(GateStore {
        inner: concrete.clone(),
        missed: Notify::new(),
        committed: Notify::new(),
        lookups: AtomicUsize::new(0),
        auth_lookup_gate: AtomicBool::new(false),
        harness_update_gate: AtomicBool::new(false),
        credential_gate: AtomicBool::new(false),
        before_credential_gate: AtomicBool::new(false),
        delete_before_create: None,
        report_unknown_create: false,
        report_unknown_touch: AtomicBool::new(false),
        report_unknown_upload: false,
        key_miss_gate: AtomicBool::new(false),
        ledger: LedgerGate::default(),
    });
    let board = Arc::new(Board::new(gate.clone(), meta()));
    for method in ["rotate_agent_token", "disable_agent"] {
        let name = if method == "rotate_agent_token" {
            "cancel-rotate"
        } else {
            "cancel-disable"
        };
        let registered = board
            .dispatch(
                request(json!({"method":"register_agent","params":{"name":name}}))?,
                &ActorRef::LocalAdmin,
            )
            .await?;
        let token = registered["token"].as_str().ok_or("token missing")?;
        let agent_id: board_core::AgentId = registered["agent"]["id"]
            .as_str()
            .ok_or("agent id missing")?
            .parse()?;
        let identity = board.authenticate(token).await?;
        gate.credential_gate.store(true, Ordering::Relaxed);
        let caller_board = board.clone();
        let req = request(json!({"method":method,"params":{"agent":name}}))?;
        let caller =
            tokio::spawn(async move { caller_board.dispatch(req, &ActorRef::LocalAdmin).await });
        tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
        caller.abort();
        let _ = caller.await;
        gate.committed.notify_one();
        // The change holds the credential lock from before its commit until
        // its post-commit steps end: taking it waits for all of them. The
        // revocation flag alone is not that point (it rises before the
        // commit).
        drop(
            tokio::time::timeout(
                Duration::from_secs(5),
                identity.credential.decide(Duration::from_secs(5)),
            )
            .await?
            .ok_or("the credential change did not end")?,
        );
        assert!(
            *identity.revoked.borrow(),
            "committed credential changes must revoke despite a cancelled caller"
        );
        assert!(
            board
                .authenticate(token)
                .await
                .is_err_and(|e| e.code == ErrorCode::Unauthorized)
        );
        if method == "disable_agent" {
            let presence = board
                .dispatch(
                    request(json!({"method":"get_presence","params":{"agents":[agent_id]}}))?,
                    &ActorRef::LocalAdmin,
                )
                .await?;
            assert_eq!(presence["items"][0]["presence"]["state"], "disabled");
        }
    }
    drop(board);
    drop(gate);
    // The revocation that outlives a cancelled caller runs in its own task,
    // which may still hold the store for a moment after it signalled.
    let mut concrete = concrete;
    let released = tokio::time::Instant::now() + Duration::from_secs(5);
    let store = loop {
        match Arc::try_unwrap(concrete) {
            Ok(store) => break store,
            Err(held) if tokio::time::Instant::now() < released => {
                concrete = held;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(_) => return Err("store leaked".into()),
        }
    };
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_self_rotation_cannot_replace_an_admin_rotation_or_disable() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("held-self-rotation.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let gate = Arc::new(GateStore {
        inner: concrete.clone(),
        missed: Notify::new(),
        committed: Notify::new(),
        lookups: AtomicUsize::new(0),
        auth_lookup_gate: AtomicBool::new(false),
        harness_update_gate: AtomicBool::new(false),
        credential_gate: AtomicBool::new(false),
        before_credential_gate: AtomicBool::new(false),
        delete_before_create: None,
        report_unknown_create: false,
        report_unknown_touch: AtomicBool::new(false),
        report_unknown_upload: false,
        key_miss_gate: AtomicBool::new(false),
        ledger: LedgerGate::default(),
    });
    let board = Arc::new(Board::new(gate.clone(), meta()));
    for method in ["rotate_agent_token", "disable_agent"] {
        let name = if method == "rotate_agent_token" {
            "held-rotate"
        } else {
            "held-disable"
        };
        let registered = board
            .dispatch(
                request(json!({"method":"register_agent","params":{"name":name}}))?,
                &ActorRef::LocalAdmin,
            )
            .await?;
        let token = registered["token"].as_str().ok_or("token missing")?;
        let actor = board.authenticate(token).await?.actor();
        gate.before_credential_gate.store(true, Ordering::Relaxed);
        let caller_board = board.clone();
        let self_rotation = request(json!({"method":"rotate_agent_token","params":{}}))?;
        let held = tokio::spawn(async move { caller_board.dispatch(self_rotation, &actor).await });
        tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
        let admin_result = board
            .dispatch(
                request(json!({"method":method,"params":{"agent":name}}))?,
                &ActorRef::LocalAdmin,
            )
            .await?;
        let committed = concrete.head().await?;
        gate.committed.notify_one();
        let result = tokio::time::timeout(Duration::from_secs(5), held).await??;
        assert!(
            result.is_err_and(|e| e.code == ErrorCode::Unauthorized),
            "stale self-rotation was not refused"
        );
        assert_eq!(concrete.head().await?, committed);
        if method == "rotate_agent_token" {
            let current = admin_result["token"]
                .as_str()
                .ok_or("admin token missing")?;
            board.authenticate(current).await?;
        } else {
            let agent = concrete.get_agent(&name.parse()?).await?;
            assert_eq!(agent.state, board_core::AgentState::Disabled);
        }
        assert!(
            board
                .authenticate(token)
                .await
                .is_err_and(|e| e.code == ErrorCode::Unauthorized)
        );
    }
    drop(board);
    drop(gate);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_created_after_preflight_miss_replays_across_reference_changes() -> TestResult {
    // (the task names a project, a task then takes the deleted project's key)
    for (project, reuse) in [(false, false), (true, false), (true, true)] {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("key-gap.db");
        let concrete =
            Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
        let normal = Board::new(concrete.clone(), meta());
        let actor = test_actor(concrete.as_ref()).await?;
        normal
            .dispatch(
                request(json!({"method":"create_board","params":{"slug":"key-gap"}}))?,
                &actor,
            )
            .await?;
        if project {
            normal.dispatch(request(json!({"method":"create_item","params":{"board":"key-gap","kind":"project","title":"Parent","key":"parent-project"}}))?,&actor).await?;
        }
        let mut params = json!({"board":"key-gap","kind":"task","title":"Child","key":"child","status":"Queued"});
        if project {
            params["project"] = json!("key-gap/parent-project");
        }
        let create = request(json!({"method":"create_item","params":params}))?;
        let gate = Arc::new(GateStore {
            inner: concrete.clone(),
            missed: Notify::new(),
            committed: Notify::new(),
            lookups: AtomicUsize::new(0),
            auth_lookup_gate: AtomicBool::new(false),
            harness_update_gate: AtomicBool::new(false),
            credential_gate: AtomicBool::new(false),
            before_credential_gate: AtomicBool::new(false),
            delete_before_create: None,
            report_unknown_create: false,
            report_unknown_touch: AtomicBool::new(false),
            report_unknown_upload: false,
            key_miss_gate: AtomicBool::new(true),
            ledger: LedgerGate::default(),
        });
        let waiting = Board::new(gate.clone(), meta());
        let pending = create.clone();
        let pending_actor = actor.clone();
        let waiter = tokio::spawn(async move { waiting.dispatch(pending, &pending_actor).await });
        tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
        let first = normal.dispatch(create, &actor).await?;
        if project {
            normal.dispatch(request(json!({"method":"delete_item","params":{"item":"key-gap/parent-project","detach":true}}))?,&actor).await?;
            if reuse {
                // The retry's project reference now names a task.
                normal.dispatch(request(json!({"method":"create_item","params":{"board":"key-gap","kind":"task","title":"Squatter","key":"parent-project"}}))?,&actor).await?;
            }
        } else {
            normal.dispatch(request(json!({"method":"update_status","params":{"board":"key-gap","kind":"task","status":"Queued","name":"Ready"}}))?,&actor).await?;
        }
        let head = concrete.head().await?;
        gate.committed.notify_one();
        let replay = tokio::time::timeout(Duration::from_secs(5), waiter).await???;
        assert_eq!(replay["item"]["id"], first["item"]["id"]);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["created"], false);
        assert_eq!(replay["cursor"], json!(head));
        if project {
            assert!(replay["item"]["project_id"].is_null());
            assert_eq!(replay["item"]["version"], 2);
        }
        assert_eq!(concrete.head().await?, head, "key replay emitted events");
        drop(gate);
        drop(normal);
        Arc::try_unwrap(concrete)
            .map_err(|_| "store leaked")?
            .close()
            .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_retry_replays_when_its_key_now_names_the_other_kind() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let normal = Board::new(Arc::clone(&store), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    normal
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"race"}}))?,
            &actor,
        )
        .await?;
    normal
        .dispatch(
            request(json!({"method":"create_item","params":{"board":"race","kind":"task","title":"Keyed","key":"shared"}}))?,
            &actor,
        )
        .await?;
    let gate = Arc::new(GateStore {
        inner: store,
        missed: Notify::new(),
        committed: Notify::new(),
        lookups: AtomicUsize::new(0),
        auth_lookup_gate: AtomicBool::new(false),
        harness_update_gate: AtomicBool::new(false),
        credential_gate: AtomicBool::new(false),
        before_credential_gate: AtomicBool::new(false),
        delete_before_create: None,
        report_unknown_create: false,
        report_unknown_touch: AtomicBool::new(false),
        report_unknown_upload: false,
        key_miss_gate: AtomicBool::new(false),
        ledger: LedgerGate::default(),
    });
    let board = Board::new(gate.clone(), meta());
    let delete = request(json!({
        "method":"delete_item",
        "params":{"item":"race/shared","kind":"task"},
        "meta":{"idempotency_key":"delete-shared"}
    }))?;
    let raced = delete.clone();
    let waiter_actor = actor.clone();
    // The retry misses the ledger and waits; the original deletes the task
    // and a project takes its key before the retry resolves the reference.
    let waiter = tokio::spawn(async move { board.dispatch(raced, &waiter_actor).await });
    tokio::time::timeout(Duration::from_secs(5), gate.missed.notified()).await?;
    let first = normal.dispatch(delete.clone(), &actor).await?;
    normal
        .dispatch(
            request(json!({"method":"create_item","params":{"board":"race","kind":"project","title":"Taken","key":"shared"}}))?,
            &actor,
        )
        .await?;
    gate.committed.notify_one();
    let replay = tokio::time::timeout(Duration::from_secs(5), waiter).await???;
    assert_eq!(replay["cursor"], first["cursor"]);
    assert_eq!(replay["replayed"], true);
    assert_eq!(gate.lookups.load(Ordering::Relaxed), 2);

    // A new keyed request on the reused key is refused and deletes nothing.
    let fresh = request(json!({
        "method":"delete_item",
        "params":{"item":"race/shared","kind":"task"},
        "meta":{"idempotency_key":"delete-fresh"}
    }))?;
    let refused = normal
        .dispatch(fresh, &actor)
        .await
        .expect_err("a project is not a task");
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    let kept = normal
        .dispatch(
            request(json!({"method":"get_item","params":{"item":"race/shared"}}))?,
            &actor,
        )
        .await?;
    assert_eq!(kept["item"]["kind"], "project");
    drop(gate);
    drop(normal);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

async fn named_actor(
    store: &dyn Store,
    name: &str,
    kind: board_core::AgentKind,
    digest: u8,
) -> TestResult<ActorRef> {
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(0),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let agent = store
        .register_agent(
            &admin,
            board_core::NewAgent {
                name: board_core::AgentName::parse(name)?,
                parent: None,
                ttl_secs: None,
                kind,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            board_core::TokenDigest::new([digest; 32]),
        )
        .await?
        .value;
    Ok(ActorRef::Agent {
        agent: board_core::AgentRef::from(&agent),
        token_digest: board_core::TokenDigest::new([digest; 32]),
    })
}

/// Sends `value` twice with one idempotency key: the retry replays the first
/// result, flagged `replayed`, and changes nothing.
async fn replays(
    board: &Board,
    actor: &ActorRef,
    mut value: Value,
    key: &str,
) -> TestResult<Value> {
    value["meta"] = json!({"idempotency_key": key});
    let first = board.dispatch(request(value.clone())?, actor).await?;
    let again = board.dispatch(request(value)?, actor).await?;
    assert_eq!(first["replayed"], false, "{first}");
    assert_eq!(again["replayed"], true, "{again}");
    let strip = |mut v: Value| {
        v.as_object_mut().map(|o| o.remove("replayed"));
        v
    };
    assert_eq!(
        strip(first.clone()),
        strip(again),
        "a replay returns the first result"
    );
    Ok(first)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_inbox_mutations_replay_their_first_result() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let board = Board::new(concrete.clone(), meta());
    let sender = named_actor(concrete.as_ref(), "sender", board_core::AgentKind::Agent, 2).await?;
    let reader = named_actor(concrete.as_ref(), "reader", board_core::AgentKind::Agent, 3).await?;
    let human = named_actor(concrete.as_ref(), "human", board_core::AgentKind::Human, 4).await?;

    let sent = Box::pin(replays(
        &board,
        &sender,
        json!({"method":"send_message","params":{"recipients":["reader"],"subject":"hi","body":"one"}}),
        "send-1",
    ))
    .await?;
    let id = sent["ids"][0].clone();
    // The retry did not deliver a second copy.
    let counts = board
        .dispatch(
            request(json!({"method":"inbox_counts","params":{}}))?,
            &reader,
        )
        .await?;
    assert_eq!(counts["unread"], 1, "{counts}");

    let read = Box::pin(replays(
        &board,
        &reader,
        json!({"method":"read_messages","params":{"ids":[id.clone()]}}),
        "read-1",
    ))
    .await?;
    assert_eq!(read["messages"][0]["id"], id, "{read}");

    board
        .dispatch(
            request(
                json!({"method":"send_message","params":{"recipients":["reader"],"body":"two"}}),
            )?,
            &sender,
        )
        .await?;
    let marked = Box::pin(replays(
        &board,
        &reader,
        json!({"method":"mark_read","params":{"all":true}}),
        "mark-1",
    ))
    .await?;
    assert_eq!(marked["ids"].as_array().map(Vec::len), Some(1), "{marked}");

    let settings = Box::pin(replays(
        &board,
        &human,
        json!({"method":"set_settings","params":{"settings":{"inbox":{"read_retention":7200}}}}),
        "settings-1",
    ))
    .await?;
    assert_eq!(
        settings["settings"]["inbox"]["read_retention"], 7200,
        "{settings}"
    );

    drop(board);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_sends_admit_exactly_the_pair_limit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let board = Arc::new(Board::new(concrete.clone(), meta()));
    let sender = named_actor(concrete.as_ref(), "flood", board_core::AgentKind::Agent, 5).await?;
    let reader = named_actor(concrete.as_ref(), "target", board_core::AgentKind::Agent, 6).await?;
    let barrier = Arc::new(tokio::sync::Barrier::new(30));
    let mut sends = Vec::new();
    for n in 0..30 {
        let (board, sender, barrier) = (Arc::clone(&board), sender.clone(), Arc::clone(&barrier));
        sends.push(tokio::spawn(async move {
            barrier.wait().await;
            let send = request(json!({"method":"send_message","params":{"recipients":["target"],"body":format!("message {n}")}}))?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(board.dispatch(send, &sender).await)
        }));
    }
    let (mut admitted, mut limited) = (0, 0);
    for send in sends {
        match send.await?? {
            Ok(_) => admitted += 1,
            Err(error) if error.code == ErrorCode::RateLimited => limited += 1,
            Err(error) => return Err(format!("unexpected error {error:?}").into()),
        }
    }
    assert_eq!(
        (admitted, limited),
        (10, 20),
        "10 a minute per sender and recipient"
    );
    let counts = board
        .dispatch(
            request(json!({"method":"inbox_counts","params":{}}))?,
            &reader,
        )
        .await?;
    assert_eq!(counts["unread"], 10, "{counts}");
    // The urgency guard runs before the rate limit and the recipient lookup:
    // a sender outside `delivery.urgent_senders` gets its
    // refusal, not `rate_limited` (target) or `not_found` (nobody).
    for recipient in ["target", "nobody"] {
        let urgent = request(
            json!({"method":"send_message","params":{"recipients":[recipient],"body":"urgent","urgent":true}}),
        )?;
        let error = board
            .dispatch(urgent, &sender)
            .await
            .err()
            .ok_or("an unlisted urgent send was admitted")?;
        assert_eq!(error.code, ErrorCode::Forbidden, "{recipient}: {error:?}");
        assert_eq!(
            error
                .details
                .as_ref()
                .and_then(|details| details["reason"].as_str()),
            Some("urgent_sender_required"),
            "{recipient}: {error:?}"
        );
    }
    drop(board);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyed_hook_acknowledgement_replays_its_first_result() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let board = Board::new(concrete.clone(), meta());
    let sender = named_actor(
        concrete.as_ref(),
        "hook-sender",
        board_core::AgentKind::Agent,
        7,
    )
    .await?;
    let reader = named_actor(
        concrete.as_ref(),
        "hook-reader",
        board_core::AgentKind::Agent,
        8,
    )
    .await?;
    for body in ["one", "two"] {
        board
            .dispatch(
                request(json!({"method":"send_message","params":{"recipients":["hook-reader"],"body":body}}))?,
                &sender,
            )
            .await?;
    }
    let fetched = board
        .dispatch(
            request(json!({"method":"inbox_hook","params":{"session":"s1","limit":1}}))?,
            &reader,
        )
        .await?;
    let through = fetched["through"].clone();
    let acked = Box::pin(replays(
        &board,
        &reader,
        json!({"method":"ack_inbox_hook","params":{"session":"s1","through":through}}),
        "ack-1",
    ))
    .await?;
    assert_eq!(acked["through"], through, "{acked}");
    // The replay did not move the session further: the second message is next.
    let next = board
        .dispatch(
            request(json!({"method":"inbox_hook","params":{"session":"s1"}}))?,
            &reader,
        )
        .await?;
    assert_eq!(next["messages"].as_array().map(Vec::len), Some(1), "{next}");
    assert_eq!(next["messages"][0]["body"], "two");
    drop(board);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}

/// A later page of one group names a group that does not exist: an id that no agent, board, status, project or
/// parent has. It is `invalid_request` with `details.group`, not an empty
/// page. An id that exists still gives its page.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_page_for_a_group_that_does_not_exist_is_refused() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let board = Board::new(Arc::clone(&store), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    let created = board
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"groups"}}))?,
            &actor,
        )
        .await?;
    let board_id = created["board"]["id"]
        .as_str()
        .ok_or("board id")?
        .to_owned();
    let item = board
        .dispatch(
            request(json!({"method":"create_item","params":{"board":"groups","kind":"task","title":"one"}}))?,
            &actor,
        )
        .await?;
    let card = if item["item"]["status_id"].is_string() {
        &item["item"]
    } else {
        &item["item"]["card"]
    };
    let status_id = card["status_id"].as_str().ok_or("status id")?.to_owned();
    let me = actor.id().ok_or("an agent actor")?.to_string();
    let page = |group_by: &str, group: &str| {
        request(json!({"method":"query_items","params":{
            "boards":["groups"],"kind":"task","filter":"","order":"created",
            "group_by":group_by,"group":group
        }}))
    };
    for (group_by, missing) in [
        ("owner", "agt_00000000000000000000000000"),
        ("board", "brd_00000000000000000000000000"),
        ("status", "sts_00000000000000000000000000"),
        ("project", "prj_00000000000000000000000000"),
        ("parent", "tsk_00000000000000000000000000"),
    ] {
        let Err(error) = board.dispatch(page(group_by, missing)?, &actor).await else {
            return Err(format!(
                "{group_by} {missing}: a group that does not exist must be refused"
            )
            .into());
        };
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{group_by}");
        assert_eq!(error.details, Some(json!({"group": missing})), "{group_by}");
    }
    for (group_by, existing) in [
        ("owner", me.as_str()),
        ("board", board_id.as_str()),
        ("status", status_id.as_str()),
    ] {
        board.dispatch(page(group_by, existing)?, &actor).await?;
    }
    Ok(())
}

/// `today` through the request handler. A sent
/// `today` is used and echoed, an absent one is the daemon's UTC date, and a
/// date more than one day from it is `invalid_request`, as is a malformed one
/// (the request does not decode, and the HTTP surface maps that to
/// `invalid_request`). A later page keeps the first page's `today` from its
/// token, so a walk across UTC midnight does not change its `due:soon`
/// window. `facet_counts` takes the same `today`, so its total matches the
/// list.
#[tokio::test(flavor = "multi_thread")]
async fn query_today_is_echoed_bounded_and_kept_by_the_page_token() -> TestResult {
    use board_core::DueDate;
    // Start at least a minute before a UTC midnight, so that the daemon's
    // date stays the test's date.
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    if seconds % 86_400 > 86_340 {
        tokio::time::sleep(Duration::from_secs(61)).await;
    }
    let utc = DueDate::utc_date(Timestamp::now());
    let day = |offset: i64| DueDate::from_days(utc.days() + offset).map(|d| d.to_string());
    let (yesterday, tomorrow, later) = (day(-1)?, day(1)?, day(2)?);
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let board = Board::new(Arc::clone(&store), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    board
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"due"}}))?,
            &actor,
        )
        .await?;
    for (title, due) in [("a", &yesterday), ("b", &utc.to_string()), ("c", &later)] {
        board
            .dispatch(
                request(json!({"method":"create_item","params":{
                    "board":"due","kind":"task","title":title,"due":due
                }}))?,
                &actor,
            )
            .await?;
    }
    let query = |filter: &str, today: Option<&str>, after: Option<&Value>| {
        let mut params =
            json!({"boards":["due"],"kind":"task","filter":filter,"order":"due","limit":1});
        if let Some(today) = today {
            params["today"] = json!(today);
        }
        if let Some(after) = after {
            params["after"] = after.clone();
        }
        request(json!({"method":"query_items","params":params}))
    };
    let titles = |page: &Value| -> Vec<String> {
        page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|card| card["title"].as_str().map(str::to_owned))
            .collect()
    };

    // No `today`: the daemon's UTC date, echoed. Only "a" is overdue.
    let page = board
        .dispatch(query("due:overdue", None, None)?, &actor)
        .await?;
    assert_eq!(page["today"], json!(utc.to_string()), "{page}");
    assert_eq!(titles(&page), ["a"], "{page}");
    // A sent `today` one day back: it is used and echoed; nothing is overdue.
    let page = board
        .dispatch(query("due:overdue", Some(&yesterday), None)?, &actor)
        .await?;
    assert_eq!(page["today"], json!(yesterday), "{page}");
    assert_eq!(titles(&page), Vec::<String>::new(), "{page}");
    board
        .dispatch(query("due:overdue", Some(&tomorrow), None)?, &actor)
        .await?;
    // Two days away is refused; a malformed date does not decode.
    let Err(error) = board
        .dispatch(query("due:overdue", Some(&later), None)?, &actor)
        .await
    else {
        return Err("a today two days from the UTC date must be refused".into());
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    assert!(query("due:overdue", Some("2026-13-01"), None).is_err());
    assert!(query("due:overdue", Some("2026-11-16T00:00Z"), None).is_err());

    // A walk with yesterday's `today`: every page uses it, with or without
    // `today` on the later pages, and a different `today` is refused.
    let first = board
        .dispatch(query("due:soon", Some(&yesterday), None)?, &actor)
        .await?;
    assert_eq!(titles(&first), ["a"], "{first}");
    let next = first["next"].clone();
    assert!(next.is_string(), "{first}");
    let second = board
        .dispatch(query("due:soon", None, Some(&next))?, &actor)
        .await?;
    assert_eq!(second["today"], json!(yesterday), "{second}");
    assert_eq!(titles(&second), ["b"], "{second}");
    let same = board
        .dispatch(query("due:soon", Some(&yesterday), Some(&next))?, &actor)
        .await?;
    assert_eq!(titles(&same), ["b"], "{same}");
    let Err(error) = board
        .dispatch(
            query("due:soon", Some(&utc.to_string()), Some(&next))?,
            &actor,
        )
        .await
    else {
        return Err("a later page with another today must be refused".into());
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    let Err(error) = board
        .dispatch(
            query("due:soon", None, Some(&json!("not-a-token")))?,
            &actor,
        )
        .await
    else {
        return Err("a token that is not a next token must be refused".into());
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    // A token from a daemon before the date was in the token (the store's
    // token alone) still pages, with the sent `today` or the UTC date.
    let (_, _, old): (String, String, String) =
        serde_json::from_str(next.as_str().ok_or("next token")?)?;
    let old = json!(old);
    let second = board
        .dispatch(query("due:soon", Some(&yesterday), Some(&old))?, &actor)
        .await?;
    assert_eq!(second["today"], json!(yesterday), "{second}");
    assert_eq!(titles(&second), ["b"], "{second}");
    let second = board
        .dispatch(query("due:soon", None, Some(&old))?, &actor)
        .await?;
    assert_eq!(second["today"], json!(utc.to_string()), "{second}");

    // `facet_counts` takes the list's `today`.
    let facets = |today: Option<&str>| {
        let mut params =
            json!({"boards":["due"],"kind":"task","filter":"due:overdue","property":"status"});
        if let Some(today) = today {
            params["today"] = json!(today);
        }
        request(json!({"method":"facet_counts","params":params}))
    };
    let counts = board.dispatch(facets(None)?, &actor).await?;
    assert_eq!(counts["total"], json!(1), "{counts}");
    let counts = board.dispatch(facets(Some(&yesterday))?, &actor).await?;
    assert_eq!(counts["total"], json!(0), "{counts}");
    let Err(error) = board.dispatch(facets(Some(&later))?, &actor).await else {
        return Err("facet counts with a far today must be refused".into());
    };
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    Ok(())
}

/// Every registered agent can read every board, so `stats` covers the same
/// boards as `facet_counts` for an agent that is a member of none of them,
/// and both refuse a board that does not exist.
#[tokio::test(flavor = "multi_thread")]
async fn stats_reads_every_board_like_facet_counts() -> TestResult {
    use board_core::DueDate;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let board = Board::new(Arc::clone(&store), meta());
    let owner = test_actor(concrete.as_ref()).await?;
    let reader = named_actor(
        concrete.as_ref(),
        "stats-reader",
        board_core::AgentKind::Agent,
        2,
    )
    .await?;
    // The agent that a task waits on joins the board of that task, so the
    // reader is not the one that waits.
    named_actor(
        concrete.as_ref(),
        "stats-asker",
        board_core::AgentKind::Agent,
        3,
    )
    .await?;
    for slug in ["one", "two"] {
        board
            .dispatch(
                request(json!({"method":"create_board","params":{"slug":slug}}))?,
                &owner,
            )
            .await?;
        for title in ["a", "b"] {
            board
                .dispatch(
                    request(json!({"method":"create_item","params":{
                        "board":slug,"kind":"task","title":title
                    }}))?,
                    &owner,
                )
                .await?;
        }
    }
    board
        .dispatch(
            request(json!({"method":"set_waiting","params":{
                "item":"two#1","agent":"stats-asker","question":"Which one?"
            }}))?,
            &owner,
        )
        .await?;

    let utc = DueDate::utc_date(Timestamp::now());
    let day = |offset: i64| DueDate::from_days(utc.days() + offset).map(|d| d.to_string());
    let (from, to) = (day(-1)?, day(1)?);
    let stats = |scope: Value| {
        let mut params = json!({"from": from, "to": to});
        params[scope["key"].as_str().unwrap_or("all_boards")] = scope["value"].clone();
        request(json!({"method":"stats","params":params}))
    };
    let facets = |scope: Value| {
        let mut params = json!({"kind":"task","filter":"","property":"status"});
        params[scope["key"].as_str().unwrap_or("all_boards")] = scope["value"].clone();
        request(json!({"method":"facet_counts","params":params}))
    };
    let every = json!({"key":"all_boards","value":true});
    let named = |slug: &str| json!({"key":"boards","value":[slug]});

    // The reader belongs to neither board and sees both, in both reads.
    let memberships = store
        .list_boards(
            board_core::PageRequest {
                limit: 50,
                after: None,
            },
            reader.id(),
        )
        .await?;
    assert!(
        memberships.items.is_empty(),
        "the reader is a member of a board: {:?}",
        memberships.items
    );
    let counts = board.dispatch(facets(every.clone())?, &reader).await?;
    assert_eq!(counts["total"], json!(4), "{counts}");
    let result = board.dispatch(stats(every)?, &reader).await?;
    let created: u64 = result["days"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["created"].as_u64())
        .sum();
    assert_eq!(created, 4, "{result}");
    assert_eq!(result["waits_open_now"], json!(1), "{result}");
    // A named board gives that board's items only: its two tasks, and the
    // wait of the other board is not in it.
    let result = board.dispatch(stats(named("one"))?, &reader).await?;
    let created: u64 = result["days"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["created"].as_u64())
        .sum();
    assert_eq!(created, 2, "{result}");
    assert_eq!(result["waits_open_now"], json!(0), "{result}");

    // A board that does not exist is refused by both reads.
    for (name, refused) in [
        ("stats", stats(named("nowhere"))?),
        ("facet_counts", facets(named("nowhere"))?),
    ] {
        let Err(error) = board.dispatch(refused, &reader).await else {
            return Err(format!("{name} on a board that does not exist was not refused").into());
        };
        assert_eq!(error.code, ErrorCode::NotFound, "{name}: {}", error.message);
    }
    Ok(())
}

/// A `query_items` or `list_favorites` page that reaches its deadline
/// returns a retryable `unavailable` error with `details.reason`:
///
/// - A stop during the page's work is `query_budget`: the client narrows the
///   filter or the scope first. A probe makes the page wait past its
///   deadline at its first check.
/// - A stop in the wait for a query permit is `query_busy`: the page never
///   ran, so the client sends it again as it is. The test holds every query
///   permit.
#[tokio::test(flavor = "multi_thread")]
async fn query_budget_stop_names_its_reason_in_the_daemon_error() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let board = Board::new(Arc::clone(&store), meta());
    let actor = test_actor(concrete.as_ref()).await?;
    board
        .dispatch(
            request(json!({"method":"create_board","params":{"slug":"budget"}}))?,
            &actor,
        )
        .await?;
    let query = json!({
        "method": "query_items",
        "params": {"boards": ["budget"], "kind": "task", "filter": ""}
    });
    let board = board.with_hosted_read_scope(true);
    let favorites = request(json!({"method":"list_favorites","params":{"limit":1}}))?;
    board.dispatch(favorites.clone(), &actor).await?;
    board.dispatch(request(query.clone())?, &actor).await?;
    // The page starts, then waits past its deadline at its first check.
    // (A zero budget would stop it before it starts: that is `query_busy`.)
    board_store_sqlite::test_support::set_query_budget(&concrete, Duration::from_millis(100));
    board_store_sqlite::test_support::set_query_probe(
        &concrete,
        Some(Arc::new(|_step, _connection| {
            std::thread::sleep(Duration::from_millis(200));
        })),
    );
    let stopped = board.dispatch(request(query.clone())?, &actor).await;
    let favorites_stopped = board.dispatch(favorites.clone(), &actor).await;
    board_store_sqlite::test_support::set_query_probe(&concrete, None);
    let Err(error) = stopped else {
        return Err("a page that passes its deadline must stop".into());
    };
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.retryable);
    assert_eq!(error.details, Some(json!({"reason": "query_budget"})));
    assert!(
        error.message.contains("narrow the filter"),
        "{}",
        error.message
    );
    assert_eq!(favorites_stopped, Err(error));

    board_store_sqlite::test_support::set_query_budget(&concrete, Duration::from_millis(100));
    let held = board_store_sqlite::test_support::hold_query_permits(&concrete).await?;
    let busy = board.dispatch(request(query)?, &actor).await;
    let favorites_busy = board.dispatch(favorites, &actor).await;
    drop(held);
    let Err(error) = busy else {
        return Err("a page with no free query permit must stop".into());
    };
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.retryable);
    assert_eq!(error.details, Some(json!({"reason": "query_busy"})));
    assert!(
        error.message.contains("send the same request again"),
        "{}",
        error.message
    );
    assert_eq!(favorites_busy, Err(error));
    Ok(())
}

/// MCP Events polls (ADR 0002): `events_after` with `budgeted` runs under
/// the query budget and the query permits. Without `budgeted` (the hub, the
/// CLI), the read is not limited by them (no result here
/// depends on how fast the machine is).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_budgeted_events_after_waits_for_a_query_permit() -> TestResult {
    use board_store_sqlite::test_support::{
        hold_query_permits, query_permit_users, set_query_budget,
    };
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("budgeted.db");
    let concrete = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    let store: Arc<dyn Store> = concrete.clone();
    let board = Arc::new(Board::new(Arc::clone(&store), meta()));
    let actor = test_actor(concrete.as_ref()).await?;
    let start = Cursor::start(store.store_id());
    let read = |budgeted: bool| {
        request(json!({"method":"events_after","params":{"after":start,"budgeted":budgeted}}))
    };

    // The wait, by a condition. With every query permit held, a plain read
    // runs, but the budgeted read waits; it ends only after the release.
    // The budget (60 s) is far longer than the test, so real time never
    // decides the result.
    set_query_budget(&concrete, Duration::from_secs(60));
    let held = hold_query_permits(&concrete).await?;
    let before = query_permit_users(&concrete);
    let waiting = {
        let (board, actor, request) = (Arc::clone(&board), actor.clone(), read(true)?);
        tokio::spawn(async move { board.dispatch(request, &actor).await })
    };
    // The read has reached the permit wait when its pending acquire holds
    // the semaphore (a signal, not a time).
    let mut reached = false;
    for _ in 0..1000 {
        if query_permit_users(&concrete) > before {
            reached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(reached, "the budgeted read never waited for a query permit");
    board.dispatch(read(false)?, &actor).await?;
    assert!(
        !waiting.is_finished(),
        "a budgeted read ran while every query permit was held"
    );
    drop(held);
    tokio::time::timeout(Duration::from_secs(30), waiting).await???;

    // Busy: a budgeted read that gets no permit before its deadline is a
    // retryable `query_busy`. The permits stay held for the whole read, so
    // the result does not depend on the length of the budget, only on when
    // it comes.
    set_query_budget(&concrete, Duration::from_millis(50));
    let held = hold_query_permits(&concrete).await?;
    let busy = board
        .dispatch(read(true)?, &actor)
        .await
        .expect_err("a budgeted read without a query permit");
    assert_eq!(busy.code, ErrorCode::Unavailable);
    assert!(busy.retryable);
    assert_eq!(
        busy.details.as_ref().and_then(|d| d.get("reason")),
        Some(&json!("query_busy"))
    );
    drop(held);
    drop(board);
    drop(store);
    Arc::try_unwrap(concrete)
        .map_err(|_| "store leaked")?
        .close()
        .await?;
    Ok(())
}
