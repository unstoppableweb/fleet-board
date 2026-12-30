//! Phase 6 invariants run unchanged by every backend.
use super::{
    AgentId, Arc, BoardPatch, CaseResult, ClaimItem, ClaimNext, CommentBody, CommentKind,
    ConflictReason, EventBody, Fingerprint, ItemPatch, MoveTo, PageRequest, Position, Precondition,
    ReleaseItem, SetOwner, StatusCategory, Store, StoreError, Timestamp, WriteCtx, context,
    context_as, item_input, make_board, make_item, status_input,
};
use crate::{DeliveryReader, InboxFilter, MemberListQuery, VisibilityScope};
use board_core::input::{ItemQuery, LabelPatch, MarkDuplicate, NewLabel, NewStatus};
use board_core::{
    AgentLookup, AttachmentId, BoardId, BoardRef, BoardRole, BoardWatchLevel, Instructions, ItemId,
    ItemKind, ItemRef, ItemSort, LabelAppliesTo, LabelName, LabelRef, OwnerFilter, StatusMessage,
    TaskId, Topic,
};
use std::sync::atomic::{AtomicBool, Ordering};

fn label(name: &str) -> CaseResult<NewLabel> {
    Ok(NewLabel {
        name: LabelName::parse(name)?,
        color: None,
        description: None,
        group: None,
        applies_to: LabelAppliesTo::Any,
    })
}
fn id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}
async fn active_admin_count(
    store: &dyn Store,
    board: board_core::BoardId,
    now: Timestamp,
) -> CaseResult<usize> {
    let members = store.list_members(board, PageRequest::first()).await?.items;
    let mut active_admins = 0;
    for member in members
        .iter()
        .filter(|member| member.role == BoardRole::Admin)
    {
        let agent = store
            .get_agent(&board_core::AgentLookup::Id(member.agent.id))
            .await?;
        if agent.state == board_core::AgentState::Active
            && agent.expires_at.is_none_or(|expires_at| expires_at > now)
        {
            active_admins += 1;
        }
    }
    Ok(active_admins)
}

async fn has_member(store: &dyn Store, board: BoardId, agent: AgentId) -> CaseResult<bool> {
    match store.get_board_for_member(board, agent).await {
        Ok(_) => Ok(true),
        Err(StoreError::NotFound { what: "board" }) => Ok(false),
        Err(error) => Err(error),
    }
}
fn project_id(item: board_core::ItemId) -> CaseResult<board_core::ProjectId> {
    match item {
        board_core::ItemId::Project(id) => Ok(id),
        board_core::ItemId::Task(_) => Err(StoreError::Invalid("expected project fixture".into())),
    }
}

fn assert_admin_required<T>(result: &CaseResult<T>, board: board_core::BoardId) {
    assert!(matches!(
        result,
        Err(StoreError::Forbidden(
            crate::ForbiddenReason::AdminRequired { board: denied_board }
        )) if *denied_board == board
    ));
}

