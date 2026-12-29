use std::sync::Arc;

use board_core::{
    ActorRef, AgentId, AgentKind, AgentLookup, AgentName, AgentRef, BoardId, BoardRef,
    ConflictReason, EventBody, Fingerprint, IdempotencyKey, ItemChange, ItemId, ItemKey, ItemKind,
    ItemRef, ItemSort, ItemTitle, MilestoneCounts, MilestoneName, OwnerFilter, PageRequest,
    ProjectId, ProjectMilestone, StatusCategory, StatusId, SubscriptionLevel, TaskId, Timestamp,
    TitleQuery, TokenDigest, WaitingQuestion,
    filter::{Grouping, QueryOrder, ResolvedFilter},
    input::{ItemPatch, ItemQuery, MoveTo, Position, Precondition, SetOwner, SetWaiting},
    limits,
};

use super::{
    CaseResult, attachments::attachment_input, context, context_as, item_input, make_board,
};
use crate::{
    EventFilter, FilterQuery, FindItemsQuery, GroupQuery, Idempotency, ItemSearch, NewAgent, Store,
    StoreError, WriteCtx,
    write_scope::{Target, run},
};

#[doc(hidden)]
pub async fn milestone_catalog_contract(store: Arc<dyn Store>) -> CaseResult {
    if !store.supports_milestones() {
        return Ok(());
    }
    run_milestone_catalog_contract(store).await
}

