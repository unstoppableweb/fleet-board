//! `Store` for [`PgStore`]. This backend has agent registration and lookup,
//! settings reads, boards, statuses, self-membership, the event log and idempotent replay. Every
//! other method returns `StoreError::Internal` ("not yet implemented") until
//! a later change adds it.

use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use board_core::{
    ActivityQuery, ActivitySince, Agent, AgentId, AgentLookup, AgentPatch, AnswerWait, Attachment,
    AttachmentId, BlobDigest, Board, BoardId, BoardRef, BoardSlug, Comment, CommentBody, CommentId,
    CommentKind, Cursor, DescriptionRevision, Event, Fingerprint, IdempotencyKey, ItemBoardMoved,
    ItemCard, ItemDetail, ItemId, ItemKind, ItemRef, Label, LabelId, LabelRef, MentionListItem,
    NewAgent, Page, PageRequest, ProjectId, RelationRecord, Status, StatusId, StatusMessage,
    StatusRef, StoreId, Timestamp, TokenDigest,
    input::{
        BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, LabelPatch, MarkDuplicate, MoveTo,
        NewBoard, NewItem, NewLabel, NewStatus, Precondition, ReleaseItem, SetOwner, StatusPatch,
    },
};
use board_store::{
    AgentListQuery, AttachmentAdmission, BoardView, BoardWithStatuses, CatalogQuery,
    ChannelExclusion, ChannelProbe, CommentAdded, CommentOptions, DeliveryBatch, DeliveryOutcome,
    EventFeed, EventFilter, FacetResolver, FilterQuery, FindItemsQuery, GroupQuery, GroupResolver,
    HookMessages, InboxCounts, InboxFeed, InboxFilter, InboxPage, ItemCreated, ItemTransition,
    ItemUpdated, MarkDuplicateResult, MemberListQuery, MessageSent, NewAttachment, ScopeCatalog,
    ScopeResolver, ScopedQueryError, SendMessage, Snapshot, StatsQuery, Store, StoreError,
    StoredResult, WaitAnswered, WriteCtx, Written,
};

use board_store::write_scope;

use super::{
    PgStore, Result,
    db::{self, deferred},
    hosted, ops,
};