/// Membership gates every board mutation, while assignments join active identities.
pub async fn membership_ownership_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let other = context_as(store.as_ref(), "other", 2).await?;
    let b = make_board(&store, "members", 1).await?;
    let board = b.board.id;
    let blocked = store
        .create_item(
            &other,
            item_input(board, None, "blocked", Position::Bottom, None, None)?,
            None,
        )
        .await;
    assert!(
        matches!(blocked,Err(StoreError::Conflict(ConflictReason::NotAMember {board:b})) if b==board)
    );
    let new = label("bug")?;
    assert!(matches!(
        store.create_label(&other, board, new).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert!(matches!(
        store
            .create_status(
                &other,
                board,
                ItemKind::Task,
                status_input("extra", StatusCategory::Queued)?,
                None
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    let item = make_item(&store, board, None, "owned", 2).await?.item;
    assert!(matches!(
        store
            .add_comment(
                &other,
                item.id,
                CommentBody::parse("no")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    let owned = store
        .set_owner(
            &ctx,
            item.id,
            SetOwner {
                owner: Some(id(&other)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(owned.value.owner.as_ref().map(|a| a.id), Some(id(&other)?));
    assert!(
        owned
            .events
            .iter()
            .any(|e| matches!(e.body, EventBody::MemberJoined { auto: true, .. }))
    );
    store
        .set_member_role(
            &ctx,
            board,
            board_core::AgentLookup::Id(id(&other)?),
            board_core::BoardRole::Admin,
        )
        .await?;
    let instructions = Instructions::parse("Members may update this process.")?;
    let edited = store
        .update_board(
            &other,
            board,
            BoardPatch {
                instructions: Some(instructions.clone()),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(edited.value.board.instructions, instructions);
    store
        .add_comment(
            &other,
            item.id,
            CommentBody::parse("Joined and started")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    let members = store.list_members(board, PageRequest::first()).await?;
    assert_eq!(members.items.len(), 2);
    assert!(
        members
            .items
            .iter()
            .all(|member| member.role == board_core::BoardRole::Admin)
    );
    let subscribed = store
        .add_subscribers(
            &ctx,
            item.id,
            vec![id(&ctx)?, id(&other)?],
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(subscribed.value.subscriber_ids, vec![id(&ctx)?]);
    assert_eq!(subscribed.value.subscriber_count, 1);
    assert_eq!(
        (store
            .add_subscribers(
                &ctx,
                item.id,
                vec![id(&ctx)?],
                None,
                Precondition::default()
            )
            .await?
            .events)
            .len(),
        0
    );
    let switched = store
        .set_owner(
            &other,
            item.id,
            SetOwner {
                owner: Some(id(&ctx)?),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!((switched.value.subscriber_ids).len(), 0);
    store.leave_board(&ctx, board).await?;
    assert!(
        !store
            .list_members(board, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|member| Some(member.agent.id) == ctx.actor.id())
    );
    assert_eq!(
        store
            .get_item(item.id)
            .await?
            .value
            .card
            .owner
            .as_ref()
            .map(|a| a.id),
        Some(id(&ctx)?)
    );
    assert!(matches!(
        store
            .release_item(
                &ctx,
                item.id,
                ReleaseItem::default(),
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    let joined = store.join_board(&ctx, board).await?;
    assert_eq!(joined.value.task_statuses.len(), 6);
    assert_eq!(joined.value.project_statuses.len(), 5);
    let admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(4),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.disable_agent(&admin, id(&other)?).await?;
    assert!(matches!(
        store
            .set_owner(
                &ctx,
                item.id,
                SetOwner {
                    owner: Some(id(&other)?),
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .add_subscribers(
                &ctx,
                item.id,
                vec![id(&other)?],
                None,
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    Box::pin(member_scoped_reads(&store)).await?;
    Box::pin(membership_snapshot(&store, &admin)).await
}

async fn membership_snapshot(store: &Arc<dyn Store>, admin: &WriteCtx) -> CaseResult {
    let member = id(&context_as(store.as_ref(), "snapshot-reader", 27).await?)?;
    let lookup = AgentLookup::Id(member);
    let left = make_board(store, "snapshot-left", 1).await?.board.id;
    let right = make_board(store, "snapshot-right", 1).await?.board.id;
    let boards = [left, right].repeat(128);
    store.add_member(admin, left, lookup.clone(), None).await?;
    assert_eq!(
        store
            .board_memberships(member, &[left, right, left, BoardId::new()])
            .await?,
        [left].into_iter().collect()
    );
    let switch = async {
        for _ in 0..64 {
            for (before, after) in [(left, right), (right, left)] {
                store
                    .remove_member(admin, before, lookup.clone(), false)
                    .await?;
                store.add_member(admin, after, lookup.clone(), None).await?;
            }
        }
        Ok::<_, StoreError>(())
    };
    let read = async {
        for _ in 0..16 {
            let granted = store.board_memberships(member, &boards).await?;
            if granted.len() > 1 {
                return Ok::<_, StoreError>(false);
            }
        }
        Ok(true)
    };
    let ((), consistent) = tokio::try_join!(switch, read)?;
    assert!(consistent, "the agent never had both grants at once");
    store.add_member(admin, right, lookup, None).await?;
    assert_eq!(
        store.board_memberships(member, &[]).await?,
        [left, right].into_iter().collect()
    );
    assert_eq!(
        store.board_memberships(member, &boards).await?,
        [left, right].into_iter().collect()
    );
    Box::pin(event_grant_watches(store, admin, member, left, right)).await
}

async fn event_grant_watches(
    store: &Arc<dyn Store>,
    admin: &WriteCtx,
    agent: AgentId,
    left: BoardId,
    right: BoardId,
) -> CaseResult {
    let grants = VisibilityScope::grants;
    let left_watch = store.watch_visibility(grants(agent, &[left])).await?;
    let all_watch = store.watch_visibility(grants(agent, &[])).await?;
    let private = make_board(store, "snapshot-private", 1).await?.board.id;
    store.delete_board(admin, private).await?;
    assert!(all_watch.is_open());

    let other = id(&context_as(store.as_ref(), "snapshot-other", 28).await?)?;
    let other_lookup = AgentLookup::Id(other);
    store
        .add_member(admin, left, other_lookup.clone(), None)
        .await?;
    store
        .remove_member(admin, left, other_lookup, false)
        .await?;
    assert!(left_watch.is_open());
    assert!(all_watch.is_open());

    let right_watch = store.watch_visibility(grants(agent, &[right])).await?;
    store.delete_board(admin, right).await?;
    assert!(!right_watch.is_open());
    assert!(!all_watch.is_open());
    assert!(left_watch.is_open());
    store.disable_agent(admin, agent).await?;
    assert!(!left_watch.is_open());
    Ok(())
}

fn assert_opaque<T>(result: &CaseResult<T>, what: &'static str) {
    assert_eq!(result.as_ref().err(), Some(&StoreError::NotFound { what }));
}

async fn assert_scoped_reads_denied(
    store: &dyn Store,
    board: BoardId,
    item: &ItemRef,
    member: AgentId,
) {
    assert_opaque(&store.get_board_for_member(board, member).await, "board");
    assert_opaque(&store.get_item_for_member(item, member).await, "item");
    assert_opaque(&store.resolve_item_for_member(item, member).await, "item");
    for newest_first in [false, true] {
        assert_opaque(
            &store
                .list_comments_for_member(item, PageRequest::first(), newest_first, member)
                .await,
            "item",
        );
    }
}

async fn assert_remaining_reads_denied(
    store: &dyn Store,
    board: BoardId,
    attachment: AttachmentId,
    member: AgentId,
) {
    let first = PageRequest::first;
    let list = scoped_item_list(board);
    let refs = crate::ItemListRefs::default();
    let task = ItemKind::Task;
    let agent_list = scoped_agent_list(board);
    let member_list = scoped_member_list(board);
    let grant = Some(member);
    let reference = board_core::BoardRef::Id(board);
    assert_opaque(
        &store.resolve_board_for_member(&reference, member).await,
        "board",
    );
    assert_opaque(
        &store.list_labels_for_member(board, first(), member).await,
        "board",
    );
    assert_opaque(
        &store.list_agents_filtered_scoped(agent_list, grant).await,
        "board",
    );
    assert_opaque(
        &store
            .list_items_for_member(list, refs, first(), member)
            .await,
        "board",
    );
    assert_opaque(
        &store
            .get_board_view_for_member(board, task, 10, member)
            .await,
        "board",
    );
    assert_opaque(
        &store.list_statuses_for_member(board, task, member).await,
        "board",
    );
    assert_opaque(
        &store.list_members_scoped(board, first(), grant).await,
        "board",
    );
    assert_opaque(
        &store
            .list_members_with_presence_scoped(member_list, grant)
            .await,
        "board",
    );
    assert_opaque(
        &store.get_attachment_for_member(attachment, member).await,
        "attachment",
    );
    assert_opaque(
        &store.attachment_blob_for_member(attachment, member).await,
        "attachment",
    );
}

fn scoped_agent_list(board: BoardId) -> crate::AgentListQuery {
    crate::AgentListQuery {
        page: PageRequest::first(),
        parent: None,
        presence: None,
        board: Some(board),
        connected_agents: Vec::new(),
        recent_agents: Vec::new(),
        now: Timestamp(13),
    }
}

pub(super) fn scoped_item_list(board: BoardId) -> ItemQuery {
    ItemQuery {
        board,
        kind: ItemKind::Task,
        status: None,
        owner: OwnerFilter::Any,
        subscriber: None,
        project: None,
        label: None,
        parent: None,
        blocked: None,
        pull_request: None,
        repo: None,
        active_before: None,
        owner_state: None,
        sort: ItemSort::Rank,
        fields: Vec::new(),
    }
}

fn scoped_member_list(board: BoardId) -> MemberListQuery {
    MemberListQuery {
        board,
        page: PageRequest::first(),
        connected_agents: Vec::new(),
        recent_agents: Vec::new(),
        now: Timestamp(13),
        delivery_reader: DeliveryReader::Nobody,
    }
}

async fn member_scoped_reads(store: &Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    let source = make_board(store, "scoped-source", 10).await?.board.id;
    let target = make_board(store, "scoped-target", 11).await?.board.id;
    let admin = context(store.as_ref(), 12).await?;
    let input = item_input(
        source,
        None,
        "Scoped task",
        Position::Bottom,
        None,
        Some("scoped-key"),
    )?;
    let fingerprint = |byte| Some(Fingerprint::from_bytes([byte; 32]));
    let item = store
        .create_item(&admin, input.clone(), fingerprint(1))
        .await?
        .value
        .item;
    let item_ref = ItemRef::Id(item.id);
    let reader = context_as(store.as_ref(), "scoped-reader", 13).await?;
    let member = id(&reader)?;
    let attachment = store
        .add_attachment(
            &admin,
            super::attachments::attachment_input(
                item.id,
                None,
                "scoped-blob",
                "read.bin",
                5,
                100,
                None,
            )?,
        )
        .await?
        .value;
    assert_scoped_reads_denied(store.as_ref(), source, &item_ref, member).await;
    assert_remaining_reads_denied(store.as_ref(), source, attachment.id, member).await;
    for reference in ["scoped-source#999", "scoped-source/missing"] {
        let missing = reference.parse()?;
        assert_scoped_reads_denied(store.as_ref(), source, &missing, member).await;
    }
    store
        .add_member(&admin, source, AgentLookup::Id(member), None)
        .await?;
    let subscriber = id(&context_as(store.as_ref(), "scoped-subscriber", 13).await?)?;
    assert!(!store.admin_grants_only());
    store.set_admin_grants_only(true);
    assert!(store.admin_grants_only());
    let no_change = store.head().await?;
    let join = store.join_board(&reader, target);
    let leave = store.leave_board(&reader, source);
    for result in [
        run(member, "join_board", Target::Global, join)
            .await
            .map(drop),
        run(member, "leave_board", Target::Global, leave)
            .await
            .map(drop),
    ] {
        assert!(matches!(
            result,
            Err(StoreError::Forbidden(
                crate::ForbiddenReason::MembershipGrantRequired
            ))
        ));
    }
    assert!(matches!(
        run(
            member,
            "create_board",
            Target::Global,
            store.create_board(&reader, super::board_input("refused-board", None)?)
        )
        .await,
        Err(StoreError::LocalAdminRequired)
    ));
    assert!(matches!(
        store.resolve_board(&"refused-board".parse()?).await,
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(store.head().await?, no_change);
    assert!(!has_member(store.as_ref(), target, member).await?);
    assert!(has_member(store.as_ref(), source, member).await?);
    let subscribe = |ctx| {
        store.add_subscribers(
            ctx,
            item.id,
            vec![subscriber],
            None,
            Precondition::default(),
        )
    };
    let item_target = || Target::Item(item_ref.clone(), None);
    let denied = run(member, "add_subscribers", item_target(), subscribe(&reader)).await;
    assert_admin_required(&denied, source);
    assert!(!has_member(store.as_ref(), source, subscriber).await?);
    run(
        id(&admin)?,
        "add_subscribers",
        item_target(),
        subscribe(&admin),
    )
    .await?;
    assert!(has_member(store.as_ref(), source, subscriber).await?);
    store.set_admin_grants_only(false);
    assert!(
        store
            .join_board(&reader, target)
            .await?
            .events
            .iter()
            .any(|event| matches!(event.body, EventBody::MemberJoined { .. }))
    );
    store.leave_board(&reader, target).await?;
    assert!(!has_member(store.as_ref(), target, member).await?);

    let board = store.get_board_for_member(source, member).await?;
    assert_eq!(board.value.board.id, source);
    assert_eq!(
        store
            .resolve_board_for_member(&"scoped-source".parse()?, member)
            .await?,
        source
    );
    assert_eq!(
        store
            .list_labels_for_member(source, PageRequest::first(), member)
            .await?
            .items,
        store.list_labels(source, PageRequest::first()).await?.items
    );
    let agents = store
        .list_agents_filtered_scoped(scoped_agent_list(source), Some(member))
        .await?;
    assert!(agents.items.iter().any(|agent| agent.id == member));
    let detail = store.get_item_for_member(&item_ref, member).await?;
    assert_eq!(detail.value.card.id, item.id);
    assert_eq!(detail.value.card.board_id, source);
    assert_eq!(
        store
            .resolve_item_for_member(&ItemRef::Id(item.id), member)
            .await?,
        item.id
    );
    let list = scoped_item_list(source);
    let refs = crate::ItemListRefs::default();
    let first = PageRequest::first;
    let task = ItemKind::Task;
    let items = store
        .list_items_for_member(list, refs, first(), member)
        .await?;
    let view = store
        .get_board_view_for_member(source, task, 10, member)
        .await?;
    let statuses = store.list_statuses_for_member(source, task, member).await?;
    assert_eq!(items.items[0].id, item.id);
    assert_eq!(view.board.id, source);
    assert_eq!(statuses.value, board.value.task_statuses);
    for members in [
        store
            .list_members_scoped(source, PageRequest::first(), Some(member))
            .await?,
        store
            .list_members_with_presence_scoped(scoped_member_list(source), Some(member))
            .await?,
    ] {
        assert!(members.items.iter().any(|entry| entry.agent.id == member));
    }
    let attachment_id = attachment.id;
    let metadata = store
        .get_attachment_for_member(attachment_id, member)
        .await?;
    let blob = store
        .attachment_blob_for_member(attachment_id, member)
        .await?;
    assert_eq!(metadata.value, attachment);
    let expected_key = super::attachments::fixture_blob_digest("scoped-blob", 5)?.key;
    assert_eq!(blob.value, (attachment.clone(), expected_key));
    assert_scoped_item_links(store, source, target, member, &admin).await?;

    let mut comments = Vec::new();
    for (text, time) in [("First comment", 14), ("Second comment", 15)] {
        let ctx = context(store.as_ref(), time).await?;
        let comment = store
            .add_comment(
                &ctx,
                item.id,
                CommentBody::parse(text)?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        comments.push(comment.value.comment.id);
    }
    let comment = comments[0];
    assert_eq!(
        store.get_comment_for_member(comment, member).await?,
        store.get_comment(comment).await?
    );
    let missing_item = ItemRef::Id(ItemId::from(TaskId::new()));
    assert!(matches!(
        store.get_item_for_member(&missing_item, member).await,
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.get_board_for_member(BoardId::new(), member).await,
        Err(StoreError::NotFound { .. })
    ));
    let page_for =
        |reference, page, newest| store.list_comments_for_member(reference, page, newest, member);
    let mut continuations = Vec::new();
    for (newest_first, order) in [(false, [0, 1]), (true, [1, 0])] {
        let first = page_for(&item_ref, PageRequest::new(Some(1), None)?, newest_first).await?;
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].id, comments[order[0]]);
        assert!(first.next.is_some());
        let continuation = PageRequest::new(Some(1), first.next)?;
        let second = page_for(&item_ref, continuation.clone(), newest_first).await?;
        continuations.push((newest_first, continuation));
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].id, comments[order[1]]);
        assert!(second.next.is_none());
        assert!(matches!(
            page_for(&missing_item, PageRequest::first(), newest_first).await,
            Err(StoreError::NotFound { .. })
        ));
    }

    let mut keyed = reader.clone();
    keyed.idempotency = Some(crate::Idempotency {
        key: "scoped-update".parse()?,
        method: "update_item".into(),
        fingerprint: Fingerprint::from_bytes([3; 32]),
    });
    let update = || {
        store.update_item(
            &keyed,
            item.id,
            ItemPatch::default(),
            Precondition::default(),
        )
    };
    update().await?;
    let admin = context(store.as_ref(), 16).await?;
    let watch = store
        .watch_visibility(VisibilityScope::attachment(member, &attachment))
        .await?;
    let other_watch = store
        .watch_visibility(VisibilityScope::attachment(subscriber, &attachment))
        .await?;
    assert!(watch.is_open());
    store
        .remove_member(&admin, source, AgentLookup::Id(member), false)
        .await?;
    assert!(watch.revoked().await);
    assert!(!other_watch.revoked().await);
    assert_opaque(
        &store.get_comment_for_member(comment, member).await,
        "comment",
    );
    store.set_admin_grants_only(true);
    assert!(matches!(update().await, Err(StoreError::Internal(_))));
    assert!(matches!(
        store.lookup_scoped_idempotency(&keyed).await,
        Err(StoreError::Internal(_))
    ));
    assert!(matches!(
        store
            .lookup_idempotency(
                member,
                &"scoped-update".parse()?,
                "update_item",
                &Fingerprint::from_bytes([3; 32]),
                keyed.now
            )
            .await,
        Err(StoreError::Internal(_))
    ));
    store.set_admin_grants_only(false);
    assert_scoped_reads_denied(store.as_ref(), source, &item_ref, member).await;
    assert_remaining_reads_denied(store.as_ref(), source, attachment.id, member).await;
    for (newest_first, page) in &continuations {
        assert_opaque(
            &page_for(&item_ref, page.clone(), *newest_first).await,
            "item",
        );
    }

    let admin = context(store.as_ref(), 17).await?;
    store
        .add_member(&admin, source, AgentLookup::Id(member), None)
        .await?;
    let before_move = store.get_item_for_member(&item_ref, member).await?;
    let admin = context(store.as_ref(), 18).await?;
    let lookup = AgentLookup::Id(member);
    let local = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        ..admin.clone()
    };
    store
        .set_member_role(&local, source, lookup.clone(), BoardRole::Admin)
        .await?;
    store
        .add_member(&local, target, lookup.clone(), Some(BoardRole::Admin))
        .await?;
    let mut retry = reader.clone();
    retry.idempotency = Some(crate::Idempotency {
        key: "cross-board-replay".parse()?,
        method: "move_item_board".into(),
        fingerprint: Fingerprint::from_bytes([4; 32]),
    });
    let move_item = || {
        store.move_item_board(
            &retry,
            item.id,
            target,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
    };
    store.set_admin_grants_only(true);
    run(
        member,
        "move_item_board",
        Target::Move(item_ref.clone(), board_core::BoardRef::Id(target)),
        async {
            assert!(store.lookup_scoped_idempotency(&retry).await?.is_none());
            assert!(!has_member(store.as_ref(), target, subscriber).await?);
            assert!(!move_item().await?.replayed);
            assert!(has_member(store.as_ref(), target, subscriber).await?);
            assert!(move_item().await?.replayed);
            for board in [source, target] {
                store
                    .set_member_role(&local, board, lookup.clone(), BoardRole::Member)
                    .await?;
                assert_admin_required(&store.lookup_scoped_idempotency(&retry).await, board);
                assert_admin_required(&move_item().await, board);
                store
                    .set_member_role(&local, board, lookup.clone(), BoardRole::Admin)
                    .await?;
            }
            Ok::<_, StoreError>(())
        },
    )
    .await?;
    store.remove_member(&local, target, lookup, false).await?;
    store.set_admin_grants_only(false);
    let destination_edit = store
        .update_item(
            &admin,
            item.id,
            ItemPatch {
                title: Some("Private after move".parse()?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?
        .cursor
        .seq;
    store.set_admin_grants_only(true);
    for name in ["Queued", "Absent"] {
        let status = name.parse()?;
        let lookup = store.resolve_status(before_move.value.card.board_id, ItemKind::Task, &status);
        assert_opaque(
            &run(
                member,
                "move_item",
                Target::Item(item_ref.clone(), None),
                lookup,
            )
            .await,
            "item",
        );
    }
    for byte in [1, 2] {
        let retry = store.create_item(&reader, input.clone(), fingerprint(byte));
        let scope = Target::Board(board_core::BoardRef::Id(source));
        assert_opaque(&run(member, "create_item", scope, retry).await, "item");
    }
    store.set_admin_grants_only(false);
    assert_scoped_reads_denied(store.as_ref(), target, &item_ref, member).await;
    for newest_first in [false, true] {
        assert_opaque(
            &store
                .item_history_for_member(item.id, None, PageRequest::first(), newest_first, member)
                .await,
            "item",
        );
    }
    assert_opaque(
        &store
            .activity_for_member(
                board_core::ActivityQuery {
                    scope: board_core::ActivityScope::Item(item.id),
                    kinds: Vec::new(),
                    since: None,
                    filters: board_core::ActivityFilters::default(),
                },
                PageRequest::first(),
                member,
            )
            .await,
        "item",
    );
    assert_remaining_reads_denied(store.as_ref(), target, attachment.id, member).await;
    for (newest_first, page) in continuations {
        assert_opaque(&page_for(&item_ref, page, newest_first).await, "item");
    }
    let aliases = [
        format!("scoped-source#{}", item.number).parse()?,
        "scoped-source/scoped-key".parse()?,
    ];
    for alias in &aliases {
        assert_scoped_reads_denied(store.as_ref(), target, alias, member).await;
    }

    let admin = context(store.as_ref(), 19).await?;
    store
        .add_member(&admin, target, AgentLookup::Id(member), None)
        .await?;
    for alias in &aliases {
        let detail = store.get_item_for_member(alias, member).await?;
        assert_eq!(detail.value.card.id, item.id);
        for newest_first in [false, true] {
            let page = page_for(alias, PageRequest::first(), newest_first).await?;
            assert_eq!(page.items.len(), comments.len());
        }
    }
    store
        .remove_member(&admin, source, AgentLookup::Id(member), false)
        .await?;
    let detail = store.get_item_for_member(&item_ref, member).await?;
    assert_eq!(detail.value.card.board_id, target);
    for alias in &aliases {
        assert_scoped_reads_denied(store.as_ref(), source, alias, member).await;
    }
    Box::pin(scoped_event_pages(store, item.id, member, destination_edit)).await?;
    Box::pin(scoped_item_relations(store, source, target, &admin, member)).await
}

async fn scoped_item_relations(
    store: &Arc<dyn Store>,
    source: BoardId,
    target: BoardId,
    admin: &WriteCtx,
    member: AgentId,
) -> CaseResult {
    let create = |board, title, time| make_item(store, board, None, title, time);
    let visible = create(target, "Visible endpoint", 20).await?.item.id;
    let another_visible = create(target, "Visible duplicate", 21).await?.item.id;
    let private = create(source, "Private endpoint", 22).await?.item.id;
    let reverse_private = create(source, "Private dependent", 23).await?.item.id;
    let update_dep = |dependency| ItemPatch {
        add_dependencies: vec![dependency],
        ..ItemPatch::default()
    };
    let task = |item| match item {
        ItemId::Task(task) => Ok(task),
        ItemId::Project(_) => Err(StoreError::Internal("expected a task".into())),
    };
    for (item, dependency) in [(visible, private), (reverse_private, visible)] {
        store
            .update_item(
                admin,
                item,
                update_dep(task(dependency)?),
                Precondition::default(),
            )
            .await?;
    }
    store.relate_items(admin, visible, private).await?;
    let duplicate = MarkDuplicate {
        repoint_deps: false,
        message: None,
        precondition: Precondition::default(),
    };
    for (item, canonical) in [(reverse_private, visible), (another_visible, private)] {
        store
            .mark_duplicate(admin, item, canonical, duplicate.clone())
            .await?;
    }

    store
        .add_member(admin, source, AgentLookup::Id(member), None)
        .await?;
    let visible_ref = ItemRef::Id(visible);
    let duplicate_ref = ItemRef::Id(another_visible);
    let get = |item| store.get_item_for_member(item, member);
    let snapshot = get(&visible_ref).await?.value;
    assert_eq!(
        (
            snapshot.dependencies[0].id,
            snapshot.dependents[0].id,
            snapshot.relations.related[0].id,
            snapshot.relations.duplicates[0].id,
            snapshot.card.dep_count,
            snapshot.card.open_deps,
        ),
        (
            task(private)?,
            task(reverse_private)?,
            private,
            reverse_private,
            Some(1),
            Some(1)
        ),
    );
    let duplicate = get(&duplicate_ref).await?.value;
    assert_eq!(
        duplicate.card.duplicate_of.map(|item| item.id),
        Some(private)
    );
    assert_eq!(
        duplicate.relations.duplicate_of.map(|item| item.id),
        Some(private)
    );

    store
        .remove_member(admin, source, AgentLookup::Id(member), false)
        .await?;
    let snapshot = get(&visible_ref).await?.value;
    assert_eq!(snapshot.card.id, visible);
    assert!(
        snapshot.dependencies.is_empty()
            && snapshot.dependents.is_empty()
            && snapshot.relations.related.is_empty()
            && snapshot.relations.duplicates.is_empty()
    );
    assert_eq!(
        (snapshot.card.dep_count, snapshot.card.open_deps),
        (None, None)
    );
    let duplicate = get(&duplicate_ref).await?.value;
    assert!(duplicate.card.duplicate_of.is_none());
    assert!(duplicate.relations.duplicate_of.is_none());
    Ok(())
}

async fn scoped_event_pages(
    store: &Arc<dyn Store>,
    item: ItemId,
    member: AgentId,
    destination_edit: board_core::Seq,
) -> CaseResult {
    // The current grant covers the edit made before the regrant.
    for newest_first in [false, true] {
        let page = store
            .item_history_for_member(
                item,
                None,
                PageRequest {
                    limit: 1,
                    after: None,
                },
                newest_first,
                member,
            )
            .await?;
        assert_eq!(
            page.items.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![destination_edit]
        );
        assert!(page.next.is_none());
    }
    let activity = store
        .activity_for_member(
            board_core::ActivityQuery {
                scope: board_core::ActivityScope::Item(item),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest {
                limit: 1,
                after: None,
            },
            member,
        )
        .await?;
    assert_eq!(
        activity
            .items
            .iter()
            .map(|event| event.seq)
            .collect::<Vec<_>>(),
        vec![destination_edit]
    );
    assert!(activity.next.is_none());
    Ok(())
}

async fn assert_scoped_item_links(
    store: &Arc<dyn Store>,
    source: BoardId,
    target: BoardId,
    member: AgentId,
    admin: &WriteCtx,
) -> CaseResult {
    let make = |board, title| make_item(store, board, None, title, 13);
    let item = make(source, "Linked task").await?.item.id;
    let visible = make(source, "Local link").await?.item.id;
    let hidden = make(target, "Private link").await?.item.id;
    let (ItemId::Task(visible_id), ItemId::Task(hidden_id)) = (visible, hidden) else {
        panic!("expected tasks");
    };
    let patch = ItemPatch {
        add_dependencies: vec![visible_id, hidden_id],
        ..ItemPatch::default()
    };
    store
        .update_item(admin, item, patch, Precondition::default())
        .await?;
    for link in [visible, hidden] {
        store.relate_items(admin, item, link).await?;
    }
    let full = store.get_item(item).await?.value;
    assert_eq!(full.relations.related.len(), 2);
    assert_eq!(full.dependencies.len(), 2);
    assert_eq!(full.card.dep_count, Some(2));
    let scoped = store
        .get_item_for_member(&ItemRef::Id(item), member)
        .await?
        .value;
    assert_eq!(scoped.relations.related.len(), 1);
    assert_eq!(scoped.relations.related[0].id, visible);
    assert_eq!(scoped.dependencies.len(), 1);
    assert_eq!(scoped.dependencies[0].id, visible_id);
    assert_eq!(scoped.card.dep_count, Some(1));
    assert_eq!(scoped.card.open_deps, Some(1));
    Ok(())
}

async fn check_board_creation_fields(
    store: &dyn Store,
    admin: &WriteCtx,
    events: &[Arc<board_core::Event>],
) -> CaseResult {
    let original_fields = ["slug", "name", "description", "instructions", "move_policy"];
    assert!(events.iter().any(|event| matches!(
        &event.body, EventBody::BoardCreated { fields, .. } if fields == &original_fields
    )));
    for (slug, icon, color, extra) in [
        ("icon-only", Some("folder"), None, &["icon"][..]),
        ("color-only", None, Some("#abc"), &["color"][..]),
        (
            "icon-and-color",
            Some("folder"),
            Some("#abc"),
            &["icon", "color"][..],
        ),
    ] {
        let mut input = super::board_input(slug, None)?;
        input.icon = icon.map(String::from);
        input.color = color.map(board_core::Color::parse).transpose()?;
        let written = store.create_board(admin, input).await?;
        let expected = [&original_fields[..], extra].concat();
        assert!(
            written.events.iter().any(|event| matches!(
                &event.body, EventBody::BoardCreated { fields, .. } if fields == &expected
            )),
            "expected creation fields {expected:?}"
        );
    }
    Ok(())
}

/// Board structure, instructions, roles, membership and revision purges are admin-only.
pub async fn board_roles_admin_operations_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 1).await?;
    let member = context_as(store.as_ref(), "role-member", 2).await?;
    let outsider = context_as(store.as_ref(), "role-outsider", 3).await?;
    let inactive = context_as(store.as_ref(), "role-inactive", 4).await?;
    let created = store
        .create_board(&admin, super::board_input("role-admin-ops", None)?)
        .await?;
    Box::pin(check_board_creation_fields(
        store.as_ref(),
        &admin,
        &created.events,
    ))
    .await?;
    let board = created.value;
    let board_id = board.board.id;
    let admin_id = id(&admin)?;
    let member_id = id(&member)?;
    let outsider_id = id(&outsider)?;
    let inactive_id = id(&inactive)?;
    // The creator is admin by definition: no role event, only its join.
    assert!(
        !created
            .events
            .iter()
            .any(|event| matches!(&event.body, EventBody::MemberRoleChanged { .. }))
    );
    store.join_board(&member, board_id).await?;
    assert!(matches!(
        store
            .add_member(
                &outsider,
                board_id,
                board_core::AgentLookup::Id(id(&member)?),
                Some(board_core::BoardRole::Member),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied }))
            if denied == board_id
    ));
    assert!(matches!(
        store
            .remove_member(
                &outsider,
                board_id,
                board_core::AgentLookup::Id(id(&member)?),
                false,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied }))
            if denied == board_id
    ));
    assert_admin_required(
        &store
            .add_member(
                &member,
                board_id,
                board_core::AgentLookup::Id(outsider_id),
                Some(BoardRole::Member),
            )
            .await,
        board_id,
    );
    assert_admin_required(
        &store
            .remove_member(
                &member,
                board_id,
                board_core::AgentLookup::Id(outsider_id),
                false,
            )
            .await,
        board_id,
    );

    store
        .disable_agent(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now: Timestamp(5),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            inactive_id,
        )
        .await?;
    assert!(matches!(
        store
            .add_member(
                &admin,
                board_id,
                board_core::AgentLookup::Id(inactive_id),
                Some(BoardRole::Member),
            )
            .await,
        Err(StoreError::Invalid(message)) if message == "only active agents can be added"
    ));

    let members = store
        .list_members(board_id, PageRequest::first())
        .await?
        .items;
    assert_eq!(
        members
            .iter()
            .find(|row| row.agent.id == admin_id)
            .map(|row| row.role),
        Some(board_core::BoardRole::Admin)
    );
    assert_eq!(
        members
            .iter()
            .find(|row| row.agent.id == member_id)
            .map(|row| row.role),
        Some(board_core::BoardRole::Member)
    );

    assert_admin_required(&store.delete_board(&member, board_id).await, board_id);
    assert_admin_required(
        &store
            .create_status(
                &member,
                board_id,
                ItemKind::Task,
                status_input("member-status", StatusCategory::Queued)?,
                None,
            )
            .await,
        board_id,
    );

    let missing = BoardId::new();
    assert!(
        matches!(
            store.get_board(missing).await,
            Err(StoreError::NotFound { what: "board" })
        ),
        "reading a missing board must return board not found"
    );
    assert!(
        matches!(
            store
                .create_status(
                    &member,
                    missing,
                    ItemKind::Task,
                    status_input("new-status", StatusCategory::Queued)?,
                    None,
                )
                .await,
            Err(StoreError::NotFound { what: "board" })
        ),
        "creating a status on a missing board must return board not found"
    );

    assert!(matches!(
        &store
            .update_board(
                &outsider,
                board_id,
                BoardPatch {
                    instructions: Some(Instructions::parse("outside")?),
                    ..BoardPatch::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: denied }))
            if *denied == board_id
    ));
    assert_admin_required(
        &store
            .update_board(
                &member,
                board_id,
                BoardPatch {
                    instructions: Some(Instructions::parse("member instructions")?),
                    ..BoardPatch::default()
                },
            )
            .await,
        board_id,
    );
    assert_admin_required(
        &store
            .update_board(
                &member,
                board_id,
                BoardPatch {
                    move_policy: Some(board_core::MovePolicy::Owner),
                    ..BoardPatch::default()
                },
            )
            .await,
        board_id,
    );
    for patch in [
        BoardPatch {
            slug: Some("admin-renamed".parse()?),
            ..BoardPatch::default()
        },
        BoardPatch {
            name: Some("Admin renamed".into()),
            ..BoardPatch::default()
        },
        BoardPatch {
            description: Some("Admin description".into()),
            ..BoardPatch::default()
        },
    ] {
        assert_admin_required(
            &store.update_board(&member, board_id, patch.clone()).await,
            board_id,
        );
        store.update_board(&admin, board_id, patch).await?;
    }
    // Renaming back reclaims the board's own former slug, so the rest of this
    // case (and its notices) still name `role-admin-ops`.
    store
        .update_board(
            &admin,
            board_id,
            BoardPatch {
                slug: Some("role-admin-ops".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_admin_required(
        &store
            .set_member_role(
                &member,
                board_id,
                board_core::AgentLookup::Id(id(&member)?),
                board_core::BoardRole::Admin,
            )
            .await,
        board_id,
    );

    let status = store
        .create_status(
            &admin,
            board_id,
            ItemKind::Task,
            status_input("admin-status", StatusCategory::Queued)?,
            None,
        )
        .await?
        .value;
    assert_admin_required(
        &store
            .update_status(
                &member,
                status.id,
                board_core::input::StatusPatch {
                    name: Some(board_core::StatusName::parse("member-rename")?),
                    ..Default::default()
                },
            )
            .await,
        board_id,
    );
    assert_admin_required(
        &store
            .reorder_statuses(
                &member,
                board_id,
                ItemKind::Task,
                board
                    .task_statuses
                    .iter()
                    .rev()
                    .map(|row| row.id)
                    .chain(std::iter::once(status.id))
                    .collect(),
            )
            .await,
        board_id,
    );
    assert_admin_required(
        &store.delete_status(&member, status.id, None).await,
        board_id,
    );

    let item = make_item(&store, board_id, None, "revision target", 4)
        .await?
        .item;
    store
        .update_item(
            &admin,
            item.id,
            ItemPatch {
                description: Some(board_core::Description::parse("second revision")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_admin_required(
        &store.purge_description_revisions(&member, item.id).await,
        board_id,
    );

    let updated = store
        .update_board(
            &admin,
            board_id,
            BoardPatch {
                instructions: Some(Instructions::parse("admin instructions")?),
                move_policy: Some(board_core::MovePolicy::Owner),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(
        updated.value.board.move_policy,
        board_core::MovePolicy::Owner
    );
    assert!(updated.events.iter().any(|event| matches!(
        &event.body,
        EventBody::BoardUpdated { fields, changes, .. }
            if fields.iter().map(String::as_str).collect::<Vec<_>>()
                == ["instructions", "move_policy"]
                && changes == &[board_core::BoardChange::MovePolicy {
                    from: board_core::MovePolicy::Any,
                    to: board_core::MovePolicy::Owner,
                }]
    )));
    let icon = BoardPatch {
        icon: Some(Some("folder".into())),
        ..Default::default()
    };
    let color = BoardPatch {
        color: Some(Some(board_core::Color::parse("#AbC")?)),
        ..Default::default()
    };
    let clear = BoardPatch {
        icon: Some(None),
        color: Some(None),
        ..Default::default()
    };
    assert_admin_required(
        &store.update_board(&member, board_id, clear.clone()).await,
        board_id,
    );
    assert_admin_required(
        &store.update_board(&member, board_id, icon.clone()).await,
        board_id,
    );
    assert!(matches!(
        store.update_board(&outsider, board_id, color.clone()).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board })) if board == board_id
    ));
    assert!(matches!(
        store
            .update_board(
                &admin,
                board_id,
                BoardPatch {
                    icon: Some(Some("Folder".into())),
                    ..Default::default()
                }
            )
            .await,
        Err(StoreError::Invalid(_))
    ));

    let (icon_write, color_write) = tokio::join!(
        store.update_board(&admin, board_id, icon),
        store.update_board(&admin, board_id, color.clone())
    );
    let normalized = board_core::Color::parse("#aabbcc")?;
    let icon_change = board_core::BoardChange::Icon {
        from: None,
        to: Some("folder".into()),
    };
    let color_change = board_core::BoardChange::Color {
        from: None,
        to: Some(normalized.clone()),
    };
    for (write, field, change) in [
        (icon_write?, "icon", icon_change),
        (color_write?, "color", color_change),
    ] {
        assert!(matches!(
            write.events.as_slice(),
            [event] if matches!(
                &event.body, EventBody::BoardUpdated { fields, changes, .. }
                if fields == &[field] && changes == &[change]
            )
        ));
    }
    let unchanged = store.update_board(&admin, board_id, color).await?;
    assert_eq!(unchanged.events, []);
    assert_eq!(unchanged.value.board.icon.as_deref(), Some("folder"));
    assert_eq!(unchanged.value.board.color, Some(normalized));
    let guarded_noop = store
        .update_board(
            &admin,
            board_id,
            BoardPatch {
                icon: Some(Some("folder".into())),
                if_appearance: Some(board_core::appearance::BoardAppearance {
                    icon: Some("folder".into()),
                    color: Some(board_core::Color::parse("#ABC")?),
                }),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(guarded_noop.events, []);
    assert_eq!(
        guarded_noop.value.board.version,
        unchanged.value.board.version
    );
    assert_eq!(
        unchanged.value.board.version,
        updated.value.board.version + 2
    );
    assert_eq!(
        unchanged.value.board.instructions_version,
        updated.value.board.instructions_version
    );
    store.set_admin_grants_only(true);
    let board_ref = BoardRef::Id(board_id);
    let scoped = store.get_board_scoped(&board_ref, member_id).await?;
    assert_eq!(scoped.value.board.icon, unchanged.value.board.icon);
    assert_eq!(scoped.value.board.color, unchanged.value.board.color);
    assert!(
        store
            .get_board_scoped(&board_ref, outsider_id)
            .await
            .is_err()
    );
    let denied = crate::write_scope::run(
        member_id,
        "update_board",
        crate::write_scope::Target::Board(board_ref),
        store.update_board(&member, board_id, clear.clone()),
    )
    .await;
    assert_admin_required(&denied, board_id);
    store.set_admin_grants_only(false);

    let cleared = store.update_board(&admin, board_id, clear).await?;
    assert_eq!(cleared.events.len(), 1);
    assert!(cleared.value.board.icon.is_none() && cleared.value.board.color.is_none());
    assert_eq!(
        cleared.value.board.version,
        unchanged.value.board.version + 1
    );

    // Editors that read the same appearance cannot both replace it.
    let guarded = |icon: &str| BoardPatch {
        icon: Some(Some(icon.into())),
        if_appearance: Some(board_core::appearance::BoardAppearance::default()),
        ..Default::default()
    };
    let (first, second) = tokio::join!(
        store.update_board(&admin, board_id, guarded("rocket")),
        store.update_board(&admin, board_id, guarded("gem")),
    );
    let (winner, refusal) = if first.is_ok() {
        (first, second)
    } else {
        (second, first)
    };
    let winner = winner?;
    assert_eq!(winner.events.len(), 1);
    assert!(matches!(
        refusal,
        Err(StoreError::Conflict(
            ConflictReason::BoardAppearanceMismatch
        ))
    ));

    assert_eq!(
        store
            .update_status(
                &admin,
                status.id,
                board_core::input::StatusPatch {
                    name: Some(board_core::StatusName::parse("admin-rename")?),
                    ..Default::default()
                },
            )
            .await?
            .value
            .name
            .as_str(),
        "admin-rename"
    );
    let mut reordered = board
        .task_statuses
        .iter()
        .rev()
        .map(|row| row.id)
        .collect::<Vec<_>>();
    reordered.push(status.id);
    store
        .reorder_statuses(&admin, board_id, ItemKind::Task, reordered)
        .await?;
    store.delete_status(&admin, status.id, None).await?;
    store.purge_description_revisions(&admin, item.id).await?;
    let changed = store
        .set_member_role(
            &admin,
            board_id,
            board_core::AgentLookup::Id(id(&member)?),
            board_core::BoardRole::Admin,
        )
        .await?;
    assert_eq!(changed.value.role, board_core::BoardRole::Admin);
    assert!(changed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberRoleChanged {
            role: board_core::BoardRole::Admin,
            previous_role: board_core::BoardRole::Member,
            auto: false,
            ..
        }
    )));
    let unchanged = store
        .set_member_role(
            &admin,
            board_id,
            board_core::AgentLookup::Id(id(&member)?),
            board_core::BoardRole::Admin,
        )
        .await?;
    assert_eq!(unchanged.value.role, board_core::BoardRole::Admin);
    assert_eq!(unchanged.events.len(), 0);
    let invite_instructions = Instructions::parse("Follow the board workflow.")?;
    let invite_board = store
        .update_board(
            &admin,
            board_id,
            BoardPatch {
                instructions: Some(invite_instructions.clone()),
                ..BoardPatch::default()
            },
        )
        .await?
        .value;
    let added = store
        .add_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            Some(BoardRole::Member),
        )
        .await?;
    assert_eq!(added.value.role, BoardRole::Member);
    assert!(added.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberJoined {
            agent,
            auto: false,
            admin: true,
            role: Some(BoardRole::Member),
            ..
        } if agent.id == outsider_id
            && event.actor == Some(admin_id)
            && event.actor_name == admin.actor.name()
    )));
    let joined = store
        .list_inbox(
            outsider_id,
            InboxFilter {
                topic: Some(Topic::BoardJoined),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(joined.items.len(), 1);
    assert_eq!(
        joined.items[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.instruction_version),
        Some(invite_board.board.instructions_version)
    );
    let instructions_read = store
        .read_messages(&outsider, vec![joined.items[0].id])
        .await?;
    assert_eq!(
        instructions_read.value[0].instructions.as_deref(),
        Some(invite_instructions.as_str())
    );

    let same_role = store
        .add_member(
            &admin,
            board_id,
            board_core::AgentLookup::Name(board_core::AgentName::parse("role-outsider")?),
            Some(BoardRole::Member),
        )
        .await?;
    assert_eq!(same_role.value.role, BoardRole::Member);
    assert_eq!(same_role.events, Vec::new());
    let promoted = store
        .add_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            Some(BoardRole::Admin),
        )
        .await?;
    assert_eq!(promoted.value.role, BoardRole::Admin);
    assert!(promoted.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberRoleChanged {
            role: BoardRole::Admin,
            previous_role: BoardRole::Member,
            auto: false,
            ..
        }
    )));
    // Without a role, re-adding an existing member keeps its role: the
    // `member` default applies only to a new member, never as a demotion.
    let readded_admin = store
        .add_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            None,
        )
        .await?;
    assert_eq!(readded_admin.value.role, BoardRole::Admin);
    assert_eq!(readded_admin.events, Vec::new());
    store
        .add_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            Some(BoardRole::Member),
        )
        .await?;

    let mut retained_subscription_input = item_input(
        board_id,
        None,
        "retained item subscription",
        Position::Bottom,
        None,
        None,
    )?;
    // Main subscribes the creator at `all` by default; keep that second
    // subscriber in the removal assertions below.
    retained_subscription_input.creator_level = None;
    let retained_subscription = store
        .create_item(&admin, retained_subscription_input, None)
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &admin,
            retained_subscription.id,
            vec![outsider_id],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let subscribers_before = store
        .get_item(retained_subscription.id)
        .await?
        .value
        .subscribers;
    assert_eq!(subscribers_before.len(), 2);
    assert!(subscribers_before.iter().any(|subscription| {
        subscription.agent.id == admin_id
            && subscription.level == board_core::SubscriptionLevel::All
    }));
    assert!(subscribers_before.iter().any(|subscription| {
        subscription.agent.id == outsider_id
            && subscription.level == board_core::SubscriptionLevel::All
    }));

    let claimed_item = make_item(&store, board_id, None, "retained ownership", 5)
        .await?
        .item;
    store
        .claim_item(
            &outsider,
            claimed_item.id,
            ClaimItem {
                owner: outsider_id,
                to_status: None,
                steal: false,
                reopen: false,
                message: None,
            },
            Precondition::default(),
        )
        .await?;
    store
        .watch_board(&outsider, board_id, BoardWatchLevel::All)
        .await?;
    let removed = store
        .remove_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            false,
        )
        .await?;
    assert!(removed.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberLeft {
            agent,
            auto: false,
            admin: true,
            ..
        } if agent.id == outsider_id
            && event.actor == Some(admin_id)
            && event.actor_name == admin.actor.name()
    )));
    let removal_notices = store
        .list_inbox(
            outsider_id,
            InboxFilter {
                topic: Some(Topic::MemberRemoved),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(removal_notices.items.len(), 1);
    assert!(
        removal_notices.items[0]
            .body
            .as_str()
            .contains(admin.actor.name())
    );
    assert!(
        removal_notices.items[0]
            .body
            .as_str()
            .contains("role-admin-ops#")
    );
    assert!(
        removal_notices.items[0]
            .body
            .as_str()
            .contains("retained ownership")
    );
    let repeated_removal = store
        .remove_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            false,
        )
        .await?;
    assert_eq!(repeated_removal.events, Vec::new());
    assert_eq!(
        store
            .list_inbox(
                outsider_id,
                InboxFilter {
                    topic: Some(Topic::MemberRemoved),
                    ..InboxFilter::default()
                },
                PageRequest::first(),
            )
            .await?
            .items
            .len(),
        1,
        "a repeated removal does not send another notice"
    );
    assert_eq!(
        store
            .list_board_watches(outsider_id, PageRequest::first())
            .await?
            .items,
        Vec::new()
    );
    let subscribers_after = store
        .get_item(retained_subscription.id)
        .await?
        .value
        .subscribers;
    assert_eq!(subscribers_after, subscribers_before);
    assert_eq!(
        store
            .get_item(claimed_item.id)
            .await?
            .value
            .card
            .owner
            .map(|owner| owner.id),
        Some(outsider_id)
    );

    store
        .add_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            Some(BoardRole::Member),
        )
        .await?;
    let second_claim = make_item(&store, board_id, None, "released ownership", 6)
        .await?
        .item;
    store
        .claim_item(
            &outsider,
            second_claim.id,
            ClaimItem {
                owner: outsider_id,
                to_status: None,
                steal: false,
                reopen: false,
                message: None,
            },
            Precondition::default(),
        )
        .await?;
    let released = store
        .remove_member(
            &admin,
            board_id,
            board_core::AgentLookup::Id(outsider_id),
            true,
        )
        .await?;
    assert!(released.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemReleased {
            item,
            reason: Some(board_core::HandOffReason::MemberRemoved),
            previous_owner,
            ..
        } if item.id == claimed_item.id && previous_owner.id == outsider_id
    )));
    for item in [claimed_item, second_claim] {
        assert_eq!(store.get_item(item.id).await?.value.card.owner, None);
    }
    let released_notice = store
        .list_inbox(
            outsider_id,
            InboxFilter {
                topic: Some(Topic::MemberRemoved),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(released_notice.items.len(), 2);
    assert!(
        released_notice.items[0]
            .body
            .as_str()
            .contains("retained ownership")
    );
    assert!(
        released_notice.items[0]
            .body
            .as_str()
            .contains("released ownership")
    );
    // The notice is built before the release runs, so it must not call the
    // released claims "open".
    assert!(
        released_notice.items[0]
            .body
            .as_str()
            .contains("were released from you")
    );
    assert!(released.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberLeft { agent, released: true, .. } if agent.id == outsider_id
    )));
    let bounded_board = store
        .create_board(&admin, super::board_input("removal-notice-bound", None)?)
        .await?
        .value;
    store
        .add_member(
            &admin,
            bounded_board.board.id,
            board_core::AgentLookup::Id(outsider_id),
            Some(BoardRole::Member),
        )
        .await?;
    let mut claim_ctx = outsider.clone();
    claim_ctx.now = Timestamp(50);
    for index in 0..11 {
        let item = make_item(
            &store,
            bounded_board.board.id,
            None,
            &format!("bounded claim {index:02}"),
            10 + i64::from(index),
        )
        .await?
        .item;
        store
            .claim_item(
                &claim_ctx,
                item.id,
                ClaimItem {
                    owner: outsider_id,
                    to_status: None,
                    steal: false,
                    reopen: false,
                    message: None,
                },
                Precondition::default(),
            )
            .await?;
    }
    let mut removal_ctx = admin.clone();
    removal_ctx.now = Timestamp(60);
    store
        .remove_member(
            &removal_ctx,
            bounded_board.board.id,
            board_core::AgentLookup::Id(outsider_id),
            false,
        )
        .await?;
    let bounded_notice = store
        .list_inbox(
            outsider_id,
            InboxFilter {
                topic: Some(Topic::MemberRemoved),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .find(|notice| {
            notice
                .reference
                .as_ref()
                .is_some_and(|reference| reference.board == Some(bounded_board.board.id))
        })
        .ok_or_else(|| StoreError::Internal("bounded member removal notice missing".into()))?;
    assert!(bounded_notice.body.as_str().contains("bounded claim 00"));
    assert!(bounded_notice.body.as_str().contains("bounded claim 09"));
    assert!(!bounded_notice.body.as_str().contains("bounded claim 10"));
    assert!(
        bounded_notice
            .body
            .as_str()
            .contains("And more open claims")
    );

    store.delete_board(&admin, board_id).await?;
    store.delete_board(&admin, bounded_board.board.id).await?;
    Ok(())
}

/// Owner-only move policy guards user moves but leaves unowned claims available.
/// System releases (an agent disabled or expired) never pass through these
/// operations, so the policy does not apply to them.
pub async fn board_move_policy_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 10).await?;
    let owner = context_as(store.as_ref(), "policy-owner", 11).await?;
    let member = context_as(store.as_ref(), "policy-member", 12).await?;
    let board = make_board(&store, "owner-move-policy", 10).await?;
    let board_id = board.board.id;
    let owner_id = id(&owner)?;
    let member_id = id(&member)?;
    store.join_board(&member, board_id).await?;
    let owned = make_item(&store, board_id, None, "owned item", 14)
        .await?
        .item;
    store
        .set_owner(
            &admin,
            owned.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .update_board(
            &admin,
            board_id,
            BoardPatch {
                move_policy: Some(board_core::MovePolicy::Owner),
                ..BoardPatch::default()
            },
        )
        .await?;

    let move_to = MoveTo {
        status: board.task_statuses[1].id,
        position: Position::Bottom,
    };
    for result in [
        store
            .move_item(&member, owned.id, move_to, None, Precondition::default())
            .await
            .map(|_| ()),
        store
            .claim_item(
                &member,
                owned.id,
                ClaimItem {
                    owner: member_id,
                    to_status: None,
                    steal: true,
                    reopen: false,
                    message: None,
                },
                Precondition::default(),
            )
            .await
            .map(|_| ()),
        store
            .release_item(
                &member,
                owned.id,
                ReleaseItem {
                    to_status: Some(board.task_statuses[1].id),
                    ..ReleaseItem::default()
                },
                Precondition::default(),
            )
            .await
            .map(|_| ()),
        store
            .release_item(
                &member,
                owned.id,
                ReleaseItem::default(),
                Precondition::default(),
            )
            .await
            .map(|_| ()),
        store
            .set_owner(
                &member,
                owned.id,
                SetOwner {
                    owner: None,
                    steal: true,
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await
            .map(|_| ()),
        // A steal to oneself would otherwise get around the policy.
        store
            .set_owner(
                &member,
                owned.id,
                SetOwner {
                    owner: Some(id(&member)?),
                    steal: true,
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await
            .map(|_| ()),
    ] {
        assert!(matches!(
            result,
            Err(StoreError::Conflict(ConflictReason::OwnerOnly { owner: Some(owner) }))
                if owner.id == owner_id
        ));
    }

    store
        .move_item(&owner, owned.id, move_to, None, Precondition::default())
        .await?;
    store
        .move_item(
            &admin,
            owned.id,
            MoveTo {
                status: board.task_statuses[0].id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;

    let unowned = make_item(&store, board_id, None, "unowned claim", 15)
        .await?
        .item;
    let claimed = store
        .claim_item(
            &member,
            unowned.id,
            ClaimItem {
                owner: member_id,
                to_status: None,
                steal: false,
                reopen: false,
                message: None,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        claimed.value.owner.as_ref().map(|agent| agent.id),
        Some(member_id)
    );

    let queued = make_item(
        &store,
        board_id,
        Some(board.task_statuses[1].id),
        "claim next unowned",
        16,
    )
    .await?
    .item;
    let next = store
        .claim_next_task(
            &member,
            ClaimNext {
                project: None,
                message: None,
                board: board_id,
                owner: board_core::ClaimNextOwner::Unowned(member_id),
                from: Vec::new(),
                to_status: None,
                labels: Vec::new(),
                min_priority: None,
                reopen: false,
            },
        )
        .await?;
    assert_eq!(next.value.map(|item| item.id), Some(queued.id));

    Ok(())
}

/// Boards retain an admin. Disable transfers the role; concurrent removal and demotion
/// must also leave an active admin.
pub async fn board_roles_last_admin_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 20).await?;
    let member = context_as(store.as_ref(), "last-admin-member", 21).await?;
    let board = make_board(&store, "last-admin-refusal", 20).await?;
    store.join_board(&member, board.board.id).await?;
    assert!(matches!(
        store
            .set_member_role(
                &admin,
                board.board.id,
                board_core::AgentLookup::Id(id(&admin)?),
                board_core::BoardRole::Member,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied }))
            if denied == board.board.id
    ));
    assert!(matches!(
        store.leave_board(&admin, board.board.id).await,
        Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied }))
            if denied == board.board.id
    ));
    assert!(matches!(
        store
            .remove_member(
                &admin,
                board.board.id,
                board_core::AgentLookup::Id(id(&admin)?),
                false,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied }))
            if denied == board.board.id
    ));
    assert!(matches!(
        store
            .add_member(
                &admin,
                board.board.id,
                board_core::AgentLookup::Id(id(&admin)?),
                Some(board_core::BoardRole::Member),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied }))
            if denied == board.board.id
    ));

    // Writes count the store clock as well as `now`. The expiry case starts
    // at the current time, and its backup admin expires 60 s later.
    let start = Timestamp::now().0;
    let expiry_admin = context(store.as_ref(), start).await?;
    let expiring_name = board_core::AgentName::parse("expired-admin-guard")?;
    let expiring_digest = board_core::TokenDigest::new([47; 32]);
    let expires_at = Timestamp(start + 60_000);
    let expiring_agent = store
        .register_agent(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now: Timestamp(start),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_core::NewAgent {
                name: expiring_name,
                kind: board_core::AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: Some(60),
            },
            expiring_digest,
        )
        .await?
        .value;
    let expiry_board = store
        .create_board(
            &expiry_admin,
            super::board_input("expired-admin-not-counted", None)?,
        )
        .await?
        .value;
    let expiry_board_id = expiry_board.board.id;
    store
        .add_member(
            &expiry_admin,
            expiry_board_id,
            board_core::AgentLookup::Id(expiring_agent.id),
            Some(BoardRole::Admin),
        )
        .await?;
    let mut after_expiry = expiry_admin.clone();
    after_expiry.now = expires_at;
    let still_unswept = store
        .get_agent(&board_core::AgentLookup::Id(expiring_agent.id))
        .await?;
    assert_eq!(still_unswept.state, board_core::AgentState::Active);
    assert_eq!(still_unswept.expires_at, Some(expires_at));
    assert!(matches!(
        store
            .remove_member(
                &after_expiry,
                expiry_board_id,
                board_core::AgentLookup::Id(id(&after_expiry)?),
                false,
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::LastAdmin { board: denied }))
            if denied == expiry_board_id
    ));
    store
        .remove_member(
            &after_expiry,
            expiry_board_id,
            board_core::AgentLookup::Id(expiring_agent.id),
            false,
        )
        .await?;

    let successor_a = context_as(store.as_ref(), "successor-a", 22).await?;
    let successor_b = context_as(store.as_ref(), "successor-b", 23).await?;
    let transfer_creator = context_as(store.as_ref(), "transfer-creator", 24).await?;
    let transfer = store
        .create_board(
            &transfer_creator,
            super::board_input("admin-disable-transfer", None)?,
        )
        .await?
        .value;
    store.join_board(&successor_a, transfer.board.id).await?;
    store.join_board(&successor_b, transfer.board.id).await?;
    let local_admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(25),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let disabled = store
        .disable_agent(&local_admin, id(&transfer_creator)?)
        .await?;
    let successor_a_id = id(&successor_a)?;
    assert!(disabled.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberRoleChanged {
            agent,
            role: board_core::BoardRole::Admin,
            previous_role: board_core::BoardRole::Member,
            auto: true,
            ..
        } if agent.id == successor_a_id
    )));
    let transfer_members = store
        .list_members(transfer.board.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(
        transfer_members
            .iter()
            .find(|row| row.agent.id == successor_a_id)
            .map(|row| row.role),
        Some(board_core::BoardRole::Admin)
    );
    assert!(
        transfer_members
            .iter()
            .filter(|row| row.role == board_core::BoardRole::Admin)
            .count()
            >= 1
    );

    let solo = context_as(store.as_ref(), "disabled-solo-admin", 26).await?;
    let solo_board = store
        .create_board(&solo, super::board_input("disabled-no-successor", None)?)
        .await?
        .value;
    store.disable_agent(&local_admin, id(&solo)?).await?;
    let solo_members = store
        .list_members(solo_board.board.id, PageRequest::first())
        .await?
        .items;
    for row in solo_members
        .iter()
        .filter(|row| row.role == board_core::BoardRole::Admin)
    {
        let member = store
            .get_agent(&board_core::AgentLookup::Id(row.agent.id))
            .await?;
        assert_eq!(member.state, board_core::AgentState::Disabled);
    }
    let recovery = context_as(store.as_ref(), "local-admin-recovery", 29).await?;
    store.join_board(&recovery, solo_board.board.id).await?;
    let local_admin = WriteCtx {
        now: Timestamp(29),
        ..local_admin
    };
    let recovered = store
        .set_member_role(
            &local_admin,
            solo_board.board.id,
            board_core::AgentLookup::Id(id(&recovery)?),
            board_core::BoardRole::Admin,
        )
        .await?;
    assert_eq!(recovered.value.role, board_core::BoardRole::Admin);

    let race_a = context_as(store.as_ref(), "demotion-race-a", 27).await?;
    let race_b = context_as(store.as_ref(), "demotion-race-b", 28).await?;
    let race_board = store
        .create_board(&race_a, super::board_input("admin-demotion-race", None)?)
        .await?
        .value;
    store.join_board(&race_b, race_board.board.id).await?;
    store
        .set_member_role(
            &race_a,
            race_board.board.id,
            board_core::AgentLookup::Id(id(&race_b)?),
            board_core::BoardRole::Admin,
        )
        .await?;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let left_store = Arc::clone(&store);
    let right_store = Arc::clone(&store);
    let left_barrier = Arc::clone(&barrier);
    let right_barrier = Arc::clone(&barrier);
    let left_ctx = race_a.clone();
    let right_ctx = race_b.clone();
    let board_id = race_board.board.id;
    let left_target = id(&race_b)?;
    let right_target = id(&race_a)?;
    let left = tokio::spawn(async move {
        left_barrier.wait().await;
        left_store
            .remove_member(
                &left_ctx,
                board_id,
                board_core::AgentLookup::Id(left_target),
                false,
            )
            .await
    });
    let right = tokio::spawn(async move {
        right_barrier.wait().await;
        right_store
            .set_member_role(
                &right_ctx,
                board_id,
                board_core::AgentLookup::Id(right_target),
                board_core::BoardRole::Member,
            )
            .await
    });
    let left = left
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let right = right
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_ne!(left.is_ok(), right.is_ok());
    // The two results have different value types, so compare the losing error.
    let denied = if left.is_ok() {
        right.as_ref().err()
    } else {
        left.as_ref().err()
    };
    assert!(matches!(
        denied,
        Some(StoreError::Forbidden(_) | StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert_eq!(
        active_admin_count(store.as_ref(), race_board.board.id, Timestamp(30)).await?,
        1,
        "removal racing demotion must leave one active admin"
    );

    let mutual = store
        .create_board(
            &race_a,
            super::board_input("admin-mutual-demotion-race", None)?,
        )
        .await?
        .value;
    store.join_board(&race_b, mutual.board.id).await?;
    store
        .set_member_role(
            &race_a,
            mutual.board.id,
            board_core::AgentLookup::Id(id(&race_b)?),
            BoardRole::Admin,
        )
        .await?;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let left_store = Arc::clone(&store);
    let right_store = Arc::clone(&store);
    let left_barrier = Arc::clone(&barrier);
    let right_barrier = Arc::clone(&barrier);
    let left_ctx = race_a.clone();
    let right_ctx = race_b.clone();
    let board_id = mutual.board.id;
    let left_target = id(&race_a)?;
    let right_target = id(&race_b)?;
    let left = tokio::spawn(async move {
        left_barrier.wait().await;
        left_store
            .set_member_role(
                &left_ctx,
                board_id,
                board_core::AgentLookup::Id(left_target),
                BoardRole::Member,
            )
            .await
            .map(|_| ())
    });
    let right = tokio::spawn(async move {
        right_barrier.wait().await;
        right_store
            .set_member_role(
                &right_ctx,
                board_id,
                board_core::AgentLookup::Id(right_target),
                BoardRole::Member,
            )
            .await
            .map(|_| ())
    });
    let left = left
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let right = right
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    assert_eq!(
        usize::from(matches!(
            &left,
            Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == mutual.board.id
        )) + usize::from(matches!(
            &right,
            Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == mutual.board.id
        )),
        1,
        "mutual self-demotions must reject exactly one operation as last_admin"
    );
    assert_eq!(
        active_admin_count(store.as_ref(), mutual.board.id, Timestamp(30)).await?,
        1,
        "mutual self-demotions must leave one active admin"
    );

    let self_target = store
        .create_board(&race_a, super::board_input("admin-self-target-race", None)?)
        .await?
        .value;
    store.join_board(&race_b, self_target.board.id).await?;
    store
        .set_member_role(
            &race_a,
            self_target.board.id,
            board_core::AgentLookup::Id(id(&race_b)?),
            BoardRole::Admin,
        )
        .await?;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let left_store = Arc::clone(&store);
    let right_store = Arc::clone(&store);
    let left_barrier = Arc::clone(&barrier);
    let right_barrier = Arc::clone(&barrier);
    let left_ctx = race_a.clone();
    let right_ctx = race_b.clone();
    let board_id = self_target.board.id;
    let left_target = id(&race_a)?;
    let right_target = id(&race_b)?;
    let left = tokio::spawn(async move {
        left_barrier.wait().await;
        left_store
            .remove_member(
                &left_ctx,
                board_id,
                board_core::AgentLookup::Id(left_target),
                false,
            )
            .await
            .map(|_| ())
    });
    let right = tokio::spawn(async move {
        right_barrier.wait().await;
        right_store
            .add_member(
                &right_ctx,
                board_id,
                board_core::AgentLookup::Id(right_target),
                Some(BoardRole::Member),
            )
            .await
            .map(|_| ())
    });
    let left = left
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    let right = right
        .await
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_eq!(usize::from(left.is_ok()) + usize::from(right.is_ok()), 1);
    assert_eq!(
        usize::from(matches!(
            &left,
            Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == self_target.board.id
        )) + usize::from(matches!(
            &right,
            Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == self_target.board.id
        )),
        1,
        "self-target removal racing demotion must reject exactly one operation as last_admin"
    );
    assert_eq!(
        active_admin_count(store.as_ref(), self_target.board.id, Timestamp(30)).await?,
        1,
        "self-target removal racing demotion must leave one active admin"
    );
    Ok(())
}

/// Both item kinds share numbering/keys but use separate processes and counters.
pub async fn projects_messages_instructions_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let b = make_board(&store, "projects", 1).await?;
    let mut new = item_input(
        b.board.id,
        None,
        "Project",
        Position::Bottom,
        None,
        Some("same-key"),
    )?;
    new.kind = ItemKind::Project;
    let p = store
        .create_item(&ctx, new, Some(Fingerprint::from_bytes([9; 32])))
        .await?
        .value
        .item;
    let pid = project_id(p.id)?;
    assert_eq!(p.number, 1);
    let conflicting = item_input(
        b.board.id,
        None,
        "task key conflict",
        Position::Bottom,
        None,
        Some("same-key"),
    )?;
    assert!(
        matches!(store.create_item(&ctx,conflicting,Some(Fingerprint::from_bytes([8;32]))).await,Err(StoreError::Conflict(ConflictReason::KeyExists {item})) if item==p.id)
    );
    assert!(matches!(
        store
            .move_item(
                &ctx,
                p.id,
                MoveTo {
                    status: b.task_statuses[1].id,
                    position: Position::Bottom
                },
                None,
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(p.task_count, Some(0));
    assert_eq!(p.child_count, None);
    let mut new = item_input(b.board.id, None, "Task", Position::Bottom, None, None)?;
    new.project = Some(pid);
    let t = store.create_item(&ctx, new, None).await?.value.item;
    assert_eq!(t.number, 2);
    let read = store.get_item(p.id).await?.value.card;
    assert_eq!(read.version, p.version);
    assert_eq!(read.task_count, Some(1));
    assert_eq!(read.open_task_count, Some(1));
    let msg = StatusMessage::parse("PR ready")?;
    let moved = store
        .move_item(
            &ctx,
            t.id,
            MoveTo {
                status: b.task_statuses[5].id,
                position: Position::Bottom,
            },
            Some(msg.clone()),
            Precondition::default(),
        )
        .await?;
    assert!(
        moved
            .events
            .iter()
            .any(|e| matches!(&e.body,EventBody::ItemMoved {message:Some(m),..} if *m==msg))
    );
    assert_eq!(
        store.get_item(p.id).await?.value.card.open_task_count,
        Some(0)
    );
    let claimed = store
        .claim_item(
            &ctx,
            p.id,
            ClaimItem {
                owner: id(&ctx)?,
                to_status: None,
                message: Some(msg.clone()),
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(claimed.value.status_id, b.project_statuses[1].id);
    let released = store
        .release_item(
            &ctx,
            p.id,
            ReleaseItem {
                to_status: Some(b.project_statuses[0].id),
                message: Some(msg),
                steal: false,
            },
            Precondition::default(),
        )
        .await?;
    assert!(released.events.iter().any(|e| matches!(
        &e.body,
        EventBody::ItemReleased {
            message: Some(_),
            ..
        }
    )));
    assert!(matches!(
        store
            .delete_item(&ctx, p.id, false, false, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::HasTasks { count: 1 }))
    ));
    let other = make_board(&store, "other", 2).await?;
    let mut bad = item_input(
        other.board.id,
        None,
        "wrong board",
        Position::Bottom,
        None,
        None,
    )?;
    bad.project = Some(pid);
    assert!(matches!(
        store.create_item(&ctx, bad, None).await,
        Err(StoreError::Invalid(_))
    ));
    let mut bad = item_input(b.board.id, None, "wrong kind", Position::Bottom, None, None)?;
    bad.kind = ItemKind::Project;
    bad.project = Some(pid);
    assert!(matches!(
        store.create_item(&ctx, bad, None).await,
        Err(StoreError::Invalid(_))
    ));
    store
        .delete_item(&ctx, p.id, false, true, Precondition::default())
        .await?;
    assert_eq!(store.get_item(t.id).await?.value.card.project_id, None);
    let text = Instructions::parse("Claim first, then report.")?;
    let changed = store
        .update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                instructions: Some(text.clone()),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(
        changed.value.board.instructions_version,
        b.board.instructions_version + 1
    );
    assert!(
        !serde_json::to_string(&changed.events.iter().map(AsRef::as_ref).collect::<Vec<_>>())
            .map_err(|e| StoreError::Internal(e.to_string()))?
            .contains("Claim first")
    );
    let unchanged = store
        .update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                instructions: Some(text.clone()),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!((unchanged.events).len(), 0);
    assert_eq!(
        store
            .join_board(&ctx, b.board.id)
            .await?
            .value
            .board
            .instructions,
        text
    );

    // `if_instructions_version` guards a read-modify-write: a stale version
    // changes nothing and names the current one; the current version applies.
    let current = changed.value.board.instructions_version;
    let stale = store
        .update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                instructions: Some(Instructions::parse("lost update")?),
                if_instructions_version: Some(current - 1),
                ..BoardPatch::default()
            },
        )
        .await;
    assert!(matches!(
        stale,
        Err(StoreError::Conflict(ConflictReason::InstructionsVersionMismatch { current_version }))
            if current_version == current
    ));
    let appended = Instructions::parse("Claim first, then report.\n\nHeartbeat while working.")?;
    let guarded = store
        .update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                instructions: Some(appended.clone()),
                if_instructions_version: Some(current),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(guarded.value.board.instructions, appended);
    assert_eq!(guarded.value.board.instructions_version, current + 1);
    assert!(matches!(
        store
            .update_board(
                &ctx,
                b.board.id,
                BoardPatch {
                    if_instructions_version: Some(current + 1),
                    ..BoardPatch::default()
                },
            )
            .await,
        Err(StoreError::Invalid(_))
    ));

    // `append_instructions` appends a paragraph in the write transaction:
    // blank lines around the addition are dropped, the result ends with one
    // newline, and the version bumps once.
    let appended = store
        .update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                append_instructions: Some("\n \t\n\nPost a comment when blocked.\n\n".into()),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(
        appended.value.board.instructions.as_str(),
        "Claim first, then report.\n\nHeartbeat while working.\n\nPost a comment when blocked.\n"
    );
    assert_eq!(appended.value.board.instructions_version, current + 2);
    for invalid in [
        BoardPatch {
            append_instructions: Some(" \n\t\n".into()),
            ..BoardPatch::default()
        },
        BoardPatch {
            instructions: Some(Instructions::parse("both")?),
            append_instructions: Some("both".into()),
            ..BoardPatch::default()
        },
    ] {
        assert!(matches!(
            store.update_board(&ctx, b.board.id, invalid).await,
            Err(StoreError::Invalid(_))
        ));
    }
    assert!(matches!(
        store
            .update_board(
                &ctx,
                b.board.id,
                BoardPatch {
                    append_instructions: Some("Late.".into()),
                    if_instructions_version: Some(current),
                    ..BoardPatch::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::InstructionsVersionMismatch { current_version }))
            if current_version == current + 2
    ));
    // Concurrent appends both land: neither overwrites the other.
    let (first, second) = tokio::join!(
        store.update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                append_instructions: Some("Rule A.".into()),
                ..BoardPatch::default()
            },
        ),
        store.update_board(
            &ctx,
            b.board.id,
            BoardPatch {
                append_instructions: Some("Rule B.".into()),
                ..BoardPatch::default()
            },
        ),
    );
    first?;
    second?;
    let text = store
        .join_board(&ctx, b.board.id)
        .await?
        .value
        .board
        .instructions;
    assert!(
        text.as_str()
            .ends_with("Post a comment when blocked.\n\nRule A.\n\nRule B.\n")
            || text
                .as_str()
                .ends_with("Post a comment when blocked.\n\nRule B.\n\nRule A.\n"),
        "both appends land as separate paragraphs: {text:?}"
    );

    // A keyed append replays: the retry returns the recorded result and the
    // paragraph is not added twice.
    let mut keyed = ctx.clone();
    keyed.idempotency = Some(super::Idempotency {
        key: board_core::IdempotencyKey::parse("append-once")?,
        method: "update_board".into(),
        fingerprint: Fingerprint::from_bytes([83; 32]),
    });
    let append = || BoardPatch {
        append_instructions: Some("Rule K.".into()),
        ..BoardPatch::default()
    };
    let first = store.update_board(&keyed, b.board.id, append()).await?;
    let retry = store.update_board(&keyed, b.board.id, append()).await?;
    assert!(!first.replayed);
    assert!(retry.replayed);
    assert_eq!(retry.value, first.value);
    assert_eq!(retry.events.len(), 0);
    let text = store
        .join_board(&ctx, b.board.id)
        .await?
        .value
        .board
        .instructions;
    assert_eq!(text.as_str().matches("Rule K.").count(), 1, "{text:?}");
    Ok(())
}

/// Catalog identity, grouping, applicability, transactional creation and deletion history.
/// Catalog mutations and paging also work without item applications.
pub async fn label_catalog_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "label-catalog", 1).await?.board.id;
    let (group, bug, feature) = label_catalog_setup(store.as_ref(), &ctx, board).await?;
    let first = store
        .list_labels(board, PageRequest::new(Some(1), None)?)
        .await?;
    assert_eq!(first.items, vec![bug.clone()]);
    let rest = store
        .list_labels(board, PageRequest::new(Some(3), first.next)?)
        .await?;
    assert_eq!(rest.items.first(), Some(&feature));
    assert_eq!(rest.items.get(1), Some(&group));
    assert_eq!(rest.items.len(), 3);
    assert_eq!(rest.cursor, first.cursor);
    let renamed = store
        .update_label(
            &ctx,
            bug.id,
            LabelPatch {
                name: Some(LabelName::parse("Defect")?),
                ..LabelPatch::default()
            },
        )
        .await?;
    assert_eq!(renamed.value.version, bug.version + 1);
    assert!(
        matches!(&renamed.events[0].body, EventBody::LabelUpdated { label } if label == &renamed.value)
    );
    let deleted = store.delete_label(&ctx, group.id).await?;
    assert_eq!(deleted.events.len(), 3);
    assert!(
        matches!(&deleted.events[2].body, EventBody::LabelDeleted { label_id } if *label_id == group.id)
    );
    let labels = store.list_labels(board, PageRequest::first()).await?;
    assert_eq!(labels.cursor, deleted.cursor);
    assert!(labels.items.iter().all(|label| label.group.is_none()));
    Ok(())
}

async fn label_catalog_setup(
    store: &dyn Store,
    ctx: &WriteCtx,
    board: BoardId,
) -> CaseResult<(board_core::Label, board_core::Label, board_core::Label)> {
    let group = store.create_label(ctx, board, label("Type")?).await?.value;
    let mut bug = label("Bug")?;
    bug.group = Some(group.id);
    bug.applies_to = LabelAppliesTo::Task;
    let bug = store.create_label(ctx, board, bug).await?.value;
    let mut feature = label("Feature")?;
    feature.group = Some(group.id);
    let feature = store.create_label(ctx, board, feature).await?.value;
    let mut nested = label("nested")?;
    nested.group = Some(bug.id);
    assert!(matches!(
        store.create_label(ctx, board, nested).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .update_label(
                ctx,
                group.id,
                LabelPatch {
                    group: Some(Some(group.id)),
                    ..LabelPatch::default()
                }
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    let unicode = store
        .create_label(ctx, board, label("Änderung")?)
        .await?
        .value;
    assert_eq!(
        store
            .resolve_label(board, &LabelRef::parse("änderung")?)
            .await?,
        unicode.id
    );

    assert!(matches!(
        store.create_label(ctx, board, label("BUG")?).await,
        Err(StoreError::Conflict(ConflictReason::NameTaken))
    ));
    Ok((group, bug, feature))
}

pub async fn labels_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let b = make_board(&store, "labels", 1).await?;
    let (group, bug, feature) = label_catalog_setup(store.as_ref(), &ctx, b.board.id).await?;
    let mut new = item_input(b.board.id, None, "labels", Position::Bottom, None, None)?;
    new.labels = vec![LabelRef::Id(bug.id), LabelRef::Id(feature.id)];
    let item = store.create_item(&ctx, new, None).await?.value.item;
    assert_eq!(item.labels, vec![feature.id]);
    let before = store.head().await?;
    let failed = store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                add_labels: vec![LabelRef::parse("typo")?],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await;
    assert!(matches!(failed, Err(StoreError::NotFound { .. })));
    assert_eq!(store.head().await?, before);
    let added = store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                add_labels: vec![LabelRef::parse("new")?, LabelRef::Id(bug.id)],
                create_missing: true,
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(added.value.item.labels.len(), 2);
    assert!(!added.value.item.labels.contains(&feature.id));
    assert!(
        added
            .events
            .iter()
            .any(|e| matches!(e.body, EventBody::LabelCreated { .. }))
    );
    let mut project = item_input(b.board.id, None, "project", Position::Bottom, None, None)?;
    project.kind = ItemKind::Project;
    project.labels = vec![LabelRef::Id(bug.id)];
    assert!(matches!(
        store.create_item(&ctx, project, None).await,
        Err(StoreError::Invalid(_))
    ));
    let renamed = store
        .update_label(
            &ctx,
            bug.id,
            LabelPatch {
                name: Some(LabelName::parse("Defect")?),
                ..LabelPatch::default()
            },
        )
        .await?;
    assert_eq!(renamed.value.id, bug.id);
    assert_eq!(
        store.get_item(item.id).await?.value.card.version,
        added.value.item.version
    );
    let mut another = item_input(b.board.id, None, "another", Position::Bottom, None, None)?;
    another.labels = vec![LabelRef::Id(bug.id)];
    let another = store.create_item(&ctx, another, None).await?.value.item;
    let deleted = store.delete_label(&ctx, bug.id).await?;
    assert_eq!(
        deleted
            .events
            .iter()
            .filter(|e| matches!(&e.body,EventBody::ItemUpdated {fields,..} if fields==&["labels"]))
            .count(),
        2
    );
    assert_eq!(
        store.get_item(another.id).await?.value.card.version,
        another.version + 1
    );

    assert!(matches!(
        deleted.events.last().map(|e| &e.body),
        Some(EventBody::LabelDeleted { .. })
    ));
    assert!(
        deleted
            .events
            .iter()
            .any(|e| matches!(&e.body,EventBody::ItemUpdated {fields,..} if fields==&["labels"]))
    );
    store.delete_label(&ctx, group.id).await?;
    let catalog = store.list_labels(b.board.id, PageRequest::first()).await?;
    assert!(
        catalog
            .items
            .iter()
            .find(|l| l.id == feature.id)
            .is_some_and(|l| l.group.is_none())
    );
    let view = store
        .get_board_view(b.board.id, ItemKind::Task, 10, None)
        .await?;
    assert_eq!(view.labels, catalog.items);
    Ok(())
}

/// Bounded subscriber/member/catalog/item sets and rollback of auto-created metadata.
pub async fn bounds_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let b = make_board(&store, "bounds", 1).await?;
    let item = make_item(&store, b.board.id, None, "bounds", 1).await?.item;
    assert!(board_core::FieldKey::parse("Bad-key").is_err());
    assert!(board_core::FieldValue::parse("two\nlines").is_err());
    assert!(board_core::FieldValue::parse(" ").is_err());
    let full_fields = (0..32)
        .map(|index| {
            Ok((
                board_core::FieldKey::parse(&format!("field-{index}"))?,
                board_core::FieldValue::parse(&format!("value-{index}"))?,
            ))
        })
        .collect::<CaseResult<std::collections::BTreeMap<_, _>>>()?;
    let mut invalid_create = item_input(
        b.board.id,
        None,
        "Too many fields",
        Position::Bottom,
        None,
        None,
    )?;
    invalid_create.fields = full_fields.clone();
    invalid_create.fields.insert(
        board_core::FieldKey::parse("field-32")?,
        board_core::FieldValue::parse("value-32")?,
    );
    let before = store.head().await?;
    assert!(matches!(
        store.create_item(&ctx, invalid_create, None).await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.head().await?, before);
    store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                set_fields: full_fields,
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let before = store.head().await?;
    assert!(matches!(
        store
            .update_item(
                &ctx,
                item.id,
                ItemPatch {
                    set_fields: std::collections::BTreeMap::from([(
                        board_core::FieldKey::parse("field-32")?,
                        board_core::FieldValue::parse("value-32")?,
                    )]),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.head().await?, before);
    let mut agents = Vec::new();
    for i in 0..65 {
        agents.push(id(&context_as(
            store.as_ref(),
            &format!("subscriber-{i}"),
            2,
        )
        .await?)?);
    }
    let subscribed = store
        .add_subscribers(
            &ctx,
            item.id,
            agents[..64].to_vec(),
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(subscribed.value.subscriber_count, 64);
    let before = store.head().await?;
    assert!(matches!(
        store
            .add_subscribers(
                &ctx,
                item.id,
                vec![agents[64]],
                None,
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.head().await?, before);
    assert_eq!(
        store
            .list_members(b.board.id, PageRequest::new(Some(500), None)?)
            .await?
            .items
            .len(),
        65
    );
    let labels = (0..33)
        .map(|i| LabelRef::parse(&format!("tag-{i}")))
        .collect::<Result<Vec<_>, _>>()?;
    assert!(matches!(
        store
            .update_item(
                &ctx,
                item.id,
                ItemPatch {
                    add_labels: labels.clone(),
                    create_missing: true,
                    ..ItemPatch::default()
                },
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(
        (store
            .list_labels(b.board.id, PageRequest::first())
            .await?
            .items)
            .len(),
        0
    );
    store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                add_labels: labels[..32].to_vec(),
                create_missing: true,
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    for i in 32..500 {
        store
            .create_label(&ctx, b.board.id, label(&format!("tag-{i}"))?)
            .await?;
    }
    assert!(matches!(
        store
            .create_label(&ctx, b.board.id, label("overflow")?)
            .await,
        Err(StoreError::Invalid(_))
    ));
    // Creator + 64 subscriber members already joined. Fill through the public join command.
    for i in 0..935 {
        let member = context_as(store.as_ref(), &format!("member-{i}"), 3).await?;
        store.join_board(&member, b.board.id).await?;
    }
    let extra = context_as(store.as_ref(), "member-overflow", 3).await?;
    assert!(matches!(
        store.join_board(&extra, b.board.id).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .set_owner(
                &ctx,
                item.id,
                SetOwner {
                    owner: Some(agents[64]),
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    Ok(())
}

/// Claim-next applies all label filters and a project filter before choosing priority.
pub async fn claim_next_filters_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let b = make_board(&store, "claim-filters", 1).await?;
    let mut new = item_input(b.board.id, None, "project", Position::Bottom, None, None)?;
    new.kind = ItemKind::Project;
    let p = project_id(store.create_item(&ctx, new, None).await?.value.item.id)?;
    let tag = store
        .create_label(&ctx, b.board.id, label("ready")?)
        .await?
        .value
        .id;
    let mut owned = None;
    for (name, project, labels) in [
        ("outside", None, vec![LabelRef::Id(tag)]),
        ("untagged", Some(p), vec![]),
        ("match", Some(p), vec![LabelRef::Id(tag)]),
        ("owned", None, vec![]),
    ] {
        let mut new = item_input(
            b.board.id,
            Some(b.task_statuses[1].id),
            name,
            Position::Bottom,
            None,
            None,
        )?;
        new.project = project;
        new.labels = labels;
        let created = store.create_item(&ctx, new, None).await?.value.item.id;
        if name == "owned" {
            owned = Some(created);
        }
    }
    let owned = owned.ok_or(StoreError::NotFound { what: "item" })?;
    let mine = SetOwner {
        owner: Some(id(&ctx)?),
        ..SetOwner::default()
    };
    let owned = store
        .set_owner(&ctx, owned, mine, Precondition::default())
        .await?
        .value;
    // A claim of the caller's own next task needs the agent itself: the
    // local administrator acting for it is refused, and nothing is written.
    let agent = ctx
        .actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)?;
    let on_behalf = WriteCtx {
        actor: board_core::ActorRef::LocalAdminOnBehalfOf { agent },
        ..ctx.clone()
    };
    let before = store.head().await?;
    let refused = store
        .claim_next_task(
            &on_behalf,
            ClaimNext {
                board: b.board.id,
                owner: board_core::ClaimNextOwner::Mine,
                from: vec![b.task_statuses[1].id],
                to_status: None,
                project: None,
                labels: vec![],
                min_priority: None,
                message: None,
                reopen: false,
            },
        )
        .await;
    assert!(
        matches!(refused, Err(StoreError::Unauthorized)),
        "{refused:?}"
    );
    assert_eq!(store.head().await?.seq, before.seq);
    let after = store.get_item(owned.id).await?.value.card;
    assert_eq!(
        (after.version, after.status_id, after.owner.map(|o| o.id)),
        (owned.version, owned.status_id, Some(id(&ctx)?))
    );
    let result = store
        .claim_next_task(
            &ctx,
            ClaimNext {
                board: b.board.id,
                owner: board_core::ClaimNextOwner::Unowned(id(&ctx)?),
                from: vec![],
                to_status: None,
                project: Some(p),
                labels: vec![tag],
                min_priority: None,
                message: Some(StatusMessage::parse("started")?),
                reopen: false,
            },
        )
        .await?;
    assert_eq!(
        result.value.as_ref().map(|i| i.title.as_str()),
        Some("match")
    );
    assert!(result.events.iter().any(|e| matches!(
        &e.body,
        EventBody::ItemClaimed {
            message: Some(_),
            ..
        }
    )));
    Ok(())
}

/// Concurrent auto-joins, missing-label creation and project roll-ups are atomic.
pub async fn label_membership_counter_races_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let owner = context_as(store.as_ref(), "shared-owner", 1).await?;
    let owner = id(&owner)?;
    let b = make_board(&store, "phase-six-races", 1).await?;
    let mut project = item_input(b.board.id, None, "fan-out", Position::Bottom, None, None)?;
    project.kind = ItemKind::Project;
    let project = store.create_item(&ctx, project, None).await?.value.item;
    let pid = project_id(project.id)?;
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut jobs = tokio::task::JoinSet::new();
    for n in 0..16 {
        let store = Arc::clone(&store);
        let ctx = ctx.clone();
        let barrier = Arc::clone(&barrier);
        let mut new = item_input(
            b.board.id,
            None,
            &format!("child-{n}"),
            Position::Bottom,
            None,
            None,
        )?;
        new.project = Some(pid);
        new.owner = Some(owner);
        new.labels = vec![LabelRef::parse("Shared")?];
        new.create_missing = true;
        jobs.spawn(async move {
            barrier.wait().await;
            store.create_item(&ctx, new, None).await
        });
    }
    let mut created = Vec::new();
    let mut joins = 0;
    let mut labels = 0;
    while let Some(result) = jobs.join_next().await {
        let written = result.map_err(|e| StoreError::Internal(e.to_string()))??;
        joins += written
            .events
            .iter()
            .filter(|e| matches!(e.body, EventBody::MemberJoined { auto: true, .. }))
            .count();
        labels += written
            .events
            .iter()
            .filter(|e| matches!(e.body, EventBody::LabelCreated { .. }))
            .count();
        created.push(written.value.item);
    }
    assert_eq!(joins, 1);
    assert_eq!(labels, 1);
    assert_eq!(
        store
            .list_members(b.board.id, PageRequest::first())
            .await?
            .items
            .len(),
        2
    );
    let label = store
        .resolve_label(b.board.id, &LabelRef::parse("shared")?)
        .await?;
    assert!(
        created.iter().all(
            |item| item.labels == [label] && item.owner.as_ref().is_some_and(|a| a.id == owner)
        )
    );
    let mut numbers = created.iter().map(|i| i.number).collect::<Vec<_>>();
    numbers.sort_unstable();
    assert_eq!(numbers, (2..=17).collect::<Vec<_>>());
    let mut moves = tokio::task::JoinSet::new();
    for item in created {
        let store = Arc::clone(&store);
        let ctx = ctx.clone();
        let done = b.task_statuses[5].id;
        moves.spawn(async move {
            store
                .move_item(
                    &ctx,
                    item.id,
                    MoveTo {
                        status: done,
                        position: Position::Bottom,
                    },
                    None,
                    Precondition::default(),
                )
                .await
        });
    }
    while let Some(result) = moves.join_next().await {
        result.map_err(|e| StoreError::Internal(e.to_string()))??;
    }
    let counters = store.get_item(project.id).await?.value.card;
    assert_eq!(counters.task_count, Some(16));
    assert_eq!(counters.open_task_count, Some(0));
    assert_eq!(counters.version, project.version);
    Ok(())
}

/// Category changes reconcile item timestamps, versions, history and project roll-ups.
pub async fn status_category_completion_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let at = |now| WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    };
    let b = make_board(&store, "status-completion", 1).await?;
    let mut new = item_input(b.board.id, None, "project", Position::Bottom, None, None)?;
    new.kind = ItemKind::Project;
    let project = store.create_item(&ctx, new, None).await?.value.item;
    assert_eq!(project.status_category, Some(StatusCategory::Backlog));
    let pid = project_id(project.id)?;
    let mut new = item_input(
        b.board.id,
        Some(b.task_statuses[0].id),
        "open",
        Position::Bottom,
        None,
        None,
    )?;
    new.project = Some(pid);
    let open = store.create_item(&ctx, new, None).await?.value.item;
    assert_eq!(open.status_category, Some(StatusCategory::Backlog));
    let sibling = store
        .create_item(
            &ctx,
            item_input(
                b.board.id,
                Some(b.task_statuses[0].id),
                "sibling",
                Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let mut new = item_input(
        b.board.id,
        Some(b.task_statuses[5].id),
        "done",
        Position::Bottom,
        None,
        None,
    )?;
    new.project = Some(pid);
    new.owner = Some(id(&ctx)?);
    let (done, done_version) = {
        let item = store.create_item(&at(2), new, None).await?.value.item;
        (item.id, item.version)
    };
    let changed = store
        .update_status(
            &at(10),
            b.task_statuses[0].id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Done),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    let status_event = changed
        .events
        .iter()
        .position(|event| matches!(&event.body, EventBody::StatusUpdated { .. }))
        .ok_or_else(|| StoreError::Internal("status update event was missing".into()))?;
    let completed = store.get_item(open.id).await?.value.card;
    assert_eq!(completed.completed_at, Some(Timestamp(10)));
    assert_eq!(completed.version, open.version + 1);
    assert_eq!(completed.status_category, Some(StatusCategory::Done));
    assert_eq!(completed.status_changed_at, open.status_changed_at);
    assert!(changed.events.iter().any(|e|matches!(&e.body,EventBody::ItemUpdated {item,fields,..} if item.id==open.id && fields==&["completed_at"])));
    let category_event = changed.events.iter().find_map(|event| match &event.body {
        EventBody::ItemUpdated {
            item,
            fields,
            changes,
            ..
        } if item.id == open.id && fields == &["status_category"] => Some((item, changes)),
        _ => None,
    });
    let (category_card, changes) = category_event.ok_or_else(|| {
        StoreError::Internal("category reclassification omitted its item event".into())
    })?;
    assert!(
        changed
            .events
            .iter()
            .position(|event| matches!(
                &event.body,
                EventBody::ItemUpdated { item, fields, .. }
                    if item.id == open.id && fields == &["status_category"]
            ))
            .is_some_and(|position| position > status_event)
    );
    assert_eq!(category_card.status_category, Some(StatusCategory::Done));
    assert_eq!(category_card.version, open.version);
    assert!(changes.is_none());
    let reclassified = changed
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemUpdated {
                item,
                fields,
                changes,
                ..
            } if fields == &["status_category"] => Some((item, fields, changes)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(reclassified.len(), 2);
    assert!(reclassified.iter().any(|(item, fields, changes)| {
        item.id == sibling.id
            && item.status_category == Some(StatusCategory::Done)
            && item.version == sibling.version
            && *fields == &["status_category"]
            && changes.is_none()
    }));
    assert_eq!(
        store.get_item(project.id).await?.value.card.open_task_count,
        Some(0)
    );
    let active_category = store
        .update_status(
            &at(20),
            b.task_statuses[0].id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Active),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    let reopened = store.get_item(open.id).await?.value.card;
    assert_eq!(reopened.completed_at, None);
    assert_eq!(reopened.version, open.version + 2);
    let active_category_event = active_category
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::ItemUpdated {
                item,
                fields,
                changes,
                ..
            } if item.id == open.id && fields == &["status_category"] => Some((item, changes)),
            _ => None,
        });
    let (active_card, changes) = active_category_event.ok_or_else(|| {
        StoreError::Internal("status category event missing after reopening".into())
    })?;
    assert_eq!(active_card.status_category, Some(StatusCategory::Active));
    assert_eq!(active_card.version, completed.version);
    assert!(changes.is_none());

    let category_only = store
        .update_status(
            &at(25),
            b.task_statuses[0].id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Review),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    let review_card = store.get_item(open.id).await?.value.card;
    assert_eq!(review_card.status_category, Some(StatusCategory::Review));
    assert_eq!(review_card.version, reopened.version);
    assert!(category_only.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { item, fields, changes: None, .. }
            if item.id == open.id
                && item.version == reopened.version
                && item.status_category == Some(StatusCategory::Review)
                && fields == &["status_category"]
    )));
    store
        .update_status(
            &at(30),
            b.project_statuses[0].id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Done),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    let completed_project = store.get_item(project.id).await?.value.card;
    assert_eq!(completed_project.completed_at, Some(Timestamp(30)));
    assert_eq!(completed_project.version, project.version + 1);
    assert_eq!(
        completed_project.status_category,
        Some(StatusCategory::Done)
    );
    let owner_clocks = {
        let item = store.heartbeat_item(&at(35), done).await?.value;
        (item.owner_assigned_at, item.owner_active_at)
    };
    assert_eq!(owner_clocks, (Some(Timestamp(2)), Some(Timestamp(35))));
    store
        .update_status(
            &at(40),
            b.task_statuses[5].id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Review),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    let reopened = store.get_item(done).await?.value.card;
    assert_eq!(reopened.completed_at, None);
    assert_eq!(reopened.version, done_version + 1);
    assert_eq!(
        (reopened.owner_assigned_at, reopened.owner_active_at),
        owner_clocks
    );
    let counters = store.get_item(project.id).await?.value.card;
    assert_eq!(counters.task_count, Some(2));
    assert_eq!(counters.open_task_count, Some(2));
    assert_eq!(counters.version, completed_project.version);
    let unchanged = store
        .update_status(
            &at(41),
            b.task_statuses[5].id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Review),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    assert_eq!(unchanged.events.len(), 0);

    let reclassify_done = store
        .create_status(
            &at(50),
            b.board.id,
            ItemKind::Task,
            NewStatus {
                name: "Prior Done".parse()?,
                category: StatusCategory::Done,
                color: None,
            },
            None,
        )
        .await?
        .value;
    let relation_duplicate = make_item(&store, b.board.id, None, "reclassified duplicate", 51)
        .await?
        .item;
    let relation_canonical = make_item(&store, b.board.id, None, "reclass canonical", 52)
        .await?
        .item;
    store
        .mark_duplicate(
            &at(53),
            relation_duplicate.id,
            relation_canonical.id,
            MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    store
        .move_item(
            &at(54),
            relation_duplicate.id,
            MoveTo {
                status: reclassify_done.id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let before_reclassify = store.get_item(relation_duplicate.id).await?.value.card;
    assert_eq!(
        before_reclassify.duplicate_of.map(|of| of.id),
        Some(relation_canonical.id)
    );
    let reclassified = store
        .update_status(
            &at(55),
            reclassify_done.id,
            board_core::StatusPatch {
                category: Some(StatusCategory::Active),
                ..board_core::StatusPatch::default()
            },
        )
        .await?;
    let after_reclassify = store.get_item(relation_duplicate.id).await?.value.card;
    assert!(after_reclassify.duplicate_of.is_none());
    assert_eq!(after_reclassify.completed_at, None);
    assert_eq!(after_reclassify.version, before_reclassify.version + 1);
    let duplicate_reclass_updates = reclassified
        .events
        .iter()
        .filter(|event| {
            matches!(
                &event.body,
                EventBody::ItemUpdated { item, .. } if item.id == relation_duplicate.id
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(duplicate_reclass_updates.len(), 1);
    assert!(matches!(
        duplicate_reclass_updates.first().map(|event| &event.body),
        Some(EventBody::ItemUpdated { item, .. }) if item.completed_at.is_none()
    ));
    assert!(reclassified.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated {
            item,
            fields,
            changes: Some(changes), ..
        } if item.id == relation_duplicate.id
            && item.completed_at.is_none()
            && fields == &["status_category", "completed_at", "relations"]
            && changes.iter().any(|change| matches!(
                change,
                board_core::ItemChange::Relations { added, removed, .. }
                    if added.is_empty()
                        && removed.iter().any(|relation| relation.item.id == relation_canonical.id)
            ))
    )));
    assert!(reclassified.events.iter().any(|event| matches!(
        &event.body,
        EventBody::RelationsChanged {
            item_id,
            reason: board_core::RelationChangeReason::Reopened,
            derived: true,
            ..
        } if *item_id == relation_canonical.id
    )));
    Ok(())
}

/// Permanent-key replay is atomic, current, correctly shaped and credential-gated.
pub async fn atomic_key_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let b = make_board(&store, "atomic-key", 1).await?;
    let key = board_core::ItemKey::parse("child")?;
    let fp = Fingerprint::from_bytes([81; 32]);
    assert!(matches!(
        store
            .replay_item_key(&ctx, b.board.id, key.clone(), fp.clone())
            .await,
        Err(StoreError::NotFound { .. })
    ));
    let new = item_input(
        b.board.id,
        None,
        "initial",
        Position::Bottom,
        None,
        Some(key.as_str()),
    )?;
    let created = store
        .create_item(&ctx, new.clone(), Some(fp.clone()))
        .await?
        .value
        .item;
    let updated = store
        .update_item(
            &ctx,
            created.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("current")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let replay = store
        .replay_item_key(&ctx, b.board.id, key.clone(), fp.clone())
        .await?;
    assert!(replay.replayed);
    assert!(!replay.value.created);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(replay.value.item, updated.value.item);
    assert_eq!(replay.cursor, updated.cursor);
    assert!(matches!(
        store
            .replay_item_key(
                &ctx,
                b.board.id,
                key.clone(),
                Fingerprint::from_bytes([82; 32])
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::KeyExists { .. }))
    ));
    let outsider = context_as(store.as_ref(), "key-outsider", 1).await?;
    assert!(matches!(
        store
            .replay_item_key(&outsider, b.board.id, key.clone(), fp.clone())
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    let mut idem = ctx.clone();
    idem.idempotency = Some(super::Idempotency {
        key: board_core::IdempotencyKey::parse("key-fallback")?,
        method: "create_item".into(),
        fingerprint: fp.clone(),
    });
    let remembered = store
        .replay_item_key(&idem, b.board.id, key.clone(), fp.clone())
        .await?;
    store.delete_board(&ctx, b.board.id).await?;
    let replay = store.create_item(&idem, new, Some(fp.clone())).await?;
    // The board delete redacted the stored result: the
    // replay is the remembered card as a tombstone, with the placeholder
    // title.
    let mut redacted = remembered.value.clone();
    redacted.item.title = board_core::ItemTitle::parse("(deleted item)")?;
    redacted.item.deleted = true;
    assert_eq!(replay.value, redacted);
    assert_eq!(replay.cursor, remembered.cursor);
    assert!(replay.replayed);
    let admin = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(2),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store
        .rotate_agent_token(&admin, id(&ctx)?, board_core::TokenDigest::new([99; 32]))
        .await?;
    assert!(matches!(
        store.replay_item_key(&idem, b.board.id, key, fp).await,
        Err(StoreError::Unauthorized)
    ));
    Ok(())
}

/// Tasks resolving a board's slugs around each rename in
/// `board_aliases_contract`.
const ALIAS_RESOLVERS: usize = 32;

/// Rounds of the `alias-b` -> `alias-c` -> `alias-a` rename cycle in
/// `board_aliases_contract`, each hop raced by `ALIAS_RESOLVERS` tasks.
const ALIAS_RENAME_ROUNDS: usize = 8;

/// Rounds of each create-versus-rename race in `board_aliases_contract`.
const SLUG_RACE_ROUNDS: usize = 8;

/// One lookup that must keep naming the renamed board.
enum AliasLookup {
    Board(board_core::BoardRef),
    Item(board_core::ItemRef),
}

/// Renames `board` to `to` while `ALIAS_RESOLVERS` tasks keep resolving the
/// slugs in `held` (as a board, as `slug#n` and as `slug/alias-key`) until
/// the rename returns, then once more. Every slug in `held` names the board
/// on both sides of the commit, so every lookup must return it. A resolve
/// that read current slugs and aliases in two snapshots would miss it for a
/// slug that changes role in this commit: the old current slug becoming an
/// alias, or a reclaimed alias becoming current.
async fn rename_while_resolving(
    store: &Arc<dyn Store>,
    ctx: &WriteCtx,
    board: board_core::BoardId,
    item: (board_core::ItemId, u64),
    held: &[&'static str],
    to: &str,
) -> CaseResult<crate::Written<crate::BoardWithStatuses>> {
    let renamed = Arc::new(AtomicBool::new(false));
    let start = Arc::new(tokio::sync::Barrier::new(ALIAS_RESOLVERS + 1));
    let mut resolvers = tokio::task::JoinSet::new();
    for n in 0..ALIAS_RESOLVERS {
        let slug = held[n % held.len()];
        let lookup = match (n / held.len()) % 3 {
            0 => AliasLookup::Board(slug.parse()?),
            1 => AliasLookup::Item(format!("{slug}#{}", item.1).parse()?),
            _ => AliasLookup::Item(format!("{slug}/alias-key").parse()?),
        };
        let (store, renamed, start) = (Arc::clone(store), Arc::clone(&renamed), Arc::clone(&start));
        resolvers.spawn(async move {
            start.wait().await;
            loop {
                let done = renamed.load(Ordering::Acquire);
                match &lookup {
                    AliasLookup::Board(reference) => {
                        let resolved = store.resolve_board(reference).await;
                        assert!(
                            matches!(resolved, Ok(id) if id == board),
                            "`{slug}` lost its board around the rename: {resolved:?}"
                        );
                    }
                    AliasLookup::Item(reference) => {
                        let resolved = store.resolve_item(reference).await;
                        assert!(
                            matches!(resolved, Ok(id) if id == item.0),
                            "`{reference}` lost its item around the rename: {resolved:?}"
                        );
                    }
                }
                if done {
                    break;
                }
            }
        });
    }
    start.wait().await;
    let patch = BoardPatch {
        slug: Some(to.parse()?),
        ..BoardPatch::default()
    };
    let result = store.update_board(ctx, board, patch).await;
    renamed.store(true, Ordering::Release);
    while let Some(joined) = resolvers.join_next().await {
        joined.map_err(|e| StoreError::Internal(e.to_string()))?;
    }
    result
}

/// A create and a rename to one slug, concurrently: exactly one wins, the
/// loser gets `slug_taken` or `slug_reserved`, and the loser's board keeps
/// its slug. A create racing the rename that moves a board off that slug
/// always loses, whichever commits first.
async fn slug_create_rename_races(store: &Arc<dyn Store>, ctx: &WriteCtx) -> CaseResult {
    let lost = |result: &Result<_, StoreError>| {
        matches!(
            result,
            Err(StoreError::Conflict(
                ConflictReason::SlugTaken | ConflictReason::SlugReserved { .. }
            ))
        )
    };
    for round in 0..SLUG_RACE_ROUNDS {
        let target = format!("race-to-{round}");
        let from = format!("race-from-{round}");
        let renaming = make_board(store, &from, 1).await?.board;
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let create = {
            let (store, ctx, start) = (Arc::clone(store), ctx.clone(), Arc::clone(&start));
            let new = super::board_input(&target, None)?;
            tokio::spawn(async move {
                start.wait().await;
                store.create_board(&ctx, new).await
            })
        };
        let rename = {
            let (store, ctx, start) = (Arc::clone(store), ctx.clone(), Arc::clone(&start));
            let patch = BoardPatch {
                slug: Some(target.parse()?),
                ..BoardPatch::default()
            };
            tokio::spawn(async move {
                start.wait().await;
                store.update_board(&ctx, renaming.id, patch).await
            })
        };
        let created = create
            .await
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        let renamed = rename
            .await
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        let winner = match (&created, &renamed) {
            (Ok(created), _) if lost(&renamed) => created.value.board.id,
            (_, Ok(_)) if lost(&created) => renaming.id,
            _ => panic!("exactly one must win: {created:?} / {renamed:?}"),
        };
        assert_eq!(store.resolve_board(&target.parse()?).await?, winner);
        let kept = store.get_board(renaming.id).await?.value.board.slug;
        if winner == renaming.id {
            assert_eq!(kept.as_str(), target);
        } else {
            assert_eq!(kept.as_str(), from);
        }

        // Now the holder of `target` moves away while a create takes it.
        let holder = winner;
        let away = format!("race-away-{round}");
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let create = {
            let (store, ctx, start) = (Arc::clone(store), ctx.clone(), Arc::clone(&start));
            let new = super::board_input(&target, None)?;
            tokio::spawn(async move {
                start.wait().await;
                store.create_board(&ctx, new).await
            })
        };
        let rename = {
            let (store, ctx, start) = (Arc::clone(store), ctx.clone(), Arc::clone(&start));
            let patch = BoardPatch {
                slug: Some(away.parse()?),
                ..BoardPatch::default()
            };
            tokio::spawn(async move {
                start.wait().await;
                store.update_board(&ctx, holder, patch).await
            })
        };
        let created = create
            .await
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        rename
            .await
            .map_err(|e| StoreError::Internal(e.to_string()))??;
        assert!(
            matches!(
                &created,
                Err(StoreError::Conflict(ConflictReason::SlugTaken))
            ) || matches!(
                &created,
                Err(StoreError::Conflict(ConflictReason::SlugReserved { board })) if *board == holder
            ),
            "{created:?}"
        );
        assert_eq!(store.resolve_board(&target.parse()?).await?, holder);
    }
    Ok(())
}

/// Former slugs reserve a board's identity and resolve atomically through renames.
pub async fn board_aliases_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "alias-a", 1).await?.board;
    let other = make_board(&store, "alias-other", 1).await?.board;
    assert_eq!(
        store.get_board(board.id).await?.value.aliases,
        Vec::<board_core::BoardSlug>::new()
    );
    let item = store
        .create_item(
            &ctx,
            item_input(
                board.id,
                None,
                "alias item",
                Position::Bottom,
                None,
                Some("alias-key"),
            )?,
            Some(Fingerprint::from_bytes([65; 32])),
        )
        .await?
        .value
        .item;
    // a -> b -> c, then round and round: from the second hop to `alias-a` on,
    // every hop reclaims an alias (which becomes current) while the current
    // slug becomes an alias. It ends on `alias-b`.
    let mut held = vec!["alias-a"];
    let hops = (0..ALIAS_RENAME_ROUNDS)
        .flat_map(|_| ["alias-b", "alias-c", "alias-a"])
        .chain(["alias-b"]);
    for slug in hops {
        let old = store.get_board(board.id).await?.value.board.slug;
        let renamed =
            rename_while_resolving(&store, &ctx, board.id, (item.id, item.number), &held, slug)
                .await?;
        assert!(
            matches!(&renamed.events[0].body, EventBody::BoardUpdated { previous_slug: Some(previous), board: current, .. } if previous == &old && current.slug.as_str() == slug)
        );
        if !held.contains(&slug) {
            held.push(slug);
        }
    }
    assert_eq!(
        store
            .get_board(board.id)
            .await?
            .value
            .aliases
            .iter()
            .map(board_core::BoardSlug::as_str)
            .collect::<Vec<_>>(),
        vec!["alias-a", "alias-c"]
    );
    for slug in ["alias-a", "alias-b", "alias-c"] {
        let resolved = store.resolve_board(&slug.parse()?).await?;
        assert_eq!(store.get_board(resolved).await?.value.board.id, board.id);
        assert_eq!(
            store
                .resolve_item(&format!("{slug}#{}", item.number).parse()?)
                .await?,
            item.id
        );
        assert_eq!(
            store
                .resolve_item(&format!("{slug}/alias-key").parse()?)
                .await?,
            item.id
        );
    }
    // Both a create and another board's rename must respect the reservation,
    // for every former slug, including one a reclaim left behind (alias-a).
    for slug in ["alias-a", "alias-c"] {
        assert!(
            matches!(store.create_board(&ctx, super::board_input(slug, None)?).await, Err(StoreError::Conflict(ConflictReason::SlugReserved { board: owner })) if owner == board.id)
        );
        assert!(
            matches!(store.update_board(&ctx, other.id, BoardPatch { slug: Some(slug.parse()?), ..BoardPatch::default() }).await, Err(StoreError::Conflict(ConflictReason::SlugReserved { board: owner })) if owner == board.id)
        );
    }
    // The current slug is taken, not reserved.
    assert!(matches!(
        store
            .create_board(&ctx, super::board_input("alias-b", None)?)
            .await,
        Err(StoreError::Conflict(ConflictReason::SlugTaken))
    ));
    // The refusals changed nothing.
    assert_eq!(
        store.get_board(other.id).await?.value.board.slug.as_str(),
        "alias-other"
    );
    store
        .update_board(
            &ctx,
            board.id,
            BoardPatch {
                slug: Some("alias-a".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert!(
        matches!(store.update_board(&ctx, other.id, BoardPatch { slug: Some("alias-b".parse()?), ..BoardPatch::default() }).await, Err(StoreError::Conflict(ConflictReason::SlugReserved { board: owner })) if owner == board.id)
    );
    for slug in ["alias-a", "alias-b", "alias-c"] {
        assert_eq!(store.resolve_board(&slug.parse()?).await?, board.id);
    }
    store.delete_board(&ctx, board.id).await?;
    for slug in ["alias-a", "alias-b", "alias-c"] {
        assert!(matches!(
            store.resolve_board(&slug.parse()?).await,
            Err(StoreError::NotFound { .. })
        ));
        store
            .create_board(&ctx, super::board_input(slug, None)?)
            .await?;
    }
    exercise_board_alias_release(&store, &ctx).await?;
    board_alias_cap_contract(&store, &ctx).await?;
    slug_create_rename_races(&store, &ctx).await
}

pub async fn board_alias_release_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context(store.as_ref(), 1).await?;
    exercise_board_alias_release(&store, &ctx).await
}

/// An exact keyed retry of a released alias returns the stored result while
/// the caller is an admin of the board, with the alias free or naming
/// another board. A retry after the caller lost the admin role, and a
/// different request with the same key, are refused. The refusal for a
/// board the caller cannot see is not found.
pub async fn released_alias_keyed_retry_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    use board_core::BoardRef;

    async fn retry(
        store: &Arc<dyn Store>,
        member: AgentId,
        ctx: &WriteCtx,
        target: BoardRef,
    ) -> CaseResult<Option<crate::StoredResult>> {
        run(
            member,
            "release_board_alias",
            Target::AdminBoard(target),
            store.lookup_scoped_idempotency(ctx),
        )
        .await
    }

    let owner = context_as(store.as_ref(), "retry-owner", 1).await?;
    let backup = context_as(store.as_ref(), "retry-backup", 2).await?;
    let rival = context_as(store.as_ref(), "retry-rival", 3).await?;
    let owner_id = id(&owner)?;
    let local = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        ..owner.clone()
    };
    let board = store
        .create_board(&owner, super::board_input("retry-alias", None)?)
        .await?
        .value
        .board
        .id;
    store
        .update_board(
            &owner,
            board,
            BoardPatch {
                slug: Some("retry-board".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    store
        .add_member(
            &owner,
            board,
            AgentLookup::Id(id(&backup)?),
            Some(BoardRole::Admin),
        )
        .await?;
    store
        .create_board(&rival, super::board_input("retry-hidden", None)?)
        .await?;
    let mut keyed = owner.clone();
    keyed.idempotency = Some(super::Idempotency {
        key: "release-retry".parse()?,
        method: "release_board_alias".into(),
        fingerprint: Fingerprint::from_bytes([108; 32]),
    });
    let alias: BoardRef = "retry-alias".parse()?;

    store.set_admin_grants_only(true);
    let first = run(
        owner_id,
        "release_board_alias",
        Target::AdminBoard(alias.clone()),
        async {
            let resolved = store.resolve_board(&alias).await?;
            store
                .release_board_alias(&keyed, resolved, "retry-alias".parse()?)
                .await
        },
    )
    .await?;
    assert!(!first.replayed);
    let stored = |result: Option<crate::StoredResult>| -> CaseResult {
        let result =
            result.ok_or_else(|| StoreError::Internal("the keyed result is missing".into()))?;
        assert_eq!(result.cursor, first.cursor);
        assert_eq!(result.value["board"]["id"], board.to_string());
        Ok(())
    };
    // The released alias is free.
    stored(retry(&store, owner_id, &keyed, alias.clone()).await?)?;
    let mut other = keyed.clone();
    if let Some(identity) = &mut other.idempotency {
        identity.fingerprint = Fingerprint::from_bytes([109; 32]);
    }
    assert!(matches!(
        retry(&store, owner_id, &other, BoardRef::Id(board)).await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));
    assert!(matches!(
        retry(&store, owner_id, &other, "retry-hidden".parse()?).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    store.set_admin_grants_only(false);

    // The released alias names another board that the caller can see.
    let reassigned = store
        .create_board(&rival, super::board_input("retry-alias", None)?)
        .await?
        .value
        .board
        .id;
    store.join_board(&owner, reassigned).await?;
    store.set_admin_grants_only(true);
    stored(retry(&store, owner_id, &keyed, alias.clone()).await?)?;
    store.set_admin_grants_only(false);

    store
        .set_member_role(&local, board, AgentLookup::Id(owner_id), BoardRole::Member)
        .await?;
    store.set_admin_grants_only(true);
    assert!(matches!(
        retry(&store, owner_id, &keyed, alias).await,
        Err(StoreError::Forbidden(crate::ForbiddenReason::AdminRequired { board: denied }))
            if denied == board
    ));
    store.set_admin_grants_only(false);
    Ok(())
}

async fn exercise_board_alias_release(store: &Arc<dyn Store>, ctx: &WriteCtx) -> CaseResult {
    let board = make_board(store, "release-a", 1).await?.board;
    let other = make_board(store, "release-other", 1).await?.board;
    store
        .update_board(
            ctx,
            board.id,
            BoardPatch {
                slug: Some("release-b".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    store
        .update_board(
            ctx,
            board.id,
            BoardPatch {
                slug: Some("release-c".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(
        store.get_board(board.id).await?.value.aliases,
        vec!["release-a".parse()?, "release-b".parse()?]
    );

    let member = context_as(store.as_ref(), "release-member", 2).await?;
    store.join_board(&member, board.id).await?;
    let head = store.head().await?;
    assert!(matches!(
        store
            .release_board_alias(&member, board.id, "release-a".parse()?)
            .await,
        Err(StoreError::Forbidden(crate::ForbiddenReason::AdminRequired { board: denied }))
            if denied == board.id
    ));
    assert_eq!(store.head().await?, head);
    assert_eq!(store.get_board(board.id).await?.value.aliases.len(), 2);

    assert!(matches!(
        store
            .release_board_alias(ctx, board.id, "release-nope".parse()?)
            .await,
        Err(StoreError::NotFound {
            what: "board alias"
        })
    ));
    assert!(matches!(
        store
            .release_board_alias(ctx, other.id, "release-b".parse()?)
            .await,
        Err(StoreError::NotFound {
            what: "board alias"
        })
    ));

    let mut keyed = ctx.clone();
    keyed.idempotency = Some(super::Idempotency {
        key: board_core::IdempotencyKey::parse("release-alias-once")?,
        method: "release_board_alias".into(),
        fingerprint: Fingerprint::from_bytes([107; 32]),
    });
    let (first, retry) = tokio::join!(
        store.release_board_alias(&keyed, board.id, "release-a".parse()?),
        store.release_board_alias(&keyed, board.id, "release-a".parse()?),
    );
    let first = first?;
    let retry = retry?;
    assert_ne!(first.replayed, retry.replayed);
    assert_eq!(first.value, retry.value);
    assert_eq!(first.cursor, retry.cursor);
    assert_eq!(first.events.len() + retry.events.len(), 1);
    let emitted = if first.events.is_empty() {
        &retry.events
    } else {
        &first.events
    };
    assert!(matches!(
        &emitted[0].body,
        EventBody::BoardUpdated { previous_slug: None, released_alias: Some(alias), fields, changes, .. }
            if fields == &["aliases"]
                && alias == &"release-a".parse()?
                && changes.is_empty()
    ));
    assert_eq!(first.value.aliases, vec!["release-b".parse()?]);
    assert!(first.replayed || retry.replayed);
    assert_eq!(first.events.len() + retry.events.len(), 1);
    assert!(matches!(
        store.resolve_board(&"release-a".parse()?).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    store
        .create_board(ctx, super::board_input("release-a", None)?)
        .await?;

    store
        .release_board_alias(ctx, board.id, "release-b".parse()?)
        .await?;
    store
        .update_board(
            ctx,
            other.id,
            BoardPatch {
                slug: Some("release-b".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(store.resolve_board(&"release-b".parse()?).await?, other.id);
    Ok(())
}

async fn board_alias_cap_contract(store: &Arc<dyn Store>, ctx: &WriteCtx) -> CaseResult {
    let board = make_board(store, "cap-start", 1).await?.board;
    for index in 0..board_core::limits::MAX_BOARD_ALIASES {
        let slug = format!("cap-{index}").parse()?;
        store
            .update_board(
                ctx,
                board.id,
                BoardPatch {
                    slug: Some(slug),
                    ..BoardPatch::default()
                },
            )
            .await?;
    }
    let before = store.get_board(board.id).await?.value;
    assert_eq!(before.aliases.len(), 32);
    let head = store.head().await?;
    assert!(matches!(
        store
            .update_board(
                ctx,
                board.id,
                BoardPatch {
                    slug: Some("cap-overflow".parse()?),
                    ..BoardPatch::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::TooManyAliases {
            limit: 32
        }))
    ));
    assert_eq!(store.head().await?, head);
    let unchanged = store.get_board(board.id).await?.value;
    assert_eq!(unchanged.board.slug, before.board.slug);
    assert_eq!(unchanged.aliases.len(), 32);

    let reclaimed = store
        .update_board(
            ctx,
            board.id,
            BoardPatch {
                slug: Some("cap-0".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(reclaimed.value.board.slug.as_str(), "cap-0");
    assert_eq!(reclaimed.value.aliases.len(), 32);
    store
        .release_board_alias(ctx, board.id, "cap-1".parse()?)
        .await?;
    let renamed = store
        .update_board(
            ctx,
            board.id,
            BoardPatch {
                slug: Some("cap-after-release".parse()?),
                ..BoardPatch::default()
            },
        )
        .await?;
    assert_eq!(renamed.value.board.slug.as_str(), "cap-after-release");
    assert_eq!(renamed.value.aliases.len(), 32);
    Ok(())
}

/// The local administrator at `at`.
fn local_admin(at: i64) -> WriteCtx {
    WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        now: Timestamp(at),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

/// Registers an agent at `at` and returns its context.
async fn register_agent_at(
    store: &dyn Store,
    (name, byte): (&str, u8),
    at: i64,
    parent: Option<AgentId>,
    ttl_secs: Option<u64>,
) -> CaseResult<WriteCtx> {
    use board_core::{ActorRef, AgentKind, AgentName, AgentRef, NewAgent, TokenDigest};
    let (name, parent) = (AgentName::parse(name)?, parent.map(AgentLookup::Id));
    #[rustfmt::skip]
    let new = NewAgent {
        name, parent, ttl_secs, kind: AgentKind::Agent, display_name: None, harness: None,
        harness_ref: None, delivery_channels: Vec::new(),
    };
    let (token_digest, admin) = (TokenDigest::new([byte; 32]), local_admin(at));
    let agent = store.register_agent(&admin, new, token_digest).await?.value;
    let agent = AgentRef::from(&agent);
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent,
            token_digest,
        },
        ..admin
    })
}

pub async fn hosted_retained_owner_claim_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};

    let member = context(store.as_ref(), 1).await?;
    let owner = context_as(store.as_ref(), "retained-owner", 1).await?;
    let board = make_board(&store, "retained-claim", 1).await?.board.id;
    store.join_board(&owner, board).await?;
    let item = make_item(&store, board, None, "Retained claim", 2)
        .await?
        .item
        .id;
    let claim = ClaimItem {
        owner: id(&owner)?,
        to_status: None,
        message: None,
        steal: false,
        reopen: false,
    };
    store
        .claim_item(&owner, item, claim.clone(), Precondition::default())
        .await?;
    store.set_admin_grants_only(true);
    store
        .remove_member(&local_admin(3), board, AgentLookup::Id(claim.owner), false)
        .await?;
    let retained = store.get_item(item).await?.value.card.owner;
    assert_eq!(retained.map(|agent| agent.id), Some(claim.owner));
    let result = run(
        id(&member)?,
        "claim_item",
        Target::Item(ItemRef::Id(item), None),
        store.claim_item(&member, item, claim, Precondition::default()),
    )
    .await;
    store.set_admin_grants_only(false);
    assert!(matches!(
        result,
        Err(StoreError::Forbidden(crate::ForbiddenReason::ProposedOwnerNotMember { board: denied }))
            if denied == board
    ));
    Ok(())
}

async fn hosted_create_ledger(store: &dyn Store, board: BoardId, member: &WriteCtx) -> CaseResult {
    use crate::write_scope::{Target, run};
    use board_core::ItemKey;

    let fingerprint = Fingerprint::from_bytes([56; 32]);
    let first =
        super::context_with_idempotency(store, 1, "first", "create_item", fingerprint.clone())
            .await?;
    let other_key =
        super::context_with_idempotency(store, 1, "second", "create_item", fingerprint).await?;
    let other_agent = WriteCtx {
        idempotency: first.idempotency.clone(),
        ..member.clone()
    };
    let create = async |ctx: &WriteCtx, key: &ItemKey, resolve: bool| {
        let mut input = item_input(
            board,
            None,
            "Scope replay item",
            Position::Bottom,
            None,
            None,
        )?;
        input.key = Some(key.clone());
        run(
            id(ctx)?,
            "create_item",
            Target::Board(BoardRef::Id(board)),
            async {
                if resolve {
                    store
                        .resolve_item(&ItemRef::Key(BoardRef::Id(board), key.clone()))
                        .await?;
                }
                store
                    .create_item(ctx, input, Some(Fingerprint::from_bytes([57; 32])))
                    .await
            },
        )
        .await
    };
    let key = ItemKey::parse("real-key")?;
    let created = create(&first, &key, false).await?;
    assert!(created.value.created && !created.replayed);
    let retry = create(&first, &key, true).await?;
    assert!(retry.replayed && retry.value.created && retry.events.is_empty());
    assert_eq!(retry.value.item.id, created.value.item.id);
    let different = ItemKey::parse("other-key")?;
    let second = create(member, &different, false).await?;
    assert_ne!(second.value.item.id, created.value.item.id);
    assert!(matches!(
        create(&first, &different, true).await,
        Err(StoreError::NotFound { what: "item" })
    ));
    for ctx in [&other_key, &other_agent] {
        let existing = create(ctx, &key, false).await?;
        assert!(!existing.value.created);
        assert_eq!(existing.value.item.id, created.value.item.id);
        assert!(matches!(
            create(ctx, &key, true).await,
            Err(StoreError::NotFound { what: "item" })
        ));
    }
    Ok(())
}

/// A hosted keyed create that is sent again resolves the key's item for
/// the member and replays it in the write transaction: the same
/// fingerprint answers the item, another one conflicts, and a grant lost
/// after the key resolved hides it.
pub async fn hosted_keyed_create_retry_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    use board_core::ItemKey;
    let member = context_as(store.as_ref(), "hosted-key-member", 1).await?;
    let member_id = id(&member)?;
    let board = make_board(&store, "hosted-key-retry", 1).await?.board.id;
    store.join_board(&member, board).await?;
    store.set_admin_grants_only(true);
    hosted_create_ledger(store.as_ref(), board, &member).await?;
    let key = ItemKey::parse("hosted/retry")?;
    let first = Fingerprint::from_bytes([41; 32]);
    let target = || Target::Board(BoardRef::Id(board));
    // As the daemon does: resolve the key for the member, then create.
    let create = |fingerprint: Fingerprint| {
        let (store, member) = (Arc::clone(&store), member.clone());
        let key = key.clone();
        run(member_id, "create_item", target(), async move {
            let reference = ItemRef::Key(BoardRef::Id(board), key.clone());
            let existing = store.resolve_item(&reference).await.ok();
            let mut new = item_input(board, None, "Keyed", Position::Bottom, None, None)?;
            new.kind = ItemKind::Project;
            new.appearance.icon = Some("folder".into());
            new.key = Some(key);
            if let Some(item) = existing {
                new.position = Position::Before(item);
            }
            store.create_item(&member, new, Some(fingerprint)).await
        })
    };
    let created = create(first.clone()).await?;
    assert!(created.value.created);
    let item = created.value.item.id;
    let retried = create(first.clone()).await?;
    assert!(!retried.value.created && retried.replayed && retried.events.is_empty());
    assert_eq!(retried.value.item.id, item);
    assert_eq!(
        retried.value.item.appearance.icon.as_deref(),
        Some("folder")
    );
    let other = create(Fingerprint::from_bytes([42; 32])).await;
    assert!(
        matches!(other, Err(StoreError::Conflict(ConflictReason::KeyExists { item: found })) if found == item),
        "{other:?}"
    );
    // The key resolves while the member has its grant; the write runs after
    // the grant is gone.
    let admin = local_admin(1);
    let revoked = run(member_id, "create_item", target(), async {
        let reference = ItemRef::Key(BoardRef::Id(board), key.clone());
        assert_eq!(store.resolve_item(&reference).await?, item);
        let lookup = AgentLookup::Id(member_id);
        store.remove_member(&admin, board, lookup, false).await?;
        let mut new = item_input(board, None, "Keyed", Position::Before(item), None, None)?;
        new.kind = ItemKind::Project;
        new.appearance.icon = Some("folder".into());
        new.key = Some(key.clone());
        store.create_item(&member, new, Some(first.clone())).await
    })
    .await;
    assert!(
        matches!(revoked, Err(StoreError::NotFound { .. })),
        "{revoked:?}"
    );
    store.set_admin_grants_only(false);
    Ok(())
}

/// Concurrent retries check access to the saved card before reporting a key
/// conflict. They leave the event sequence unchanged.
pub async fn hosted_existing_key_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};

    let source = make_board(&store, "replay-source", 1).await?.board.id;
    let destination = make_board(&store, "replay-destination", 1).await?.board.id;
    let mut member = context_as(store.as_ref(), "replay-member", 1).await?;
    let member_id = id(&member)?;
    store.join_board(&member, source).await?;
    let new = item_input(source, None, "Task", Position::Bottom, None, Some("task"))?;
    let fingerprint = Fingerprint::from_bytes([64; 32]);
    let created = store
        .create_item(
            &context(store.as_ref(), 2).await?,
            new.clone(),
            Some(fingerprint.clone()),
        )
        .await?;
    assert!(created.value.created);
    let item = created.value.item.id;

    store.set_admin_grants_only(true);
    let identity = crate::Idempotency {
        key: "create-retry".parse()?,
        method: "create_item".into(),
        fingerprint: fingerprint.clone(),
    };
    member.idempotency = Some(identity.clone());
    let target = || Target::Board(BoardRef::Id(source));
    let create = async |ctx: &WriteCtx, input, fingerprint| {
        run(
            member_id,
            "create_item",
            target(),
            store.create_item(ctx, input, Some(fingerprint)),
        )
        .await
    };
    let existing = create(&member, new.clone(), fingerprint).await?;
    assert!(!existing.value.created);
    assert_eq!(existing.value.item.id, item);

    let changed = Fingerprint::from_bytes([65; 32]);
    member.idempotency = Some(crate::Idempotency {
        fingerprint: changed.clone(),
        ..identity
    });
    let lookup = || {
        run(
            member_id,
            "create_item",
            target(),
            store.lookup_scoped_idempotency(&member),
        )
    };
    let mut updated = new;
    updated.title = board_core::ItemTitle::parse("Updated task")?;
    let retry = || create(&member, updated.clone(), changed.clone());
    let before = store.head().await?;
    let (stored, first, second) = tokio::join!(lookup(), retry(), retry());
    let conflict = StoreError::Conflict(ConflictReason::IdempotencyKeyReused);
    for result in [first, second] {
        assert_eq!(result, Err(conflict.clone()));
    }
    assert_eq!(stored, Err(conflict));
    assert_eq!(store.head().await?, before);

    store
        .move_item_board(
            &local_admin(3),
            item,
            destination,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    let before = store.head().await?;
    let (stored, first, second) = tokio::join!(lookup(), retry(), retry());
    let missing = StoreError::NotFound { what: "item" };
    for result in [first, second] {
        assert_eq!(result, Err(missing.clone()));
    }
    assert_eq!(stored, Err(missing));
    assert_eq!(store.head().await?, before);
    store.set_admin_grants_only(false);
    Ok(())
}

/// Unknown, disabled and expired `@handles` stay plain text in an item's
/// title and description, and each write reports them as unresolved.
pub async fn unresolved_mentions_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{
        AgentName, Description, ItemTitle, UnresolvedMention, UnresolvedMentionReason as Reason,
    };
    let now = Timestamp::now().0;
    let creator = context(store.as_ref(), now).await?;
    let made = make_board(&store, "unresolved-mentions", now).await?;
    let board = made.board.id;
    let disabled = register_agent_at(store.as_ref(), ("mention-disabled", 91), now, None, None);
    store
        .disable_agent(&local_admin(now), id(&disabled.await?)?)
        .await?;
    let expired = ("mention-expired", 92);
    register_agent_at(store.as_ref(), expired, now - 120_000, None, Some(60)).await?;
    let unresolved = |names: &[(&str, Reason)]| -> CaseResult<Vec<UnresolvedMention>> {
        names
            .iter()
            .map(|(name, reason)| {
                Ok(UnresolvedMention {
                    name: AgentName::parse(name)?,
                    reason: *reason,
                })
            })
            .collect()
    };
    let mut new = item_input(
        board,
        None,
        "Ask @nobody-here",
        Position::Bottom,
        None,
        None,
    )?;
    new.description =
        Description::parse("cc @mention-disabled, @mention-expired and @nobody-here")?;
    let created = store.create_item(&creator, new, None).await?.value;
    let expected = unresolved(&[
        ("nobody-here", Reason::Unknown),
        ("mention-disabled", Reason::Disabled),
        ("mention-expired", Reason::Disabled),
    ])?;
    assert_eq!(created.mentions.unresolved_mentions, expected);
    let id = created.item.id;
    let detail = store.get_item(id).await?.value;
    assert_eq!(detail.card.title.as_str(), "Ask @nobody-here");
    assert_eq!(
        detail.description.as_str(),
        "cc @mention-disabled, @mention-expired and @nobody-here"
    );
    assert_eq!(detail.mentions, Vec::new());

    let title = Some(ItemTitle::parse("Ask @mention-expired again")?);
    let patch = ItemPatch {
        title,
        ..ItemPatch::default()
    };
    let none = Precondition::default();
    let updated = store.update_item(&creator, id, patch, none).await?.value;
    assert_eq!(
        updated.mentions.unresolved_mentions,
        unresolved(&[("mention-expired", Reason::Disabled)])?
    );
    assert_eq!(updated.item.title.as_str(), "Ask @mention-expired again");
    Ok(())
}

/// A member reads an item and resolves its statuses in one snapshot; an
/// outsider, a missing item and a missing status are refused.
pub async fn member_item_statuses_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{StatusName, StatusRef};
    let member = id(&context(store.as_ref(), 1).await?)?;
    let outsider = id(&context_as(store.as_ref(), "statuses-outsider", 1).await?)?;
    let made = make_board(&store, "member-item-statuses", 1).await?;
    let item = make_item(&store, made.board.id, None, "Statuses", 2)
        .await?
        .item
        .id;
    let name = |name: &str| StatusName::parse(name).map(StatusRef::Name);
    let (backlog, done, unknown) = (name("backlog")?, name("done")?, name("no-such-status")?);
    let of = |category| {
        made.task_statuses
            .iter()
            .find(|s| s.category == category)
            .map(|s| s.id)
    };
    let by_id = ItemRef::Id(item);
    let (detail, statuses) = store
        .get_item_and_statuses_for_member(&by_id, [Some(&backlog), Some(&done)], member)
        .await?;
    assert_eq!(detail.value.card.id, item);
    assert_eq!(
        statuses,
        [of(StatusCategory::Backlog), of(StatusCategory::Done)]
    );
    let (_, statuses) = store
        .get_item_and_statuses_for_member(&by_id, [None, Some(&done)], member)
        .await?;
    assert_eq!(statuses, [None, of(StatusCategory::Done)]);
    let outside = store.get_item_and_statuses_for_member(&by_id, [None, None], outsider);
    let outside = outside.await;
    assert!(
        matches!(outside, Err(StoreError::NotFound { .. })),
        "{outside:?}"
    );
    let missing = ItemRef::Number(BoardRef::Id(made.board.id), 999);
    let absent = store.get_item_and_statuses_for_member(&missing, [None, None], member);
    let absent = absent.await;
    assert!(
        matches!(absent, Err(StoreError::NotFound { .. })),
        "{absent:?}"
    );
    let status = store.get_item_and_statuses_for_member(&by_id, [Some(&unknown), None], member);
    let status = status.await;
    assert!(
        matches!(status, Err(StoreError::NotFound { what: "status" })),
        "{status:?}"
    );
    Ok(())
}

/// Expiring a delegate that owns a task releases the task in the expiry
/// transaction, and the next sweep has nothing left to expire.
pub async fn expired_item_owner_release_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{
        ActorRef, AgentKind, AgentName, AgentState, HandOffReason as Reason, NewAgent,
        ReleaseDetail, TokenDigest,
    };
    // Expiry is checked at the request time or the store clock, whichever
    // is greater.
    let now = Timestamp::now().0;
    let creator = context(store.as_ref(), now).await?;
    let board = make_board(&store, "expired-item-owner", now)
        .await?
        .board
        .id;
    let admin = |at: i64| WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(at),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let delegate = NewAgent {
        name: AgentName::parse("expired-item-owner-delegate")?,
        parent: Some(AgentLookup::Id(id(&creator)?)),
        ttl_secs: Some(60),
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    };
    let digest = TokenDigest::new([97; 32]);
    let delegate = store
        .register_agent(&admin(now - 120_000), delegate, digest)
        .await?
        .value
        .id;
    let item = make_item(&store, board, None, "Owned by an expired delegate", now)
        .await?
        .item;
    let assign = SetOwner {
        owner: Some(delegate),
        ..SetOwner::default()
    };
    let assigned = store
        .set_owner(&creator, item.id, assign, Precondition::default())
        .await?
        .value;
    assert_eq!(assigned.owner.map(|o| o.id), Some(delegate));

    let expired = store.expire_agents(&admin(now), 10).await?;
    assert_eq!(expired.value, vec![delegate]);
    let releases: Vec<_> = expired
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemReleased {
                item,
                previous_owner,
                reason,
                detail,
                ..
            } => Some((item.id, previous_owner.id, *reason, *detail)),
            _ => None,
        })
        .collect();
    let release = (
        item.id,
        delegate,
        Some(Reason::AgentDisabled),
        Some(ReleaseDetail::Expired),
    );
    assert_eq!(releases, vec![release]);
    let after = store.get_item(item.id).await?.value.card;
    assert!(after.owner.is_none() && after.claimed_at.is_none() && after.owner_active_at.is_none());
    assert_eq!(
        (after.status_id, after.version),
        (assigned.status_id, assigned.version + 1)
    );
    let state = store.get_agent(&AgentLookup::Id(delegate)).await?.state;
    assert_eq!(state, AgentState::Disabled);

    // Nothing is left to expire: the sweep does not stall on the owner.
    let again = store.expire_agents(&admin(now + 1), 10).await?;
    assert!(again.value.is_empty() && again.events.is_empty());
    assert_eq!(store.next_agent_expiry().await?, None);
    Ok(())
}

/// Only the member who deleted the tree can replay the count and erasure source.
/// Both replay paths require the current board grant.
pub async fn hosted_keyed_item_delete_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};

    let board = make_board(&store, "hosted-item-delete", 1).await?.board.id;
    let root = make_item(&store, board, None, "root", 2).await?.item.id;
    let ItemId::Task(parent) = root else {
        return Err(StoreError::Invalid("task fixture expected".into()));
    };
    let child = item_input(
        board,
        None,
        "child",
        Position::default(),
        Some(parent),
        None,
    )?;
    store
        .create_item(&context(store.as_ref(), 3).await?, child, None)
        .await?;
    let mut member = context_as(store.as_ref(), "delete-member", 4).await?;
    let mut other = context_as(store.as_ref(), "delete-other", 4).await?;
    store.join_board(&member, board).await?;
    store.join_board(&other, board).await?;
    let member_id = id(&member)?;
    let local = WriteCtx {
        actor: board_core::ActorRef::LocalAdmin,
        ..context(store.as_ref(), 5).await?
    };
    member.idempotency = Some(crate::Idempotency {
        key: "hosted-item-delete".parse()?,
        method: "delete_item".into(),
        fingerprint: Fingerprint::from_bytes([62; 32]),
    });
    other.idempotency.clone_from(&member.idempotency);
    store.set_admin_grants_only(true);
    let target = || Target::Item(ItemRef::Id(root), None);
    let delete = || {
        run(
            member_id,
            "delete_item",
            target(),
            store.delete_item(&member, root, true, false, Precondition::default()),
        )
    };
    let lookup = || {
        run(
            member_id,
            "delete_item",
            target(),
            store.lookup_scoped_idempotency(&member),
        )
    };
    let deleted = delete().await?;
    assert!(!deleted.replayed);
    assert_eq!(deleted.value, 2);
    let source = Some(crate::ErasureSource::Item(root));
    let saved = lookup()
        .await?
        .ok_or(StoreError::NotFound { what: "replay" })?;
    assert_eq!(saved.value, serde_json::json!(2));
    assert_eq!(saved.erasure, source);
    assert_eq!(saved.cursor, deleted.cursor);
    let replay = delete().await?;
    assert!(replay.replayed && replay.events.is_empty());
    assert_eq!(replay.value, 2);
    assert_eq!(replay.erasure, source);
    assert_eq!(replay.cursor, deleted.cursor);
    let foreign = run(
        id(&other)?,
        "delete_item",
        target(),
        store.lookup_scoped_idempotency(&other),
    );
    assert_eq!(foreign.await?, None);
    store
        .remove_member(&local, board, AgentLookup::Id(member_id), false)
        .await?;
    assert!(matches!(lookup().await, Err(StoreError::NotFound { .. })));
    assert!(matches!(delete().await, Err(StoreError::NotFound { .. })));
    store.set_admin_grants_only(false);
    Ok(())
}

/// A member's keyed board delete replays from the saved proof of its own
/// request after the board is gone, by id and by slug. Another agent with
/// the same key reads no answer.
pub async fn hosted_keyed_board_delete_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    for (now, by_slug) in [(1, false), (10, true)] {
        let slug = if by_slug {
            "hosted-delete-slug"
        } else {
            "hosted-delete-id"
        };
        let board = make_board(&store, slug, now).await?.board.id;
        let mut member = context_as(store.as_ref(), &format!("{slug}-member"), now).await?;
        let member_id = id(&member)?;
        let local = WriteCtx {
            actor: board_core::ActorRef::LocalAdmin,
            ..context(store.as_ref(), now).await?
        };
        let lookup = AgentLookup::Id(member_id);
        store
            .add_member(&local, board, lookup, Some(BoardRole::Admin))
            .await?;
        member.idempotency = Some(crate::Idempotency {
            key: "hosted-board-delete".parse()?,
            method: "delete_board".into(),
            fingerprint: Fingerprint::from_bytes([61; 32]),
        });
        let reference = if by_slug {
            BoardRef::Slug(slug.parse()?)
        } else {
            BoardRef::Id(board)
        };
        let target = || Target::AdminBoard(reference.clone());
        store.set_admin_grants_only(true);
        let deleted = run(
            member_id,
            "delete_board",
            target(),
            store.delete_board(&member, board),
        );
        let deleted = deleted.await?;
        let replay = run(
            member_id,
            "delete_board",
            target(),
            store.lookup_scoped_idempotency(&member),
        );
        let replay = replay
            .await?
            .ok_or(StoreError::NotFound { what: "replay" })?;
        assert_eq!(replay.value, serde_json::json!(deleted.value), "{slug}");
        assert_eq!(replay.cursor, deleted.cursor, "{slug}");
        assert_eq!(replay.created_at, member.now, "{slug}");
        let mut other = context_as(store.as_ref(), &format!("{slug}-other"), now).await?;
        other.idempotency.clone_from(&member.idempotency);
        let other_id = id(&other)?;
        let foreign = run(
            other_id,
            "delete_board",
            target(),
            store.lookup_scoped_idempotency(&other),
        );
        assert!(matches!(foreign.await, Ok(None)), "{slug}");
        store.set_admin_grants_only(false);
    }
    Ok(())
}

/// Hosted retries refuse retained local results, even when the slug names
/// another board. The refusal does not disclose whether that board exists.
pub async fn hosted_retry_of_local_write_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::write_scope::{Target, run};
    use board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS;

    let slug = "local-delete";
    let original = make_board(&store, slug, 1).await?.board.id;
    let mut member = super::context_with_idempotency(
        store.as_ref(),
        2,
        "local-delete",
        "delete_board",
        Fingerprint::from_bytes([63; 32]),
    )
    .await?;
    let member_id = id(&member)?;
    let reference = BoardRef::Slug(slug.parse()?);
    let deleted = store.delete_board(&member, original).await?;
    assert!(!deleted.replayed);
    assert!(matches!(
        store.resolve_board(&reference).await,
        Err(StoreError::NotFound { what: "board" })
    ));

    member.now.0 += IDEMPOTENCY_KEY_RETENTION_MS;
    store.set_admin_grants_only(true);
    let retry = |board, stage| {
        let target = || Target::AdminBoard(reference.clone());
        let lookup = run(
            member_id,
            "delete_board",
            target(),
            store.lookup_scoped_idempotency(&member),
        );
        let write = run(
            member_id,
            "delete_board",
            target(),
            store.delete_board(&member, board),
        );
        let store = &store;
        async move {
            let before = store.head().await?;
            let lookup = lookup.await;
            let write = write.await;
            let Err(StoreError::NotFound { what }) = lookup else {
                panic!("{stage}: lookup returned {lookup:?}");
            };
            // SQLite says "item" and PostgreSQL says "board". Each store
            // must give the same error for all three states of the slug.
            assert!(matches!(what, "item" | "board"), "{stage}: {what}");
            assert!(
                matches!(write, Err(StoreError::NotFound { what: found }) if found == what),
                "{stage}: write returned {write:?}"
            );
            assert_eq!(store.head().await?, before, "{stage}: retry wrote events");
            Ok::<_, StoreError>(what)
        }
    };

    let missing = retry(original, "missing slug").await?;
    let admin = local_admin(3);
    let owner = context_as(store.as_ref(), "replacement-owner", 3).await?;
    let provision = WriteCtx {
        actor: board_core::ActorRef::LocalAdminOnBehalfOf {
            agent: owner
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?,
        },
        ..admin.clone()
    };
    let replacement = store
        .create_board(&provision, super::board_input(slug, None)?)
        .await?
        .value
        .board
        .id;
    assert_ne!(replacement, original);
    store
        .add_member(
            &admin,
            replacement,
            AgentLookup::Id(member_id),
            Some(BoardRole::Admin),
        )
        .await?;
    assert_eq!(
        store
            .resolve_board_for_member(&reference, member_id)
            .await?,
        replacement
    );
    assert_eq!(retry(replacement, "reused slug").await?, missing);
    store
        .remove_member(&admin, replacement, AgentLookup::Id(member_id), false)
        .await?;
    assert!(matches!(
        store.resolve_board_for_member(&reference, member_id).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    assert_eq!(retry(replacement, "removed grant").await?, missing);
    assert_eq!(store.resolve_board(&reference).await?, replacement);

    member.now.0 += 1;
    let expired = run(
        member_id,
        "delete_board",
        Target::AdminBoard(reference),
        store.lookup_scoped_idempotency(&member),
    )
    .await?;
    assert!(expired.is_none());
    store.set_admin_grants_only(false);
    Ok(())
}
