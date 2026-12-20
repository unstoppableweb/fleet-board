//! The `stats` read ([`board_store::Store::stats`]).
//!
//! The cost has a bound without an index on `events.at`:
//!
//! - `created`, `completed`, `scope` and `done` come from the items table:
//!   one grouped statement and one count each, on the `(kind, created_at)`
//!   and `(kind, completed_at)` indexes (or their board forms).
//! - `comments` and `status_changes` come from ONE walk of a `seq` range.
//!   Events are appended in nearly `at` order, so a binary search on the
//!   `seq` primary key finds the range. The daemon takes `at` when a
//!   request starts and the writer gives `seq` at the commit, so the range
//!   has a slack ([`board_core::limits::STATS_SLACK_MS`]) at each end, and
//!   each event counts in the day of its own `at`.
//! - The walk reads at most `max_events` events of the range. A longer range
//!   gives `truncated`: the same data gives the same result each time.
//! - The walk drives from `events` (`CROSS JOIN` keeps that order) and finds
//!   each item by its primary key, so its cost is the length of the range.
//! - The references of the filter (boards, projects, owners) resolve inside
//!   the read, so the permit and the deadline cover them.
//! - The two ends of the `seq` range are two seeks on the primary key. One
//!   statement with both `min` and `max` would scan the whole table.
//! - A member-scoped read uses `event_scope_boards` to count only events
//!   whose scope boards are all granted to the member. The binary search
//!   bounds that probe to the date window via the `(board_id, seq)` index.
//!   An admin read uses the global seq-range walk even with a board filter;
//!   it matches the item's current board, not the event's scope boards.

use board_core::{
    AgentLookup, DueDate, ItemId, Stats, StatsDay, StatsTruncated, StatsTruncation, StoreId,
    Timestamp, limits,
};
use board_store::{StatsQuery, StoreError};
use rusqlite::{Connection, OptionalExtension, params_from_iter, types::Value};

use crate::{
    Result,
    budget::{Deadline, Step},
    db, queries,
};

const DAY_MS: i64 = 86_400_000;
/// The widest offset from UTC, in minutes (UTC+14:00).
const MAX_OFFSET_MIN: i32 = 840;

/// The UTC time at which the first day of `query` starts.
fn start_of(query: &StatsQuery) -> i64 {
    query.from.days() * DAY_MS - i64::from(query.tz_offset_min) * 60_000
}

/// The item conditions of a read, as SQL on the alias `i`, with the values
/// of its placeholders.
struct ItemFilter {
    sql: String,
    values: Vec<Value>,
    boards: Option<Vec<String>>,
}

/// The ids that the references of a query name.
struct Resolved {
    boards: Option<Vec<String>>,
    projects: Vec<String>,
    owners: Vec<String>,
}

/// Resolves the references of `query` on the read's own connection. The
/// deadline is checked before each reference.
fn resolve(conn: &Connection, query: &StatsQuery, deadline: &Deadline) -> Result<Resolved> {
    let boards = match (&query.boards, query.member) {
        (None, None) => None,
        (None, Some(member)) => {
            deadline.check(Step::Stats, conn)?;
            let mut stmt = conn
                .prepare(
                    "SELECT b.id FROM board_members m \
                     JOIN boards b ON b.id=m.board_id \
                     WHERE m.agent_id=? ORDER BY b.slug",
                )
                .map_err(db::error)?;
            let rows = stmt
                .query_map([member.to_string()], |row| row.get::<_, String>(0))
                .map_err(db::error)?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(db::error)?);
            }
            Some(ids)
        }
        (Some(references), member) => {
            let mut ids = Vec::with_capacity(references.len());
            for reference in references {
                deadline.check(Step::Stats, conn)?;
                let id = match member {
                    Some(m) => queries::hosted_board(conn, reference, m)?,
                    None => queries::resolve_board(conn, reference)?,
                };
                ids.push(id.to_string());
            }
            Some(ids)
        }
    };
    let mut projects = Vec::with_capacity(query.projects.len());
    for reference in &query.projects {
        deadline.check(Step::Stats, conn)?;
        let id = if let Some(member) = query.member {
            queries::hosted_item(conn, reference, member).map_err(|e| match e {
                StoreError::NotFound { .. } => StoreError::NotFound { what: "project" },
                e => e,
            })?
        } else {
            queries::item(conn, reference)?
        };
        if !matches!(id, ItemId::Project(_)) {
            return Err(StoreError::Invalid("expected a project item".into()));
        }
        projects.push(id.to_string());
    }
    let mut owners = Vec::with_capacity(query.owners.len());
    for reference in &query.owners {
        deadline.check(Step::Stats, conn)?;
        owners.push(agent_id(conn, reference)?);
    }
    Ok(Resolved {
        boards,
        projects,
        owners,
    })
}