#[async_trait]
impl Store for PgStore {
    #[rustfmt::skip]    fn store_id(&self) -> StoreId { self.store_id }
    #[rustfmt::skip]    fn feed(&self) -> EventFeed { EventFeed::new(self.feed.subscribe()) }
    /// Empty until the inbox is in this backend.
    #[rustfmt::skip]    fn inbox_feed(&self) -> InboxFeed { InboxFeed::new(self.inbox_feed.subscribe()) }
    #[rustfmt::skip]    async fn head(&self) -> Result<Cursor> { self.read(db::head).await }
    async fn check_cursor(&self, cursor: &Cursor) -> Result<()> {
        let cursor = *cursor;
        self.read(move |c, store| db::check_cursor(c, store, &cursor))
            .await
    }
    async fn events_after(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>> {
        db::check_event_filter(filter)?;
        let (cursor, filter) = (*cursor, filter.clone());
        self.read(move |c, store| {
            db::check_cursor(c, store, &cursor)?;
            db::events(c, cursor.seq.0, &filter, limit)
        })
        .await
    }
    async fn events_after_budgeted(
        &self,
        cursor: &Cursor,
        filter: &EventFilter,
        limit: u32,
    ) -> Result<Vec<Arc<Event>>> {
        db::check_event_filter(filter)?;
        let (cursor, filter) = (*cursor, filter.clone());
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        self.lease(Some(budget), move |c, store| {
            db::check_cursor(c, store, &cursor)?;
            db::events(c, cursor.seq.0, &filter, limit)
        })
        .await
    }
    async fn lookup_idempotency(
        &self,
        agent: AgentId,
        key: &IdempotencyKey,
        method: &str,
        fingerprint: &Fingerprint,
        now: Timestamp,
    ) -> Result<Option<StoredResult>> {
        // Hosted mode: only the scoped lookup, which checks access again.
        if self.grants_only() {
            return Err(write_scope::missing_scope());
        }
        let input = (
            agent,
            key.clone(),
            method.to_owned(),
            fingerprint.clone(),
            now,
        );
        self.read(move |c, _| ops::lookup_idempotency(c, input))
            .await
    }
    async fn idempotency_method(
        &self,
        agent: AgentId,
        key: &IdempotencyKey,
        now: Timestamp,
    ) -> Result<Option<String>> {
        let key = key.clone();
        let scope = self.scope()?;
        self.read(move |c, _| {
            if let Some(scope) = &scope {
                scope.check_agent(agent)?;
                hosted::authorize(c, agent, scope)?;
            }
            ops::idempotency_row(c, agent, &key, now)?
                .map(|row| db::col(&row, 0))
                .transpose()
        })
        .await
    }
    fn admin_grants_only(&self) -> bool {
        self.grants_only()
    }
    fn set_admin_grants_only(&self, enabled: bool) {
        self.set_grants_only(enabled);
    }
    async fn lookup_scoped_idempotency(&self, ctx: &WriteCtx) -> Result<Option<StoredResult>> {
        let ctx = ctx.clone();
        let scope = write_scope::capture().ok_or_else(write_scope::missing_scope)?;
        self.read(move |c, _| {
            db::authorize_write(c, &ctx)?;
            let member = ctx.actor.id().ok_or(StoreError::Unauthorized)?;
            scope.check_agent(member)?;
            hosted::replay(c, member, &ctx, &scope)
        })
        .await
    }

    #[rustfmt::skip]    async fn register_agent(&self, ctx: &WriteCtx, new: NewAgent, digest: TokenDigest) -> Result<Written<Agent>> { self.write(ctx, (new, digest), ops::register_agent).await }
    async fn agent_by_token(&self, digest: &TokenDigest) -> Result<Option<Agent>> {
        let digest = *digest;
        self.read(move |c, _| {
            c.opt(
                "SELECT data FROM @.agents WHERE token_sha256=$1",
                &[&digest.as_bytes().as_slice()],
            )?
            .map(|row| db::decode(db::col(&row, 0)?))
            .transpose()
        })
        .await
    }
    async fn get_agent(&self, agent: &AgentLookup) -> Result<Agent> {
        let lookup = agent.clone();
        self.read(move |c, _| ops::get_agent(c, &lookup)).await
    }
    async fn list_agents(&self, page: PageRequest) -> Result<Page<Agent>> {
        self.list_agents_filtered(AgentListQuery {
            page,
            parent: None,
            presence: None,
            board: None,
            connected_agents: Vec::new(),
            recent_agents: Vec::new(),
            now: Timestamp(0),
        })
        .await
    }
    #[rustfmt::skip]    async fn list_agents_filtered(&self, query: AgentListQuery) -> Result<Page<Agent>> { self.read(move |c, store| ops::agent_page(c, store, &query)) .await }
    #[rustfmt::skip]    async fn rotate_agent_token(&self, ctx: &WriteCtx, agent: AgentId, digest: TokenDigest) -> Result<Written<Agent>> { self.write(ctx, (agent, digest), ops::rotate_agent_token) .await }

    async fn get_settings(&self) -> Result<Snapshot<board_core::Settings>> {
        self.read(|c, store| {
            Ok(Snapshot {
                value: db::settings(c)?,
                cursor: db::head(c, store)?,
            })
        })
        .await
    }

    async fn resolve_board(&self, board: &BoardRef) -> Result<BoardId> {
        let reference = board.clone();
        // A hosted dispatch resolves for its member only and records the
        // binding, which the write checks again.
        let Some(member) = write_scope::agent() else {
            return self
                .read(move |c, _| ops::resolve_board(c, &reference))
                .await;
        };
        let id = self
            .read(move |c, _| hosted::board(c, &reference, member))
            .await?;
        write_scope::record_board(board.clone(), id);
        Ok(id)
    }
    async fn resolve_status(
        &self,
        board: BoardId,
        kind: ItemKind,
        status: &StatusRef,
    ) -> Result<StatusId> {
        let status = status.clone();
        let scope = write_scope::capture().zip(write_scope::agent());
        self.read(move |c, _| {
            if let Some((scope, member)) = &scope {
                hosted::authorize(c, *member, scope)?;
                hosted::board(c, &BoardRef::Id(board), *member)?;
            }
            ops::resolve_status(c, board, kind, &status)
        })
        .await
    }
    async fn get_board(&self, board: BoardId) -> Result<Snapshot<BoardWithStatuses>> {
        self.read(move |c, store| {
            Ok(Snapshot {
                value: ops::board_with_statuses(c, board)?,
                cursor: db::head(c, store)?,
            })
        })
        .await
    }
    #[rustfmt::skip]    async fn list_boards(&self, page: PageRequest, member: Option<AgentId>) -> Result<Page<Board>> { self.read(move |c, store| ops::board_page(c, store, &page, member)) .await }
    #[rustfmt::skip]    async fn create_board(&self, ctx: &WriteCtx, new: NewBoard) -> Result<Written<BoardWithStatuses>> { self.write(ctx, new, ops::create_board).await }
    #[rustfmt::skip]    async fn update_board(&self, ctx: &WriteCtx, board: BoardId, patch: BoardPatch) -> Result<Written<BoardWithStatuses>> { self.write(ctx, (board, patch), ops::update_board).await }
    async fn join_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
    ) -> Result<Written<BoardWithStatuses>> {
        self.write(ctx, board, |m, board| {
            let agent = m.ctx.actor.id().ok_or(StoreError::Unauthorized)?;
            ops::join(m, board, agent)?;
            ops::board_with_statuses(&mut m.c, board)
        })
        .await
    }
    #[rustfmt::skip]    async fn leave_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<()>> { self.write(ctx, board, ops::leave_board).await }

