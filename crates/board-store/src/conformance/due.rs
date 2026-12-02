//! Optional due dates. A due date is a calendar date
//! with no time and no zone; any board accepts any valid date, a write records
//! `ItemChange::Due`, `if_version` and idempotency keys guard it as every
//! write, and a board move keeps it.

use super::{
    Arc, CaseResult, EventBody, Store, StoreError, WriteCtx, context, item_input, make_board,
    make_item,
};
use crate::{Idempotency, Written};
use board_core::{
    ConflictReason, DueDate, Fingerprint, IdempotencyKey, ItemChange, ItemId, ItemKind, Timestamp,
    input::{ItemPatch, Precondition},
};

type DueChange = (Option<DueDate>, Option<DueDate>);

fn at(ctx: &WriteCtx, now: i64) -> WriteCtx {
    WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    }
}

fn date(raw: &str) -> CaseResult<DueDate> {
    Ok(DueDate::parse(raw)?)
}

async fn set_due(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
    due: Option<DueDate>,
    pre: Precondition,
) -> CaseResult<Written<crate::ItemUpdated>> {
    store
        .update_item(
            ctx,
            item,
            ItemPatch {
                due: Some(due),
                ..ItemPatch::default()
            },
            pre,
        )
        .await
}

fn due_changes(changes: &[ItemChange]) -> Vec<DueChange> {
    changes
        .iter()
        .filter_map(|change| match change {
            ItemChange::Due { from, to } => Some((*from, *to)),
            _ => None,
        })
        .collect()
}

fn updated(written: &Written<crate::ItemUpdated>) -> (Vec<DueChange>, Vec<String>) {
    let mut changes = Vec::new();
    let mut fields = Vec::new();
    for event in &written.events {
        if let EventBody::ItemUpdated {
            changes: Some(list),
            fields: names,
            ..
        } = &event.body
        {
            changes.extend(due_changes(list));
            fields.extend(names.iter().cloned());
        }
    }
    (changes, fields)
}

async fn due_of(store: &dyn Store, item: ItemId) -> CaseResult<Option<DueDate>> {
    Ok(store.get_item(item).await?.value.card.due)
}