/// The id of an agent that exists, by id or by name.
fn agent_id(conn: &Connection, reference: &AgentLookup) -> Result<String> {
    let (sql, key) = match reference {
        AgentLookup::Id(id) => ("SELECT id FROM agents WHERE id=?", id.to_string()),
        AgentLookup::Name(name) => ("SELECT id FROM agents WHERE name=?", name.to_string()),
    };
    conn.query_row(sql, [key], |row| row.get::<_, String>(0))
        .optional()
        .map_err(db::error)?
        .ok_or(StoreError::NotFound { what: "agent" })
}

impl ItemFilter {
    fn new(query: &StatsQuery, resolved: Resolved) -> Self {
        let boards = resolved.boards.clone();
        let mut filter = Self {
            sql: "i.kind=?".to_owned(),
            values: vec![Value::Text(query.kind.as_str().to_owned())],
            boards,
        };
        if let Some(boards) = resolved.boards {
            filter.any("i.board_id", boards.into_iter());
        }
        if !query.projects.is_empty() {
            filter.any("i.project_id", resolved.projects.into_iter());
        }
        if !query.owners.is_empty() {
            filter.any("i.owner", resolved.owners.into_iter());
        }
        filter
    }

    /// `column IN (...)`. No value matches no item.
    fn any(&mut self, column: &str, ids: impl Iterator<Item = String>) {
        let ids: Vec<String> = ids.collect();
        if ids.is_empty() {
            self.sql.push_str(" AND 0");
            return;
        }
        let marks = vec!["?"; ids.len()].join(",");
        self.sql.push_str(" AND ");
        self.sql.push_str(column);
        self.sql.push_str(" IN (");
        self.sql.push_str(&marks);
        self.sql.push(')');
        self.values.extend(ids.into_iter().map(Value::Text));
    }

    /// The filter's values, then `more`.
    fn with(&self, more: &[i64]) -> Vec<Value> {
        let mut values = self.values.clone();
        values.extend(more.iter().copied().map(Value::Integer));
        values
    }
}

