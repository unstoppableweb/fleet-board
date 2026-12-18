//! `stats` cases: the day series of a fixed timeline under each filter and
//! an offset, events a little out of `at` order, a move inside one status,
//! the event cap (the counts and the cutoff of the walked prefix), the
//! references of the filter and the range checks.

use std::sync::Arc;

use board_core::{
    AgentId, AgentLookup, AgentName, BoardId, BoardRef, BoardSlug, CommentBody, CommentKind,
    DueDate, EventKind, ItemCard, ItemId, ItemKind, ItemRef, Stats, StatsTruncation,
    StatusCategory, Timestamp, WaitingQuestion,
    input::{MoveTo, Position, Precondition},
};

use super::{CaseResult, board_input, context, context_as, item_input, status_input};
use crate::{BoardWithStatuses, StatsQuery, Store, StoreError};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

fn internal(error: impl std::fmt::Display) -> StoreError {
    StoreError::Internal(error.to_string())
}

/// `[created, completed, scope, done, comments, status_changes]` of each day.
fn rows(stats: &Stats) -> Vec<[u64; 6]> {
    stats
        .days
        .iter()
        .map(|d| {
            [
                d.created,
                d.completed,
                d.scope,
                d.done,
                d.comments,
                d.status_changes,
            ]
        })
        .collect()
}

fn expect(what: &str, stats: &Stats, want: &[[u64; 6]], waits: u64) -> CaseResult {
    if rows(stats) != want || stats.waits_open_now != waits || stats.truncated.is_some() {
        return Err(internal(format!(
            "{what}: got {:?} waits {} truncated {:?}, want {want:?} waits {waits}",
            rows(stats),
            stats.waits_open_now,
            stats.truncated
        )));
    }
    Ok(())
}