#[doc(hidden)]
pub async fn run_milestone_catalog_contract(store: Arc<dyn Store>) -> CaseResult {
    let created_board = make_board(&store, "milestones", 1).await?;
    let board = created_board.board.id;
    let owner = context(store.as_ref(), 2).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    let outsider = context_as(store.as_ref(), "outsider", 3).await?;
    let outsider_id = outsider.actor.id().ok_or(StoreError::Unauthorized)?;

    let mut proj_in = item_input(board, None, "Proj A", Position::Bottom, None, None)?;
    proj_in.kind = ItemKind::Project;
    let p1 = match store
        .create_item(&owner, proj_in.clone(), None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };
    proj_in.title = board_core::ItemTitle::parse("Proj B")?;
    let p2 = match store
        .create_item(&owner, proj_in, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };

    // Seed one unassigned task in each category to verify exact scope/started/completed counts.
    for (idx, cat) in [
        StatusCategory::Backlog,
        StatusCategory::Queued,
        StatusCategory::Active,
        StatusCategory::Review,
        StatusCategory::Done,
    ]
    .into_iter()
    .enumerate()
    {
        let status = created_board
            .task_statuses
            .iter()
            .find(|s| s.category == cat)
            .map(|s| s.id);
        let mut t = item_input(
            board,
            status,
            &format!("T{idx}"),
            Position::Bottom,
            None,
            None,
        )?;
        t.project = Some(p1);
        store.create_item(&owner, t, None).await?;
    }

    let empty = store.list_project_milestones(p1, Some(owner_id)).await?;
    assert_eq!(empty.value.milestones.len(), 0);
    assert_eq!(
        empty.value.unassigned,
        MilestoneCounts {
            scope: 5,
            started: 2,
            completed: 1,
        }
    );

    // Nonexistent project and hosted read scope concealment.
    let missing = ProjectId::new();
    assert!(matches!(
        store.list_project_milestones(missing, None).await,
        Err(StoreError::NotFound { what: "project" })
    ));
    assert!(matches!(
        store
            .list_project_milestones(missing, Some(outsider_id))
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert!(matches!(
        store.list_project_milestones(p1, Some(outsider_id)).await,
        Err(StoreError::NotFound { what: "item" })
    ));

    // Create milestones, verify positions, events, case-fold uniqueness, and cross-project reuse.
    let m0 = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("MVP")?)
        .await?;
    assert_eq!(m0.value.position, 0);
    assert_eq!(m0.events.len(), 1);
    assert_eq!(m0.events[0].item, Some(ItemId::Project(p1)));
    assert!(matches!(
        &m0.events[0].body,
        EventBody::ProjectMilestoneCreated { project_id, milestone }
            if *project_id == p1 && *milestone == m0.value
    ));
    let m1 = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("Beta")?)
        .await?;
    let m2 = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("GA")?)
        .await?;
    assert_eq!((m1.value.position, m2.value.position), (1, 2));

    assert!(matches!(
        store
            .create_project_milestone(&owner, p1, MilestoneName::parse("mvp")?)
            .await,
        Err(StoreError::Conflict(ConflictReason::NameTaken))
    ));
    let other_m = store
        .create_project_milestone(&owner, p2, MilestoneName::parse("MVP")?)
        .await?;
    assert_eq!(other_m.value.project_id, p2);

    // Token guard on create and rename.
    let secret_name =
        MilestoneName::parse("bat_aaaqeayeaudaocajbifqydiob4ibceqtcqkrmfyydenbwha5dypq")?;
    assert!(matches!(
        store
            .create_project_milestone(&owner, p1, secret_name.clone())
            .await,
        Err(StoreError::TokenInText {
            field: "milestone.name"
        })
    ));
    assert!(matches!(
        store
            .rename_project_milestone(&owner, p1, m0.value.id, secret_name)
            .await,
        Err(StoreError::TokenInText {
            field: "milestone.name"
        })
    ));

    // Non-member refusal in local mode vs hosted concealment.
    assert!(matches!(
        store
            .create_project_milestone(&outsider, p1, MilestoneName::parse("Nope")?)
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: b })) if b == board
    ));
    store.set_admin_grants_only(true);
    assert!(matches!(
        run(
            outsider_id,
            "create_project_milestone",
            Target::Item(ItemRef::Id(ItemId::Project(p1)), None),
            store.create_project_milestone(&outsider, p1, MilestoneName::parse("Nope")?),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));

    // Idempotency replay on create and hosted replay scope check.
    let keyed = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-create-key")?,
            method: "create_project_milestone".into(),
            fingerprint: Fingerprint::from_bytes([7; 32]),
        }),
        ..owner.clone()
    };
    let first = run(
        owner_id,
        "create_project_milestone",
        Target::Item(ItemRef::Id(ItemId::Project(p1)), None),
        store.create_project_milestone(&keyed, p1, MilestoneName::parse("Replay")?),
    )
    .await?;
    let second = run(
        owner_id,
        "create_project_milestone",
        Target::Item(ItemRef::Id(ItemId::Project(p1)), None),
        store.create_project_milestone(&keyed, p1, MilestoneName::parse("Replay")?),
    )
    .await?;
    assert!(!first.replayed);
    assert!(second.replayed);
    assert_eq!(second.value, first.value);
    assert_eq!(second.events.len(), 0);
    let scoped = run(
        owner_id,
        "create_project_milestone",
        Target::Item(ItemRef::Id(ItemId::Project(p1)), None),
        store.lookup_scoped_idempotency(&keyed),
    )
    .await?;
    assert!(scoped.is_some());
    store.set_admin_grants_only(false);

    // Rename: case-only allowed, identical no-op emits no event, duplicate fold refused, cross-project NotFound.
    let cased = store
        .rename_project_milestone(&owner, p1, m0.value.id, MilestoneName::parse("mvp")?)
        .await?;
    assert_eq!(cased.value.name.as_str(), "mvp");
    assert_eq!(cased.events.len(), 1);
    assert!(matches!(
        &cased.events[0].body,
        EventBody::ProjectMilestoneRenamed { project_id, milestone }
            if *project_id == p1 && milestone.name.as_str() == "mvp"
    ));
    let noop = store
        .rename_project_milestone(&owner, p1, m0.value.id, MilestoneName::parse("mvp")?)
        .await?;
    assert_eq!(noop.events.len(), 0);
    assert_eq!(noop.value.name.as_str(), "mvp");
    assert!(matches!(
        store
            .rename_project_milestone(&owner, p1, m0.value.id, MilestoneName::parse("BETA")?)
            .await,
        Err(StoreError::Conflict(ConflictReason::NameTaken))
    ));
    assert!(matches!(
        store
            .rename_project_milestone(&owner, p2, m0.value.id, MilestoneName::parse("Cross")?)
            .await,
        Err(StoreError::NotFound { what: "milestone" })
    ));

    let ids = vec![m0.value.id, m1.value.id, m2.value.id, first.value.id];
    let race_a = vec![first.value.id, m2.value.id, m0.value.id, m1.value.id];
    let race_b = vec![m2.value.id, first.value.id, m1.value.id, m0.value.id];
    let (res_a, res_b) = tokio::join!(
        store.reorder_project_milestones(&owner, p1, race_a.clone(), Some(ids.clone())),
        store.reorder_project_milestones(&owner, p1, race_b.clone(), Some(ids.clone())),
    );
    let (won, winner_order) = match (res_a, res_b) {
        (Ok(w), Err(StoreError::Conflict(ConflictReason::MilestoneOrderChanged))) => (w, race_a),
        (Err(StoreError::Conflict(ConflictReason::MilestoneOrderChanged)), Ok(w)) => (w, race_b),
        (a, b) => {
            panic!("expected one winner and one MilestoneOrderChanged, got ({a:?}, {b:?})")
        }
    };
    assert_eq!(won.events.len(), 1);
    assert!(matches!(
        &won.events[0].body,
        EventBody::ProjectMilestonesReordered { project_id, order }
            if *project_id == p1 && *order == winner_order
    ));
    let stored: Vec<_> = store
        .list_project_milestones(p1, Some(owner_id))
        .await?
        .value
        .milestones
        .into_iter()
        .map(|row| row.milestone.id)
        .collect();
    assert_eq!(stored, winner_order);

    let want = vec![m1.value.id, m0.value.id, m2.value.id, first.value.id];
    assert!(matches!(
        store
            .reorder_project_milestones(&owner, p1, want.clone(), Some(ids))
            .await,
        Err(StoreError::Conflict(ConflictReason::MilestoneOrderChanged))
    ));
    assert!(matches!(
        store
            .reorder_project_milestones(&owner, p1, vec![m0.value.id, m0.value.id], None)
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store
            .reorder_project_milestones(
                &owner,
                p1,
                vec![other_m.value.id, m1.value.id, m2.value.id, first.value.id],
                None
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    let reordered = store
        .reorder_project_milestones(&owner, p1, want.clone(), Some(winner_order))
        .await?;
    assert_eq!(reordered.events.len(), 1);
    assert!(matches!(
        &reordered.events[0].body,
        EventBody::ProjectMilestonesReordered { project_id, order }
            if *project_id == p1 && *order == want
    ));
    let got_ids: Vec<_> = reordered.value.iter().map(|m| (m.id, m.position)).collect();
    assert_eq!(
        got_ids,
        vec![
            (m1.value.id, 0),
            (m0.value.id, 1),
            (m2.value.id, 2),
            (first.value.id, 3),
        ]
    );
    let reorder_noop = store
        .reorder_project_milestones(&owner, p1, want.clone(), Some(want))
        .await?;
    assert_eq!(reorder_noop.events.len(), 0);

    // 64-milestone cap on p2 (already has 1).
    for idx in 1..limits::MAX_PROJECT_MILESTONES {
        store
            .create_project_milestone(&owner, p2, MilestoneName::parse(&format!("M{idx}"))?)
            .await?;
    }
    assert!(matches!(
        store
            .create_project_milestone(&owner, p2, MilestoneName::parse("M65")?)
            .await,
        Err(StoreError::Conflict(ConflictReason::MilestoneLimit { limit }))
            if limit == u64::try_from(limits::MAX_PROJECT_MILESTONES).unwrap_or(64)
    ));
    Ok(())
}

struct SetPhase {
    board: BoardId,
    owner: WriteCtx,
    owner_id: AgentId,
    member: WriteCtx,
    member_id: AgentId,
    outsider: WriteCtx,
    outsider_id: AgentId,
    active_st: StatusId,
    p1: ProjectId,
    p2: ProjectId,
    m0: ProjectMilestone,
    m1: ProjectMilestone,
    m2: ProjectMilestone,
    p2_m: ProjectMilestone,
    t1: TaskId,
    t2: TaskId,
}

async fn run_set_phase(store: &Arc<dyn Store>) -> CaseResult<SetPhase> {
    let created_board = make_board(store, "ms-assign", 1).await?;
    let board = created_board.board.id;
    let owner = context(store.as_ref(), 2).await?;
    let owner_id = owner.actor.id().ok_or(StoreError::Unauthorized)?;
    let member = context_as(store.as_ref(), "ms-member", 3).await?;
    let member_id = member.actor.id().ok_or(StoreError::Unauthorized)?;
    let outsider = context_as(store.as_ref(), "ms-outsider", 4).await?;
    let outsider_id = outsider.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .add_member(&owner, board, AgentLookup::Id(member_id), None)
        .await?;

    let active_st = created_board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Active)
        .map(|s| s.id)
        .ok_or_else(|| StoreError::Invalid("missing active status".into()))?;
    let done_st = created_board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Done)
        .map(|s| s.id)
        .ok_or_else(|| StoreError::Invalid("missing done status".into()))?;

    let mut proj_in = item_input(board, None, "Proj 1", Position::Bottom, None, None)?;
    proj_in.kind = ItemKind::Project;
    let p1 = match store
        .create_item(&owner, proj_in.clone(), None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };
    proj_in.title = board_core::ItemTitle::parse("Proj 2")?;
    let p2 = match store
        .create_item(&owner, proj_in, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };

    let m0 = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("Alpha")?)
        .await?
        .value;
    let m1 = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("Beta")?)
        .await?
        .value;
    let m2 = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("Gamma")?)
        .await?
        .value;
    let p2_m = store
        .create_project_milestone(&owner, p2, MilestoneName::parse("Other")?)
        .await?
        .value;

    let make_task = |title: &str, status, project| {
        let mut t = item_input(board, status, title, Position::Bottom, None, None)?;
        t.project = project;
        Ok::<_, StoreError>(t)
    };
    let t1 = match store
        .create_item(&owner, make_task("T1", Some(active_st), Some(p1))?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t2 = match store
        .create_item(&owner, make_task("T2", Some(done_st), Some(p1))?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_no_proj = match store
        .create_item(&owner, make_task("TNoProj", Some(active_st), None)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };

    // Assign, reassign, no-op, clear, no-op clear, and exact catalog counts.
    let set1 = store
        .set_task_milestone(&owner, t1, p1, Some(m0.id), Precondition::default())
        .await?;
    assert_eq!(set1.value.version, 2);
    assert_eq!(
        set1.value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m0.id, "Alpha"))
    );
    assert_eq!(set1.events.len(), 1);
    assert!(matches!(
        &set1.events[0].body,
        EventBody::ItemUpdated { fields, changes: Some(changes), .. }
            if fields == &["milestone"]
                && changes == &[ItemChange::MilestoneId { from: None, to: Some(m0.id) }]
    ));

    let cat = store
        .list_project_milestones(p1, Some(owner_id))
        .await?
        .value;
    assert_eq!(
        cat.milestones[0].counts,
        MilestoneCounts {
            scope: 1,
            started: 1,
            completed: 0,
        }
    );
    assert_eq!(
        cat.unassigned,
        MilestoneCounts {
            scope: 1,
            started: 0,
            completed: 1,
        }
    );

    let set2 = store
        .set_task_milestone(&owner, t1, p1, Some(m1.id), Precondition::default())
        .await?;
    assert_eq!(set2.value.version, 3);
    assert!(matches!(
        &set2.events[0].body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes == &[ItemChange::MilestoneId { from: Some(m0.id), to: Some(m1.id) }]
    ));
    let noop = store
        .set_task_milestone(&owner, t1, p1, Some(m1.id), Precondition::default())
        .await?;
    assert_eq!(noop.events.len(), 0);
    assert_eq!(noop.value.version, 3);
    assert_eq!(noop.value.milestone.as_deref().map(|m| m.id), Some(m1.id));
    assert_eq!(noop.value.status_category, Some(StatusCategory::Active));

    let cleared = store
        .set_task_milestone(&owner, t1, p1, None, Precondition::default())
        .await?;
    assert_eq!(cleared.value.version, 4);
    assert!(cleared.value.milestone.is_none());
    assert!(matches!(
        &cleared.events[0].body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes == &[ItemChange::MilestoneId { from: Some(m1.id), to: None }]
    ));
    let clear_noop = store
        .set_task_milestone(&owner, t1, p1, None, Precondition::default())
        .await?;
    assert_eq!(clear_noop.events.len(), 0);
    assert_eq!(clear_noop.value.version, 4);

    // Refusals: foreign milestone, wrong project, preconditions, non-member.
    assert!(matches!(
        store
            .set_task_milestone(&owner, t1, p1, Some(p2_m.id), Precondition::default())
            .await,
        Err(StoreError::NotFound { what: "milestone" })
    ));
    assert!(matches!(
        store
            .set_task_milestone(&owner, t_no_proj, p1, Some(m0.id), Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::TaskProjectChanged))
    ));
    assert!(matches!(
        store
            .set_task_milestone(&owner, t1, p2, Some(p2_m.id), Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::TaskProjectChanged))
    ));
    assert!(matches!(
        store
            .set_task_milestone(
                &owner,
                t1,
                p1,
                Some(m0.id),
                Precondition {
                    if_version: Some(99),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch {
            current_version: 4,
        }))
    ));
    assert!(matches!(
        store
            .set_task_milestone(
                &owner,
                t1,
                p1,
                Some(m0.id),
                Precondition {
                    if_status: Some(done_st),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::StatusMismatch {
            current_status,
        })) if current_status == active_st
    ));
    assert!(matches!(
        store
            .set_task_milestone(&outsider, t1, p1, Some(m0.id), Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { board: b })) if b == board
    ));

    // Same-version writes allow one task milestone update.
    let ver = store.get_item(ItemId::Task(t1)).await?.value.card.version;
    let pre = Precondition {
        if_version: Some(ver),
        ..Precondition::default()
    };
    let (ra, rb) = tokio::join!(
        store.set_task_milestone(&owner, t1, p1, Some(m0.id), pre),
        store.set_task_milestone(&member, t1, p1, Some(m1.id), pre),
    );
    let (won, winner_ms) = match (ra, rb) {
        (Ok(w), Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))) => (w, m0.id),
        (Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. })), Ok(w)) => (w, m1.id),
        (a, b) => panic!("expected one winner and one VersionMismatch, got ({a:?}, {b:?})"),
    };
    assert_eq!(won.events.len(), 1);
    assert_eq!(
        store
            .get_item(ItemId::Task(t1))
            .await?
            .value
            .card
            .milestone
            .as_deref()
            .map(|m| m.id),
        Some(winner_ms)
    );

    // Status-guarded assignment either commits before a status change or returns StatusMismatch.
    let t_status = match store
        .create_item(
            &owner,
            make_task("TStatusGuard", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let (move_res, status_set_res) = tokio::join!(
        store.move_item(
            &owner,
            ItemId::Task(t_status),
            MoveTo {
                status: done_st,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        ),
        store.set_task_milestone(
            &member,
            t_status,
            p1,
            Some(m0.id),
            Precondition {
                if_status: Some(active_st),
                ..Precondition::default()
            },
        ),
    );
    let move_ok = move_res?;
    assert_eq!(move_ok.value.item.status_id, done_st);
    let final_status_card = store.get_item(ItemId::Task(t_status)).await?.value.card;
    assert_eq!(final_status_card.status_id, done_st);
    match status_set_res {
        Ok(set_ok) => {
            assert_eq!(set_ok.events.len(), 1);
            assert!(set_ok.events[0].seq < move_ok.events[0].seq);
            assert_eq!(
                final_status_card.milestone.as_deref().map(|m| m.id),
                Some(m0.id)
            );
        }
        Err(StoreError::Conflict(ConflictReason::StatusMismatch { current_status }))
            if current_status == done_st =>
        {
            assert!(final_status_card.milestone.is_none());
        }
        other => panic!("unexpected status-guard outcome: {other:?}"),
    }

    let t_status_stale = match store
        .create_item(
            &owner,
            make_task("TStatusStale", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    store
        .move_item(
            &owner,
            ItemId::Task(t_status_stale),
            MoveTo {
                status: done_st,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store
            .set_task_milestone(
                &member,
                t_status_stale,
                p1,
                Some(m0.id),
                Precondition {
                    if_status: Some(active_st),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::StatusMismatch {
            current_status,
        })) if current_status == done_st
    ));
    assert!(
        store
            .get_item(ItemId::Task(t_status_stale))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    // Owner-guarded assignment either commits before an owner change or returns OwnerMismatch.
    let t_owner = match store
        .create_item(
            &owner,
            make_task("TOwnerGuard", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let (owner_res, owner_set_res) = tokio::join!(
        store.set_owner(
            &owner,
            ItemId::Task(t_owner),
            SetOwner {
                owner: Some(owner_id),
                steal: false,
                message: None,
            },
            Precondition::default(),
        ),
        store.set_task_milestone(
            &member,
            t_owner,
            p1,
            Some(m0.id),
            Precondition {
                if_owner: Some(None),
                ..Precondition::default()
            },
        ),
    );
    let owner_ok = owner_res?;
    assert_eq!(owner_ok.value.owner.as_ref().map(|a| a.id), Some(owner_id));
    let final_owner_card = store.get_item(ItemId::Task(t_owner)).await?.value.card;
    assert_eq!(
        final_owner_card.owner.as_ref().map(|a| a.id),
        Some(owner_id)
    );
    match owner_set_res {
        Ok(set_ok) => {
            assert_eq!(set_ok.events.len(), 1);
            assert!(set_ok.events[0].seq < owner_ok.events[0].seq);
            assert_eq!(
                final_owner_card.milestone.as_deref().map(|m| m.id),
                Some(m0.id)
            );
        }
        Err(StoreError::Conflict(ConflictReason::OwnerMismatch { owner: Some(cur) }))
            if cur.id == owner_id =>
        {
            assert!(final_owner_card.milestone.is_none());
        }
        other => panic!("unexpected owner-guard outcome: {other:?}"),
    }

    let t_owner_stale = match store
        .create_item(
            &owner,
            make_task("TOwnerStale", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    store
        .set_owner(
            &owner,
            ItemId::Task(t_owner_stale),
            SetOwner {
                owner: Some(owner_id),
                steal: false,
                message: None,
            },
            Precondition::default(),
        )
        .await?;
    assert!(matches!(
        store
            .set_task_milestone(
                &member,
                t_owner_stale,
                p1,
                Some(m0.id),
                Precondition {
                    if_owner: Some(None),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::OwnerMismatch {
            owner: Some(cur),
        })) if cur.id == owner_id
    ));
    assert!(
        store
            .get_item(ItemId::Task(t_owner_stale))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    for extra in [t_status, t_status_stale, t_owner, t_owner_stale] {
        store
            .delete_item(
                &owner,
                ItemId::Task(extra),
                false,
                false,
                Precondition::default(),
            )
            .await?;
    }

    Ok(SetPhase {
        board,
        owner,
        owner_id,
        member,
        member_id,
        outsider,
        outsider_id,
        active_st,
        p1,
        p2,
        m0,
        m1,
        m2,
        p2_m,
        t1,
        t2,
    })
}

#[doc(hidden)]
pub async fn run_milestone_set_contract(store: Arc<dyn Store>) -> CaseResult {
    let fx = Box::pin(run_set_phase(&store)).await?;
    let key = IdempotencyKey::parse("ms-set-idem-1")?;
    let mut idem_ctx = fx.owner.clone();
    idem_ctx.idempotency = Some(Idempotency {
        key: key.clone(),
        method: "set_task_milestone".into(),
        fingerprint: Fingerprint::from_bytes([11; 32]),
    });
    let first = store
        .set_task_milestone(
            &idem_ctx,
            fx.t2,
            fx.p1,
            Some(fx.m2.id),
            Precondition::default(),
        )
        .await?;
    assert!(!first.replayed);
    assert_eq!(first.events.len(), 1);
    assert_eq!(
        first
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((fx.m2.id, "Gamma"))
    );
    let replay = store
        .set_task_milestone(
            &idem_ctx,
            fx.t2,
            fx.p1,
            Some(fx.m2.id),
            Precondition::default(),
        )
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(replay.value, first.value);
    let mut bad_idem = idem_ctx.clone();
    bad_idem.idempotency = Some(Idempotency {
        key,
        method: "set_task_milestone".into(),
        fingerprint: Fingerprint::from_bytes([12; 32]),
    });
    assert!(matches!(
        store
            .set_task_milestone(
                &bad_idem,
                fx.t2,
                fx.p1,
                Some(fx.m0.id),
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));

    let tid = ItemId::Task(fx.t2);
    let check_name = |card: &board_core::ItemCard, want: &str| {
        assert_eq!(
            card.milestone.as_deref().map(|m| (m.id, m.name.as_str())),
            Some((fx.m2.id, want))
        );
    };
    check_name(&store.get_item(tid).await?.value.card, "Gamma");
    for sort in [ItemSort::Rank, ItemSort::Activity] {
        let listed = store
            .list_items(
                ItemQuery {
                    board: fx.board,
                    kind: ItemKind::Task,
                    status: None,
                    owner: OwnerFilter::Any,
                    subscriber: None,
                    project: Some(fx.p1),
                    label: None,
                    parent: None,
                    blocked: None,
                    pull_request: None,
                    repo: None,
                    active_before: None,
                    owner_state: None,
                    sort,
                    fields: Vec::new(),
                },
                PageRequest {
                    limit: 20,
                    after: None,
                },
            )
            .await?
            .items;
        let card = listed
            .iter()
            .find(|c| c.id == tid)
            .ok_or(StoreError::NotFound { what: "item" })?;
        check_name(card, "Gamma");
    }
    let view = store
        .get_board_view(fx.board, ItemKind::Task, 50, Some(fx.owner_id))
        .await?;
    let view_card = view
        .columns
        .iter()
        .flat_map(|col| &col.items)
        .find(|c| c.id == tid)
        .ok_or(StoreError::NotFound { what: "item" })?;
    check_name(view_card, "Gamma");
    let filter_query = FilterQuery {
        boards: vec![fx.board],
        kind: ItemKind::Task,
        filter: ResolvedFilter::default(),
        order: QueryOrder::Rank,
        now: Timestamp(100),
    };
    let queried = store
        .query_items(
            filter_query.clone(),
            PageRequest {
                limit: 20,
                after: None,
            },
        )
        .await?
        .items;
    let qcard = queried
        .iter()
        .find(|c| c.id == tid)
        .ok_or(StoreError::NotFound { what: "item" })?;
    check_name(qcard, "Gamma");
    let grouped = store
        .query_groups(
            GroupQuery {
                query: filter_query,
                group_by: Grouping::Status,
                sub_group_by: None,
            },
            PageRequest {
                limit: 20,
                after: None,
            },
        )
        .await?;
    let gcard = grouped
        .groups
        .iter()
        .flat_map(|g| &g.items)
        .find(|c| c.id == tid)
        .ok_or(StoreError::NotFound { what: "item" })?;
    check_name(gcard, "Gamma");
    let found = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                title: Some(TitleQuery::parse("T2")?),
                ..Default::default()
            }),
            PageRequest::first(),
        )
        .await?
        .items;
    let fcard = found
        .iter()
        .find(|c| c.id == tid)
        .ok_or(StoreError::NotFound { what: "item" })?;
    check_name(fcard, "Gamma");

    store
        .rename_project_milestone(&fx.owner, fx.p1, fx.m2.id, MilestoneName::parse("Gamma2")?)
        .await?;
    check_name(&store.get_item(tid).await?.value.card, "Gamma2");
    let updated = store
        .update_item(
            &fx.owner,
            tid,
            ItemPatch {
                title: Some(ItemTitle::parse("T2 Updated")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    check_name(&updated.value.item, "Gamma2");
    assert!(updated.events.iter().any(|ev| matches!(
        &ev.body,
        EventBody::ItemUpdated { item, .. }
            if item.id == tid
                && item.milestone.as_deref().map(|m| (m.id, m.name.as_str()))
                    == Some((fx.m2.id, "Gamma2"))
    )));
    Ok(())
}

#[doc(hidden)]
pub async fn milestone_assignment_and_delete_contract(store: Arc<dyn Store>) -> CaseResult {
    Box::pin(milestone_assignment_and_delete_contract_for(
        store, None, "item",
    ))
    .await
}

#[doc(hidden)]
pub async fn milestone_assignment_and_delete_contract_for(
    store: Arc<dyn Store>,
    expected_noop_status_category: Option<StatusCategory>,
    expected_send_message_missing: &'static str,
) -> CaseResult {
    if !store.supports_milestones() {
        return Ok(());
    }
    let SetPhase {
        board,
        owner,
        owner_id,
        member,
        member_id,
        outsider,
        outsider_id,
        active_st,
        p1,
        p2,
        m0,
        m1,
        m2,
        p2_m,
        t1,
        t2,
    } = Box::pin(run_set_phase(&store)).await?;
    let make_task = |title: &str, status, project| {
        let mut t = item_input(board, status, title, Position::Bottom, None, None)?;
        t.project = project;
        Ok::<_, StoreError>(t)
    };

    // Project-guarded assignment either commits before a project change or returns TaskProjectChanged.
    let t_proj = match store
        .create_item(
            &owner,
            make_task("TProjectGuard", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let (proj_upd_res, proj_set_res) = tokio::join!(
        store.update_item(
            &owner,
            ItemId::Task(t_proj),
            ItemPatch {
                project: Some(Some(p2)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        ),
        store.set_task_milestone(&member, t_proj, p1, Some(m0.id), Precondition::default()),
    );
    let proj_upd = proj_upd_res?;
    assert_eq!(proj_upd.value.item.project_id, Some(p2));
    assert!(proj_upd.value.item.milestone.is_none());
    let final_proj_card = store.get_item(ItemId::Task(t_proj)).await?.value.card;
    assert_eq!(final_proj_card.project_id, Some(p2));
    assert!(final_proj_card.milestone.is_none());
    match proj_set_res {
        Ok(set_ok) => {
            assert_eq!(set_ok.events.len(), 1);
            assert!(set_ok.events[0].seq < proj_upd.events[0].seq);
            assert!(matches!(
                &proj_upd.events[0].body,
                EventBody::ItemUpdated { fields, changes: Some(changes), .. }
                    if fields.iter().any(|f| f == "milestone")
                        && changes.contains(&ItemChange::MilestoneId { from: Some(m0.id), to: None })
            ));
        }
        Err(StoreError::Conflict(ConflictReason::TaskProjectChanged)) => {
            assert!(matches!(
                &proj_upd.events[0].body,
                EventBody::ItemUpdated { fields, .. } if !fields.iter().any(|f| f == "milestone")
            ));
        }
        other => panic!("unexpected project-guard outcome: {other:?}"),
    }

    // Assignment or detach-free deletion leaves one consistent milestone state.
    let m_race = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("MilestoneAlpha")?)
        .await?
        .value;
    let (set_res, del_res) = tokio::join!(
        store.set_task_milestone(&owner, t2, p1, Some(m_race.id), Precondition::default()),
        store.delete_project_milestone(&member, p1, m_race.id, false),
    );
    match (set_res, del_res) {
        (Ok(_), Err(StoreError::Conflict(ConflictReason::MilestoneInUse { count: 1 }))) => {
            assert_eq!(
                store
                    .get_item(ItemId::Task(t2))
                    .await?
                    .value
                    .card
                    .milestone
                    .as_deref()
                    .map(|m| m.id),
                Some(m_race.id)
            );
            store
                .delete_project_milestone(&owner, p1, m_race.id, true)
                .await?;
        }
        (Err(StoreError::NotFound { what: "milestone" }), Ok(deleted)) => {
            assert_eq!(deleted.value, m_race.id);
            assert!(
                store
                    .get_item(ItemId::Task(t2))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );
        }
        (a, b) => panic!("expected assign-vs-delete serialization, got ({a:?}, {b:?})"),
    }

    // Detach deletion clears the task when both delete modes target its milestone.
    let m_inuse = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("MilestoneBeta")?)
        .await?
        .value;
    store
        .set_task_milestone(&owner, t2, p1, Some(m_inuse.id), Precondition::default())
        .await?;
    let (no_detach, with_detach) = tokio::join!(
        store.delete_project_milestone(&member, p1, m_inuse.id, false),
        store.delete_project_milestone(&owner, p1, m_inuse.id, true),
    );
    let del_ok = with_detach?;
    assert_eq!(del_ok.value, m_inuse.id);
    assert!(matches!(
        no_detach,
        Err(
            StoreError::Conflict(ConflictReason::MilestoneInUse { count: 1 })
                | StoreError::NotFound { what: "milestone" }
        )
    ));
    assert!(
        store
            .get_item(ItemId::Task(t2))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    let m_rm_set = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("MemberRemovalSet")?)
        .await?
        .value;
    let (set_res, rm_res) = tokio::join!(
        store.set_task_milestone(&member, t2, p1, Some(m_rm_set.id), Precondition::default()),
        store.remove_member(&owner, board, AgentLookup::Id(member_id), false),
    );
    let rm_w = rm_res?;
    match set_res {
        Ok(set_w) => {
            assert!(set_w.events[0].seq < rm_w.events[0].seq);
            assert_eq!(
                store
                    .get_item(ItemId::Task(t2))
                    .await?
                    .value
                    .card
                    .milestone
                    .as_deref()
                    .map(|m| m.id),
                Some(m_rm_set.id)
            );
            store
                .set_task_milestone(&owner, t2, p1, None, Precondition::default())
                .await?;
        }
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. })) => {
            assert!(
                store
                    .get_item(ItemId::Task(t2))
                    .await?
                    .value
                    .card
                    .milestone
                    .is_none()
            );
        }
        other => panic!("unexpected set vs member removal outcome: {other:?}"),
    }
    store
        .add_member(&owner, board, AgentLookup::Id(member_id), None)
        .await?;

    let (del_res, rm_res) = tokio::join!(
        store.delete_project_milestone(&member, p1, m_rm_set.id, false),
        store.remove_member(&owner, board, AgentLookup::Id(member_id), false),
    );
    let rm_w = rm_res?;
    match del_res {
        Ok(del_w) => {
            assert!(del_w.events[0].seq < rm_w.events[0].seq);
            assert!(
                !store
                    .list_project_milestones(p1, Some(owner_id))
                    .await?
                    .value
                    .milestones
                    .iter()
                    .any(|r| r.milestone.id == m_rm_set.id)
            );
        }
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. })) => {
            assert!(
                store
                    .list_project_milestones(p1, Some(owner_id))
                    .await?
                    .value
                    .milestones
                    .iter()
                    .any(|r| r.milestone.id == m_rm_set.id)
            );
            store
                .delete_project_milestone(&owner, p1, m_rm_set.id, false)
                .await?;
        }
        other => panic!("unexpected delete vs member removal outcome: {other:?}"),
    }
    store
        .add_member(&owner, board, AgentLookup::Id(member_id), None)
        .await?;

    let b_move_target = make_board(&store, "ms-move-target", 71).await?.board.id;
    store
        .add_member(&owner, b_move_target, AgentLookup::Id(member_id), None)
        .await?;
    let m_mv_set = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("MoveSet")?)
        .await?
        .value;
    let t_mv_set = match store
        .create_item(
            &owner,
            make_task("TaskMoveSet", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let (set_res, mv_res) = tokio::join!(
        store.set_task_milestone(
            &member,
            t_mv_set,
            p1,
            Some(m_mv_set.id),
            Precondition::default()
        ),
        store.move_item_board(
            &owner,
            ItemId::Task(t_mv_set),
            b_move_target,
            None,
            None,
            None,
            Precondition::default(),
            limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
        ),
    );
    let mv_w = mv_res?;
    assert!(mv_w.value.item.milestone.is_none());
    match set_res {
        Ok(set_w) => {
            assert!(set_w.events[0].seq < mv_w.events[0].seq);
            assert!(mv_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemBoardChanged { changes, .. }
                    if changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_mv_set.id),
                        to: None,
                    })
            )));
        }
        Err(StoreError::Conflict(ConflictReason::TaskProjectChanged)) => {}
        other => panic!("unexpected set vs board move outcome: {other:?}"),
    }
    assert!(
        store
            .get_item(ItemId::Task(t_mv_set))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    let t_mv_del = match store
        .create_item(
            &owner,
            make_task("TaskMoveDelete", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    store
        .set_task_milestone(
            &owner,
            t_mv_del,
            p1,
            Some(m_mv_set.id),
            Precondition::default(),
        )
        .await?;
    let (del_res, mv_res) = tokio::join!(
        store.delete_project_milestone(&member, p1, m_mv_set.id, true),
        store.move_item_board(
            &owner,
            ItemId::Task(t_mv_del),
            b_move_target,
            None,
            None,
            None,
            Precondition::default(),
            limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
        ),
    );
    let (del_w, mv_w) = (del_res?, mv_res?);
    let cleared_by_del = del_w.events.iter().any(|ev| {
        matches!(
            &ev.body,
            EventBody::ItemUpdated {
                item,
                changes: Some(changes),
                ..
            } if item.id == ItemId::Task(t_mv_del)
                && changes.contains(&ItemChange::MilestoneId {
                    from: Some(m_mv_set.id),
                    to: None,
                })
        )
    });
    let cleared_by_mv = mv_w.events.iter().any(|ev| {
        matches!(
            &ev.body,
            EventBody::ItemBoardChanged { changes, .. }
                if changes.contains(&ItemChange::MilestoneId {
                    from: Some(m_mv_set.id),
                    to: None,
                })
        )
    });
    assert_ne!(cleared_by_del, cleared_by_mv);
    assert!(
        store
            .get_item(ItemId::Task(t_mv_del))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    let m_det_set = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("DetachSet")?)
        .await?
        .value;
    let (set_res, det_res) = tokio::join!(
        store.set_task_milestone(&member, t2, p1, Some(m_det_set.id), Precondition::default()),
        store.delete_project_milestone(&owner, p1, m_det_set.id, true),
    );
    let det_w = det_res?;
    match set_res {
        Ok(set_w) => {
            assert!(set_w.events[0].seq < det_w.events[0].seq);
            assert!(det_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t2)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_det_set.id),
                        to: None,
                    })
            )));
        }
        Err(StoreError::NotFound { what: "milestone" }) => {
            assert_eq!(det_w.events.len(), 1);
        }
        other => panic!("unexpected set vs detach delete outcome: {other:?}"),
    }
    assert!(
        store
            .get_item(ItemId::Task(t2))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    let mut p_det_in = item_input(board, None, "ProjectDetach", Position::Bottom, None, None)?;
    p_det_in.kind = ItemKind::Project;
    let p_det = match store
        .create_item(&owner, p_det_in, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };
    let m_pdet = store
        .create_project_milestone(&owner, p_det, MilestoneName::parse("ProjectDetach")?)
        .await?
        .value;
    let t_pdet = match store
        .create_item(
            &owner,
            make_task("TaskProjectDetach", Some(active_st), Some(p_det))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let (set_res, pdel_res) = tokio::join!(
        store.set_task_milestone(
            &member,
            t_pdet,
            p_det,
            Some(m_pdet.id),
            Precondition::default()
        ),
        store.delete_item(
            &owner,
            ItemId::Project(p_det),
            false,
            true,
            Precondition::default()
        ),
    );
    let pdel_w = pdel_res?;
    match set_res {
        Ok(set_w) => {
            assert!(set_w.events[0].seq < pdel_w.events[0].seq);
            assert!(pdel_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t_pdet)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_pdet.id),
                        to: None,
                    })
            )));
        }
        Err(StoreError::Conflict(ConflictReason::TaskProjectChanged)) => {}
        other => panic!("unexpected set vs project detach delete outcome: {other:?}"),
    }
    let t_pdet_after = store.get_item(ItemId::Task(t_pdet)).await?.value.card;
    assert!(t_pdet_after.project_id.is_none());
    assert!(t_pdet_after.milestone.is_none());

    let mut p_det2_in = item_input(
        board,
        None,
        "ProjectDetachDelete",
        Position::Bottom,
        None,
        None,
    )?;
    p_det2_in.kind = ItemKind::Project;
    let p_det2 = match store
        .create_item(&owner, p_det2_in, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };
    let m_pdet2 = store
        .create_project_milestone(&owner, p_det2, MilestoneName::parse("ProjectDetachDelete")?)
        .await?
        .value;
    let t_pdet2 = match store
        .create_item(
            &owner,
            make_task("TaskProjectDetachDelete", Some(active_st), Some(p_det2))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    store
        .set_task_milestone(
            &owner,
            t_pdet2,
            p_det2,
            Some(m_pdet2.id),
            Precondition::default(),
        )
        .await?;
    let (ms_del_res, proj_del_res) = tokio::join!(
        store.delete_project_milestone(&member, p_det2, m_pdet2.id, true),
        store.delete_item(
            &owner,
            ItemId::Project(p_det2),
            false,
            true,
            Precondition::default()
        ),
    );
    let proj_del_w = proj_del_res?;
    match ms_del_res {
        Ok(ms_del_w) => {
            assert!(ms_del_w.events[0].seq < proj_del_w.events[0].seq);
            assert!(ms_del_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t_pdet2)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_pdet2.id),
                        to: None,
                    })
            )));
        }
        Err(StoreError::NotFound { what: "project" }) => {
            assert!(proj_del_w.events.iter().any(|ev| matches!(
                &ev.body,
                EventBody::ItemUpdated {
                    item,
                    changes: Some(changes),
                    ..
                } if item.id == ItemId::Task(t_pdet2)
                    && changes.contains(&ItemChange::MilestoneId {
                        from: Some(m_pdet2.id),
                        to: None,
                    })
            )));
        }
        other => panic!("unexpected milestone detach vs project detach outcome: {other:?}"),
    }
    let t_pdet2_after = store.get_item(ItemId::Task(t_pdet2)).await?.value.card;
    assert!(t_pdet2_after.project_id.is_none());
    assert!(t_pdet2_after.milestone.is_none());

    // Empty deletion keeps order; in-use deletion requires detach, clears each assignment, and emits one event per task.
    store
        .set_task_milestone(&owner, t1, p1, Some(m0.id), Precondition::default())
        .await?;
    store
        .set_task_milestone(&owner, t2, p1, Some(m0.id), Precondition::default())
        .await?;
    let del_empty = store
        .delete_project_milestone(&owner, p1, m1.id, false)
        .await?;
    assert_eq!(del_empty.value, m1.id);
    assert_eq!(del_empty.events.len(), 1);
    assert!(matches!(
        &del_empty.events[0].body,
        EventBody::ProjectMilestoneDeleted {
            project_id,
            milestone_id,
        } if *project_id == p1 && *milestone_id == m1.id
    ));
    let remaining: Vec<_> = store
        .list_project_milestones(p1, Some(owner_id))
        .await?
        .value
        .milestones
        .into_iter()
        .map(|row| row.milestone.id)
        .collect();
    assert_eq!(remaining, vec![m0.id, m2.id]);

    assert!(matches!(
        store
            .delete_project_milestone(&owner, p1, m0.id, false)
            .await,
        Err(StoreError::Conflict(ConflictReason::MilestoneInUse {
            count: 2
        }))
    ));
    let del_detach = store
        .delete_project_milestone(&owner, p1, m0.id, true)
        .await?;
    assert_eq!(del_detach.value, m0.id);
    assert_eq!(del_detach.events.len(), 3);
    let mut expected_detached = vec![ItemId::Task(t1), ItemId::Task(t2)];
    expected_detached.sort_by_key(ToString::to_string);
    let mut got_detached = Vec::new();
    for ev in &del_detach.events[..2] {
        match &ev.body {
            EventBody::ItemUpdated {
                item,
                fields,
                changes: Some(changes),
                ..
            } => {
                assert_eq!(ev.item, Some(item.id));
                assert_eq!(fields, &["milestone"]);
                assert_eq!(
                    changes,
                    &[ItemChange::MilestoneId {
                        from: Some(m0.id),
                        to: None,
                    }]
                );
                assert!(item.milestone.is_none());
                got_detached.push(item.id);
            }
            other => panic!("expected ItemUpdated detach event, got {other:?}"),
        }
    }
    assert_eq!(got_detached, expected_detached);
    assert!(matches!(
        &del_detach.events[2].body,
        EventBody::ProjectMilestoneDeleted {
            project_id,
            milestone_id,
        } if *project_id == p1 && *milestone_id == m0.id
    ));
    assert!(
        store
            .get_item(ItemId::Task(t1))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );
    assert!(
        store
            .get_item(ItemId::Task(t2))
            .await?
            .value
            .card
            .milestone
            .is_none()
    );

    // Deleting one milestone leaves its name in project events.
    let history = store
        .item_history(
            ItemId::Project(p1),
            PageRequest {
                limit: 50,
                after: None,
            },
        )
        .await?;
    assert!(history.items.iter().any(|ev| matches!(
        &ev.body,
        EventBody::ProjectMilestoneCreated { milestone, .. }
            if milestone.id == m0.id && milestone.name.as_str() == "Alpha"
    )));

    // Hosted replay for set_task_milestone and delete_project_milestone.
    store.set_admin_grants_only(true);
    assert!(matches!(
        run(
            outsider_id,
            "set_task_milestone",
            Target::Relation(
                ItemRef::Id(ItemId::Task(t1)),
                ItemRef::Id(ItemId::Project(p1)),
            ),
            store.set_task_milestone(&outsider, t1, p1, Some(m2.id), Precondition::default()),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    let set_key = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-set-hosted")?,
            method: "set_task_milestone".into(),
            fingerprint: Fingerprint::from_bytes([19; 32]),
        }),
        ..member.clone()
    };
    let set_target = Target::Relation(
        ItemRef::Id(ItemId::Task(t1)),
        ItemRef::Id(ItemId::Project(p1)),
    );
    let set_first = run(
        member_id,
        "set_task_milestone",
        set_target.clone(),
        store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
    )
    .await?;
    assert!(!set_first.replayed);
    run(
        owner_id,
        "rename_project_milestone",
        Target::Item(ItemRef::Id(ItemId::Project(p1)), None),
        store.rename_project_milestone(&owner, p1, m2.id, MilestoneName::parse("GammaRenamed")?),
    )
    .await?;
    let set_replay = run(
        member_id,
        "set_task_milestone",
        set_target.clone(),
        store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
    )
    .await?;
    assert!(set_replay.replayed);
    assert_eq!(
        set_replay
            .value
            .milestone
            .as_deref()
            .map(|m| m.name.as_str()),
        Some("GammaRenamed")
    );

    // Hosted replay keeps the saved milestone ID and refreshes its name in the saved project.
    store.set_admin_grants_only(false);
    let t_moved_replay = match store
        .create_item(
            &owner,
            make_task("TReplayMove", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_clear_replay = match store
        .create_item(
            &owner,
            make_task("TReplayClear", Some(active_st), Some(p1))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    store.set_admin_grants_only(true);
    let clear_target = Target::Relation(
        ItemRef::Id(ItemId::Task(t_clear_replay)),
        ItemRef::Id(ItemId::Project(p1)),
    );
    run(
        member_id,
        "set_task_milestone",
        clear_target.clone(),
        store.set_task_milestone(
            &member,
            t_clear_replay,
            p1,
            Some(m2.id),
            Precondition::default(),
        ),
    )
    .await?;
    let clear_key = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-clear-hosted")?,
            method: "set_task_milestone".into(),
            fingerprint: Fingerprint::from_bytes([22; 32]),
        }),
        ..member.clone()
    };
    let clear_first = run(
        member_id,
        "set_task_milestone",
        clear_target.clone(),
        store.set_task_milestone(
            &clear_key,
            t_clear_replay,
            p1,
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert!(!clear_first.replayed);
    assert!(clear_first.value.milestone.is_none());
    run(
        member_id,
        "set_task_milestone",
        clear_target.clone(),
        store.set_task_milestone(
            &member,
            t_clear_replay,
            p1,
            Some(m2.id),
            Precondition::default(),
        ),
    )
    .await?;
    let clear_replayed = run(
        member_id,
        "set_task_milestone",
        clear_target.clone(),
        store.set_task_milestone(
            &clear_key,
            t_clear_replay,
            p1,
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert!(clear_replayed.replayed);
    assert_eq!(clear_replayed.value.project_id, Some(p1));
    assert!(clear_replayed.value.milestone.is_none());

    let noop_item_target = Target::Item(ItemRef::Id(ItemId::Task(t_clear_replay)), None);
    let clear_wait_key = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-noop-clear-wait")?,
            method: "clear_waiting".into(),
            fingerprint: Fingerprint::from_bytes([23; 32]),
        }),
        ..member.clone()
    };
    let noop_clear_wait = run(
        member_id,
        "clear_waiting",
        noop_item_target.clone(),
        store.clear_waiting(
            &clear_wait_key,
            ItemId::Task(t_clear_replay),
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert_eq!(
        noop_clear_wait.value.status_category,
        expected_noop_status_category
    );
    assert_eq!(
        noop_clear_wait
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );
    let noop_upd = run(
        member_id,
        "update_item",
        noop_item_target.clone(),
        store.update_item(
            &member,
            ItemId::Task(t_clear_replay),
            ItemPatch::default(),
            Precondition::default(),
        ),
    )
    .await?;
    assert_eq!(
        noop_upd
            .value
            .item
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );
    let noop_set_ms = run(
        member_id,
        "set_task_milestone",
        clear_target.clone(),
        store.set_task_milestone(
            &member,
            t_clear_replay,
            p1,
            Some(m2.id),
            Precondition::default(),
        ),
    )
    .await?;
    assert_eq!(
        noop_set_ms
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );
    run(
        member_id,
        "add_subscribers",
        noop_item_target.clone(),
        store.add_subscribers(
            &member,
            ItemId::Task(t_clear_replay),
            vec![member_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        ),
    )
    .await?;
    let noop_sub = run(
        member_id,
        "set_subscription_level",
        noop_item_target.clone(),
        store.set_subscription_level(
            &member,
            ItemId::Task(t_clear_replay),
            member_id,
            SubscriptionLevel::All,
            Precondition::default(),
        ),
    )
    .await?;
    assert_eq!(
        noop_sub.value.status_category,
        expected_noop_status_category
    );
    assert_eq!(
        noop_sub
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );
    run(
        member_id,
        "set_waiting",
        noop_item_target.clone(),
        store.ask(
            &member,
            ItemId::Task(t_clear_replay),
            SetWaiting {
                agent: owner_id,
                question: WaitingQuestion::parse("ready?")?,
                questions: None,
            },
            false,
            Precondition::default(),
        ),
    )
    .await?;
    let noop_reactivate = run(
        member_id,
        "reactivate_wait",
        noop_item_target.clone(),
        store.reactivate_wait(
            &member,
            ItemId::Task(t_clear_replay),
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert_eq!(
        noop_reactivate.value.status_category,
        expected_noop_status_category
    );
    assert_eq!(
        noop_reactivate
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );

    let move_replay_key = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-set-moved-project")?,
            method: "set_task_milestone".into(),
            fingerprint: Fingerprint::from_bytes([20; 32]),
        }),
        ..member.clone()
    };
    let move_replay_target = Target::Relation(
        ItemRef::Id(ItemId::Task(t_moved_replay)),
        ItemRef::Id(ItemId::Project(p1)),
    );
    run(
        member_id,
        "set_task_milestone",
        move_replay_target.clone(),
        store.set_task_milestone(
            &move_replay_key,
            t_moved_replay,
            p1,
            Some(m2.id),
            Precondition::default(),
        ),
    )
    .await?;
    run(
        owner_id,
        "update_item",
        Target::Item(ItemRef::Id(ItemId::Task(t_moved_replay)), None),
        store.update_item(
            &owner,
            ItemId::Task(t_moved_replay),
            ItemPatch {
                project: Some(Some(p2)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        ),
    )
    .await?;
    run(
        owner_id,
        "set_task_milestone",
        Target::Relation(
            ItemRef::Id(ItemId::Task(t_moved_replay)),
            ItemRef::Id(ItemId::Project(p2)),
        ),
        store.set_task_milestone(
            &owner,
            t_moved_replay,
            p2,
            Some(p2_m.id),
            Precondition::default(),
        ),
    )
    .await?;
    let moved_replay = run(
        member_id,
        "set_task_milestone",
        move_replay_target.clone(),
        store.set_task_milestone(
            &move_replay_key,
            t_moved_replay,
            p1,
            Some(m2.id),
            Precondition::default(),
        ),
    )
    .await?;
    assert!(moved_replay.replayed);
    assert_eq!(moved_replay.value.project_id, Some(p1));
    assert_eq!(
        moved_replay
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );

    let del_key = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-del-hosted")?,
            method: "delete_project_milestone".into(),
            fingerprint: Fingerprint::from_bytes([21; 32]),
        }),
        ..member.clone()
    };
    let del_target = Target::Item(ItemRef::Id(ItemId::Project(p1)), None);
    let del_first = run(
        member_id,
        "delete_project_milestone",
        del_target.clone(),
        store.delete_project_milestone(&del_key, p1, m2.id, true),
    )
    .await?;
    assert!(!del_first.replayed);
    assert_eq!(del_first.value, m2.id);
    let moved_after_del = run(
        member_id,
        "set_task_milestone",
        move_replay_target.clone(),
        store.set_task_milestone(
            &move_replay_key,
            t_moved_replay,
            p1,
            Some(m2.id),
            Precondition::default(),
        ),
    )
    .await?;
    assert!(moved_after_del.replayed);
    assert_eq!(moved_after_del.value.project_id, Some(p1));
    assert_eq!(
        moved_after_del
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );
    let set_after_del = run(
        member_id,
        "set_task_milestone",
        set_target.clone(),
        store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
    )
    .await?;
    assert!(set_after_del.replayed);
    assert_eq!(
        set_after_del
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "Gamma"))
    );
    let clear_wait_after_del = run(
        member_id,
        "clear_waiting",
        noop_item_target.clone(),
        store.clear_waiting(
            &clear_wait_key,
            ItemId::Task(t_clear_replay),
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert!(clear_wait_after_del.replayed);
    assert_eq!(
        clear_wait_after_del
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "GammaRenamed"))
    );
    let del_replay = run(
        member_id,
        "delete_project_milestone",
        del_target.clone(),
        store.delete_project_milestone(&del_key, p1, m2.id, true),
    )
    .await?;
    assert!(del_replay.replayed);
    assert_eq!(del_replay.value, m2.id);

    let msg_key = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-send-msg-hosted")?,
            method: "send_message".into(),
            fingerprint: Fingerprint::from_bytes([24; 32]),
        }),
        ..member.clone()
    };
    let make_msg = || -> Result<crate::SendMessage, StoreError> {
        Ok(crate::SendMessage {
            recipients: vec![owner_id],
            subject: None,
            body: board_core::MessageBody::parse("about task")?,
            reference: Some(board_core::MessageRef {
                board: Some(board),
                item: Some(ItemId::Task(t1)),
                ..board_core::MessageRef::default()
            }),
            urgent: false,
        })
    };
    run(member_id, "send_message", Target::Global, async {
        crate::write_scope::record_item(ItemRef::Id(ItemId::Task(t1)), ItemId::Task(t1));
        store.send_message(&msg_key, make_msg()?).await
    })
    .await?;

    // After membership removal, both replays are refused.
    store.set_admin_grants_only(false);
    let b_hidden = make_board(&store, "ms-hidden-proj", 88).await?.board.id;
    store
        .add_member(&owner, b_hidden, AgentLookup::Id(member_id), None)
        .await?;
    store
        .move_item_board(
            &owner,
            ItemId::Task(t_moved_replay),
            b_hidden,
            None,
            None,
            None,
            Precondition::default(),
            limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
        )
        .await?;
    store
        .remove_member(&owner, board, AgentLookup::Id(member_id), false)
        .await?;
    store.set_admin_grants_only(true);
    let repeated_msg = run(
        member_id,
        "send_message",
        Target::Global,
        store.send_message(&msg_key, make_msg()?),
    )
    .await;
    assert!(
        matches!(
            repeated_msg,
            Err(StoreError::NotFound { what }) if what == expected_send_message_missing
        ),
        "got {repeated_msg:?}"
    );
    assert!(matches!(
        run(
            member_id,
            "set_task_milestone",
            set_target.clone(),
            store.lookup_scoped_idempotency(&set_key),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert!(matches!(
        run(
            member_id,
            "set_task_milestone",
            set_target.clone(),
            store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert!(matches!(
        run(member_id, "set_task_milestone", move_replay_target, async {
            crate::write_scope::record_item(
                ItemRef::Id(ItemId::Task(t_moved_replay)),
                ItemId::Task(t_moved_replay),
            );
            crate::write_scope::record_item(ItemRef::Id(ItemId::Project(p1)), ItemId::Project(p1));
            store
                .set_task_milestone(
                    &move_replay_key,
                    t_moved_replay,
                    p1,
                    Some(m2.id),
                    Precondition::default(),
                )
                .await
        },)
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert!(matches!(
        run(
            member_id,
            "delete_project_milestone",
            del_target.clone(),
            store.lookup_scoped_idempotency(&del_key),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));

    // A member can replay data-free milestone deletion after project deletion.
    store.set_admin_grants_only(false);
    store
        .add_member(&owner, board, AgentLookup::Id(member_id), None)
        .await?;
    let set_after_proj_recorded = run(member_id, "set_task_milestone", set_target.clone(), async {
        crate::write_scope::record_item(ItemRef::Id(ItemId::Task(t1)), ItemId::Task(t1));
        crate::write_scope::record_item(ItemRef::Id(ItemId::Project(p1)), ItemId::Project(p1));
        store
            .delete_item(
                &owner,
                ItemId::Project(p1),
                false,
                true,
                Precondition::default(),
            )
            .await?;
        store.set_admin_grants_only(true);
        store
            .set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default())
            .await
    })
    .await?;
    assert!(set_after_proj_recorded.replayed);
    assert!(set_after_proj_recorded.value.project_id.is_none());
    assert_eq!(
        set_after_proj_recorded
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "(deleted milestone)"))
    );
    let del_after_proj = run(
        member_id,
        "delete_project_milestone",
        del_target,
        store.delete_project_milestone(&del_key, p1, m2.id, true),
    )
    .await?;
    assert!(del_after_proj.replayed);
    assert_eq!(del_after_proj.value, m2.id);
    let clear_wait_after_proj = run(
        member_id,
        "clear_waiting",
        noop_item_target,
        store.clear_waiting(
            &clear_wait_key,
            ItemId::Task(t_clear_replay),
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert!(clear_wait_after_proj.replayed);
    assert!(clear_wait_after_proj.value.project_id.is_none());
    assert_eq!(
        clear_wait_after_proj
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "(deleted milestone)"))
    );
    let set_after_proj = run(
        member_id,
        "set_task_milestone",
        set_target.clone(),
        store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
    )
    .await?;
    assert!(set_after_proj.replayed);
    assert!(set_after_proj.value.project_id.is_none());
    assert_eq!(
        set_after_proj
            .value
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((m2.id, "(deleted milestone)"))
    );
    let clear_ms_after_proj = run(
        member_id,
        "set_task_milestone",
        clear_target,
        store.set_task_milestone(
            &clear_key,
            t_clear_replay,
            p1,
            None,
            Precondition::default(),
        ),
    )
    .await?;
    assert!(clear_ms_after_proj.replayed);
    assert!(clear_ms_after_proj.value.project_id.is_none());
    assert!(clear_ms_after_proj.value.milestone.is_none());

    store.set_admin_grants_only(false);
    let b_secret = make_board(&store, "ms-secret-proj", 89).await?.board.id;
    let mut p_secret_in = item_input(b_secret, None, "PSecret", Position::Bottom, None, None)?;
    p_secret_in.kind = ItemKind::Project;
    p_secret_in.key = Some(ItemKey::parse("HIDPROJ")?);
    let p_secret_card = store
        .create_item(&owner, p_secret_in, Some(Fingerprint::from_bytes([89; 32])))
        .await?
        .value
        .item;
    store.set_admin_grants_only(true);
    let hidden_num_ref = ItemRef::Number(BoardRef::Id(b_secret), p_secret_card.number);
    let hidden_key_ref = ItemRef::Key(BoardRef::Id(b_secret), ItemKey::parse("HIDPROJ")?);
    for proj_ref in [&hidden_num_ref, &hidden_key_ref] {
        assert!(matches!(
            run(
                member_id,
                "set_task_milestone",
                Target::Relation(ItemRef::Id(ItemId::Task(t1)), proj_ref.clone()),
                store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
            )
            .await,
            Err(StoreError::NotFound { what: "item" })
        ));
        assert!(matches!(
            run(member_id, "set_task_milestone", set_target.clone(), async {
                crate::write_scope::record_item(ItemRef::Id(ItemId::Task(t1)), ItemId::Task(t1));
                crate::write_scope::record_item(proj_ref.clone(), ItemId::Project(p1));
                store
                    .set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default())
                    .await
            })
            .await,
            Err(StoreError::NotFound { what: "item" })
        ));
    }

    store.set_admin_grants_only(false);
    store
        .remove_member(&owner, board, AgentLookup::Id(member_id), false)
        .await?;
    store.set_admin_grants_only(true);
    assert!(matches!(
        run(
            member_id,
            "set_task_milestone",
            set_target.clone(),
            store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    store.set_admin_grants_only(false);
    store
        .add_member(&owner, board, AgentLookup::Id(member_id), None)
        .await?;
    store
        .delete_item(
            &owner,
            ItemId::Task(t1),
            false,
            false,
            Precondition::default(),
        )
        .await?;
    store.set_admin_grants_only(true);
    assert!(matches!(
        run(
            member_id,
            "set_task_milestone",
            set_target,
            store.set_task_milestone(&set_key, t1, p1, Some(m2.id), Precondition::default()),
        )
        .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    store.set_admin_grants_only(false);

    let t_exp = match store
        .create_item(
            &owner,
            make_task("TExpMarker", Some(active_st), Some(p2))?,
            None,
        )
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    store
        .set_task_milestone(&owner, t_exp, p2, Some(p2_m.id), Precondition::default())
        .await?;
    let base_now = Timestamp::now().0;
    let exp_digest = TokenDigest::new([77; 32]);
    let admin_base = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let exp_agent = store
        .register_agent(
            &admin_base,
            NewAgent {
                name: AgentName::parse("ms-exp-target")?,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: Some(60),
            },
            exp_digest,
        )
        .await?
        .value;
    let exp_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: exp_agent.id,
                name: exp_agent.name,
                presence: None,
            },
            token_digest: exp_digest,
        },
        now: Timestamp(base_now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.join_board(&exp_ctx, board).await?;
    let owner_base = WriteCtx {
        now: Timestamp(base_now),
        ..owner.clone()
    };
    store
        .set_waiting(
            &owner_base,
            ItemId::Task(t_exp),
            SetWaiting {
                agent: exp_agent.id,
                question: WaitingQuestion::parse("ready?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let admin_sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now + 60_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let swept = store.expire_agents(&admin_sweep, 10).await?;
    let exp_card_after = store.get_item(ItemId::Task(t_exp)).await?.value.card;
    let exp_event_card = swept
        .events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::ItemUpdated {
                item,
                changes: Some(changes),
                ..
            } if item.id == ItemId::Task(t_exp)
                && changes.iter().any(|c| {
                    matches!(
                        c,
                        ItemChange::WaitingOn {
                            target_expired: true,
                            ..
                        }
                    )
                }) =>
            {
                Some(item)
            }
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("missing target_expired event".into()))?;
    assert_eq!(exp_event_card.milestone, exp_card_after.milestone);
    assert_eq!(
        exp_event_card
            .milestone
            .as_deref()
            .map(|m| (m.id, m.name.as_str())),
        Some((p2_m.id, p2_m.name.as_str()))
    );

    let att_added = store
        .add_attachment(
            &owner,
            attachment_input(
                ItemId::Task(t_exp),
                None,
                "ms-att",
                "note.txt",
                8,
                limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
                None,
            )?,
        )
        .await?;
    let att_read = store.get_item(ItemId::Task(t_exp)).await?.value.card;
    let att_add_card = att_added
        .events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::AttachmentAdded { item, .. } => Some(item),
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("missing attachment_added event".into()))?;
    assert_eq!(att_add_card.milestone, att_read.milestone);
    let att_removed = store
        .delete_attachment(&owner, att_added.value.id, None)
        .await?;
    let att_del_card = att_removed
        .events
        .iter()
        .find_map(|ev| match &ev.body {
            EventBody::AttachmentRemoved { item, .. } => Some(item),
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("missing attachment_removed event".into()))?;
    assert_eq!(att_del_card.milestone, att_read.milestone);
    Ok(())
}

#[doc(hidden)]
pub async fn milestone_exit_and_redaction_contract(store: Arc<dyn Store>) -> CaseResult {
    if !store.supports_milestones() {
        return Ok(());
    }
    let start_cursor = store.head().await?;
    let b1 = make_board(&store, "ms-exit-a", 1).await?.board.id;
    let b2 = make_board(&store, "ms-exit-b", 2).await?.board.id;
    let owner = context(store.as_ref(), 3).await?;

    let make_proj = |board, title| {
        let mut p = item_input(board, None, title, Position::Bottom, None, None)?;
        p.kind = ItemKind::Project;
        Ok::<_, StoreError>(p)
    };
    let p1 = match store
        .create_item(&owner, make_proj(b1, "P1")?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };
    let p2 = match store
        .create_item(&owner, make_proj(b1, "P2")?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };
    let p_b2 = match store
        .create_item(&owner, make_proj(b2, "PB2")?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(StoreError::Invalid("expected project".into())),
    };

    let m_old = store
        .create_project_milestone(&owner, p1, MilestoneName::parse("MilestoneAlpha")?)
        .await?
        .value;
    let keyed_create = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-redact-create")?,
            method: "create_project_milestone".into(),
            fingerprint: Fingerprint::from_bytes([31; 32]),
        }),
        ..owner.clone()
    };
    let m_live = store
        .create_project_milestone(&keyed_create, p1, MilestoneName::parse("SecretLive")?)
        .await?
        .value;
    let keyed_rename = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-redact-rename")?,
            method: "rename_project_milestone".into(),
            fingerprint: Fingerprint::from_bytes([32; 32]),
        }),
        ..owner.clone()
    };
    store
        .rename_project_milestone(
            &keyed_rename,
            p1,
            m_old.id,
            MilestoneName::parse("MilestoneBeta")?,
        )
        .await?;
    let keyed_reorder = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-redact-reorder")?,
            method: "reorder_project_milestones".into(),
            fingerprint: Fingerprint::from_bytes([33; 32]),
        }),
        ..owner.clone()
    };
    store
        .reorder_project_milestones(&keyed_reorder, p1, vec![m_live.id, m_old.id], None)
        .await?;
    // Project deletion redacts stored names for milestones removed from the project.
    store
        .delete_project_milestone(&owner, p1, m_old.id, false)
        .await?;

    let mk_task = |title, project| {
        let mut t = item_input(b1, None, title, Position::Bottom, None, None)?;
        t.project = Some(project);
        Ok::<_, StoreError>(t)
    };
    let t_clear = match store
        .create_item(&owner, mk_task("TClear", p1)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_switch = match store
        .create_item(&owner, mk_task("TSwitch", p1)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_move_none = match store
        .create_item(&owner, mk_task("TMoveNone", p1)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_move_proj = match store
        .create_item(&owner, mk_task("TMoveProj", p1)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_del = match store
        .create_item(&owner, mk_task("TDel", p1)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };
    let t_detach = match store
        .create_item(&owner, mk_task("TDetach", p1)?, None)
        .await?
        .value
        .item
        .id
    {
        ItemId::Task(id) => id,
        ItemId::Project(_) => return Err(StoreError::Invalid("expected task".into())),
    };

    for t in [t_clear, t_switch, t_move_none, t_move_proj, t_del] {
        store
            .set_task_milestone(&owner, t, p1, Some(m_live.id), Precondition::default())
            .await?;
    }
    let keyed_set = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-redact-set")?,
            method: "set_task_milestone".into(),
            fingerprint: Fingerprint::from_bytes([34; 32]),
        }),
        ..owner.clone()
    };
    store
        .set_task_milestone(
            &keyed_set,
            t_detach,
            p1,
            Some(m_live.id),
            Precondition::default(),
        )
        .await?;

    // update_item clearing project and switching project both clear milestone and emit MilestoneId change.
    let upd_none = store
        .update_item(
            &owner,
            ItemId::Task(t_clear),
            ItemPatch {
                project: Some(None),
                add_dependencies: vec![t_switch],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(upd_none.value.item.milestone.is_none());
    assert!(matches!(
        &upd_none.events[0].body,
        EventBody::ItemUpdated { fields, changes: Some(changes), .. }
            if fields.iter().any(|f| f == "project")
                && fields.iter().any(|f| f == "milestone")
                && matches!(changes.as_slice(), [
                    ..,
                    ItemChange::Dependencies { added, removed },
                    ItemChange::MilestoneId { from: Some(from), to: None },
                ] if added.len() == 1 && added[0].id == ItemId::Task(t_switch)
                    && removed.is_empty() && *from == m_live.id)
    ));

    let upd_switch = store
        .update_item(
            &owner,
            ItemId::Task(t_switch),
            ItemPatch {
                project: Some(Some(p2)),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(upd_switch.value.item.milestone.is_none());
    assert!(matches!(
        &upd_switch.events[0].body,
        EventBody::ItemUpdated { fields, changes: Some(changes), .. }
            if fields.iter().any(|f| f == "project")
                && fields.iter().any(|f| f == "milestone")
                && changes.contains(&ItemChange::MilestoneId { from: Some(m_live.id), to: None })
    ));

    // move_item_board clears milestone and emits ID-only MilestoneId on departure and arrival.
    for (tid, target_proj) in [(t_move_none, None), (t_move_proj, Some(p_b2))] {
        let moved = store
            .move_item_board(
                &owner,
                ItemId::Task(tid),
                b2,
                None,
                target_proj,
                None,
                Precondition::default(),
                limits::ATTACHMENT_QUOTA_BYTES_DEFAULT,
            )
            .await?;
        assert!(moved.value.item.milestone.is_none());
        let board_events: Vec<_> = moved
            .events
            .iter()
            .filter(|ev| matches!(ev.body, EventBody::ItemBoardChanged { .. }))
            .collect();
        assert_eq!(board_events.len(), 2);
        for ev in board_events {
            assert!(matches!(
                &ev.body,
                EventBody::ItemBoardChanged { changes, item, .. }
                    if item.milestone.is_none()
                        && changes.contains(&ItemChange::MilestoneId { from: Some(m_live.id), to: None })
            ));
            let json =
                serde_json::to_string(&ev.body).map_err(|e| StoreError::Internal(e.to_string()))?;
            assert!(!json.contains("SecretLive"));
        }
    }

    // Deleting a task with a milestone leaves the milestone intact.
    store
        .delete_item(
            &owner,
            ItemId::Task(t_del),
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store
            .list_project_milestones(p1, None)
            .await?
            .value
            .milestones
            .len(),
        1
    );

    // Deleting a project with tasks requires detach: true.
    assert!(matches!(
        store
            .delete_item(
                &owner,
                ItemId::Project(p1),
                false,
                false,
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::HasTasks { count: 1 }))
    ));
    let proj_del = store
        .delete_item(
            &owner,
            ItemId::Project(p1),
            false,
            true,
            Precondition::default(),
        )
        .await?;
    assert!(proj_del.events.iter().any(|ev| matches!(
        &ev.body,
        EventBody::ItemUpdated { fields, changes: Some(changes), item, .. }
            if item.id == ItemId::Task(t_detach)
                && item.milestone.is_none()
                && fields.iter().any(|f| f == "project")
                && fields.iter().any(|f| f == "milestone")
                && changes.contains(&ItemChange::MilestoneId { from: Some(m_live.id), to: None })
    )));
    let detached_card = store.get_item(ItemId::Task(t_detach)).await?.value.card;
    assert!(detached_card.project_id.is_none());
    assert!(detached_card.milestone.is_none());

    // All stored events and keyed results for p1 have milestone names redacted.
    let all_events = store
        .events_after(&start_cursor, &EventFilter::default(), 500)
        .await?;
    let all_json = serde_json::to_string(&all_events.iter().map(Arc::as_ref).collect::<Vec<_>>())
        .map_err(|e| StoreError::Internal(e.to_string()))?;
    for secret in ["MilestoneAlpha", "MilestoneBeta", "SecretLive"] {
        assert!(
            !all_json.contains(secret),
            "Project deletion redacts milestone names from the event feed."
        );
    }
    assert!(all_json.contains("(deleted milestone)"));
    assert_eq!(
        store
            .create_project_milestone(&keyed_create, p1, MilestoneName::parse("SecretLive")?)
            .await?
            .value
            .name
            .as_str(),
        "(deleted milestone)"
    );
    assert_eq!(
        store
            .rename_project_milestone(
                &keyed_rename,
                p1,
                m_old.id,
                MilestoneName::parse("MilestoneBeta")?,
            )
            .await?
            .value
            .name
            .as_str(),
        "(deleted milestone)"
    );
    let reordered_replay = store
        .reorder_project_milestones(&keyed_reorder, p1, vec![m_live.id, m_old.id], None)
        .await?;
    assert!(
        reordered_replay
            .value
            .iter()
            .all(|m| m.name.as_str() == "(deleted milestone)")
    );
    let set_replay = store
        .set_task_milestone(
            &keyed_set,
            t_detach,
            p1,
            Some(m_live.id),
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        set_replay
            .value
            .milestone
            .as_deref()
            .map(|m| m.name.as_str()),
        Some("(deleted milestone)")
    );

    // Board delete with projects, milestones, and assigned tasks succeeds and redacts names.
    let keyed_b2_ms = WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("ms-redact-board")?,
            method: "create_project_milestone".into(),
            fingerprint: Fingerprint::from_bytes([35; 32]),
        }),
        ..owner.clone()
    };
    let m_b2 = store
        .create_project_milestone(&keyed_b2_ms, p_b2, MilestoneName::parse("SecretBoardMs")?)
        .await?
        .value;
    store
        .set_task_milestone(
            &owner,
            t_move_proj,
            p_b2,
            Some(m_b2.id),
            Precondition::default(),
        )
        .await?;
    store.delete_board(&owner, b2).await?;
    let after_board = store
        .events_after(&start_cursor, &EventFilter::default(), 500)
        .await?;
    let after_board_json =
        serde_json::to_string(&after_board.iter().map(Arc::as_ref).collect::<Vec<_>>())
            .map_err(|e| StoreError::Internal(e.to_string()))?;
    assert!(
        !after_board_json.contains("SecretBoardMs"),
        "Board deletion redacts milestone names from the event feed."
    );
    assert_eq!(
        store
            .create_project_milestone(&keyed_b2_ms, p_b2, MilestoneName::parse("SecretBoardMs")?)
            .await?
            .value
            .name
            .as_str(),
        "(deleted milestone)"
    );
    Ok(())
}
