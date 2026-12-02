//! Optional estimates on a per-board scale. A board's
//! `estimate_scale` (off by default) decides which points a write may set; a
//! scale change keeps stored values; a board move keeps an estimate only when
//! the target board's scale accepts it, and records a cleared one.

use super::{
    Arc, CaseResult, EventBody, Store, StoreError, WriteCtx, context, context_as, item_input,
    make_board, make_item,
};
use crate::{Idempotency, Written};
use board_core::{
    BoardChange, BoardId, BoardPatch, ConflictReason, Estimate, EstimateScale, Fingerprint,
    IdempotencyKey, ItemCard, ItemChange, ItemId, Timestamp,
    input::{ItemPatch, Precondition},
};

fn at(ctx: &WriteCtx, now: i64) -> WriteCtx {
    WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    }
}

fn points(value: u8) -> CaseResult<Estimate> {
    Ok(Estimate::try_from(value)?)
}

async fn set_scale(
    store: &dyn Store,
    ctx: &WriteCtx,
    board: BoardId,
    scale: EstimateScale,
) -> CaseResult<Written<crate::BoardWithStatuses>> {
    store
        .update_board(
            ctx,
            board,
            BoardPatch {
                estimate_scale: Some(scale),
                ..BoardPatch::default()
            },
        )
        .await
}

async fn set_estimate(
    store: &dyn Store,
    ctx: &WriteCtx,
    item: ItemId,
    estimate: Option<Estimate>,
    pre: Precondition,
) -> CaseResult<Written<crate::ItemUpdated>> {
    store
        .update_item(
            ctx,
            item,
            ItemPatch {
                estimate: Some(estimate),
                ..ItemPatch::default()
            },
            pre,
        )
        .await
}

fn estimate_changes(changes: &[ItemChange]) -> Vec<(Option<Estimate>, Option<Estimate>)> {
    changes
        .iter()
        .filter_map(|change| match change {
            ItemChange::Estimate { from, to } => Some((*from, *to)),
            _ => None,
        })
        .collect()
}

fn updated_changes(
    written: &Written<crate::ItemUpdated>,
) -> Vec<(Option<Estimate>, Option<Estimate>)> {
    written
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemUpdated { changes, .. } => changes.as_deref().map(estimate_changes),
            _ => None,
        })
        .flatten()
        .collect()
}

async fn card(store: &dyn Store, item: ItemId) -> CaseResult<ItemCard> {
    Ok(store.get_item(item).await?.value.card)
}