/// A day series over three days, each item counted by its current values.
pub async fn stats_contract(store: Arc<dyn Store>) -> CaseResult {
    let from = DueDate::parse("2026-01-10")?;
    let start = from.days() * DAY;
    let statuses = || -> CaseResult<_> {
        Ok(Some(vec![
            status_input("Backlog", StatusCategory::Backlog)?,
            status_input("Doing", StatusCategory::Active)?,
            status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let me = context(store.as_ref(), MINUTE).await?;
    let alpha = store
        .create_board(&me, board_input("st-alpha", statuses()?)?)
        .await?
        .value;
    let beta = store
        .create_board(&me, board_input("st-beta", statuses()?)?)
        .await?
        .value;
    let owner: AgentId = context_as(store.as_ref(), "st-owner", MINUTE)
        .await?
        .actor
        .id()
        .ok_or(StoreError::Unauthorized)?;
    let status = |board: &BoardWithStatuses, index: usize| -> CaseResult<_> {
        board
            .task_statuses
            .get(index)
            .map(|s| s.id)
            .ok_or_else(|| internal("a status of the fixture"))
    };
    let at = |now: i64| context(store.as_ref(), now);
    let create = async |now: i64,
                        board: &BoardWithStatuses,
                        title: &str,
                        edit: &dyn Fn(&mut board_core::input::NewItem)|
           -> CaseResult<ItemCard> {
        let mut input = item_input(
            board.board.id,
            Some(status(board, 0)?),
            title,
            Position::Bottom,
            None,
            None,
        )?;
        edit(&mut input);
        Ok(store
            .create_item(&at(now).await?, input, None)
            .await?
            .value
            .item)
    };
    let move_to = async |now: i64,
                         item: ItemId,
                         to: board_core::StatusId,
                         position: Position|
           -> CaseResult<Vec<EventKind>> {
        let written = store
            .move_item(
                &at(now).await?,
                item,
                MoveTo {
                    status: to,
                    position,
                },
                None,
                Precondition::default(),
            )
            .await?;
        Ok(written.events.iter().map(|e| e.body.kind()).collect())
    };
    // The number of events that one comment writes.
    let comment = async |now: i64, item: ItemId| -> CaseResult<usize> {
        let written = store
            .add_comment(
                &at(now).await?,
                item,
                CommentBody::parse("a note")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        Ok(written.events.len())
    };

    // The timeline, in write (`seq`) order.
    let project = create(start - 2 * DAY, &alpha, "Plan", &|input| {
        input.kind = ItemKind::Project;
        input.status = None;
    })
    .await?;
    let project_id = match project.id {
        ItemId::Project(id) => id,
        ItemId::Task(_) => return Err(internal("a project expected")),
    };
    let before = create(start - DAY + HOUR, &alpha, "Before", &|_| {}).await?;
    move_to(
        start - DAY + 2 * HOUR,
        before.id,
        status(&alpha, 2)?,
        Position::Bottom,
    )
    .await?;
    create(start - 30 * MINUTE, &alpha, "Late evening", &|_| {}).await?;
    // Written before an earlier `at`, inside the slack: counts on day 0.
    comment(start + MINUTE, before.id).await?;
    // Before the range: counts nowhere at offset 0.
    comment(start - 5 * MINUTE, before.id).await?;
    let owned = create(start + HOUR, &alpha, "Owned", &|input| {
        input.owner = Some(owner);
        input.project = Some(project_id);
    })
    .await?;
    // A move inside one status is an `item_moved` event that is not a status
    // change. "Owned" goes above "Late evening" in the same column, so its
    // rank changes and the move writes its event.
    let same_status = move_to(
        start + 2 * HOUR,
        owned.id,
        status(&alpha, 0)?,
        Position::Top,
    )
    .await?;
    if same_status != [EventKind::ItemMoved] {
        return Err(internal(format!(
            "a move inside one status wrote {same_status:?}, want one item_moved event"
        )));
    }
    move_to(
        start + DAY + HOUR,
        owned.id,
        status(&alpha, 1)?,
        Position::Bottom,
    )
    .await?;
    comment(start + DAY + 2 * HOUR, owned.id).await?;
    let waiting = create(start + DAY + 3 * HOUR, &beta, "Waiting", &|_| {}).await?;
    move_to(
        start + 2 * DAY + HOUR,
        owned.id,
        status(&alpha, 2)?,
        Position::Bottom,
    )
    .await?;
    comment(start + 2 * DAY + 2 * HOUR, waiting.id).await?;
    store
        .set_waiting(
            &at(start + 2 * DAY + 4 * HOUR).await?,
            waiting.id,
            board_core::SetWaiting {
                agent: owner,
                question: WaitingQuestion::parse("Which one?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;

    let query = |boards: Option<Vec<BoardId>>| StatsQuery {
        boards: boards.map(|ids| ids.into_iter().map(BoardRef::Id).collect()),
        projects: Vec::new(),
        owners: Vec::new(),
        kind: ItemKind::Task,
        from,
        days: 3,
        tz_offset_min: 0,
        max_events: 100_000,
    };
    let all = store.stats(query(None)).await?;
    let days: Vec<DueDate> = all.days.iter().map(|d| d.day).collect();
    let want_days = (0..3)
        .map(|offset| DueDate::from_days(from.days() + offset))
        .collect::<Result<Vec<_>, _>>()?;
    if days != want_days {
        return Err(internal(format!("days {days:?}, want {want_days:?}")));
    }
    expect(
        "all boards",
        &all,
        &[[1, 0, 3, 1, 1, 0], [1, 0, 4, 1, 1, 1], [0, 1, 4, 2, 1, 1]],
        1,
    )?;
    expect(
        "alpha",
        &store.stats(query(Some(vec![alpha.board.id]))).await?,
        &[[1, 0, 3, 1, 1, 0], [0, 0, 3, 1, 1, 1], [0, 1, 3, 2, 0, 1]],
        0,
    )?;
    expect(
        "beta",
        &store.stats(query(Some(vec![beta.board.id]))).await?,
        &[[0, 0, 0, 0, 0, 0], [1, 0, 1, 0, 0, 0], [0, 0, 1, 0, 1, 0]],
        1,
    )?;
    let only_owned = [[1, 0, 1, 0, 0, 0], [0, 0, 1, 0, 1, 1], [0, 1, 1, 1, 0, 1]];
    expect(
        "owner",
        &store
            .stats(StatsQuery {
                owners: vec![AgentLookup::Id(owner)],
                ..query(None)
            })
            .await?,
        &only_owned,
        0,
    )?;
    expect(
        "project",
        &store
            .stats(StatsQuery {
                projects: vec![ItemRef::Id(project.id)],
                ..query(None)
            })
            .await?,
        &only_owned,
        0,
    )?;
    expect(
        "projects",
        &store
            .stats(StatsQuery {
                kind: ItemKind::Project,
                ..query(None)
            })
            .await?,
        &[[0, 0, 1, 0, 0, 0], [0, 0, 1, 0, 0, 0], [0, 0, 1, 0, 0, 0]],
        0,
    )?;
    // UTC+01:00: each day starts one hour earlier, so the item made at
    // 23:30 UTC and the comment at 23:55 UTC fall on day 0.
    expect(
        "offset",
        &store
            .stats(StatsQuery {
                tz_offset_min: 60,
                ..query(None)
            })
            .await?,
        &[[2, 0, 3, 1, 2, 0], [1, 0, 4, 1, 1, 1], [0, 1, 4, 2, 1, 1]],
        1,
    )?;

    // The cap, in a range of its own, in March: four comments on one task, in
    // write order and `at` order, so the walk starts at the first of them.
    // The walk stops after the events of the first two comments, and the
    // result says where. It is the same each time.
    let march = DueDate::parse("2026-03-01")?;
    let march_start = march.days() * DAY;
    let capped_task = create(march_start - HOUR, &alpha, "Capped", &|_| {}).await?;
    let per_comment = comment(march_start + HOUR, capped_task.id).await?;
    for now in [
        march_start + 2 * HOUR,
        march_start + DAY + HOUR,
        march_start + 2 * DAY + HOUR,
    ] {
        comment(now, capped_task.id).await?;
    }
    let in_march = |max_events: u64| StatsQuery {
        from: march,
        max_events,
        ..query(None)
    };
    let comments_by_day =
        |stats: &Stats| -> Vec<u64> { stats.days.iter().map(|d| d.comments).collect() };
    let whole = store.stats(in_march(100_000)).await?;
    if comments_by_day(&whole) != [2, 1, 1] || whole.truncated.is_some() {
        return Err(internal(format!(
            "march: {:?} {:?}, want [2, 1, 1] and no cutoff",
            comments_by_day(&whole),
            whole.truncated
        )));
    }
    for (comments, want_days, want_until) in [
        (2_usize, [2_u64, 0, 0], march_start + 2 * HOUR),
        (3, [2, 1, 0], march_start + DAY + HOUR),
    ] {
        let cap = u64::try_from(per_comment * comments).map_err(internal)?;
        let first = store.stats(in_march(cap)).await?;
        let again = store.stats(in_march(cap)).await?;
        let cutoff = first.truncated.map(|t| (t.reason, t.walked_until));
        if comments_by_day(&first) != want_days
            || cutoff != Some((StatsTruncation::EventCap, Timestamp(want_until)))
            || first.days != again.days
            || first.truncated != again.truncated
        {
            return Err(internal(format!(
                "capped at {cap} events: {:?} {cutoff:?} (then {:?}), want {want_days:?} until {want_until}",
                comments_by_day(&first),
                comments_by_day(&again)
            )));
        }
    }

    // The references of the filter: by slug as by id, and an unknown or
    // wrong one is refused inside the read.
    expect(
        "alpha by slug",
        &store
            .stats(StatsQuery {
                boards: Some(vec![BoardRef::Slug(BoardSlug::parse("st-alpha")?)]),
                ..query(None)
            })
            .await?,
        &[[1, 0, 3, 1, 1, 0], [0, 0, 3, 1, 1, 1], [0, 1, 3, 2, 0, 1]],
        0,
    )?;
    for (what, bad, want_missing) in [
        (
            "unknown board",
            StatsQuery {
                boards: Some(vec![BoardRef::Slug(BoardSlug::parse("st-nowhere")?)]),
                ..query(None)
            },
            true,
        ),
        (
            "unknown owner",
            StatsQuery {
                owners: vec![AgentLookup::Name(AgentName::parse("st-nobody")?)],
                ..query(None)
            },
            true,
        ),
        (
            "a task as a project",
            StatsQuery {
                projects: vec![ItemRef::Id(owned.id)],
                ..query(None)
            },
            false,
        ),
    ] {
        match (store.stats(bad).await, want_missing) {
            (Err(StoreError::NotFound { .. }), true) | (Err(StoreError::Invalid(_)), false) => {}
            (other, _) => return Err(internal(format!("{what}: {other:?}"))),
        }
    }

    for (what, bad) in [
        (
            "no days",
            StatsQuery {
                days: 0,
                ..query(None)
            },
        ),
        (
            "181 days",
            StatsQuery {
                days: 181,
                ..query(None)
            },
        ),
        (
            "offset 841",
            StatsQuery {
                tz_offset_min: 841,
                ..query(None)
            },
        ),
    ] {
        match store.stats(bad).await {
            Err(StoreError::Invalid(_)) => {}
            other => return Err(internal(format!("{what}: {other:?}"))),
        }
    }
    Ok(())
}
