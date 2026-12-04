//! `stats` cases: the day series of a fixed timeline under each filter and
//! an offset, events a little out of `at` order, the event cap and the
//! range checks.

use std::sync::Arc;

use board_core::{
    AgentId, BoardId, CommentBody, CommentKind, DueDate, ItemCard, ItemId, ItemKind, Stats,
    StatsTruncation, StatusCategory, WaitingQuestion,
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
           -> CaseResult {
        store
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
        Ok(())
    };
    let comment = async |now: i64, item: ItemId| -> CaseResult {
        store
            .add_comment(
                &at(now).await?,
                item,
                CommentBody::parse("a note")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        Ok(())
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
    // A move inside the same status is not a status change.
    move_to(
        start + 2 * DAY + 3 * HOUR,
        waiting.id,
        status(&beta, 0)?,
        Position::Top,
    )
    .await?;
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
        boards,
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
                owners: vec![owner],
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
                projects: vec![project.id],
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

    // The cap: a range with more events stops early, the same way each time.
    let capped = StatsQuery {
        max_events: 2,
        ..query(None)
    };
    let first = store.stats(capped.clone()).await?;
    let again = store.stats(capped).await?;
    if first.truncated.map(|t| t.reason) != Some(StatsTruncation::EventCap)
        || first.days != again.days
        || first.truncated != again.truncated
    {
        return Err(internal(format!(
            "capped: {:?} then {:?}",
            first.truncated, again.truncated
        )));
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
