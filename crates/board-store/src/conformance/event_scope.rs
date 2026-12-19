//! One write scenario for the board index of events.
//!
//! A backend runs the scenario, then compares its own index rows with
//! `Event::board_scope` for each event the scenario returns.

use super::{
    Arc, CaseResult, Event, EventBody, EventFilter, ItemCreated, Position, Precondition, Store,
    context, item_input, make_board, task_id,
};
use crate::{WriteCtx, Written};
use board_core::{ActorRef, BoardId, Cursor, ItemId, StatusRef, input::MoveTo};

async fn create(
    store: &dyn Store,
    ctx: &WriteCtx,
    board: BoardId,
    title: &str,
    blocker: Option<ItemId>,
) -> CaseResult<Written<ItemCreated>> {
    let mut input = item_input(board, None, title, Position::Bottom, None, None)?;
    if let Some(blocker) = blocker {
        input.dependencies.push(task_id(blocker)?);
    }
    store.create_item(ctx, input, None).await
}

fn names(event: &Event, boards: &[BoardId]) -> bool {
    let scope = event.board_scope();
    boards.iter().all(|board| scope.contains(board))
}

/// Writes a change on one board, a move between boards, a relation
/// between boards, a private dependency recount, a hosted dependency
/// recount and an agent registration. It returns the whole event log,
/// after it checks that the log has an event of each class.
#[doc(hidden)]
pub async fn event_scope_scenario(store: Arc<dyn Store>) -> CaseResult<Vec<Arc<Event>>> {
    let start = Cursor::start(store.store_id());
    let actor = context(store.as_ref(), 1).await?;
    let home = make_board(&store, "scope-home", 2).await?;
    let away = make_board(&store, "scope-away", 3).await?;
    let own = make_board(&store, "scope-own", 4).await?;
    let (home_id, away_id, own_id) = (home.board.id, away.board.id, own.board.id);

    let single = create(store.as_ref(), &actor, home_id, "single", None).await?;
    let single = single.value.item;
    let mover = create(store.as_ref(), &actor, home_id, "mover", None).await?;
    let mover = mover.value.item;
    let moved = store
        .move_item_board(
            &actor,
            mover.id,
            away_id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    let related = store.relate_items(&actor, mover.id, single.id).await?;

    let blocker = create(store.as_ref(), &actor, home_id, "blocker", None).await?;
    let blocker = blocker.value.item;
    create(
        store.as_ref(),
        &actor,
        own_id,
        "dependent",
        Some(blocker.id),
    )
    .await?;
    let done = MoveTo {
        status: home.task_statuses[5].id,
        position: Position::Bottom,
    };
    store
        .move_item(&actor, blocker.id, done, None, Precondition::default())
        .await?;

    store.set_admin_grants_only(true);
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        ..actor.clone()
    };
    let reopened = store
        .move_item_board(
            &admin,
            blocker.id,
            away_id,
            Some(StatusRef::Id(away.task_statuses[0].id)),
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await;
    store.set_admin_grants_only(false);
    let reopened = reopened?;

    let log = store
        .events_after(&start, &EventFilter::default(), 500)
        .await?;
    let in_one_board = log
        .iter()
        .any(|event| names(event, &[home_id]) && event.board_scope().len() == 1);
    let board_move = moved.events.iter().any(|event| {
        matches!(event.body, EventBody::ItemBoardChanged { .. })
            && names(event, &[home_id, away_id])
    });
    let relation = related.events.iter().any(|event| {
        matches!(event.body, EventBody::RelationsChanged { .. })
            && names(event, &[home_id, away_id])
    });
    let private_recount = log.iter().any(|event| {
        event.board.is_some()
            && event.body.is_dependency_recount()
            && event.board_scope().is_empty()
    });
    let hosted_recount = reopened.events.iter().any(|event| {
        event.body.is_dependency_recount() && names(event, &[own_id, home_id, away_id])
    });
    let no_board = log.iter().any(|event| event.board.is_none());
    assert!(in_one_board, "scenario has no one-board event");
    assert!(board_move, "scenario has no cross-board move event");
    assert!(relation, "scenario has no cross-board relation event");
    assert!(private_recount, "scenario has no private recount event");
    assert!(hosted_recount, "scenario has no hosted recount event");
    assert!(no_board, "scenario has no event without a board");
    Ok(log)
}
