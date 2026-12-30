//! Store methods run through the PostgreSQL pool and workspace transactions.

use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use board_core::{
    ActivityQuery, ActivitySince, Agent, AgentId, AgentLookup, AgentPatch, AnswerWait, Attachment,
    AttachmentId, BlobDigest, Board, BoardId, BoardMember, BoardRef, BoardRole, BoardSlug,
    BoardWatch, BoardWatchLevel, Comment, CommentBody, CommentId, Cursor, DescriptionRevision,
    Event, Fingerprint, IdempotencyKey, ItemBoardMoved, ItemCard, ItemDetail, ItemId, ItemKind,
    ItemRef, Label, LabelId, LabelRef, MentionListItem, MilestoneCatalog, MilestoneId,
    MilestoneName, NewAgent, Page, PageRequest, ProjectId, ProjectMilestone, RelationRecord,
    Status, StatusId, StatusMessage, StatusRef, StoreId, TaskId, Timestamp, TokenDigest,
    WikiLimits, WikiPath,
    board::BoardOrder,
    id::WikiPageId,
    input::{
        BoardPatch, ClaimItem, ClaimNext, ItemPatch, ItemQuery, LabelPatch, MarkDuplicate, MoveTo,
        NewBoard, NewItem, NewLabel, NewStatus, Precondition, ReleaseItem, SetOwner, StatusPatch,
    },
};
use board_store::{
    AgentListQuery, AttachmentAdmission, BlobErasure, BoardView, BoardWithStatuses, CatalogQuery,
    ChannelExclusion, ChannelProbe, CommentAdded, CommentDeleted, CommentEdited, CommentOptions,
    DeliveryBatch, DeliveryOutcome, ErasureSource, EventFeed, EventFilter, FacetResolver,
    FilterQuery, FindItemsQuery, GroupQuery, GroupResolver, HookMessages, HostedActivityRequest,
    InboxCounts, InboxFeed, InboxFilter, InboxPage, ItemCreated, ItemTransition, ItemUpdated,
    MarkDuplicateResult, MemberListQuery, MessageSent, NewAttachment, ReactionTarget, ReadWatch,
    ScopeCatalog, ScopeResolver, ScopedQueryError, SendMessage, Snapshot, StatsQuery, Store,
    StoreError, StoredResult, ThreadChanged, VisibilityScope, WaitAnswered, WikiPage, WikiPageHead,
    WikiRevision, WriteCtx, Written,
};

use board_store::write_scope;

use super::{
    PgStore, Result,
    db::{self, deferred},
    delivery, favorites, hosted, inbox,
    ops::{self, agents, items, labels, members, wiki},
};

#[async_trait]
impl Store for PgStore {
    fn supports_activity_filters(&self) -> bool {
        true
    }

    fn gaps(&self) -> board_store::StoreGaps {
        super::gaps::GAPS
    }

    #[rustfmt::skip]
    fn supports_resolve_items(&self) -> bool { true }
    #[rustfmt::skip]    fn store_id(&self) -> StoreId { self.store_id }
    #[rustfmt::skip]    fn feed(&self) -> EventFeed { EventFeed::from_messages(self.feed.subscribe()) }
    #[rustfmt::skip]    fn inbox_feed(&self) -> InboxFeed { InboxFeed::from_messages(self.inbox_feed.subscribe()) }

