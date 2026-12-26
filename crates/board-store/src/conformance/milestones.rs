use std::sync::Arc;

use board_core::{
    ConflictReason, EventBody, Fingerprint, IdempotencyKey, ItemId, ItemKind, ItemRef,
    MilestoneCounts, MilestoneName, ProjectId, StatusCategory, input::Position, limits,
};

use super::{CaseResult, context, context_as, item_input, make_board};
use crate::{
    Idempotency, Store, StoreError, WriteCtx,
    write_scope::{Target, run},
};

#[doc(hidden)]
pub async fn milestone_catalog_contract(store: Arc<dyn Store>) -> CaseResult {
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
