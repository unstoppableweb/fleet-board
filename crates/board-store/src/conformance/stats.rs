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
        member: None,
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

/// Stats reads scoped to a hosted member's grants.
///
/// - `boards: None` with a member returns only items on the member's boards.
/// - An explicit board the member holds resolves and counts correctly.
/// - An explicit board the member does not hold returns `NotFound`.
/// - A project on an ungranted board returns `NotFound`.
/// - A project on a granted board returns the correct counts.
/// - `owners` resolves by agent identity, independent of board membership.
pub async fn stats_member_scoping_contract(store: Arc<dyn Store>) -> CaseResult {
    let from = DueDate::parse("2026-02-10")?;
    let start = from.days() * DAY;
    let admin = context(store.as_ref(), MINUTE).await?;
    let statuses = || -> CaseResult<_> {
        Ok(Some(vec![
            status_input("Todo", StatusCategory::Backlog)?,
            status_input("Done", StatusCategory::Done)?,
        ]))
    };
    let visible = store
        .create_board(&admin, board_input("sv-visible", statuses()?)?)
        .await?
        .value;
    let hidden = store
        .create_board(&admin, board_input("sv-hidden", statuses()?)?)
        .await?
        .value;

    let member_ctx = context_as(store.as_ref(), "sv-member", MINUTE).await?;
    let member: AgentId = member_ctx
        .actor
        .id()
        .ok_or_else(|| internal("missing member id"))?;
    store.join_board(&member_ctx, visible.board.id).await?;

    let outsider_ctx = context_as(store.as_ref(), "sv-outsider", MINUTE).await?;
    let outsider: AgentId = outsider_ctx
        .actor
        .id()
        .ok_or_else(|| internal("missing outsider id"))?;

    let at = |now: i64| context(store.as_ref(), now);
    let todo_visible = visible
        .task_statuses
        .first()
        .map(|s| s.id)
        .ok_or_else(|| internal("no visible status"))?;
    let todo_hidden = hidden
        .task_statuses
        .first()
        .map(|s| s.id)
        .ok_or_else(|| internal("no hidden status"))?;

    // One task on the visible board, one on the hidden board, same day.
    let task_v = store
        .create_item(
            &at(start + HOUR).await?,
            item_input(
                visible.board.id,
                Some(todo_visible),
                "Visible task",
                board_core::input::Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let task_h = store
        .create_item(
            &at(start + HOUR).await?,
            item_input(
                hidden.board.id,
                Some(todo_hidden),
                "Hidden task",
                board_core::input::Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;

    // A project on the visible board (for project-scoping tests).
    let mut proj_input = item_input(
        visible.board.id,
        None,
        "Visible project",
        board_core::input::Position::Bottom,
        None,
        None,
    )?;
    proj_input.kind = ItemKind::Project;
    proj_input.status = None;
    let project_v = store
        .create_item(&at(start + 2 * HOUR).await?, proj_input, None)
        .await?
        .value
        .item;
    let project_v_id = project_v.id;

    // A project on the hidden board.
    let mut proj_hidden = item_input(
        hidden.board.id,
        None,
        "Hidden project",
        board_core::input::Position::Bottom,
        None,
        None,
    )?;
    proj_hidden.kind = ItemKind::Project;
    proj_hidden.status = None;
    let project_h = store
        .create_item(&at(start + 2 * HOUR).await?, proj_hidden, None)
        .await?
        .value
        .item;

    let base = StatsQuery {
        boards: None,
        projects: Vec::new(),
        owners: Vec::new(),
        kind: ItemKind::Task,
        from,
        days: 1,
        tz_offset_min: 0,
        max_events: 100_000,
        member: None,
    };

    // No member: sees both boards (2 tasks created).
    let all = store.stats(base.clone()).await?;
    if all.days[0].created != 2 {
        return Err(internal(format!(
            "no member: created={}, want 2",
            all.days[0].created
        )));
    }

    // Member, all boards (None): sees only the granted board (1 task).
    let scoped = store
        .stats(StatsQuery {
            member: Some(member),
            ..base.clone()
        })
        .await?;
    if scoped.days[0].created != 1
        || scoped.days[0].comments != 0
        || scoped.days[0].status_changes != 0
        || scoped.waits_open_now != 0
    {
        return Err(internal(format!(
            "member all-boards: created={} comments={} status_changes={} waits={}, \
             want 1/0/0/0",
            scoped.days[0].created,
            scoped.days[0].comments,
            scoped.days[0].status_changes,
            scoped.waits_open_now
        )));
    }

    // Member, explicit granted board: same as above.
    let explicit_granted = store
        .stats(StatsQuery {
            boards: Some(vec![BoardRef::Id(visible.board.id)]),
            member: Some(member),
            ..base.clone()
        })
        .await?;
    if explicit_granted.days[0].created != 1
        || explicit_granted.days[0].comments != 0
        || explicit_granted.days[0].status_changes != 0
        || explicit_granted.waits_open_now != 0
    {
        return Err(internal(format!(
            "member explicit granted: created={} comments={} status_changes={} waits={}, \
             want 1/0/0/0",
            explicit_granted.days[0].created,
            explicit_granted.days[0].comments,
            explicit_granted.days[0].status_changes,
            explicit_granted.waits_open_now
        )));
    }

    // Member, explicit ungranted board: NotFound.
    match store
        .stats(StatsQuery {
            boards: Some(vec![BoardRef::Id(hidden.board.id)]),
            member: Some(member),
            ..base.clone()
        })
        .await
    {
        Err(StoreError::NotFound { .. }) => {}
        other => {
            return Err(internal(format!(
                "member ungranted board: want NotFound, got {other:?}"
            )));
        }
    }

    // Member, project kind scoped to granted boards: sees only the
    // visible project (1 project created on day 0).
    let proj_scoped = store
        .stats(StatsQuery {
            kind: ItemKind::Project,
            member: Some(member),
            ..base.clone()
        })
        .await?;
    if proj_scoped.days[0].scope != 1 || proj_scoped.waits_open_now != 0 {
        return Err(internal(format!(
            "member project kind: scope={} waits={}, want 1 and 0",
            proj_scoped.days[0].scope, proj_scoped.waits_open_now
        )));
    }

    // Member, explicit project filter on the granted board: resolves
    // and returns zero tasks (no tasks assigned to this project).
    let proj_explicit = store
        .stats(StatsQuery {
            projects: vec![ItemRef::Id(project_v_id)],
            member: Some(member),
            ..base.clone()
        })
        .await
        .map_err(|e| internal(format!("member granted project: {e:?}")))?;
    if proj_explicit.days[0].created != 0 || proj_explicit.waits_open_now != 0 {
        return Err(internal(format!(
            "member explicit project: created={} waits={}, want 0 and 0",
            proj_explicit.days[0].created, proj_explicit.waits_open_now
        )));
    }

    // Member, project on hidden board via ItemRef: NotFound.
    match store
        .stats(StatsQuery {
            projects: vec![ItemRef::Id(project_h.id)],
            member: Some(member),
            ..base.clone()
        })
        .await
    {
        Err(StoreError::NotFound { .. }) => {}
        other => {
            return Err(internal(format!(
                "member hidden project: want NotFound, got {other:?}"
            )));
        }
    }

    // Member, owner filter: resolves the agent whether or not on member's boards.
    store
        .stats(StatsQuery {
            owners: vec![AgentLookup::Id(outsider)],
            member: Some(member),
            ..base.clone()
        })
        .await
        .map_err(|e| internal(format!("member outsider owner: {e:?}")))?;

    // Task on visible board with member as owner: counted in scoped stats.
    let mut owned_input = item_input(
        visible.board.id,
        Some(todo_visible),
        "Owned by member",
        board_core::input::Position::Bottom,
        None,
        None,
    )?;
    owned_input.owner = Some(member);
    store
        .create_item(&at(start + 3 * HOUR).await?, owned_input, None)
        .await?;
    let member_owned = store
        .stats(StatsQuery {
            owners: vec![AgentLookup::Id(member)],
            member: Some(member),
            ..base.clone()
        })
        .await?;
    if member_owned.days[0].created == 0 {
        return Err(internal(
            "member owner filter on granted board: expected >0 items",
        ));
    }

    // A task on the hidden board passed in projects: returns NotFound, not Invalid.
    match store
        .stats(StatsQuery {
            projects: vec![ItemRef::Id(task_h.id)],
            member: Some(member),
            ..base.clone()
        })
        .await
    {
        Err(StoreError::NotFound { .. }) => {}
        other => {
            return Err(internal(format!(
                "task on hidden board as project: want NotFound, got {other:?}"
            )));
        }
    }

    // Board-move invariant: an event written on board X is not counted
    // for a member of board Y, even after the item moves to board Y.
    // The cross-board move event itself has scope {X, Y}, so it is also
    // excluded for a member who lacks a grant on X.
    // Admin stats (global walk) count all events on the item after it
    // is on the visible board; the event scope is not checked for admin.
    let move_day = DueDate::parse("2026-02-15")?;
    let move_start = move_day.days() * DAY;
    let task_m = store
        .create_item(
            &at(move_start + HOUR).await?,
            item_input(
                hidden.board.id,
                Some(todo_hidden),
                "Move sub-test",
                board_core::input::Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    // Pre-move comment: scope board is hidden.
    store
        .add_comment(
            &at(move_start + 2 * HOUR).await?,
            task_m.id,
            CommentBody::parse("pre-move")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store
        .move_item_board(
            &at(move_start + 3 * HOUR).await?,
            task_m.id,
            visible.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    // Post-move comment: scope board is visible.
    store
        .add_comment(
            &at(move_start + 4 * HOUR).await?,
            task_m.id,
            CommentBody::parse("post-move")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let move_base = StatsQuery {
        from: move_day,
        days: 1,
        ..base.clone()
    };
    // Admin global (no boards): item is on visible, global walk counts
    // all events on the item. Expect both comments.
    let admin_mv = store.stats(move_base.clone()).await?;
    if admin_mv.days[0].comments < 2 {
        return Err(internal(format!(
            "admin move-global: comments={}, want >=2",
            admin_mv.days[0].comments
        )));
    }
    // Admin with explicit board filter: global walk, item board_id is
    // visible. Pre-move comment is included via the item join.
    let admin_mv_board = store
        .stats(StatsQuery {
            boards: Some(vec![BoardRef::Id(visible.board.id)]),
            ..move_base.clone()
        })
        .await?;
    if admin_mv_board.days[0].comments < 2 {
        return Err(internal(format!(
            "admin move-board: comments={}, want >=2",
            admin_mv_board.days[0].comments
        )));
    }
    // Member (holds visible, not hidden): walk_scoped checks event scope.
    // Pre-move comment scope is {hidden}: not counted for member.
    // Post-move comment scope is {visible}: counted for member.
    let member_mv = store
        .stats(StatsQuery {
            member: Some(member),
            ..move_base.clone()
        })
        .await?;
    if member_mv.days[0].comments != 1 {
        return Err(internal(format!(
            "member move-global: comments={}, want 1 (post-move only)",
            member_mv.days[0].comments
        )));
    }
    // Member with explicit granted board: same result as member-global.
    let member_mv_board = store
        .stats(StatsQuery {
            boards: Some(vec![BoardRef::Id(visible.board.id)]),
            member: Some(member),
            ..move_base.clone()
        })
        .await?;
    if member_mv_board.days[0].comments != 1 {
        return Err(internal(format!(
            "member move-board: comments={}, want 1 (post-move only)",
            member_mv_board.days[0].comments
        )));
    }

    // Multi-board event_scope_boards invariant: mark task_m (on visible) as
    // duplicate of task_h (on hidden), then reopen task_m on reopen_day.
    // The reopen ItemMoved carries cleared_relation pointing to hidden, so
    // its event_scope_boards is {visible, hidden}: admin counts status_changes=1,
    // while member (missing hidden) must see status_changes=0.
    store
        .mark_duplicate(
            &at(move_start + 5 * HOUR).await?,
            task_m.id,
            task_h.id,
            crate::MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let reopen_day = DueDate::parse("2026-02-16")?;
    let reopen_start = reopen_day.days() * DAY;
    store
        .move_item(
            &at(reopen_start + HOUR).await?,
            task_m.id,
            MoveTo {
                status: todo_visible,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let reopen_base = StatsQuery {
        from: reopen_day,
        days: 1,
        ..base.clone()
    };
    let admin_reopen = store
        .stats(StatsQuery {
            boards: Some(vec![BoardRef::Id(visible.board.id)]),
            ..reopen_base.clone()
        })
        .await?;
    if admin_reopen.days[0].status_changes != 1 {
        return Err(internal(format!(
            "admin reopen-board: status_changes={}, want 1",
            admin_reopen.days[0].status_changes
        )));
    }
    let member_reopen = store
        .stats(StatsQuery {
            member: Some(member),
            ..reopen_base.clone()
        })
        .await?;
    if member_reopen.days[0].status_changes != 0 {
        return Err(internal(format!(
            "member reopen-global: status_changes={}, want 0 (multi-board scope)",
            member_reopen.days[0].status_changes
        )));
    }
    let member_reopen_board = store
        .stats(StatsQuery {
            boards: Some(vec![BoardRef::Id(visible.board.id)]),
            member: Some(member),
            ..reopen_base
        })
        .await?;
    if member_reopen_board.days[0].status_changes != 0 {
        return Err(internal(format!(
            "member reopen-board: status_changes={}, want 0 (multi-board scope)",
            member_reopen_board.days[0].status_changes
        )));
    }

    // Member query_items_in_scope naming an ungranted board in FilterQuery:
    // exercises store-level scope() membership check directly.
    let hidden_board_id = hidden.board.id;
    match store
        .query_items_in_scope(
            crate::CatalogQuery {
                boards: None,
                member: Some(member),
                statuses: false,
                labels: false,
                item_names: std::collections::BTreeSet::new(),
            },
            Box::new(move |_| {
                Ok(crate::FilterQuery {
                    boards: vec![hidden_board_id],
                    kind: ItemKind::Task,
                    filter: board_core::filter::ResolvedFilter::default(),
                    order: board_core::filter::QueryOrder::Rank,
                    now: Timestamp(move_start + 5 * HOUR),
                })
            }),
            board_core::PageRequest::first(),
        )
        .await
    {
        Err(crate::ScopedQueryError::Store(StoreError::NotFound { .. })) => {}
        other => {
            return Err(internal(format!(
                "member query_items named ungranted board: want NotFound, got {other:?}"
            )));
        }
    }

    // Hidden-board events do not count against the member's event cap.
    let scope_day = DueDate::parse("2026-02-20")?;
    let scope_start = scope_day.days() * DAY;
    for i in 0..5_i64 {
        store
            .add_comment(
                &at(scope_start + (i + 1) * HOUR).await?,
                task_h.id,
                CommentBody::parse("note")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
    }
    store
        .add_comment(
            &at(scope_start + HOUR).await?,
            task_v.id,
            CommentBody::parse("note")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let scoped_walk = store
        .stats(StatsQuery {
            from: scope_day,
            days: 1,
            max_events: 2,
            member: Some(member),
            ..base.clone()
        })
        .await?;
    if scoped_walk.days[0].comments != 1 {
        return Err(internal(format!(
            "scoped walk: comments={}, want 1",
            scoped_walk.days[0].comments
        )));
    }
    if scoped_walk.truncated.is_some() {
        return Err(internal(format!(
            "scoped walk: truncated={:?}, want None",
            scoped_walk.truncated
        )));
    }

    // A member with zero board grants sees all-zero counts and no truncation.
    let zero_ctx = context_as(store.as_ref(), "sv-zero-grants", MINUTE).await?;
    let zero_id: AgentId = zero_ctx
        .actor
        .id()
        .ok_or_else(|| internal("missing zero-grants id"))?;
    let zero_stats = store
        .stats(StatsQuery {
            member: Some(zero_id),
            ..base.clone()
        })
        .await?;
    if zero_stats.days[0].created != 0 || zero_stats.truncated.is_some() {
        return Err(internal(format!(
            "zero grants: created={}, truncated={:?}, want 0 and None",
            zero_stats.days[0].created, zero_stats.truncated
        )));
    }

    // Probe item-filter contract: a comment written on a granted board
    // while the item is on that board must not count for a member after the
    // item moves to an ungranted board. The cap probe must join `items`
    // and apply the item filter, so the moved-away comment does not
    // consume `max_events` or distort `walked_until`.
    let cap_day = DueDate::parse("2026-02-22")?;
    let cap_start = cap_day.days() * DAY;
    let task_cap = store
        .create_item(
            &at(cap_start + HOUR).await?,
            item_input(
                visible.board.id,
                Some(todo_visible),
                "Cap probe sub-test",
                board_core::input::Position::Bottom,
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    // Comment on task_cap while on visible (scope: visible).
    store
        .add_comment(
            &at(cap_start + 2 * HOUR).await?,
            task_cap.id,
            CommentBody::parse("before move")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    // Move task_cap to hidden; its current board becomes hidden.
    store
        .move_item_board(
            &at(cap_start + 3 * HOUR).await?,
            task_cap.id,
            hidden.board.id,
            Some(board_core::StatusRef::Id(todo_hidden)),
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    // Comment on task_v (on visible) after the move.
    store
        .add_comment(
            &at(cap_start + 4 * HOUR).await?,
            task_v.id,
            CommentBody::parse("after move")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let cap_base = StatsQuery {
        from: cap_day,
        days: 1,
        ..base.clone()
    };
    // Member (holds visible, not hidden), max_events: 1.
    // task_cap is on hidden: its pre-move comment must not appear.
    // Only task_v's comment must count.
    let cap_one = store
        .stats(StatsQuery {
            max_events: 1,
            member: Some(member),
            ..cap_base.clone()
        })
        .await?;
    if cap_one.days[0].comments != 1 {
        return Err(internal(format!(
            "cap probe: comments={}, want 1 (moved-away comment not counted)",
            cap_one.days[0].comments
        )));
    }
    if cap_one.truncated.is_some() {
        return Err(internal(format!(
            "cap probe: truncated={:?}, want None (only 1 eligible event)",
            cap_one.truncated
        )));
    }
    // max_events: 0 with an eligible event must report truncation, not None.
    let cap_zero = store
        .stats(StatsQuery {
            max_events: 0,
            member: Some(member),
            ..cap_base.clone()
        })
        .await?;
    if cap_zero.truncated.is_none() {
        return Err(internal(
            "cap probe: max_events 0 must report truncated when events exist".to_owned(),
        ));
    }

    let _ = (task_v, task_m, task_cap);
    Ok(())
}