    fn recovery_deadline(&self) -> Option<tokio::time::Instant> {
        Some(tokio::time::Instant::now() + Duration::from_secs(5))
    }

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
    fn supports_favorites(&self) -> bool {
        true
    }
    fn supports_board_order(&self) -> bool {
        true
    }
    async fn get_board_order(&self, actor: &board_core::ActorRef) -> Result<BoardOrder> {
        let agent = board_store::personal_owner(actor)?.to_string();
        let actor = actor.clone();
        let scoped = self.grants_only();
        self.read(move |c, _| {
            db::authorize_reader(c, &actor)?;
            let row = c.opt(
                "SELECT revision, (SELECT coalesce(jsonb_agg(b.id ORDER BY r.rank), '[]')::text
                 FROM jsonb_array_elements_text(o.ids::jsonb) WITH ORDINALITY r(id,rank)
                 JOIN @.boards b ON b.id=r.id WHERE NOT $2 OR EXISTS
                 (SELECT 1 FROM @.board_members WHERE board_id=b.id AND agent_id=$1))
                 FROM @.agent_board_order o WHERE o.agent_id=$1",
                &[&agent, &scoped],
            )?;
            let Some(row) = row else {
                return Ok(BoardOrder::default());
            };
            Ok(BoardOrder {
                revision: db::col(&row, 0)?,
                ids: db::decode(db::col(&row, 1)?)?,
            })
        })
        .await
    }
    async fn set_board_order(
        &self,
        ctx: &WriteCtx,
        ids: Vec<BoardId>,
        if_revision: i64,
    ) -> Result<Written<i64>> {
        let agent = board_store::personal_owner(&ctx.actor)?.to_string();
        board_store::validate_board_order(&ids)?;
        let ids = db::encode(&ids)?;
        self.write(ctx, (agent, ids), move |m, (agent, ids)| {
            if !m.c.flag(
                "SELECT count(*)=jsonb_array_length($2::text::jsonb)
                 FROM jsonb_array_elements_text($2::text::jsonb) r(id)
                 JOIN @.boards b ON b.id=r.id WHERE NOT $3 OR EXISTS
                 (SELECT 1 FROM @.board_members WHERE board_id=b.id AND agent_id=$1)",
                &[&agent, &ids, &m.admin_grants_only],
            )? {
                return Err(StoreError::NotFound { what: "board" });
            }
            let row = m.c.opt(
                "SELECT revision, ids=$2 FROM @.agent_board_order WHERE agent_id=$1",
                &[&agent, &ids],
            )?;
            let (current, same) = match row {
                Some(row) => (db::col(&row, 0)?, db::col(&row, 1)?),
                None => (0, false),
            };
            let revision = board_store::board_order_revision(current, if_revision, same)?;
            if revision != current {
                m.c.exec("INSERT INTO @.agent_board_order(agent_id,revision,ids) VALUES($1,$2,$3)
                    ON CONFLICT(agent_id) DO UPDATE SET revision=excluded.revision, ids=excluded.ids",
                    &[&agent, &revision, &ids])?;
            }
            Ok(revision)
        }).await
    }
    fn supports_milestones(&self) -> bool {
        true
    }
    async fn favorite(&self, ctx: &WriteCtx, item: ItemRef) -> Result<Written<()>> {
        let agent = board_store::personal_owner(&ctx.actor)?;
        self.write(ctx, (agent, item, true), favorites::set).await
    }
    async fn unfavorite(&self, ctx: &WriteCtx, item: ItemRef) -> Result<Written<()>> {
        let agent = board_store::personal_owner(&ctx.actor)?;
        self.write(ctx, (agent, item, false), favorites::set).await
    }
    async fn list_favorites(
        &self,
        actor: &board_core::ActorRef,
        members_only: bool,
        item: Option<ItemId>,
        page: Option<PageRequest>,
    ) -> Result<board_store::FavoritesPage> {
        self.favorite_page(actor, members_only, item, page).await
    }
    fn set_admin_grants_only(&self, enabled: bool) {
        self.set_grants_only(enabled);
    }
    async fn lookup_scoped_idempotency(&self, ctx: &WriteCtx) -> Result<Option<StoredResult>> {
        let ctx = ctx.clone();
        let scope = write_scope::capture().ok_or_else(write_scope::missing_scope)?;
        self.read(move |c, _| {
            db::authorize_write(c, &ctx)?;
            let member = scope.replay_agent(&ctx.actor)?;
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
    async fn list_agents_filtered(&self, query: AgentListQuery) -> Result<Page<Agent>> {
        self.list_agents_filtered_scoped(query, None).await
    }
    async fn list_agents_filtered_scoped(
        &self,
        query: AgentListQuery,
        member: Option<AgentId>,
    ) -> Result<Page<Agent>> {
        self.read(move |c, store| {
            if let (Some(board), Some(member)) = (query.board, member) {
                hosted::board(c, &BoardRef::Id(board), member)?;
            }
            ops::agent_page(c, store, &query)
        })
        .await
    }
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
    async fn resolve_board_for_member(&self, board: &BoardRef, member: AgentId) -> Result<BoardId> {
        let reference = board.clone();
        self.read(move |c, _| hosted::board(c, &reference, member))
            .await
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
            ops::join(m, board, agent, false)?;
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
    fn redaction_generation(&self) -> board_store::RedactionGeneration {
        self.redaction.generation()
    }
    fn redaction_settled(&self) -> tokio::sync::futures::Notified<'_> {
        self.redaction.settled()
    }
    async fn watch_visibility(&self, scope: VisibilityScope) -> Result<Arc<ReadWatch>> {
        Ok(self.read_watches.lock().await.register(scope))
    }
    async fn get_board_for_member(
        &self,
        board: BoardId,
        member: AgentId,
    ) -> Result<Snapshot<BoardWithStatuses>> {
        self.get_board_scoped(&BoardRef::Id(board), member).await
    }
    async fn get_board_scoped(
        &self,
        board: &BoardRef,
        member: AgentId,
    ) -> Result<Snapshot<BoardWithStatuses>> {
        let board = board.clone();
        self.read(move |c, store| {
            let board = hosted::board(c, &board, member)?;
            Ok(Snapshot {
                value: ops::board_with_statuses(c, board)?,
                cursor: db::head(c, store)?,
            })
        })
        .await
    }
    async fn board_memberships(
        &self,
        agent: AgentId,
        boards: &[BoardId],
    ) -> Result<HashSet<BoardId>> {
        let boards = boards.to_vec();
        self.read(move |c, _| members::board_memberships(c, agent, &boards))
            .await
    }
    async fn list_statuses_for_member(
        &self,
        board: BoardId,
        kind: ItemKind,
        member: AgentId,
    ) -> Result<Snapshot<Vec<Status>>> {
        self.read(move |c, store| {
            hosted::board(c, &BoardRef::Id(board), member)?;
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

    async fn next_agent_expiry(&self) -> Result<Option<Timestamp>> {
        self.read(|c, _| agents::next_agent_expiry(c)).await
    }
    /// Telemetry only: the writer takes the workspace write lock and checks
    /// the workspace, then writes one row. No credential check, ledger
    /// retention pass, replay lookup or event.
    async fn touch_agent(&self, agent: AgentId, now: Timestamp) -> Result<()> {
        let (schema, store_id, fence) =
            (Arc::clone(&self.schema), self.store_id, self.fence.clone());
        let fence_wait = fence.clone();
        let redaction = Arc::clone(&self.redaction);
        let work: super::Work = Box::new(move |client, recovery| {
            super::retried(&fence, || {
                touch_once(
                    client,
                    (&schema, store_id, &fence),
                    &redaction,
                    recovery,
                    agent,
                    now,
                )
            })
        });
        let (reply, receive) = tokio::sync::oneshot::channel();
        let sender = self
            .sender
            .as_ref()
            .ok_or_else(|| StoreError::Unavailable("writer closed".into()))?;
        tokio::select! {
            biased;
            () = fence_wait.wait() => {
                return Err(StoreError::Unavailable(super::FENCED.into()));
            }
            res = sender.send(super::Job { work, reply }) => {
                res.map_err(|e| StoreError::Unavailable(e.to_string()))?;
            }
        }
        receive
            .await
            .map_err(|e| StoreError::Unavailable(e.to_string()))?
            .map(|_| ())
    }
    async fn update_agent(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        patch: AgentPatch,
    ) -> Result<Written<Agent>> {
        self.write(ctx, (agent, patch), agents::update_agent).await
    }
    async fn disable_agent(&self, ctx: &WriteCtx, agent: AgentId) -> Result<Written<Agent>> {
        self.write(ctx, agent, agents::disable_agent).await
    }
    async fn expire_agents(&self, ctx: &WriteCtx, limit: u32) -> Result<Written<Vec<AgentId>>> {
        self.write(ctx, limit, agents::expire_agents).await
    }
    async fn release_board_alias(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        alias: BoardSlug,
    ) -> Result<Written<BoardWithStatuses>> {
        self.write(ctx, (board, alias), ops::release_board_alias)
            .await
    }
    async fn set_settings(
        &self,
        ctx: &WriteCtx,
        patch: board_core::SettingsPatch,
    ) -> Result<Written<board_core::Settings>> {
        self.write(ctx, patch, |m, patch| ops::set_settings(m, &patch))
            .await
    }
    async fn list_members(&self, board: BoardId, page: PageRequest) -> Result<Page<BoardMember>> {
        self.list_members_scoped(board, page, None).await
    }
    async fn list_members_scoped(
        &self,
        board: BoardId,
        page: PageRequest,
        reader: Option<AgentId>,
    ) -> Result<Page<BoardMember>> {
        self.read(move |c, store| members::list_members(c, store, board, &page, reader))
            .await
    }
    async fn add_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: AgentLookup,
        role: Option<BoardRole>,
    ) -> Result<Written<BoardMember>> {
        self.write(ctx, (board, agent, role), members::add_member)
            .await
    }
    async fn remove_member(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: AgentLookup,
        release: bool,
    ) -> Result<Written<()>> {
        self.write(ctx, (board, agent, release), members::remove_member)
            .await
    }
    async fn set_member_role(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        agent: AgentLookup,
        role: BoardRole,
    ) -> Result<Written<BoardMember>> {
        self.write(ctx, (board, agent, role), members::set_member_role)
            .await
    }
    async fn agents_sharing_a_board(
        &self,
        caller: AgentId,
        targets: &[AgentId],
    ) -> Result<HashSet<AgentId>> {
        if targets.is_empty() {
            return Ok(HashSet::new());
        }
        let targets: Vec<_> = targets.iter().map(ToString::to_string).collect();
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        self.lease(Some(budget), move |c, _| {
            members::agents_sharing_a_board(c, caller, &targets)
        })
        .await
    }
    async fn list_members_with_presence(
        &self,
        query: MemberListQuery,
    ) -> Result<Page<BoardMember>> {
        self.list_members_with_presence_scoped(query, None).await
    }
    async fn list_members_with_presence_scoped(
        &self,
        query: MemberListQuery,
        reader: Option<AgentId>,
    ) -> Result<Page<BoardMember>> {
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        self.lease(Some(budget), move |c, store| {
            members::list_members_with_presence(c, store, &query, reader)
        })
        .await
    }
    async fn watch_board(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        level: BoardWatchLevel,
    ) -> Result<Written<BoardWatch>> {
        self.write(ctx, (board, level), members::watch_board).await
    }
    async fn unwatch_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<()>> {
        self.write(ctx, board, members::unwatch_board).await
    }
    async fn list_board_watches(
        &self,
        agent: AgentId,
        page: PageRequest,
    ) -> Result<Page<BoardWatch>> {
        self.read(move |c, store| members::list_board_watches(c, store, agent, &page))
            .await
    }
    async fn resolve_label(&self, board: BoardId, label: &LabelRef) -> Result<LabelId> {
        let label = label.clone();
        let scope = write_scope::capture().zip(write_scope::agent());
        self.read(move |c, _| {
            if let Some((scope, member)) = &scope {
                hosted::authorize(c, *member, scope)?;
                hosted::board(c, &BoardRef::Id(board), *member)?;
            }
            labels::resolve_label(c, board, &label)
        })
        .await
    }
    async fn create_label(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        label: NewLabel,
    ) -> Result<Written<Label>> {
        self.write(ctx, (board, label), labels::create_label).await
    }
    async fn list_labels(&self, board: BoardId, page: PageRequest) -> Result<Page<Label>> {
        self.read(move |c, store| labels::list_labels(c, store, board, &page))
            .await
    }
    async fn list_labels_for_member(
        &self,
        board: BoardId,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Label>> {
        self.read(move |c, store| {
            hosted::board(c, &BoardRef::Id(board), member)?;
            labels::list_labels(c, store, board, &page)
        })
        .await
    }
    async fn update_label(
        &self,
        ctx: &WriteCtx,
        label: LabelId,
        patch: LabelPatch,
    ) -> Result<Written<Label>> {
        self.write(ctx, (label, patch), labels::update_label).await
    }
    async fn delete_label(&self, ctx: &WriteCtx, label: LabelId) -> Result<Written<()>> {
        self.write(ctx, label, labels::delete_label).await
    }

    // A hosted dispatch resolves for its member only and records the item.
    #[rustfmt::skip]    async fn resolve_item(&self, item: &ItemRef) -> Result<ItemId> { let (reference, member) = (item.clone(), write_scope::agent()); let id = self.read(move |c, _| items::resolve_item(c, &reference, member)).await?; if member.is_some() { write_scope::record_item(item.clone(), id); } Ok(id) }
    #[rustfmt::skip]    async fn get_item(&self, item: ItemId) -> Result<Snapshot<ItemDetail>> { let member = write_scope::agent(); self.read(move |c, store| items::item_snapshot(c, store, item, member)).await }
    // A hosted reader resolves, checks and reads in one snapshot; an item or
    // board outside its grants is missing.
    #[rustfmt::skip]    async fn resolve_item_for_member(&self, item: &ItemRef, member: AgentId) -> Result<ItemId> { let item = item.clone(); self.read(move |c, _| items::member_item(c, &item, member)).await }
    #[rustfmt::skip]    async fn get_item_for_member(&self, item: &ItemRef, member: AgentId) -> Result<Snapshot<ItemDetail>> { self.get_item_and_statuses_for_member(item, [None; 2], member).await.map(|(detail, _)| detail) }
    #[rustfmt::skip]
    async fn get_item_and_statuses_for_member(&self, item: &ItemRef, statuses: [Option<&StatusRef>; 2], member: AgentId) -> Result<(Snapshot<ItemDetail>, [Option<StatusId>; 2])> {
        let (item, [to, expected]) = (item.clone(), statuses.map(Option::<&StatusRef>::cloned));
        self.read(move |c, store| {
            let id = items::member_item(c, &item, member)?;
            let snapshot = items::item_snapshot(c, store, id, Some(member))?;
            let (board, kind) = (snapshot.value.card.board_id, snapshot.value.card.kind);
            let mut status = |s: Option<StatusRef>| s.map(|s| ops::resolve_status(c, board, kind, &s)).transpose();
            Ok((snapshot, [status(to)?, status(expected)?]))
        }).await
    }
    #[rustfmt::skip]    async fn list_items_for_member(&self, query: ItemQuery, refs: board_store::ItemListRefs, page: PageRequest, member: AgentId) -> Result<Page<ItemCard>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::member_list(c, store, (query, refs, member), &page)).await }
    #[rustfmt::skip]    async fn get_board_view_for_member(&self, board: BoardId, kind: ItemKind, per_status: u32, member: AgentId) -> Result<BoardView> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::member_board_view(c, store, (board, kind, per_status), member)).await }
    #[rustfmt::skip]    async fn get_description_revision_for_member(&self, item: &ItemRef, revision: u64, member: AgentId) -> Result<Snapshot<DescriptionRevision>> { let item = item.clone(); self.read(move |c, store| { let id = items::member_item(c, &item, member)?; items::description_revision(c, store, id, revision) }).await }
    #[rustfmt::skip]    async fn list_items(&self, query: ItemQuery, page: PageRequest) -> Result<Page<ItemCard>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::list_items(c, store, (&query, None), &page)).await }
    #[rustfmt::skip]    async fn get_board_view(&self, board: BoardId, kind: ItemKind, per_status: u32, viewer: Option<AgentId>) -> Result<BoardView> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::board_view(c, store, board, kind, per_status, viewer)).await }
    #[rustfmt::skip]    async fn get_description_revision(&self, item: ItemId, revision: u64) -> Result<Snapshot<DescriptionRevision>> { self.read(move |c, store| items::description_revision(c, store, item, revision)).await }
    #[rustfmt::skip]
    async fn create_item(&self, ctx: &WriteCtx, item: NewItem, key_fingerprint: Option<Fingerprint>) -> Result<Written<ItemCreated>> {
        let mut written = self.write(ctx, (item, key_fingerprint), items::create_item).await?;
        written.replayed |= !written.value.created;
        Ok(written)
    }
    #[rustfmt::skip]    async fn replay_item_key(&self, ctx: &WriteCtx, board: BoardId, key: board_core::ItemKey, fingerprint: Fingerprint) -> Result<Written<ItemCreated>> { let mut written = self.write(ctx, (board, key, fingerprint), items::replay_item_key).await?; written.replayed = true; Ok(written) }
    #[rustfmt::skip]    async fn update_item(&self, ctx: &WriteCtx, item: ItemId, patch: ItemPatch, precondition: Precondition) -> Result<Written<ItemUpdated>> { self.write(ctx, (item, patch, precondition), items::update_item).await }
    #[rustfmt::skip]    async fn purge_description_revisions(&self, ctx: &WriteCtx, item: ItemId) -> Result<Written<()>> { self.write(ctx, item, items::purge_description_revisions).await }

    #[rustfmt::skip]    async fn move_item(&self, ctx: &WriteCtx, item: ItemId, to: MoveTo, message: Option<StatusMessage>, precondition: Precondition) -> Result<Written<ItemTransition>> { self.write(ctx, (item, to, message, precondition), items::move_item).await }
    #[rustfmt::skip]    async fn set_owner(&self, ctx: &WriteCtx, item: ItemId, set: SetOwner, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, set, pre), items::set_owner).await }
    #[rustfmt::skip]    async fn claim_item(&self, ctx: &WriteCtx, item: ItemId, claim: ClaimItem, precondition: Precondition) -> Result<Written<ItemTransition>> { self.write(ctx, (item, claim, precondition), items::claim_item).await }
    #[rustfmt::skip]    async fn claim_next_task(&self, ctx: &WriteCtx, claim: ClaimNext) -> Result<Written<Option<ItemTransition>>> { self.write(ctx, claim, items::claim_next_task).await }
    #[rustfmt::skip]    async fn release_item(&self, ctx: &WriteCtx, item: ItemId, release: ReleaseItem, precondition: Precondition) -> Result<Written<ItemTransition>> { self.write(ctx, (item, release, precondition), items::release_item).await }
    #[rustfmt::skip]    async fn heartbeat_item(&self, ctx: &WriteCtx, item: ItemId) -> Result<Written<ItemCard>> { self.write(ctx, item, items::heartbeat_item).await }

    #[rustfmt::skip]    async fn add_subscribers(&self, ctx: &WriteCtx, item: ItemId, agents: Vec<AgentId>, level: Option<board_core::SubscriptionLevel>, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, agents, true, level, pre), items::change_subscribers).await }
    #[rustfmt::skip]    async fn remove_subscribers(&self, ctx: &WriteCtx, item: ItemId, agents: Vec<AgentId>, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, agents, false, None, pre), items::change_subscribers).await }
    #[rustfmt::skip]    async fn set_subscription_level(&self, ctx: &WriteCtx, item: ItemId, agent: AgentId, level: board_core::SubscriptionLevel, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, agent, level, pre), items::set_subscription_level).await }
    #[rustfmt::skip]    async fn add_comment_with_options(&self, ctx: &WriteCtx, item: ItemId, body: CommentBody, options: CommentOptions) -> Result<Written<CommentAdded>> { self.write(ctx, (item, body, options), items::add_comment).await }
    #[rustfmt::skip]    async fn get_comment(&self, comment: CommentId) -> Result<Comment> { self.read(move |c, _| { let mut found = items::comment(c, comment)?; items::hydrate_reactions(c, std::slice::from_mut(&mut found))?; Ok(found) }).await }
    #[rustfmt::skip]    async fn get_live_comment_body(&self, comment: CommentId) -> Result<Option<CommentBody>> { self.read(move |c, _| items::comment(c, comment).map(|comment| (!comment.is_deleted() && !comment.redacted).then_some(comment.body))).await }
    // A hosted reader reads the comment and checks its item's current board
    // in one snapshot; a comment on an item that it cannot see is missing.
    async fn get_comment_for_member(&self, comment: CommentId, member: AgentId) -> Result<Comment> {
        self.read(move |c, _| {
            let mut found = items::comment(c, comment)?;
            match items::member_item(c, &ItemRef::Id(found.item_id), member) {
                Ok(_) => {
                    items::hydrate_reactions(c, std::slice::from_mut(&mut found))?;
                    Ok(found)
                }
                Err(StoreError::NotFound { .. }) => Err(StoreError::NotFound { what: "comment" }),
                Err(error) => Err(error),
            }
        })
        .await
    }
    #[rustfmt::skip]    async fn list_comments(&self, item: ItemId, page: PageRequest) -> Result<Page<Comment>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::comments(c, store, (item, false, None), &page)).await }
    #[rustfmt::skip]    async fn list_comments_newest_first(&self, item: ItemId, page: PageRequest) -> Result<Page<Comment>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::comments(c, store, (item, true, None), &page)).await }
    #[rustfmt::skip]    async fn list_comments_for_member(&self, item: &ItemRef, page: PageRequest, newest_first: bool, member: AgentId) -> Result<Page<Comment>> { let item = item.clone(); let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| { let id = items::member_item(c, &item, member)?; items::comments(c, store, (id, newest_first, Some(member)), &page) }).await }
    // Threads, edits, revisions and reactions. A hosted reader checks
    // the comment's item board in the same snapshot; an outsider sees a
    // missing comment or item.
    #[rustfmt::skip]    async fn delete_comment(&self, ctx: &WriteCtx, comment: CommentId) -> Result<Written<CommentDeleted>> { self.write(ctx, comment, items::delete_comment).await }
    #[rustfmt::skip]    async fn purge_comment_revisions(&self, ctx: &WriteCtx, comment: CommentId) -> Result<Written<u64>> { self.write(ctx, comment, items::purge_comment_revisions).await }
    #[rustfmt::skip]    async fn list_thread(&self, root: CommentId, page: PageRequest) -> Result<Page<Comment>> { self.read(move |c, store| items::thread(c, store, (root, None), &page)).await }
    #[rustfmt::skip]    async fn list_thread_for_member(&self, root: CommentId, page: PageRequest, member: AgentId) -> Result<Page<Comment>> { self.read(move |c, store| items::thread(c, store, (root, Some(member)), &page)).await }
    #[rustfmt::skip]    async fn resolve_thread(&self, ctx: &WriteCtx, root: CommentId, answer: Option<CommentId>) -> Result<Written<ThreadChanged>> { self.write(ctx, (root, answer), items::resolve_thread).await }
    #[rustfmt::skip]    async fn reopen_thread(&self, ctx: &WriteCtx, root: CommentId) -> Result<Written<ThreadChanged>> { self.write(ctx, root, items::reopen_thread).await }
    #[rustfmt::skip]    async fn edit_comment(&self, ctx: &WriteCtx, comment: CommentId, body: CommentBody, if_revision: Option<u64>) -> Result<Written<CommentEdited>> { self.write(ctx, (comment, body, if_revision), items::edit_comment).await }
    #[rustfmt::skip]    async fn list_comment_revisions(&self, comment: CommentId) -> Result<Snapshot<Vec<board_core::CommentRevision>>> { self.read(move |c, store| items::comment_revisions(c, store, comment)).await }
    #[rustfmt::skip]    async fn list_comment_revisions_for_member(&self, comment: CommentId, member: AgentId) -> Result<Snapshot<Vec<board_core::CommentRevision>>> { self.read(move |c, store| { let found = items::comment(c, comment).map_err(|e| match e { StoreError::NotFound { .. } => StoreError::NotFound { what: "item" }, e => e })?; items::member_item(c, &ItemRef::Id(found.item_id), member)?; items::comment_revisions(c, store, comment) }).await }
    #[rustfmt::skip]    async fn react(&self, ctx: &WriteCtx, target: ReactionTarget, name: board_core::ReactionName) -> Result<Written<Vec<board_core::ReactionSummary>>> { self.write(ctx, (target, name, true), items::react).await }
    #[rustfmt::skip]    async fn unreact(&self, ctx: &WriteCtx, target: ReactionTarget, name: board_core::ReactionName) -> Result<Written<Vec<board_core::ReactionSummary>>> { self.write(ctx, (target, name, false), items::react).await }
    #[rustfmt::skip]    async fn list_reactions(&self, target: ReactionTarget) -> Result<Snapshot<Vec<board_core::ReactionSummary>>> { self.read(move |c, store| items::list_reactions(c, store, target, false)).await }
    #[rustfmt::skip]    async fn list_reactions_for_member(&self, item: &ItemRef, comment: Option<CommentId>, member: AgentId) -> Result<Snapshot<Vec<board_core::ReactionSummary>>> { let item = item.clone(); self.read(move |c, store| { let item = items::member_item(c, &item, member)?; items::list_reactions(c, store, ReactionTarget { item, comment }, true) }).await }
    #[rustfmt::skip]    async fn item_history(&self, item: ItemId, page: PageRequest) -> Result<Page<Event>> { self.read(move |c, store| items::history(c, store, (item, None, false, None), &page)).await }
    #[rustfmt::skip]    async fn item_history_since(&self, item: ItemId, since: Option<ActivitySince>, page: PageRequest) -> Result<Page<Event>> { self.read(move |c, store| items::history(c, store, (item, since, false, None), &page)).await }
    #[rustfmt::skip]    async fn item_history_newest_first(&self, item: ItemId, since: Option<ActivitySince>, page: PageRequest) -> Result<Page<Event>> { self.read(move |c, store| items::history(c, store, (item, since, true, None), &page)).await }
    // Hosted event reads have the page budget, as in the SQLite store.
    #[rustfmt::skip]    async fn item_history_for_member(&self, item: ItemId, since: Option<ActivitySince>, page: PageRequest, newest_first: bool, member: AgentId) -> Result<Page<Event>> { self.scanned(member, move |c, store, scan| items::history(c, store, (item, since, newest_first, Some(scan)), &page)).await }
    async fn activity(&self, query: ActivityQuery, page: PageRequest) -> Result<Page<Event>> {
        let scans = Arc::clone(&self.scans);
        self.read(move |conn, store| items::activity(conn, store, (query, None, scans), &page))
            .await
    }
    async fn activity_for_member(
        &self,
        query: ActivityQuery,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Event>> {
        if query.scope == board_core::ActivityScope::AllBoards
            || query.filters != board_core::ActivityFilters::default()
        {
            return Err(StoreError::Unavailable(
                "activity filters are unavailable".into(),
            ));
        }
        self.scanned(member, move |conn, store, scan| {
            let scans = Arc::clone(&scan.scans);
            items::activity(conn, store, (query, Some(scan), scans), &page)
        })
        .await
    }
    async fn activity_hosted(
        &self,
        request: HostedActivityRequest,
        page: PageRequest,
    ) -> Result<Page<Event>> {
        let member = request.member;
        self.scanned(member, move |conn, store, scan| {
            let scans = Arc::clone(&scan.scans);
            items::activity_hosted(conn, store, (request, scan, scans), &page)
        })
        .await
    }
    #[rustfmt::skip]    async fn mentions_of(&self, agent: AgentId, page: PageRequest) -> Result<Page<MentionListItem>> { self.read(move |c, store| items::mentions_of(c, store, (agent, None), &page)).await }
    // A hosted mention read groups and orders the agent's mentions before
    // its limit, so it has the page budget too.
    #[rustfmt::skip]    async fn mentions_of_for_member(&self, agent: AgentId, page: PageRequest, member: AgentId) -> Result<Page<MentionListItem>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::mentions_of(c, store, (agent, Some(member)), &page)).await }

    #[rustfmt::skip]    async fn move_item_board(&self, ctx: &WriteCtx, item: ItemId, to_board: BoardId, status: Option<StatusRef>, project: Option<ProjectId>, message: Option<StatusMessage>, precondition: Precondition, quota: u64) -> Result<Written<ItemBoardMoved>> { self.write(ctx, (item, to_board, status, project, message, precondition, quota), items::move_item_board).await }
    #[rustfmt::skip]    async fn delete_item(&self, ctx: &WriteCtx, item: ItemId, cascade: bool, detach: bool, precondition: Precondition) -> Result<Written<u64>> { self.write(ctx, (item, cascade, detach, precondition), items::delete_item).await }
    #[rustfmt::skip]    async fn delete_board(&self, ctx: &WriteCtx, board: BoardId) -> Result<Written<u64>> { self.write(ctx, board, items::delete_board).await }

    async fn claim_delivery(
        &self,
        now: Timestamp,
        excluded: &ChannelExclusion,
    ) -> Result<Option<DeliveryBatch>> {
        let excluded = excluded.clone();
        let ctx = bookkeeping_at(now);
        let (batch, marked) = self
            .write(&ctx, excluded, |m, excluded| delivery::claim(m, &excluded))
            .await?
            .value;
        for (seq, channel) in marked {
            delivery::log_skipped_head(seq, &channel);
        }
        Ok(batch)
    }
    async fn finish_delivery_with_failure(
        &self,
        batch: &DeliveryBatch,
        outcome: DeliveryOutcome,
        failure: Option<board_core::DeliveryFailure>,
        now: Timestamp,
    ) -> Result<()> {
        let batch = batch.clone();
        let ctx = bookkeeping_at(now);
        self.write(
            &ctx,
            (batch, outcome, failure),
            |m, (batch, outcome, failure)| delivery::finish(m, &batch, outcome, failure),
        )
        .await
        .map(|w| w.value)
    }
    async fn delivery_is_current(&self, batch: &DeliveryBatch) -> Result<bool> {
        let batch = batch.clone();
        self.read(move |c, _| delivery::current(c, &batch)).await
    }
    async fn renew_delivery(&self, batch: &DeliveryBatch, now: Timestamp) -> Result<bool> {
        let batch = batch.clone();
        let ctx = bookkeeping_at(now);
        self.write(&ctx, batch, |m, batch| delivery::renew(m, &batch))
            .await
            .map(|w| w.value)
    }
    async fn delivery_counts(&self) -> Result<std::collections::BTreeMap<String, u64>> {
        self.read(|c, _| delivery::delivery_counts(c)).await
    }
    async fn delivery_skipped(&self) -> Result<Option<u64>> {
        self.read(|c, _| delivery::skipped_count(c).map(Some)).await
    }
    async fn delivery_batch(&self, channel: &str, key: &str) -> Result<Option<DeliveryBatch>> {
        let channel = channel.to_owned();
        let key = key.to_owned();
        self.read(move |c, _| delivery::batch(c, &channel, &key))
            .await
    }
    async fn delivery_report(
        &self,
        board: Option<BoardId>,
        since: Option<Timestamp>,
    ) -> Result<board_core::DeliveryReport> {
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        self.lease(Some(budget), move |c, _| delivery::report(c, board, since))
            .await
    }
    async fn scope_delivery_items(
        &self,
        agent: AgentId,
        mut payload: board_core::DeliveryPayload,
        content: board_core::DeliveryContent,
    ) -> Result<board_core::DeliveryPayload> {
        let summary_mode = content == board_core::DeliveryContent::Summary;
        self.read(move |c, _| {
            delivery::scope_item_names(c, &mut payload, agent, summary_mode)?;
            Ok(payload)
        })
        .await
    }
    async fn next_delivery_due(&self, excluded: &ChannelExclusion) -> Result<Option<Timestamp>> {
        let excluded = excluded.clone();
        self.read(move |c, _| delivery::next_due(c, &excluded))
            .await
    }
    async fn maintain_deliveries(&self, now: Timestamp) -> Result<()> {
        let ctx = bookkeeping_at(now);
        self.write(&ctx, (), |m, ()| delivery::maintain(m))
            .await
            .map(|w| w.value)
    }
    async fn claim_channel_probes(
        &self,
        now: Timestamp,
        agent: Option<AgentId>,
        limit: u32,
    ) -> Result<Vec<ChannelProbe>> {
        let ctx = bookkeeping_at(now);
        self.write(&ctx, (agent, limit), |m, (agent, limit)| {
            delivery::claim_probes(m, agent, limit).map(|probes| {
                probes
                    .into_iter()
                    .map(|p| (p.agent, p.channel, p.session))
                    .collect::<Vec<_>>()
            })
        })
        .await
        .map(|w| {
            w.value
                .into_iter()
                .map(|(agent, channel, session)| ChannelProbe {
                    agent,
                    channel,
                    session,
                })
                .collect()
        })
    }
    async fn test_delivery_succeeded(
        &self,
        agent: AgentId,
        channel: &str,
        now: Timestamp,
    ) -> Result<()> {
        let channel = channel.to_owned();
        let ctx = bookkeeping_at(now);
        self.write(&ctx, (agent, channel), |m, (agent, channel)| {
            delivery::probe_success(m, agent, &channel)
        })
        .await
        .map(|w| w.value)
    }
    async fn delivery_probe_failed(
        &self,
        agent: AgentId,
        channel: &str,
        failure: board_core::DeliveryFailure,
        now: Timestamp,
    ) -> Result<()> {
        let channel = channel.to_owned();
        let ctx = bookkeeping_at(now);
        self.write(
            &ctx,
            (agent, channel, failure),
            |m, (agent, channel, failure)| delivery::probe_failed(m, agent, &channel, failure),
        )
        .await
        .map(|w| w.value)
    }
    async fn inbox_hook(&self, agent: AgentId, session: &str, limit: u32) -> Result<HookMessages> {
        let session = session.to_owned();
        self.read(move |conn, _store| inbox::hook(conn, agent, &session, limit))
            .await
    }
    async fn ack_inbox_hook(
        &self,
        ctx: &WriteCtx,
        session: String,
        through: board_core::Seq,
    ) -> Result<Written<board_core::Seq>> {
        self.write(ctx, (session, through), |m, (session, through)| {
            inbox::ack_hook(m, session, through)
        })
        .await
    }
    async fn inbox_head(&self, agent: AgentId) -> Result<Cursor> {
        self.read(move |conn, store| inbox::head(conn, store, agent))
            .await
    }
    async fn send_message(
        &self,
        ctx: &WriteCtx,
        message: SendMessage,
    ) -> Result<Written<MessageSent>> {
        self.write(ctx, message, inbox::send).await
    }
    async fn list_inbox(
        &self,
        agent: AgentId,
        filter: InboxFilter,
        page: PageRequest,
    ) -> Result<InboxPage> {
        self.read(move |conn, store| inbox::list(conn, store, agent, &filter, &page))
            .await
    }
    async fn list_inbox_for_member(
        &self,
        agent: AgentId,
        board: BoardRef,
        mut filter: InboxFilter,
        page: PageRequest,
    ) -> Result<InboxPage> {
        self.read(move |c, store| {
            filter.board = Some(hosted::board(c, &board, agent)?);
            inbox::list(c, store, agent, &filter, &page)
        })
        .await
    }
    async fn scope_inbox_items(
        &self,
        agent: AgentId,
        mut messages: Vec<board_core::MessageSummary>,
    ) -> Result<Vec<board_core::MessageSummary>> {
        // The scoping read has its own 5 s budget, as on SQLite, and takes a
        // query permit: `query_budget` or `query_busy` when it is spent.
        let budget = Duration::from_secs(5);
        self.lease(Some(budget), move |c, _store| {
            inbox::scope_names(c, &mut messages, agent)?;
            Ok(messages)
        })
        .await
    }
    async fn read_messages(
        &self,
        ctx: &WriteCtx,
        ids: Vec<board_core::MessageId>,
    ) -> Result<Written<Vec<board_core::Message>>> {
        self.write(ctx, ids, inbox::read_messages).await
    }
    async fn mark_read(
        &self,
        ctx: &WriteCtx,
        ids: Option<Vec<board_core::MessageId>>,
    ) -> Result<Written<Vec<board_core::MessageId>>> {
        self.write(ctx, ids, inbox::mark).await
    }
    async fn unread_count(&self, agent: AgentId) -> Result<u64> {
        self.read(move |conn, _store| inbox::unread(conn, agent))
            .await
    }
    async fn inbox_counts(&self, agent: AgentId) -> Result<InboxCounts> {
        self.read(move |conn, _store| inbox::counts(conn, agent))
            .await
    }
    async fn inbox_after(
        &self,
        agent: AgentId,
        cursor: &Cursor,
        limit: u32,
    ) -> Result<Vec<Arc<board_core::InboxEvent>>> {
        let cursor = *cursor;
        self.read(move |conn, store| inbox::after(conn, store, agent, cursor, limit))
            .await
    }
    async fn repoint_fleet_channel(
        &self,
        ctx: &WriteCtx,
        agent: AgentId,
        channel: String,
        session: String,
    ) -> Result<Written<Agent>> {
        self.write(
            ctx,
            (agent, channel, session),
            |m, (agent, channel, session)| delivery::request_repoint(m, agent, &channel, &session),
        )
        .await
    }
    async fn accept_fleet_repoint(
        &self,
        agent: AgentId,
        channel: String,
        pending_session: String,
        now: Timestamp,
    ) -> Result<bool> {
        let ctx = bookkeeping_at(now);
        self.write(
            &ctx,
            (agent, channel, pending_session),
            |m, (agent, channel, pending_session)| {
                delivery::settle_repoint(m, agent, &channel, &pending_session, None)
            },
        )
        .await
        .map(|w| w.value)
    }
    async fn refuse_fleet_repoint(
        &self,
        agent: AgentId,
        channel: String,
        pending_session: String,
        reason: board_core::RepointRefusedReason,
        now: Timestamp,
    ) -> Result<bool> {
        let ctx = bookkeeping_at(now);
        self.write(
            &ctx,
            (agent, channel, pending_session, reason),
            |m, (agent, channel, pending_session, reason)| {
                delivery::settle_repoint(m, agent, &channel, &pending_session, Some(reason))
            },
        )
        .await
        .map(|w| w.value)
    }
    #[rustfmt::skip]    async fn ask(&self, ctx: &WriteCtx, item: ItemId, waiting: board_core::SetWaiting, replace: bool, pre: Precondition) -> Result<Written<board_store::WaitSet>> { let mode = if replace { items::WaitMode::Redirect } else { items::WaitMode::Multiple }; self.write(ctx, (item, waiting, mode, None, pre), items::set_waiting).await }
    #[rustfmt::skip]    async fn set_waiting_single(&self, ctx: &WriteCtx, item: ItemId, waiting: board_core::SetWaiting, replace: bool, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, waiting, items::WaitMode::Single { replace }, None, pre), |mutation, input| items::set_waiting(mutation, input).map(|result| result.item)).await }
    #[rustfmt::skip]    async fn set_waiting_with_replace(&self, ctx: &WriteCtx, item: ItemId, waiting: board_core::SetWaiting, replace_wait: Option<board_core::WaitId>, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, waiting, items::WaitMode::Multiple, replace_wait, pre), |mutation, input| items::set_waiting(mutation, input).map(|result| result.item)).await }
    #[rustfmt::skip]    async fn clear_waiting(&self, ctx: &WriteCtx, item: ItemId, expected: Option<board_core::WaitId>, pre: Precondition) -> Result<Written<ItemCard>> { self.clear_waiting_with_options(ctx, item, board_store::ClearWaiting { wait: expected, ..board_store::ClearWaiting::default() }, pre).await }
    #[rustfmt::skip]    async fn clear_waiting_with_options(&self, ctx: &WriteCtx, item: ItemId, clear: board_store::ClearWaiting, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, clear, pre), items::clear_waiting).await }
    #[rustfmt::skip]    async fn reactivate_wait(&self, ctx: &WriteCtx, item: ItemId, expected: Option<board_core::WaitId>, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, expected, items::WaitMode::Multiple, pre), items::reactivate_wait).await }
    #[rustfmt::skip]    async fn reactivate_wait_single(&self, ctx: &WriteCtx, item: ItemId, expected: Option<board_core::WaitId>, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (item, expected, items::WaitMode::Single { replace: false }, pre), items::reactivate_wait).await }
    #[rustfmt::skip]    async fn get_wait(&self, item: ItemId) -> Result<board_core::WaitRead> { self.get_wait_filtered(item, board_store::WaitFilter::default()).await }
    #[rustfmt::skip]    async fn get_wait_filtered(&self, item: ItemId, filter: board_store::WaitFilter) -> Result<board_core::WaitRead> { self.read(move |c, store| items::wait_read(c, store, (item, filter, None))).await }
    // A hosted reader resolves, checks and reads in one snapshot; an item
    // outside its grants is missing.
    #[rustfmt::skip]    async fn get_wait_for_member(&self, item: &ItemRef, kind: Option<ItemKind>, member: AgentId) -> Result<board_core::WaitRead> { self.get_wait_filtered_for_member(item, kind, board_store::WaitFilter::default(), member).await }
    #[rustfmt::skip]
    async fn get_wait_filtered_for_member(&self, item: &ItemRef, kind: Option<ItemKind>, filter: board_store::WaitFilter, member: AgentId) -> Result<board_core::WaitRead> {
        let item = item.clone();
        self.read(move |c, store| {
            let id = items::member_item(c, &item, member)?;
            if let Some(kind) = kind.filter(|kind| *kind != id.kind()) {
                return Err(StoreError::Invalid(format!("expected a {} item", kind.as_str())));
            }
            items::wait_read(c, store, (id, filter, Some(member)))
        }).await
    }
    #[rustfmt::skip]    async fn answer_wait(&self, ctx: &WriteCtx, item: ItemId, answer: AnswerWait, pre: Precondition) -> Result<Written<WaitAnswered>> { self.write(ctx, (item, answer, pre), items::answer_wait).await }
    #[rustfmt::skip]    async fn mark_duplicate(&self, ctx: &WriteCtx, item: ItemId, of: ItemId, options: MarkDuplicate) -> Result<Written<MarkDuplicateResult>> { self.write(ctx, (item, of, options), items::mark_duplicate).await }
    #[rustfmt::skip]    async fn relate_items(&self, ctx: &WriteCtx, a: ItemId, b: ItemId) -> Result<Written<RelationRecord>> { self.write(ctx, (a, b), items::relate_items).await }
    #[rustfmt::skip]    async fn unrelate_items(&self, ctx: &WriteCtx, a: ItemId, b: ItemId) -> Result<Written<Option<RelationRecord>>> { self.write(ctx, (a, b), items::unrelate_items).await }
    #[rustfmt::skip]    async fn resolve_items(&self, refs: &[String], member: Option<AgentId>) -> Result<Snapshot<Vec<board_core::ResolvedRef>>> { let refs = refs.to_vec(); self.read(move |c, store| items::resolve_items(c, store, &refs, member)).await }
    #[rustfmt::skip]    async fn find_items(&self, query: FindItemsQuery, page: PageRequest) -> Result<Page<ItemCard>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::find_items(c, store, &query, &page, None)).await }
    #[rustfmt::skip]    async fn find_items_for_member(&self, query: FindItemsQuery, page: PageRequest, member: AgentId) -> Result<Page<ItemCard>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::find_items(c, store, &query, &page, Some(member))).await }
    #[rustfmt::skip]    async fn query_items(&self, query: FilterQuery, page: PageRequest) -> Result<Page<ItemCard>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::query_items(c, store, &query, &page, None)).await }
    #[rustfmt::skip]    async fn query_groups(&self, query: GroupQuery, page: PageRequest) -> Result<board_core::filter::GroupedPage> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::query_groups(c, store, &query, &page, None)).await }
    #[rustfmt::skip]    async fn facet_counts(&self, query: FilterQuery, property: board_core::filter::Grouping) -> Result<board_core::filter::FacetCounts> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::facet_counts(c, store, &query, &property, None)).await }
    // No one-at-a-time `stats` permit here (the SQLite store has one):
    // a `stats` read takes a query read share, with its own budget.
    #[rustfmt::skip]    async fn stats(&self, query: StatsQuery) -> Result<board_core::Stats> { let budget = Duration::from_millis(board_core::limits::STATS_BUDGET_MS); self.lease(Some(budget), move |c, store| items::stats(c, store, &query)).await }
    // The catalog, the resolution and the page read one snapshot, under
    // one time budget. The resolver runs once, in the read transaction.
    async fn query_items_in_scope(
        &self,
        scope: CatalogQuery,
        resolve: ScopeResolver,
        page: PageRequest,
    ) -> Result<Page<ItemCard>, ScopedQueryError> {
        scope.validate()?;
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        let member = scope.member;
        self.lease(Some(budget), move |c, store| {
            let catalog = ops::filter_catalog(c, &scope)?;
            let query = match resolve(catalog) {
                Ok(query) => query,
                Err(ScopedQueryError::Store(error)) => return Err(error),
                Err(refused) => return Ok(Err(refused)),
            };
            items::query_items(c, store, &query, &page, member).map(Ok)
        })
        .await?
    }
    async fn query_groups_in_scope(
        &self,
        scope: CatalogQuery,
        resolve: GroupResolver,
        page: PageRequest,
    ) -> Result<board_core::filter::GroupedPage, ScopedQueryError> {
        scope.validate()?;
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        let member = scope.member;
        self.lease(Some(budget), move |c, store| {
            let catalog = ops::filter_catalog(c, &scope)?;
            let group_query = match resolve(catalog) {
                Ok(query) => query,
                Err(ScopedQueryError::Store(error)) => return Err(error),
                Err(refused) => return Ok(Err(refused)),
            };
            items::query_groups(c, store, &group_query, &page, member).map(Ok)
        })
        .await?
    }
    async fn facet_counts_in_scope(
        &self,
        scope: CatalogQuery,
        resolve: FacetResolver,
    ) -> Result<board_core::filter::FacetCounts, ScopedQueryError> {
        scope.validate()?;
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        let member = scope.member;
        self.lease(Some(budget), move |c, store| {
            let catalog = ops::filter_catalog(c, &scope)?;
            let facet_query = match resolve(catalog) {
                Ok(q) => q,
                Err(ScopedQueryError::Store(error)) => return Err(error),
                Err(refused) => return Ok(Err(refused)),
            };
            items::facet_counts(c, store, &facet_query.query, &facet_query.property, member).map(Ok)
        })
        .await?
    }
    #[rustfmt::skip]    async fn filter_catalog(&self, query: CatalogQuery) -> Result<ScopeCatalog> { self.read(move |c, _| ops::filter_catalog(c, &query)).await }
    // Attachments, blob state and the erasure ledger. The store keeps
    // the rows and does no blob I/O.
    async fn pending_blob_erasures(&self) -> Result<Vec<String>> {
        self.read(|c, _| items::pending_erasures(c)).await
    }
    /// The records and their checks are committed rows of one
    /// snapshot, so no further sync comes before the keys return.
    async fn checked_blob_erasures(&self) -> Result<Vec<(String, bool)>> {
        self.read(|c, _| items::checked_erasures(c)).await
    }
    /// The same snapshot as the checks, with the generation of each
    /// record.
    async fn checked_blob_erasures_with_generation(
        &self,
    ) -> Result<Vec<(String, bool, Option<i64>)>> {
        self.read(|c, _| items::checked_erasures_with_generation(c))
            .await
    }
    async fn comment_blob_erasures(&self, comment: CommentId) -> Result<Vec<String>> {
        self.read(move |c, _| items::erasure_sources(c, &comment.to_string()))
            .await
    }
    async fn deleted_at(
        &self,
        cursor: &Cursor,
        kind: board_store::DeletedKind,
    ) -> Result<Option<ErasureSource>> {
        use board_store::DeletedKind;
        let cursor = *cursor;
        self.read(move |conn, store| {
            match db::check_cursor(conn, store, &cursor) {
                Ok(()) => {}
                Err(StoreError::SnapshotRequired) => return Ok(None),
                Err(error) => return Err(error),
            }
            let (column, event) = match kind {
                DeletedKind::Item => ("item_id", board_core::EventKind::ItemDeleted),
                DeletedKind::Board => ("board_id", board_core::EventKind::BoardDeleted),
            };
            let sql = format!(
                "SELECT {column} FROM @.events WHERE seq<=$1 AND kind=$2 ORDER BY seq DESC LIMIT 1"
            );
            let Some(row) = conn.opt(&sql, &[&db::integer(cursor.seq.0)?, &event.as_str()])? else {
                return Ok(None);
            };
            db::col::<Option<&str>>(&row, 0)?
                .map(|id| match kind {
                    DeletedKind::Item => id.parse().map(ErasureSource::Item).map_err(db::invalid),
                    DeletedKind::Board => id.parse().map(ErasureSource::Board).map_err(db::invalid),
                })
                .transpose()
        })
        .await
    }
    async fn delete_blob_erasures(&self, source: ErasureSource) -> Result<Vec<String>> {
        let id = match source {
            ErasureSource::Comment(id) => id.to_string(),
            ErasureSource::Item(id) => id.to_string(),
            ErasureSource::Board(id) => id.to_string(),
            ErasureSource::Attachment(id) => id.to_string(),
        };
        self.read(move |c, _| items::erasure_sources(c, &id)).await
    }
    async fn finish_blob_erasures(&self, done: Vec<BlobErasure>) -> Result<()> {
        self.write(&bookkeeping(), done, |m, done| {
            items::finish_erasures(m, &done)
        })
        .await
        .map(|_| ())
    }
    async fn record_blob_erasure(&self, key: String) -> Result<()> {
        self.write(&bookkeeping(), key, |m, key| {
            items::record_orphan_erasure(m, &key)
        })
        .await
        .map(|_| ())
    }
    async fn recorded_blob_erasures(&self, keys: &[String]) -> Result<BTreeSet<String>> {
        let keys = keys.to_vec();
        self.read(move |c, _| items::recorded_erasures(c, &keys))
            .await
    }
    async fn add_attachment(
        &self,
        ctx: &WriteCtx,
        new: NewAttachment,
    ) -> Result<Written<Attachment>> {
        self.write(ctx, new, items::add_attachment).await
    }
    async fn delete_attachment(
        &self,
        ctx: &WriteCtx,
        attachment: AttachmentId,
        if_owner: Option<Option<AgentId>>,
    ) -> Result<Written<Attachment>> {
        let pre = Precondition {
            if_owner,
            ..Precondition::default()
        };
        self.write(ctx, (attachment, pre), items::delete_attachment)
            .await
    }
    async fn list_attachments(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
        page: PageRequest,
    ) -> Result<Page<Attachment>> {
        self.read(move |c, store| items::list_attachments(c, store, (item, comment, None), &page))
            .await
    }
    async fn list_attachments_for_member(
        &self,
        item: &ItemRef,
        comment: Option<CommentId>,
        page: PageRequest,
        member: AgentId,
    ) -> Result<Page<Attachment>> {
        let item = item.clone();
        self.read(move |c, store| {
            let id = items::member_item(c, &item, member)?;
            items::list_attachments(c, store, (id, comment, Some(member)), &page)
        })
        .await
    }
    async fn get_attachment(&self, attachment: AttachmentId) -> Result<Snapshot<Attachment>> {
        self.read(move |c, store| items::get_attachment(c, store, attachment))
            .await
    }
    async fn attachment_blob(
        &self,
        attachment: AttachmentId,
    ) -> Result<Snapshot<(Attachment, String)>> {
        self.read(move |c, store| items::attachment_blob(c, store, (attachment, None)))
            .await
    }
    async fn attachment_blob_for_member(
        &self,
        attachment: AttachmentId,
        member: AgentId,
    ) -> Result<Snapshot<(Attachment, String)>> {
        self.read(move |c, store| items::attachment_blob(c, store, (attachment, Some(member))))
            .await
    }
    async fn attachment_keys_referenced(&self, keys: &[String]) -> Result<BTreeSet<String>> {
        let keys = keys.to_vec();
        self.read(move |c, _| items::referenced_keys(c, &keys))
            .await
    }
    async fn attachment_parent_deleted(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
    ) -> Result<bool> {
        self.read(move |c, _| items::attachment_parent_deleted(c, (item, comment)))
            .await
    }
    async fn attachment_admission(
        &self,
        item: ItemId,
        comment: Option<CommentId>,
        agent: AgentId,
    ) -> Result<AttachmentAdmission> {
        self.read(move |c, _| items::attachment_admission(c, (item, comment, agent)))
            .await
    }
    async fn attachment_bytes_total(&self) -> Result<u64> {
        self.read(|c, _| items::attachment_total(c)).await
    }
    async fn create_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        path: WikiPath,
        markdown: String,
        limits: WikiLimits,
    ) -> Result<Written<WikiPageHead>> {
        let ctx = wiki::bind_key(ctx, board, wiki::ReplayTarget::Create(&path), &markdown);
        self.write_gated(
            &ctx,
            (board, path, markdown, limits),
            Some((board, "wiki.create")),
            wiki::create_wiki_page,
        )
        .await
    }
    async fn update_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        page: WikiPageId,
        expected_revision: u64,
        markdown: String,
        limits: WikiLimits,
    ) -> Result<Written<WikiPageHead>> {
        let ctx = wiki::bind_key(
            ctx,
            board,
            wiki::ReplayTarget::Update(page, expected_revision),
            &markdown,
        );
        self.write_gated(
            &ctx,
            (board, page, expected_revision, markdown, limits),
            Some((board, "wiki.update")),
            wiki::update_wiki_page,
        )
        .await
    }
    async fn append_wiki_page(
        &self,
        ctx: &WriteCtx,
        board: BoardId,
        page: WikiPageId,
        expected_revision: u64,
        suffix: String,
        limits: WikiLimits,
    ) -> Result<Written<WikiPageHead>> {
        let ctx = wiki::bind_key(
            ctx,
            board,
            wiki::ReplayTarget::Append(page, expected_revision),
            &suffix,
        );
        self.write_gated(
            &ctx,
            (board, page, expected_revision, suffix, limits),
            Some((board, "wiki.append")),
            wiki::append_wiki_page,
        )
        .await
    }
    async fn read_wiki_page(
        &self,
        actor: &board_core::ActorRef,
        board: BoardId,
        path: &WikiPath,
        now: Timestamp,
    ) -> Result<Snapshot<WikiPage>> {
        let (actor, path) = (actor.clone(), path.clone());
        let grants_only = self.grants_only();
        self.read(move |c, store| {
            db::authorize_reader_at(c, &actor, now)?;
            wiki::read_wiki_page(c, store, grants_only, &actor, board, &path)
        })
        .await
    }
    async fn list_wiki_pages(
        &self,
        actor: &board_core::ActorRef,
        board: BoardId,
        page: PageRequest,
        now: Timestamp,
    ) -> Result<Page<WikiPageHead>> {
        let actor = actor.clone();
        let grants_only = self.grants_only();
        self.read(move |c, store| {
            db::authorize_reader_at(c, &actor, now)?;
            wiki::list_wiki_pages(c, store, grants_only, &actor, board, &page)
        })
        .await
    }
    async fn list_wiki_revisions(
        &self,
        actor: &board_core::ActorRef,
        board: BoardId,
        page: WikiPageId,
        now: Timestamp,
    ) -> Result<Snapshot<Vec<WikiRevision>>> {
        let actor = actor.clone();
        let grants_only = self.grants_only();
        self.read(move |c, store| {
            db::authorize_reader_at(c, &actor, now)?;
            wiki::list_wiki_revisions(c, store, grants_only, &actor, board, page)
        })
        .await
    }
    #[rustfmt::skip]    async fn list_project_milestones(&self, p: ProjectId, m: Option<AgentId>) -> Result<Snapshot<MilestoneCatalog>> { let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS); self.lease(Some(budget), move |c, store| items::list_project_milestones(c, store, p, m)).await }
    #[rustfmt::skip]    async fn create_project_milestone(&self, ctx: &WriteCtx, p: ProjectId, n: MilestoneName) -> Result<Written<ProjectMilestone>> { self.write(ctx, (p, n), items::create_project_milestone).await }
    #[rustfmt::skip]    async fn rename_project_milestone(&self, ctx: &WriteCtx, p: ProjectId, id: MilestoneId, n: MilestoneName) -> Result<Written<ProjectMilestone>> { self.write(ctx, (p, id, n), items::rename_project_milestone).await }
    #[rustfmt::skip]    async fn reorder_project_milestones(&self, ctx: &WriteCtx, p: ProjectId, o: Vec<MilestoneId>, if_o: Option<Vec<MilestoneId>>) -> Result<Written<Vec<ProjectMilestone>>> { self.write(ctx, (p, o, if_o), items::reorder_project_milestones).await }
    #[rustfmt::skip]    async fn set_task_milestone(&self, ctx: &WriteCtx, t: TaskId, p: ProjectId, m: Option<MilestoneId>, pre: Precondition) -> Result<Written<ItemCard>> { self.write(ctx, (t, p, m, pre), items::set_task_milestone).await }
    #[rustfmt::skip]    async fn delete_project_milestone(&self, ctx: &WriteCtx, p: ProjectId, id: MilestoneId, d: bool) -> Result<Written<MilestoneId>> { self.write(ctx, (p, id, d), items::delete_project_milestone).await }
    #[rustfmt::skip]    async fn backup(&self, _dest: &Path) -> Result<Vec<BlobDigest>> { Err(deferred("backups")) }
}

/// The context of a bookkeeping write that has no caller: the local
/// administrator, with no idempotency key.
fn bookkeeping() -> WriteCtx {
    WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

/// [`bookkeeping`] with a caller-supplied timestamp (delivery workers
/// provide `now` to test the clock).
fn bookkeeping_at(now: Timestamp) -> WriteCtx {
    WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now,
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

/// One telemetry transaction (see `touch_agent`).
fn touch_once(
    client: &mut super::client::PgClient,
    (schema, store_id, fence): (&str, StoreId, &crate::lock::WriteFence),
    redaction: &super::watches::RedactionState,
    recovery: &super::Recovery,
    agent: AgentId,
    now: Timestamp,
) -> Result<super::Outcome, super::JobError> {
    use crate::open::Sql;
    let mut tx = client
        .transaction(postgres::IsolationLevel::ReadCommitted, false)
        .map_err(db::error)?;
    tx.batch_execute("SET LOCAL lock_timeout = '5s'")
        .map_err(db::error)?;
    let mut c = db::Conn::new(&mut tx, schema);
    // Migration 0005 creates the lock row, so a workspace without it is refused.
    let lock = format!(
        "SELECT 1 FROM @.settings WHERE key='{}' FOR UPDATE",
        db::WRITE_LOCK
    );
    c.opt(&lock, &[])?
        .ok_or_else(|| StoreError::Internal("write lock row missing".into()))?;
    db::check_meta(&mut c, store_id)?;
    agents::touch_agent(&mut c, agent, now)?;
    let cursor = db::head(&mut c, store_id)?;
    db::commit(tx, fence, redaction, recovery)?;
    Ok(super::Outcome {
        erasure: None,
        value: serde_json::Value::Null,
        events: Vec::new(),
        inbox_events: Vec::new(),
        cursor,
        inbox_cursor: None,
        replayed: false,
        checkpoint: false,
        generation: 0,
    })
}

impl PgStore {
    /// A hosted event read with the page budget. Its scan returns what it
    /// has at half of the budget, and publishes its progress before each
    /// further statement and when it returns: when the budget ends during a
    /// statement or the end of the transaction, the read returns the page of
    /// that progress, and the worker ends the statement on its own.
    pub(super) async fn scanned(
        &self,
        member: board_core::AgentId,
        read: impl FnOnce(&mut super::Conn<'_, '_>, StoreId, items::Scan) -> Result<Page<Event>>
        + Send
        + 'static,
    ) -> Result<Page<Event>> {
        let budget = Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS);
        let done: Arc<std::sync::Mutex<items::Progress>> = Arc::default();
        let (scans, stop) = (
            Arc::clone(&self.scans),
            std::time::Instant::now() + budget / 2,
        );
        let scan = items::Scan {
            member,
            scans,
            stop,
            done: Arc::clone(&done),
        };
        match self
            .lease(Some(budget), move |c, store| read(c, store, scan))
            .await
        {
            Err(StoreError::QueryBudget(text)) => {
                let page = done
                    .lock()
                    .map_err(|e| StoreError::Internal(e.to_string()))?
                    .page();
                page.unwrap_or(Err(StoreError::QueryBudget(text)))
            }
            result => result,
        }
    }
}