    async fn list_statuses(&self, board: BoardId, kind: ItemKind) -> Result<Snapshot<Vec<Status>>> {
        self.read(move |c, store| {
            Ok(Snapshot {
                value: ops::statuses(c, board, kind)?,
                cursor: db::head(c, store)?,
            })
        })
        .await
    }
    #[rustfmt::skip]    async fn create_status(&self, ctx: &WriteCtx, board: BoardId, kind: ItemKind, new: NewStatus, after: Option<StatusId>) -> Result<Written<Status>> { self.write(ctx, (board, kind, new, after), ops::create_status) .await }
    #[rustfmt::skip]    async fn update_status(&self, ctx: &WriteCtx, status: StatusId, patch: StatusPatch) -> Result<Written<Status>> { self.write(ctx, (status, patch), ops::update_status).await }
    #[rustfmt::skip]    async fn reorder_statuses(&self, ctx: &WriteCtx, board: BoardId, kind: ItemKind, ids: Vec<StatusId>) -> Result<Written<Vec<Status>>> { self.write(ctx, (board, kind, ids), ops::reorder_statuses) .await }
    #[rustfmt::skip]    async fn delete_status(&self, ctx: &WriteCtx, status: StatusId, move_to: Option<StatusId>) -> Result<Written<u64>> { self.write(ctx, (status, move_to), ops::delete_status).await }