pub(crate) fn stats(
    conn: &Connection,
    store_id: StoreId,
    query: &StatsQuery,
    deadline: &Deadline,
) -> Result<Stats> {
    if !(1..=limits::STATS_MAX_DAYS).contains(&query.days) {
        return Err(StoreError::Invalid(format!(
            "a stats range has 1 to {} days",
            limits::STATS_MAX_DAYS
        )));
    }
    if !(-MAX_OFFSET_MIN..=MAX_OFFSET_MIN).contains(&query.tz_offset_min) {
        return Err(StoreError::Invalid(format!(
            "tz_offset_min is -{MAX_OFFSET_MIN} to {MAX_OFFSET_MIN}"
        )));
    }
    let days = usize::try_from(query.days).map_err(|e| StoreError::Invalid(e.to_string()))?;
    let first = query.from.days();
    let start = start_of(query);
    let end = start + query.days * DAY_MS;
    let mut series = (0..query.days)
        .map(|offset| {
            Ok(StatsDay {
                day: DueDate::from_days(first + offset)?,
                created: 0,
                completed: 0,
                scope: 0,
                done: 0,
                comments: 0,
                status_changes: 0,
            })
        })
        .collect::<std::result::Result<Vec<_>, board_core::CoreError>>()?;
    let resolved = resolve(conn, query, deadline)?;
    let filter = ItemFilter::new(query, resolved);

    for column in ["created_at", "completed_at"] {
        deadline.check(Step::Stats, conn)?;
        let before: i64 = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM items i WHERE {} AND i.{column}<?",
                    filter.sql
                ),
                params_from_iter(filter.with(&[start])),
                |row| row.get(0),
            )
            .map_err(db::error)?;
        deadline.check(Step::Stats, conn)?;
        let mut statement = conn
            .prepare(&format!(
                "SELECT (i.{column}-?)/{DAY_MS}, count(*) FROM items i \
                 WHERE {} AND i.{column}>=? AND i.{column}<? GROUP BY 1",
                filter.sql
            ))
            .map_err(db::error)?;
        let mut values = vec![Value::Integer(start)];
        values.extend(filter.with(&[start, end]));
        let mut in_day = vec![0_u64; days];
        let rows = statement
            .query_map(params_from_iter(values), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(db::error)?;
        for row in rows {
            let (day, count) = row.map_err(db::error)?;
            if let Some(slot) = usize::try_from(day).ok().and_then(|d| in_day.get_mut(d)) {
                *slot = count_of(count);
            }
        }
        let mut total = count_of(before);
        for (entry, count) in series.iter_mut().zip(in_day) {
            total += count;
            if column == "created_at" {
                entry.created = count;
                entry.scope = total;
            } else {
                entry.completed = count;
                entry.done = total;
            }
        }
    }

    deadline.check(Step::Stats, conn)?;
    let waits_open_now: i64 = conn
        .query_row(
            &format!(
                "SELECT count(*) FROM items i WHERE {} AND i.waiting_on IS NOT NULL",
                filter.sql
            ),
            params_from_iter(filter.with(&[])),
            |row| row.get(0),
        )
        .map_err(db::error)?;

    let truncated = walk(conn, query, &filter, &mut series, deadline)?;
    Ok(Stats {
        days: series,
        waits_open_now: count_of(waits_open_now),
        truncated,
        cursor: db::head(conn, store_id)?,
    })
}