/// The board setting: off by default, set by an admin with one
/// `board_updated` event, refused to a member who is not an admin.
pub async fn estimate_scale_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 10).await?;
    let member = context_as(store.as_ref(), "estimate-member", 11).await?;
    let board = make_board(&store, "estimate-scale", 10).await?;
    let board_id = board.board.id;
    store.join_board(&member, board_id).await?;
    assert_eq!(board.board.estimate_scale, EstimateScale::Off);
    assert_eq!(
        store.get_board(board_id).await?.value.board.estimate_scale,
        EstimateScale::Off
    );

    let written = set_scale(
        store.as_ref(),
        &at(&admin, 12),
        board_id,
        EstimateScale::Fibonacci,
    )
    .await?;
    assert_eq!(written.value.board.estimate_scale, EstimateScale::Fibonacci);
    assert_eq!(written.value.board.version, board.board.version + 1);
    let changes: Vec<_> = written
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::BoardUpdated {
                changes, fields, ..
            } => Some((changes.clone(), fields.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(changes.len(), 1, "one board_updated event");
    assert_eq!(
        changes[0].0,
        [BoardChange::EstimateScale {
            from: EstimateScale::Off,
            to: EstimateScale::Fibonacci,
        }]
    );
    assert!(changes[0].1.iter().any(|field| field == "estimate_scale"));
    assert_eq!(
        store.get_board(board_id).await?.value.board.estimate_scale,
        EstimateScale::Fibonacci
    );

    // The same scale again changes nothing.
    let same = set_scale(
        store.as_ref(),
        &at(&admin, 13),
        board_id,
        EstimateScale::Fibonacci,
    )
    .await?;
    assert_eq!(same.events.len(), 0);

    // A member who is not an admin cannot change it.
    let refused = set_scale(
        store.as_ref(),
        &at(&member, 14),
        board_id,
        EstimateScale::Linear,
    )
    .await;
    assert!(
        matches!(refused, Err(StoreError::Forbidden(_))),
        "a member who is not an admin: {refused:?}"
    );
    assert_eq!(
        store.get_board(board_id).await?.value.board.estimate_scale,
        EstimateScale::Fibonacci
    );
    Ok(())
}

/// Writes: a value on the scale is stored with an `ItemChange::Estimate`; a
/// value off the scale, or any value while the scale is off, is refused with
/// no event; clearing is always accepted; a create takes an estimate too; a
/// keyed retry replays; `if_version` guards the write; a scale change keeps
/// every stored value, so a reader sees a value off the current scale.
pub async fn estimate_write_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 20).await?;
    let board = make_board(&store, "estimate-write", 20).await?;
    let board_id = board.board.id;
    let item = make_item(&store, board_id, None, "estimated", 21)
        .await?
        .item;

    // Off by default: no value is accepted, but clearing is.
    let off = set_estimate(
        store.as_ref(),
        &at(&admin, 22),
        item.id,
        Some(points(1)?),
        Precondition::default(),
    )
    .await;
    assert!(
        matches!(off, Err(StoreError::Invalid(_))),
        "estimates are off: {off:?}"
    );
    let cleared = set_estimate(
        store.as_ref(),
        &at(&admin, 23),
        item.id,
        None,
        Precondition::default(),
    )
    .await?;
    assert!(
        cleared.events.is_empty(),
        "clearing a missing estimate changes nothing"
    );
    assert_eq!(card(store.as_ref(), item.id).await?.estimate, None);

    set_scale(
        store.as_ref(),
        &at(&admin, 24),
        board_id,
        EstimateScale::Fibonacci,
    )
    .await?;
    let set = set_estimate(
        store.as_ref(),
        &at(&admin, 25),
        item.id,
        Some(points(5)?),
        Precondition::default(),
    )
    .await?;
    assert_eq!(set.value.item.estimate, Some(points(5)?));
    assert_eq!(updated_changes(&set), [(None, Some(points(5)?))]);
    assert_eq!(
        card(store.as_ref(), item.id).await?.estimate,
        Some(points(5)?)
    );

    // 4 is not on the Fibonacci scale: refused, nothing changes.
    let version = card(store.as_ref(), item.id).await?.version;
    let off_scale = set_estimate(
        store.as_ref(),
        &at(&admin, 26),
        item.id,
        Some(points(4)?),
        Precondition::default(),
    )
    .await;
    assert!(
        matches!(off_scale, Err(StoreError::Invalid(_))),
        "off the scale: {off_scale:?}"
    );
    let after = card(store.as_ref(), item.id).await?;
    assert_eq!((after.estimate, after.version), (Some(points(5)?), version));

    // `if_version` guards an estimate write like any field write.
    let stale = set_estimate(
        store.as_ref(),
        &at(&admin, 27),
        item.id,
        Some(points(8)?),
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

    // A keyed retry replays the first write and writes nothing more.
    let key = Idempotency {
        key: IdempotencyKey::parse("estimate-keyed")?,
        method: "update_item".into(),
        fingerprint: Fingerprint::from_bytes([67; 32]),
    };
    let keyed = WriteCtx {
        idempotency: Some(key),
        ..at(&admin, 28)
    };
    let first = set_estimate(
        store.as_ref(),
        &keyed,
        item.id,
        Some(points(2)?),
        Precondition::default(),
    )
    .await?;
    let retry = set_estimate(
        store.as_ref(),
        &keyed,
        item.id,
        Some(points(2)?),
        Precondition::default(),
    )
    .await?;
    assert!(retry.replayed);
    assert_eq!(retry.events.len(), 0);
    assert_eq!(retry.value.item.version, first.value.item.version);

    // A create takes an estimate the scale accepts, and refuses another.
    let mut new = item_input(
        board_id,
        None,
        "created estimated",
        board_core::input::Position::default(),
        None,
        None,
    )?;
    new.estimate = Some(points(3)?);
    let created = store
        .create_item(&at(&admin, 29), new.clone(), None)
        .await?;
    assert_eq!(created.value.item.estimate, Some(points(3)?));
    let created_card = created.events.iter().find_map(|event| match &event.body {
        EventBody::ItemCreated { item, .. } => Some(item.estimate),
        _ => None,
    });
    assert_eq!(created_card, Some(Some(points(3)?)));
    new.estimate = Some(points(4)?);
    new.title = board_core::ItemTitle::parse("refused estimate")?;
    let refused = store.create_item(&at(&admin, 30), new, None).await;
    assert!(
        matches!(refused, Err(StoreError::Invalid(_))),
        "a create off the scale: {refused:?}"
    );

    // A scale change, even to off, keeps every stored estimate and writes
    // no item event; a reader then sees a value off the current scale.
    let estimate = card(store.as_ref(), item.id).await?.estimate;
    let to_off = set_scale(
        store.as_ref(),
        &at(&admin, 31),
        board_id,
        EstimateScale::Off,
    )
    .await?;
    assert!(
        to_off
            .events
            .iter()
            .all(|event| matches!(event.body, EventBody::BoardUpdated { .. }))
    );
    assert_eq!(card(store.as_ref(), item.id).await?.estimate, estimate);
    set_scale(
        store.as_ref(),
        &at(&admin, 32),
        board_id,
        EstimateScale::Exponential,
    )
    .await?;
    let kept = card(store.as_ref(), created.value.item.id).await?;
    assert_eq!(
        kept.estimate,
        Some(points(3)?),
        "3 is off the exponential scale, and kept"
    );
    assert!(!EstimateScale::Exponential.accepts(points(3)?));
    // Keeping that value in another write is not refused; clearing it is accepted.
    let other = store
        .update_item(
            &at(&admin, 33),
            kept.id,
            ItemPatch {
                estimate: Some(Some(points(3)?)),
                title: Some(board_core::ItemTitle::parse("kept off the scale")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(other.value.item.estimate, Some(points(3)?));
    let clear = set_estimate(
        store.as_ref(),
        &at(&admin, 34),
        kept.id,
        None,
        Precondition::default(),
    )
    .await?;
    assert_eq!(updated_changes(&clear), [(Some(points(3)?), None)]);
    Ok(())
}

/// A board move keeps an estimate the target board's scale accepts, and
/// clears any other in the same move, recording it in the move's changes.
pub async fn estimate_move_board_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 40).await?;
    let source = make_board(&store, "estimate-move-source", 40).await?;
    let agrees = make_board(&store, "estimate-move-agrees", 40).await?;
    let differs = make_board(&store, "estimate-move-differs", 40).await?;
    set_scale(
        store.as_ref(),
        &at(&admin, 41),
        source.board.id,
        EstimateScale::Linear,
    )
    .await?;
    set_scale(
        store.as_ref(),
        &at(&admin, 41),
        agrees.board.id,
        EstimateScale::Fibonacci,
    )
    .await?;
    // `differs` stays off.

    let moved_changes = |written: &Written<board_core::ItemBoardMoved>| -> Vec<(Option<Estimate>, Option<Estimate>)> {
        written
            .events
            .iter()
            .filter_map(|event| match &event.body {
                EventBody::ItemBoardChanged { changes, departure: false, .. } => Some(estimate_changes(changes)),
                _ => None,
            })
            .flatten()
            .collect()
    };

    // 3 is on both the linear and the Fibonacci scale: kept, no estimate change.
    let kept = make_item(&store, source.board.id, None, "keeps its estimate", 42)
        .await?
        .item;
    set_estimate(
        store.as_ref(),
        &at(&admin, 43),
        kept.id,
        Some(points(3)?),
        Precondition::default(),
    )
    .await?;
    let moved = store
        .move_item_board(
            &at(&admin, 44),
            kept.id,
            agrees.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    assert_eq!(moved.value.item.estimate, Some(points(3)?));
    assert!(
        moved_changes(&moved).is_empty(),
        "a kept estimate is not a change"
    );
    assert_eq!(
        card(store.as_ref(), kept.id).await?.estimate,
        Some(points(3)?)
    );

    // The target board has estimates off: cleared in the move, and recorded.
    let cleared = make_item(&store, source.board.id, None, "loses its estimate", 45)
        .await?
        .item;
    set_estimate(
        store.as_ref(),
        &at(&admin, 46),
        cleared.id,
        Some(points(4)?),
        Precondition::default(),
    )
    .await?;
    let moved = store
        .move_item_board(
            &at(&admin, 47),
            cleared.id,
            differs.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    assert_eq!(moved.value.item.estimate, None);
    assert_eq!(moved_changes(&moved), [(Some(points(4)?), None)]);
    assert_eq!(card(store.as_ref(), cleared.id).await?.estimate, None);
    Ok(())
}

/// A scale change and an estimate write that race: the write either commits
/// first (and keeps its value) or sees the new scale and is refused. Never a
/// stored value the scale that committed before it refuses.
pub async fn estimate_scale_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 50).await?;
    for round in 0..8_i64 {
        let board = make_board(&store, &format!("estimate-race-{round}"), 50).await?;
        let board_id = board.board.id;
        set_scale(
            store.as_ref(),
            &at(&admin, 51),
            board_id,
            EstimateScale::Linear,
        )
        .await?;
        let item = make_item(&store, board_id, None, "raced", 52).await?.item;
        let (scale_store, write_store) = (Arc::clone(&store), Arc::clone(&store));
        let (scale_ctx, write_ctx) = (at(&admin, 53), at(&admin, 53));
        let scale = tokio::spawn(async move {
            set_scale(
                scale_store.as_ref(),
                &scale_ctx,
                board_id,
                EstimateScale::Exponential,
            )
            .await
        });
        let write = tokio::spawn(async move {
            set_estimate(
                write_store.as_ref(),
                &write_ctx,
                item.id,
                Some(Estimate::try_from(3)?),
                Precondition::default(),
            )
            .await
        });
        let scale = scale
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))??;
        let write = write
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))?;
        let scale_seq = scale.events.first().map(|event| event.seq);
        match write {
            Ok(written) => {
                let write_seq = written.events.first().map(|event| event.seq);
                assert!(
                    write_seq < scale_seq,
                    "round {round}: an accepted 3 committed before the exponential scale"
                );
                assert_eq!(
                    card(store.as_ref(), item.id).await?.estimate,
                    Some(points(3)?)
                );
            }
            Err(StoreError::Invalid(_)) => {
                assert_eq!(card(store.as_ref(), item.id).await?.estimate, None);
            }
            Err(other) => return Err(other),
        }
    }
    Ok(())
}