/// Set, clear and create with a due date, on a task and on a project; the
/// version guard and the idempotency key (cases A1 to A3, A5 and A6).
pub async fn due_write_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 10).await?;
    let board = make_board(&store, "due-write", 10).await?;
    let board_id = board.board.id;
    let item = make_item(&store, board_id, None, "dated", 11).await?.item;
    assert_eq!(item.due, None);

    // A1: a set records the change and the field, and the version goes up.
    let set = set_due(
        store.as_ref(),
        &at(&admin, 12),
        item.id,
        Some(date("2026-11-20")?),
        Precondition::default(),
    )
    .await?;
    assert_eq!(set.value.item.due, Some(date("2026-11-20")?));
    assert_eq!(set.value.item.version, item.version + 1);
    let (changes, fields) = updated(&set);
    assert_eq!(changes, [(None, Some(date("2026-11-20")?))]);
    assert!(fields.iter().any(|field| field == "due"), "{fields:?}");
    assert_eq!(
        due_of(store.as_ref(), item.id).await?,
        Some(date("2026-11-20")?)
    );

    // A leap day is a date.
    let leap = set_due(
        store.as_ref(),
        &at(&admin, 13),
        item.id,
        Some(date("2028-02-29")?),
        Precondition::default(),
    )
    .await?;
    assert_eq!(
        updated(&leap).0,
        [(Some(date("2026-11-20")?), Some(date("2028-02-29")?))]
    );

    // A5: a stale version is a conflict, and the date stays.
    let version = store.get_item(item.id).await?.value.card.version;
    let stale = set_due(
        store.as_ref(),
        &at(&admin, 14),
        item.id,
        Some(date("2030-01-01")?),
        Precondition {
            if_version: Some(version - 1),
            ..Precondition::default()
        },
    )
    .await;
    assert!(
        matches!(
            stale,
            Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))
        ),
        "a stale version: {stale:?}"
    );
    assert_eq!(
        due_of(store.as_ref(), item.id).await?,
        Some(date("2028-02-29")?)
    );
    let current = set_due(
        store.as_ref(),
        &at(&admin, 15),
        item.id,
        Some(date("2030-01-01")?),
        Precondition {
            if_version: Some(version),
            ..Precondition::default()
        },
    )
    .await?;
    assert_eq!(current.value.item.due, Some(date("2030-01-01")?));

    // A3: a clear records it; a clear of no date changes nothing.
    let cleared = set_due(
        store.as_ref(),
        &at(&admin, 16),
        item.id,
        None,
        Precondition::default(),
    )
    .await?;
    assert_eq!(updated(&cleared).0, [(Some(date("2030-01-01")?), None)]);
    assert_eq!(due_of(store.as_ref(), item.id).await?, None);
    let again = set_due(
        store.as_ref(),
        &at(&admin, 17),
        item.id,
        None,
        Precondition::default(),
    )
    .await?;
    assert!(
        again.events.is_empty(),
        "clearing a missing due date changes nothing"
    );

    // A6: a keyed update replays its first result with no second event.
    let key = Idempotency {
        key: IdempotencyKey::parse("due-keyed")?,
        method: "update_item".into(),
        fingerprint: Fingerprint::from_bytes([59; 32]),
    };
    let keyed = WriteCtx {
        idempotency: Some(key),
        ..at(&admin, 18)
    };
    let first = set_due(
        store.as_ref(),
        &keyed,
        item.id,
        Some(date("2026-12-24")?),
        Precondition::default(),
    )
    .await?;
    let retry = set_due(
        store.as_ref(),
        &keyed,
        item.id,
        Some(date("2026-12-24")?),
        Precondition::default(),
    )
    .await?;
    assert!(retry.replayed);
    assert_eq!(retry.events.len(), 0);
    assert_eq!(retry.value.item.version, first.value.item.version);

    // A2: a project created with a due date (its target date).
    let mut new = item_input(
        board_id,
        None,
        "dated project",
        board_core::input::Position::default(),
        None,
        None,
    )?;
    new.kind = ItemKind::Project;
    new.due = Some(date("2027-01-31")?);
    let created = store.create_item(&at(&admin, 19), new, None).await?;
    assert_eq!(created.value.item.kind, ItemKind::Project);
    assert_eq!(created.value.item.due, Some(date("2027-01-31")?));
    let created_card = created.events.iter().find_map(|event| match &event.body {
        EventBody::ItemCreated { item, .. } => Some(item.due),
        _ => None,
    });
    assert_eq!(created_card, Some(Some(date("2027-01-31")?)));
    Ok(())
}

/// A board move keeps the due date, and records no due change (case B1).
pub async fn due_move_board_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 30).await?;
    let source = make_board(&store, "due-move-source", 30).await?;
    let target = make_board(&store, "due-move-target", 30).await?;
    let item = make_item(&store, source.board.id, None, "keeps its date", 31)
        .await?
        .item;
    set_due(
        store.as_ref(),
        &at(&admin, 32),
        item.id,
        Some(date("2026-11-20")?),
        Precondition::default(),
    )
    .await?;
    let moved = store
        .move_item_board(
            &at(&admin, 33),
            item.id,
            target.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    assert_eq!(moved.value.item.due, Some(date("2026-11-20")?));
    let changes: Vec<DueChange> = moved
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemBoardChanged { changes, .. } => Some(due_changes(changes)),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        changes.is_empty(),
        "a kept due date is not a change: {changes:?}"
    );
    assert_eq!(
        due_of(store.as_ref(), item.id).await?,
        Some(date("2026-11-20")?)
    );
    Ok(())
}