/// Counts `comments` and `status_changes` into `series`.
fn walk(
    conn: &Connection,
    query: &StatsQuery,
    filter: &ItemFilter,
    series: &mut [StatsDay],
    deadline: &Deadline,
) -> Result<Option<StatsTruncated>> {
    if filter.boards.as_deref() == Some(&[]) {
        return Ok(None);
    }
    let start = start_of(query);
    let end = start + query.days * DAY_MS;
    if query.member.is_some()
        && let Some(boards) = filter.boards.as_deref()
    {
        return walk_scoped(conn, query, filter, series, deadline, boards, (start, end));
    }
    deadline.check(Step::Stats, conn)?;
    let Some((lowest, highest)) = event_bounds(conn)? else {
        return Ok(None);
    };
    let from = first_at_or_after(
        conn,
        start - limits::STATS_SLACK_MS,
        lowest,
        highest,
        deadline,
    )?;
    let until = first_at_or_after(conn, end + limits::STATS_SLACK_MS, from, highest, deadline)?;
    let cap = i64::try_from(query.max_events).unwrap_or(i64::MAX);
    let (until, truncated) = if until - from > cap {
        (from + cap, true)
    } else {
        (until, false)
    };

    deadline.check(Step::Stats, conn)?;
    let mut statement = conn
        .prepare(&format!(
            "SELECT (e.at-?)/{DAY_MS}, \
                    sum(e.kind='comment_added'), \
                    sum(e.kind='item_moved' AND json_extract(e.data,'$.from_status') \
                        IS NOT json_extract(e.data,'$.item.status_id')) \
             FROM events e CROSS JOIN items i ON i.id=e.item_id \
             WHERE e.seq>=? AND e.seq<? AND e.kind IN ('comment_added','item_moved') \
               AND e.at>=? AND e.at<? AND {} GROUP BY 1",
            filter.sql
        ))
        .map_err(db::error)?;
    let mut values = vec![
        Value::Integer(start),
        Value::Integer(from),
        Value::Integer(until),
        Value::Integer(start),
        Value::Integer(end),
    ];
    values.extend(filter.with(&[]));
    let rows = statement
        .query_map(params_from_iter(values), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(db::error)?;
    for row in rows {
        let (day, comments, moves) = row.map_err(db::error)?;
        if let Some(entry) = usize::try_from(day).ok().and_then(|d| series.get_mut(d)) {
            entry.comments = count_of(comments);
            entry.status_changes = count_of(moves);
        }
    }
    if !truncated {
        return Ok(None);
    }
    deadline.check(Step::Stats, conn)?;
    let walked_until: i64 = conn
        .query_row(
            "SELECT at FROM events WHERE seq<? ORDER BY seq DESC LIMIT 1",
            [until],
            |row| row.get(0),
        )
        .optional()
        .map_err(db::error)?
        .unwrap_or(start);
    Ok(Some(StatsTruncated {
        reason: StatsTruncation::EventCap,
        walked_until: Timestamp(walked_until),
    }))
}

fn walk_scoped(
    conn: &Connection,
    query: &StatsQuery,
    filter: &ItemFilter,
    series: &mut [StatsDay],
    deadline: &Deadline,
    boards: &[String],
    (start, end): (i64, i64),
) -> Result<Option<StatsTruncated>> {
    let marks = vec!["?"; boards.len()].join(",");
    let cap = i64::try_from(query.max_events).unwrap_or(i64::MAX);
    let Some((lowest, highest)) = event_bounds(conn)? else {
        return Ok(None);
    };
    let from = first_at_or_after(
        conn,
        start - limits::STATS_SLACK_MS,
        lowest,
        highest,
        deadline,
    )?;
    let seq_hi = first_at_or_after(conn, end + limits::STATS_SLACK_MS, from, highest, deadline)?;
    if from >= seq_hi {
        return Ok(None);
    }
    let member_guard = if query.member.is_some() {
        " AND NOT EXISTS(SELECT 1 FROM event_scope_boards u \
            WHERE u.seq=e.seq AND NOT EXISTS( \
                SELECT 1 FROM board_members bm \
                WHERE bm.board_id=u.board_id AND bm.agent_id=?))"
    } else {
        ""
    };
    deadline.check(Step::Stats, conn)?;
    let mut probe = conn
        .prepare(&format!(
            "SELECT DISTINCT e.seq, e.at FROM event_scope_boards esb \
             JOIN events e ON e.seq=esb.seq \
             JOIN items i ON i.id=e.item_id \
             WHERE esb.board_id IN ({marks}) \
               AND esb.seq >= ? AND esb.seq < ? \
               AND e.at>=? AND e.at<? \
               AND e.kind IN ('comment_added','item_moved'){member_guard} \
               AND {} \
             ORDER BY e.seq LIMIT ?",
            filter.sql
        ))
        .map_err(db::error)?;
    let mut probe_values: Vec<Value> = boards.iter().map(|b| Value::Text(b.clone())).collect();
    probe_values.push(Value::Integer(from));
    probe_values.push(Value::Integer(seq_hi));
    probe_values.push(Value::Integer(start - limits::STATS_SLACK_MS));
    probe_values.push(Value::Integer(end + limits::STATS_SLACK_MS));
    if let Some(member) = query.member {
        probe_values.push(Value::Text(member.to_string()));
    }
    probe_values.extend(filter.values.iter().cloned());
    probe_values.push(Value::Integer(cap.saturating_add(1)));
    let all_rows: Vec<(i64, i64)> = probe
        .query_map(params_from_iter(&probe_values), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(db::error)?
        .collect::<std::result::Result<_, _>>()
        .map_err(db::error)?;
    let truncated = i64::try_from(all_rows.len()).unwrap_or(i64::MAX) > cap;
    let cut = usize::try_from(cap)
        .unwrap_or(all_rows.len())
        .min(all_rows.len());
    let seq_rows = &all_rows[..cut];
    if seq_rows.is_empty() {
        return if truncated {
            Ok(Some(StatsTruncated {
                reason: StatsTruncation::EventCap,
                walked_until: Timestamp(start),
            }))
        } else {
            Ok(None)
        };
    }
    let walked_until_at = if truncated {
        seq_rows.last().map_or(start, |(_, at)| *at)
    } else {
        0
    };
    let from_seq = seq_rows[0].0;
    let until_seq = seq_rows.last().map_or(from_seq + 1, |(seq, _)| seq + 1);
    deadline.check(Step::Stats, conn)?;
    let mut count_stmt = conn
        .prepare(&format!(
            "SELECT (e.at-?)/{DAY_MS}, \
                    sum(e.kind='comment_added'), \
                    sum(e.kind='item_moved' AND json_extract(e.data,'$.from_status') \
                        IS NOT json_extract(e.data,'$.item.status_id')) \
             FROM events e CROSS JOIN items i ON i.id=e.item_id \
             WHERE e.seq>=? AND e.seq<? \
               AND e.kind IN ('comment_added','item_moved') \
               AND e.at>=? AND e.at<? \
               AND EXISTS( \
                   SELECT 1 FROM event_scope_boards esb \
                   WHERE esb.seq=e.seq AND esb.board_id IN ({marks})){member_guard} \
               AND {} GROUP BY 1",
            filter.sql
        ))
        .map_err(db::error)?;
    let mut count_values = vec![
        Value::Integer(start),
        Value::Integer(from_seq),
        Value::Integer(until_seq),
        Value::Integer(start),
        Value::Integer(end),
    ];
    count_values.extend(boards.iter().map(|b| Value::Text(b.clone())));
    if let Some(member) = query.member {
        count_values.push(Value::Text(member.to_string()));
    }
    count_values.extend(filter.with(&[]));
    let rows = count_stmt
        .query_map(params_from_iter(&count_values), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(db::error)?;
    for row in rows {
        let (day, comments, moves) = row.map_err(db::error)?;
        if let Some(entry) = usize::try_from(day).ok().and_then(|d| series.get_mut(d)) {
            entry.comments = count_of(comments);
            entry.status_changes = count_of(moves);
        }
    }
    if !truncated {
        return Ok(None);
    }
    Ok(Some(StatsTruncated {
        reason: StatsTruncation::EventCap,
        walked_until: Timestamp(walked_until_at),
    }))
}

/// The lowest and the highest `seq`, each by one seek on the primary key;
/// `None` when there is no event.
fn event_bounds(conn: &Connection) -> Result<Option<(i64, i64)>> {
    let seek = |sql: &str| {
        conn.query_row(sql, [], |row| row.get::<_, i64>(0))
            .optional()
            .map_err(db::error)
    };
    let Some(lowest) = seek("SELECT seq FROM events ORDER BY seq ASC LIMIT 1")? else {
        return Ok(None);
    };
    let Some(highest) = seek("SELECT seq FROM events ORDER BY seq DESC LIMIT 1")? else {
        return Ok(None);
    };
    Ok(Some((lowest, highest)))
}

/// The first `seq` in `[low, high]` whose event is at or after `at`, by a
/// binary search that takes the events as sorted by `at`; `high + 1` when
/// there is none. About 20 point reads for a million events, with a deadline
/// check before each.
fn first_at_or_after(
    conn: &Connection,
    at: i64,
    mut low: i64,
    mut high: i64,
    deadline: &Deadline,
) -> Result<i64> {
    let mut statement = conn
        .prepare_cached("SELECT seq, at FROM events WHERE seq>=? ORDER BY seq LIMIT 1")
        .map_err(db::error)?;
    let mut found = high + 1;
    while low <= high {
        deadline.check(Step::Stats, conn)?;
        let middle = low + (high - low) / 2;
        let Some((seq, event_at)) = statement
            .query_row([middle], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .optional()
            .map_err(db::error)?
        else {
            break;
        };
        if event_at >= at {
            found = found.min(seq);
            high = middle - 1;
        } else {
            low = seq + 1;
        }
    }
    Ok(found)
}

fn count_of(count: i64) -> u64 {
    u64::try_from(count).unwrap_or(0)
}