    // --- Not yet implemented in this backend: one line per method. ------
    #[rustfmt::skip]    async fn list_members(&self, _board: BoardId, _page: PageRequest) -> Result<Page<board_core::BoardMember>> { Err(deferred("list_members")) }
    #[rustfmt::skip]    async fn next_agent_expiry(&self) -> Result<Option<Timestamp>> { Err(deferred("next_agent_expiry")) }
    #[rustfmt::skip]    async fn touch_agent(&self, _agent: AgentId, _now: Timestamp) -> Result<()> { Err(deferred("touch_agent")) }
    #[rustfmt::skip]    async fn update_agent(&self, _ctx: &WriteCtx, _agent: AgentId, _patch: AgentPatch) -> Result<Written<Agent>> { Err(deferred("update_agent")) }
    #[rustfmt::skip]    async fn release_board_alias(&self, _ctx: &WriteCtx, _board: BoardId, _alias: BoardSlug) -> Result<Written<BoardWithStatuses>> { Err(deferred("release_board_alias")) }
    #[rustfmt::skip]    async fn set_settings(&self, _ctx: &WriteCtx, _patch: board_core::SettingsPatch) -> Result<Written<board_core::Settings>> { Err(deferred("set_settings")) }
    #[rustfmt::skip]    async fn claim_delivery(&self, _now: Timestamp, _excluded: &ChannelExclusion) -> Result<Option<DeliveryBatch>> { Err(deferred("claim_delivery")) }
    #[rustfmt::skip]    async fn finish_delivery_with_failure(&self, _batch: &DeliveryBatch, _outcome: DeliveryOutcome, _failure: Option<board_core::DeliveryFailure>, _now: Timestamp) -> Result<()> { Err(deferred("finish_delivery_with_failure")) }
    #[rustfmt::skip]    async fn delivery_is_current(&self, _batch: &DeliveryBatch) -> Result<bool> { Err(deferred("delivery_is_current")) }
    #[rustfmt::skip]    async fn renew_delivery(&self, _batch: &DeliveryBatch, _now: Timestamp) -> Result<bool> { Err(deferred("renew_delivery")) }
    #[rustfmt::skip]    async fn delivery_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> { Err(deferred("delivery_counts")) }
    #[rustfmt::skip]    async fn next_delivery_due(&self, _excluded: &ChannelExclusion) -> Result<Option<Timestamp>> { Err(deferred("next_delivery_due")) }
    #[rustfmt::skip]    async fn maintain_deliveries(&self, _now: Timestamp) -> Result<()> { Err(deferred("maintain_deliveries")) }
    #[rustfmt::skip]    async fn claim_channel_probes(&self, _now: Timestamp, _agent: Option<AgentId>, _limit: u32) -> Result<Vec<ChannelProbe>> { Err(deferred("claim_channel_probes")) }
    #[rustfmt::skip]    async fn test_delivery_succeeded(&self, _agent: AgentId, _channel: &str, _now: Timestamp) -> Result<()> { Err(deferred("test_delivery_succeeded")) }
    #[rustfmt::skip]    async fn delivery_probe_failed(&self, _agent: AgentId, _channel: &str, _failure: board_core::DeliveryFailure, _now: Timestamp) -> Result<()> { Err(deferred("delivery_probe_failed")) }
    #[rustfmt::skip]    async fn inbox_hook(&self, _agent: AgentId, _session: &str, _limit: u32) -> Result<HookMessages> { Err(deferred("inbox_hook")) }
    #[rustfmt::skip]    async fn ack_inbox_hook(&self, _ctx: &WriteCtx, _session: String, _through: board_core::Seq) -> Result<Written<board_core::Seq>> { Err(deferred("ack_inbox_hook")) }
    #[rustfmt::skip]    async fn inbox_head(&self, _agent: AgentId) -> Result<Cursor> { Err(deferred("inbox_head")) }
    #[rustfmt::skip]    async fn send_message(&self, _ctx: &WriteCtx, _message: SendMessage) -> Result<Written<MessageSent>> { Err(deferred("send_message")) }
    #[rustfmt::skip]    async fn list_inbox(&self, _agent: AgentId, _filter: InboxFilter, _page: PageRequest) -> Result<InboxPage> { Err(deferred("list_inbox")) }
    #[rustfmt::skip]    async fn read_messages(&self, _ctx: &WriteCtx, _ids: Vec<board_core::MessageId>) -> Result<Written<Vec<board_core::Message>>> { Err(deferred("read_messages")) }
    #[rustfmt::skip]    async fn mark_read(&self, _ctx: &WriteCtx, _ids: Option<Vec<board_core::MessageId>>) -> Result<Written<Vec<board_core::MessageId>>> { Err(deferred("mark_read")) }
    #[rustfmt::skip]    async fn unread_count(&self, _agent: AgentId) -> Result<u64> { Err(deferred("unread_count")) }
    #[rustfmt::skip]    async fn inbox_counts(&self, _agent: AgentId) -> Result<InboxCounts> { Err(deferred("inbox_counts")) }
    #[rustfmt::skip]    async fn inbox_after(&self, _agent: AgentId, _cursor: &Cursor, _limit: u32) -> Result<Vec<Arc<board_core::InboxEvent>>> { Err(deferred("inbox_after")) }
    #[rustfmt::skip]    async fn disable_agent(&self, _ctx: &WriteCtx, _agent: AgentId) -> Result<Written<Agent>> { Err(deferred("disable_agent")) }
    #[rustfmt::skip]    async fn expire_agents(&self, _ctx: &WriteCtx, _limit: u32) -> Result<Written<Vec<AgentId>>> { Err(deferred("expire_agents")) }
    #[rustfmt::skip]    async fn repoint_fleet_channel(&self, _ctx: &WriteCtx, _agent: AgentId, _channel: String, _session: String) -> Result<Written<Agent>> { Err(deferred("repoint_fleet_channel")) }
    #[rustfmt::skip]    async fn accept_fleet_repoint(&self, _agent: AgentId, _channel: String, _pending_session: String, _now: Timestamp) -> Result<bool> { Err(deferred("accept_fleet_repoint")) }
    #[rustfmt::skip]    async fn refuse_fleet_repoint(&self, _agent: AgentId, _channel: String, _pending_session: String, _reason: board_core::RepointRefusedReason, _now: Timestamp) -> Result<bool> { Err(deferred("refuse_fleet_repoint")) }
    #[rustfmt::skip]    async fn resolve_item(&self, _item: &ItemRef) -> Result<ItemId> { Err(deferred("resolve_item")) }
    #[rustfmt::skip]    async fn delete_board(&self, _ctx: &WriteCtx, _board: BoardId) -> Result<Written<u64>> { Err(deferred("delete_board")) }
    #[rustfmt::skip]    async fn add_member(&self, _ctx: &WriteCtx, _board: BoardId, _agent: AgentLookup, _role: Option<board_core::BoardRole>) -> Result<Written<board_core::BoardMember>> { Err(deferred("add_member")) }
    #[rustfmt::skip]    async fn remove_member(&self, _ctx: &WriteCtx, _board: BoardId, _agent: AgentLookup, _release: bool) -> Result<Written<()>> { Err(deferred("remove_member")) }
    #[rustfmt::skip]    async fn watch_board(&self, _ctx: &WriteCtx, _board: BoardId, _level: board_core::BoardWatchLevel) -> Result<Written<board_core::BoardWatch>> { Err(deferred("watch_board")) }
    #[rustfmt::skip]    async fn unwatch_board(&self, _ctx: &WriteCtx, _board: BoardId) -> Result<Written<()>> { Err(deferred("unwatch_board")) }
    #[rustfmt::skip]    async fn list_board_watches(&self, _agent: AgentId, _page: PageRequest) -> Result<Page<board_core::BoardWatch>> { Err(deferred("list_board_watches")) }
    #[rustfmt::skip]    async fn agents_sharing_a_board(&self, _caller: AgentId, _targets: &[AgentId]) -> Result<HashSet<AgentId>> { Err(deferred("agents_sharing_a_board")) }
    #[rustfmt::skip]    async fn list_members_with_presence(&self, _query: MemberListQuery) -> Result<Page<board_core::BoardMember>> { Err(deferred("list_members_with_presence")) }
    #[rustfmt::skip]    async fn set_member_role(&self, _ctx: &WriteCtx, _board: BoardId, _agent: AgentLookup, _role: board_core::BoardRole) -> Result<Written<board_core::BoardMember>> { Err(deferred("set_member_role")) }
    #[rustfmt::skip]    async fn resolve_label(&self, _board: BoardId, _label: &LabelRef) -> Result<LabelId> { Err(deferred("resolve_label")) }
    #[rustfmt::skip]    async fn create_label(&self, _ctx: &WriteCtx, _board: BoardId, _label: NewLabel) -> Result<Written<Label>> { Err(deferred("create_label")) }
    #[rustfmt::skip]    async fn list_labels(&self, _board: BoardId, _page: PageRequest) -> Result<Page<Label>> { Err(deferred("list_labels")) }
    #[rustfmt::skip]    async fn update_label(&self, _ctx: &WriteCtx, _label: LabelId, _patch: LabelPatch) -> Result<Written<Label>> { Err(deferred("update_label")) }
    #[rustfmt::skip]    async fn delete_label(&self, _ctx: &WriteCtx, _label: LabelId) -> Result<Written<()>> { Err(deferred("delete_label")) }
    #[rustfmt::skip]    async fn set_owner(&self, _ctx: &WriteCtx, _item: ItemId, _set: SetOwner, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("set_owner")) }
    #[rustfmt::skip]    async fn add_subscribers(&self, _ctx: &WriteCtx, _item: ItemId, _agents: Vec<AgentId>, _level: Option<board_core::SubscriptionLevel>, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("add_subscribers")) }
    #[rustfmt::skip]    async fn set_subscription_level(&self, _ctx: &WriteCtx, _item: ItemId, _agent: AgentId, _level: board_core::SubscriptionLevel, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("set_subscription_level")) }
    #[rustfmt::skip]    async fn set_waiting(&self, _ctx: &WriteCtx, _item: ItemId, _waiting: board_core::SetWaiting, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("set_waiting")) }
    #[rustfmt::skip]    async fn clear_waiting(&self, _ctx: &WriteCtx, _item: ItemId, _expected: Option<board_core::WaitId>, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("clear_waiting")) }
    #[rustfmt::skip]    async fn reactivate_wait(&self, _ctx: &WriteCtx, _item: ItemId, _expected: Option<board_core::WaitId>, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("reactivate_wait")) }
    #[rustfmt::skip]    async fn get_wait(&self, _item: ItemId) -> Result<board_core::WaitRead> { Err(deferred("get_wait")) }
    #[rustfmt::skip]    async fn answer_wait(&self, _ctx: &WriteCtx, _item: ItemId, _answer: AnswerWait, _pre: Precondition) -> Result<Written<WaitAnswered>> { Err(deferred("answer_wait")) }
    #[rustfmt::skip]    async fn remove_subscribers(&self, _ctx: &WriteCtx, _item: ItemId, _agents: Vec<AgentId>, _pre: Precondition) -> Result<Written<ItemCard>> { Err(deferred("remove_subscribers")) }
    #[rustfmt::skip]    async fn mark_duplicate(&self, _ctx: &WriteCtx, _item: ItemId, _of: ItemId, _options: MarkDuplicate) -> Result<Written<MarkDuplicateResult>> { Err(deferred("mark_duplicate")) }
    #[rustfmt::skip]    async fn relate_items(&self, _ctx: &WriteCtx, _a: ItemId, _b: ItemId) -> Result<Written<RelationRecord>> { Err(deferred("relate_items")) }
    #[rustfmt::skip]    async fn unrelate_items(&self, _ctx: &WriteCtx, _a: ItemId, _b: ItemId) -> Result<Written<Option<RelationRecord>>> { Err(deferred("unrelate_items")) }
    #[rustfmt::skip]    async fn get_item(&self, _item: ItemId) -> Result<Snapshot<ItemDetail>> { Err(deferred("get_item")) }
    #[rustfmt::skip]    async fn find_items(&self, _query: FindItemsQuery, _page: PageRequest) -> Result<Page<ItemCard>> { Err(deferred("find_items")) }
    #[rustfmt::skip]    async fn query_items(&self, _query: FilterQuery, _page: PageRequest) -> Result<Page<ItemCard>> { Err(deferred("query_items")) }
    #[rustfmt::skip]    async fn query_groups(&self, _query: GroupQuery, _page: PageRequest) -> Result<board_core::filter::GroupedPage> { Err(deferred("query_groups")) }
    #[rustfmt::skip]    async fn facet_counts(&self, _query: FilterQuery, _property: board_core::filter::Grouping) -> Result<board_core::filter::FacetCounts> { Err(deferred("facet_counts")) }
    #[rustfmt::skip]    async fn stats(&self, _query: StatsQuery) -> Result<board_core::Stats> { Err(deferred("stats")) }
    #[rustfmt::skip]    async fn query_items_in_scope(&self, _scope: CatalogQuery, _resolve: ScopeResolver, _page: PageRequest) -> Result<Page<ItemCard>, ScopedQueryError> { Err(deferred("query_items_in_scope").into()) }
    #[rustfmt::skip]    async fn query_groups_in_scope(&self, _scope: CatalogQuery, _resolve: GroupResolver, _page: PageRequest) -> Result<board_core::filter::GroupedPage, ScopedQueryError> { Err(deferred("query_groups_in_scope").into()) }
    #[rustfmt::skip]    async fn facet_counts_in_scope(&self, _scope: CatalogQuery, _resolve: FacetResolver) -> Result<board_core::filter::FacetCounts, ScopedQueryError> { Err(deferred("facet_counts_in_scope").into()) }
    #[rustfmt::skip]    async fn filter_catalog(&self, _query: CatalogQuery) -> Result<ScopeCatalog> { Err(deferred("filter_catalog")) }
    #[rustfmt::skip]    async fn mentions_of(&self, _agent: AgentId, _page: PageRequest) -> Result<Page<MentionListItem>> { Err(deferred("mentions_of")) }
    #[rustfmt::skip]    async fn list_items(&self, _query: ItemQuery, _page: PageRequest) -> Result<Page<ItemCard>> { Err(deferred("list_items")) }
    #[rustfmt::skip]    async fn get_board_view(&self, _board: BoardId, _kind: ItemKind, _per_status: u32) -> Result<BoardView> { Err(deferred("get_board_view")) }
    #[rustfmt::skip]    async fn create_item(&self, _ctx: &WriteCtx, _item: NewItem, _key_fingerprint: Option<Fingerprint>) -> Result<Written<ItemCreated>> { Err(deferred("create_item")) }
    #[rustfmt::skip]    async fn replay_item_key(&self, _ctx: &WriteCtx, _board: BoardId, _key: board_core::ItemKey, _fingerprint: Fingerprint) -> Result<Written<ItemCreated>> { Err(deferred("replay_item_key")) }
    #[rustfmt::skip]    async fn update_item(&self, _ctx: &WriteCtx, _item: ItemId, _patch: ItemPatch, _precondition: Precondition) -> Result<Written<ItemUpdated>> { Err(deferred("update_item")) }
    #[rustfmt::skip]    async fn move_item(&self, _ctx: &WriteCtx, _item: ItemId, _to: MoveTo, _message: Option<StatusMessage>, _precondition: Precondition) -> Result<Written<ItemTransition>> { Err(deferred("move_item")) }
    #[rustfmt::skip]    async fn move_item_board(&self, _ctx: &WriteCtx, _item: ItemId, _to_board: BoardId, _status: Option<StatusRef>, _project: Option<ProjectId>, _message: Option<StatusMessage>, _precondition: Precondition, _attachment_quota_bytes: u64) -> Result<Written<ItemBoardMoved>> { Err(deferred("move_item_board")) }
    #[rustfmt::skip]    async fn claim_item(&self, _ctx: &WriteCtx, _item: ItemId, _claim: ClaimItem, _precondition: Precondition) -> Result<Written<ItemTransition>> { Err(deferred("claim_item")) }
    #[rustfmt::skip]    async fn claim_next_task(&self, _ctx: &WriteCtx, _claim: ClaimNext) -> Result<Written<Option<ItemTransition>>> { Err(deferred("claim_next_task")) }
    #[rustfmt::skip]    async fn release_item(&self, _ctx: &WriteCtx, _item: ItemId, _release: ReleaseItem, _precondition: Precondition) -> Result<Written<ItemTransition>> { Err(deferred("release_item")) }
    #[rustfmt::skip]    async fn heartbeat_item(&self, _ctx: &WriteCtx, _item: ItemId) -> Result<Written<ItemCard>> { Err(deferred("heartbeat_item")) }
    #[rustfmt::skip]    async fn delete_item(&self, _ctx: &WriteCtx, _item: ItemId, _cascade: bool, _detach: bool, _precondition: Precondition) -> Result<Written<u64>> { Err(deferred("delete_item")) }
    #[rustfmt::skip]    async fn item_history(&self, _item: ItemId, _page: PageRequest) -> Result<Page<Event>> { Err(deferred("item_history")) }
    #[rustfmt::skip]    async fn item_history_since(&self, _item: ItemId, _since: Option<ActivitySince>, _page: PageRequest) -> Result<Page<Event>> { Err(deferred("item_history_since")) }
    #[rustfmt::skip]    async fn item_history_newest_first(&self, _item: ItemId, _since: Option<ActivitySince>, _page: PageRequest) -> Result<Page<Event>> { Err(deferred("item_history_newest_first")) }
    #[rustfmt::skip]    async fn activity(&self, _query: ActivityQuery, _page: PageRequest) -> Result<Page<Event>> { Err(deferred("activity")) }
    #[rustfmt::skip]    async fn get_description_revision(&self, _item: ItemId, _revision: u64) -> Result<Snapshot<DescriptionRevision>> { Err(deferred("get_description_revision")) }
    #[rustfmt::skip]    async fn purge_description_revisions(&self, _ctx: &WriteCtx, _item: ItemId) -> Result<Written<()>> { Err(deferred("purge_description_revisions")) }
    #[rustfmt::skip]    async fn add_comment(&self, _ctx: &WriteCtx, _item: ItemId, _body: CommentBody, _kind: CommentKind, _reply_to: Option<CommentId>, _pre: Precondition) -> Result<Written<CommentAdded>> { Err(deferred("add_comment")) }
    #[rustfmt::skip]    async fn list_comments(&self, _item: ItemId, _page: PageRequest) -> Result<Page<Comment>> { Err(deferred("list_comments")) }
    #[rustfmt::skip]    async fn list_comments_newest_first(&self, _item: ItemId, _page: PageRequest) -> Result<Page<Comment>> { Err(deferred("list_comments_newest_first")) }
    #[rustfmt::skip]    async fn add_attachment(&self, _ctx: &WriteCtx, _new: NewAttachment) -> Result<Written<Attachment>> { Err(deferred("add_attachment")) }
    #[rustfmt::skip]    async fn delete_attachment(&self, _ctx: &WriteCtx, _attachment: AttachmentId, _if_owner: Option<Option<AgentId>>) -> Result<Written<Attachment>> { Err(deferred("delete_attachment")) }
    #[rustfmt::skip]    async fn list_attachments(&self, _item: ItemId, _comment: Option<CommentId>, _page: PageRequest) -> Result<Page<Attachment>> { Err(deferred("list_attachments")) }
    #[rustfmt::skip]    async fn get_attachment(&self, _attachment: AttachmentId) -> Result<Snapshot<Attachment>> { Err(deferred("get_attachment")) }
    #[rustfmt::skip]    async fn attachment_blob(&self, _attachment: AttachmentId) -> Result<Snapshot<(Attachment, String)>> { Err(deferred("attachment_blob")) }
    #[rustfmt::skip]    async fn attachment_keys_referenced(&self, _keys: &[String]) -> Result<BTreeSet<String>> { Err(deferred("attachment_keys_referenced")) }
    #[rustfmt::skip]    async fn attachment_admission(&self, _item: ItemId, _comment: Option<CommentId>, _agent: AgentId) -> Result<AttachmentAdmission> { Err(deferred("attachment_admission")) }
    #[rustfmt::skip]    async fn attachment_bytes_total(&self) -> Result<u64> { Err(deferred("attachment_bytes_total")) }
    #[rustfmt::skip]    async fn add_comment_with_options(&self, _ctx: &WriteCtx, _item: ItemId, _body: CommentBody, _options: CommentOptions) -> Result<Written<CommentAdded>> { Err(deferred("add_comment_with_options")) }
    #[rustfmt::skip]    async fn get_comment(&self, _comment: CommentId) -> Result<Comment> { Err(deferred("get_comment")) }
    #[rustfmt::skip]    async fn get_live_comment_body(&self, _comment: CommentId) -> Result<Option<CommentBody>> { Err(deferred("get_live_comment_body")) }
    #[rustfmt::skip]    async fn backup(&self, _dest: &Path) -> Result<Vec<BlobDigest>> { Err(deferred("backup")) }
}
