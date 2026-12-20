//! The `stats` read ([`board_store::Store::stats`]), as the SQLite
//! store reads it:
//!
//! - `created`, `completed`, `scope` and `done` come from the items
//!   table: one grouped statement and one count for each column.
//! - `comments` and `status_changes` come from one walk of a `seq`
//!   range. Events are appended in nearly `at` order, so a binary
//!   search on the `seq` key finds the range. The range has a slack
//!   ([`board_core::limits::STATS_SLACK_MS`]) at each end, and each
//!   event counts in the day of its own `at`.
//! - The walk reads at most `max_events` events of the range. A longer
//!   range gives `truncated`: the same data gives the same result.
//! - The references of the filter (boards, projects, owners) resolve
//!   in the same read transaction as the counts.
//! - A member-scoped read uses `event_scope_boards` to count only
//!   events whose scope boards are all granted to the member. The
//!   binary search bounds that probe via the `(board_id, seq)` index.
//!   An admin read uses the global seq-range walk even with a board
//!   filter; it matches the item's current board.

use board_core::{
    DueDate, ItemId, Stats, StatsDay, StatsTruncated, StatsTruncation, StoreId, Timestamp, limits,
};
use board_store::{StatsQuery, StoreError};

use super::{Query, resolve_item};
use crate::store::{
    Conn, Result,
    db::{col, head, invalid},
    hosted, ops,
};

const DAY_MS: i64 = 86_400_000;
/// The widest offset from UTC, in minutes (UTC+14:00).
const MAX_OFFSET_MIN: i32 = 840;

/// The UTC time at which the first day of `query` starts.
fn start_of(query: &StatsQuery) -> i64 {
    query.from.days() * DAY_MS - i64::from(query.tz_offset_min) * 60_000
}

/// The item conditions of a read: the kind, and the ids that its
/// references name. The alias of the items table is `i`.
struct ItemFilter {
    kind: String,
    boards: Option<Vec<String>>,
    projects: Option<Vec<String>>,
    owners: Option<Vec<String>>,
}

impl ItemFilter {
    /// Resolves the references of `query` in the read's transaction.
    fn resolve(c: &mut Conn<'_, '_>, query: &StatsQuery) -> Result<Self> {
        let boards = match (&query.boards, query.member) {
            (None, None) => None,
            (None, Some(member)) => {
                let rows = c.rows(
                    "SELECT b.id FROM @.board_members m \
                     JOIN @.boards b ON b.id=m.board_id \
                     WHERE m.agent_id=$1 ORDER BY b.slug COLLATE \"C\"",
                    &[&member.to_string()],
                )?;
                let ids: Result<Vec<String>> = rows
                    .iter()
                    .map(|row| col::<&str>(row, 0).map(str::to_owned))
                    .collect();
                Some(ids?)
            }
            (Some(references), member) => {
                let mut ids = Vec::with_capacity(references.len());
                for reference in references {
                    let id = match member {
                        Some(m) => hosted::board(c, reference, m)?,
                        None => ops::resolve_board(c, reference)?,
                    };
                    ids.push(id.to_string());
                }
                Some(ids)
            }
        };
        let projects = if query.projects.is_empty() {
            None
        } else {
            let mut ids = Vec::with_capacity(query.projects.len());
            for reference in &query.projects {
                let id = if let Some(member) = query.member {
                    resolve_item(c, reference, Some(member)).map_err(|e| match e {
                        StoreError::NotFound { .. } => StoreError::NotFound { what: "project" },
                        e => e,
                    })?
                } else {
                    resolve_item(c, reference, None)?
                };
                if !matches!(id, ItemId::Project(_)) {
                    return Err(StoreError::Invalid("expected a project item".into()));
                }
                ids.push(id.to_string());
            }
            Some(ids)
        };
        let owners = if query.owners.is_empty() {
            None
        } else {
            let mut ids = Vec::with_capacity(query.owners.len());
            for reference in &query.owners {
                ids.push(ops::resolve_agent_id(c, reference)?.to_string());
            }
            Some(ids)
        };
        Ok(Self {
            kind: query.kind.as_str().to_owned(),
            boards,
            projects,
            owners,
        })
    }

    /// Appends the conditions. No id matches no item.
    fn apply(&self, sql: &mut Query) {
        sql.bind("i.kind=?", self.kind.clone());
        let lists = [
            ("i.board_id", &self.boards),
            ("i.project_id", &self.projects),
            ("i.owner", &self.owners),
        ];
        for (column, ids) in lists {
            if let Some(ids) = ids {
                sql.bind(&format!(" AND {column} = ANY(?::text[])"), ids.clone());
            }
        }
    }
}

/// The only row of a statement that always returns one.
fn single_row(rows: Vec<postgres::Row>) -> Result<postgres::Row> {
    rows.into_iter()
        .next()
        .ok_or_else(|| StoreError::Internal("a count returned no row".into()))
}

fn count_of(count: i64) -> u64 {
    u64::try_from(count).unwrap_or(0)
}

pub(in crate::store) fn stats(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    query: &StatsQuery,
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
    let days = usize::try_from(query.days).map_err(invalid)?;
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
    let filter = ItemFilter::resolve(c, query)?;

    for column in ["created_at", "completed_at"] {
        let mut before = Query::new("SELECT count(*) FROM @.items i WHERE ");
        filter.apply(&mut before);
        before.bind(&format!(" AND i.{column}<?"), start);
        let before: i64 = col(&single_row(before.rows(c)?)?, 0)?;

        let mut grouped = Query::default();
        grouped.bind(
            &format!("SELECT (i.{column}-?)/{DAY_MS},count(*) FROM @.items i WHERE "),
            start,
        );
        filter.apply(&mut grouped);
        grouped.bind(&format!(" AND i.{column}>=?"), start);
        grouped.bind(&format!(" AND i.{column}<? GROUP BY 1"), end);
        let mut in_day = vec![0_u64; days];
        for row in &grouped.rows(c)? {
            let (day, count): (i64, i64) = (col(row, 0)?, col(row, 1)?);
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

    let mut waits = Query::new("SELECT count(*) FROM @.items i WHERE ");
    filter.apply(&mut waits);
    waits.push(" AND i.waiting_on IS NOT NULL");
    let waits_open_now: i64 = col(&single_row(waits.rows(c)?)?, 0)?;

    let truncated = walk(c, query, &filter, &mut series)?;
    Ok(Stats {
        days: series,
        waits_open_now: count_of(waits_open_now),
        truncated,
        cursor: head(c, store)?,
    })
}

fn walk_scoped(
    c: &mut Conn<'_, '_>,
    query: &StatsQuery,
    filter: &ItemFilter,
    series: &mut [StatsDay],
    boards: &[String],
    start: i64,
    end: i64,
) -> Result<Option<StatsTruncated>> {
    let cap = i64::try_from(query.max_events).unwrap_or(i64::MAX);
    let Some((lowest, highest)) = event_bounds(c)? else {
        return Ok(None);
    };
    let Some(from) = first_at_or_after(c, start - limits::STATS_SLACK_MS, lowest, highest)? else {
        return Ok(None);
    };
    let seq_hi = first_at_or_after(c, end + limits::STATS_SLACK_MS, from, highest)?
        .unwrap_or_else(|| highest.saturating_add(1));
    if from >= seq_hi {
        return Ok(None);
    }
    let mut probe = Query::default();
    probe.bind(
        "SELECT DISTINCT e.seq, e.at FROM @.event_scope_boards esb \
         JOIN @.events e ON e.seq=esb.seq \
         JOIN @.items i ON i.id=e.item_id \
         WHERE esb.board_id=ANY(?::text[])",
        boards.to_vec(),
    );
    probe.bind(" AND esb.seq>=?", from);
    probe.bind(" AND esb.seq<?", seq_hi);
    probe.bind(" AND e.at>=?", start - limits::STATS_SLACK_MS);
    probe.bind(" AND e.at<?", end + limits::STATS_SLACK_MS);
    if let Some(member) = query.member {
        probe.bind(
            " AND NOT EXISTS(SELECT 1 FROM @.event_scope_boards u \
               WHERE u.seq=e.seq AND NOT EXISTS( \
                 SELECT 1 FROM @.board_members bm \
                 WHERE bm.board_id=u.board_id AND bm.agent_id=?))",
            member.to_string(),
        );
    }
    probe.push(" AND e.kind IN ('comment_added','item_moved') AND ");
    filter.apply(&mut probe);
    probe.push(" ORDER BY e.seq");
    probe.bind(" LIMIT ?", cap.saturating_add(1));
    let all_rows = probe.rows(c)?;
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
    let walked_until_at: i64 = if truncated {
        col(&all_rows[cut - 1], 1)?
    } else {
        0
    };
    let from_seq: i64 = col(&seq_rows[0], 0)?;
    let until_seq: i64 = col(&seq_rows[cut - 1], 0).map(|s: i64| s + 1)?;
    let mut sql = Query::default();
    sql.bind(
        &format!(
            "SELECT (e.at-?)/{DAY_MS},\
             count(*) FILTER (WHERE e.kind='comment_added'),\
             count(*) FILTER (WHERE e.kind='item_moved' \
             AND (e.data::jsonb->>'from_status') \
             IS DISTINCT FROM (e.data::jsonb->'item'->>'status_id')) \
             FROM @.events e JOIN @.items i ON i.id=e.item_id \
             WHERE e.kind IN ('comment_added','item_moved')"
        ),
        start,
    );
    sql.bind(" AND e.seq>=?", from_seq);
    sql.bind(" AND e.seq<?", until_seq);
    sql.bind(" AND e.at>=?", start);
    sql.bind(" AND e.at<?", end);
    sql.bind(
        " AND EXISTS(SELECT 1 FROM @.event_scope_boards esb \
          WHERE esb.seq=e.seq AND esb.board_id=ANY(?::text[]))",
        boards.to_vec(),
    );
    if let Some(member) = query.member {
        sql.bind(
            " AND NOT EXISTS(SELECT 1 FROM @.event_scope_boards u \
               WHERE u.seq=e.seq AND NOT EXISTS( \
                 SELECT 1 FROM @.board_members bm \
                 WHERE bm.board_id=u.board_id AND bm.agent_id=?))",
            member.to_string(),
        );
    }
    sql.push(" AND ");
    filter.apply(&mut sql);
    sql.push(" GROUP BY 1");
    for row in &sql.rows(c)? {
        let (day, comments, moves): (i64, i64, i64) = (col(row, 0)?, col(row, 1)?, col(row, 2)?);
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

/// Counts `comments` and `status_changes` into `series`.
fn walk(
    c: &mut Conn<'_, '_>,
    query: &StatsQuery,
    filter: &ItemFilter,
    series: &mut [StatsDay],
) -> Result<Option<StatsTruncated>> {
    if filter.boards.as_deref() == Some(&[]) {
        return Ok(None);
    }
    let start = start_of(query);
    let end = start + query.days * DAY_MS;
    if query.member.is_some()
        && let Some(boards) = filter.boards.as_deref()
    {
        return walk_scoped(c, query, filter, series, boards, start, end);
    }
    let Some((lowest, highest)) = event_bounds(c)? else {
        return Ok(None);
    };
    let Some(from) = first_at_or_after(c, start - limits::STATS_SLACK_MS, lowest, highest)? else {
        return Ok(None);
    };
    let until = first_at_or_after(c, end + limits::STATS_SLACK_MS, from, highest)?;
    let cap = i128::from(i64::try_from(query.max_events).unwrap_or(i64::MAX));
    let span = match until {
        Some(bound) => i128::from(bound) - i128::from(from),
        None => i128::from(highest) - i128::from(from) + 1,
    };
    let (exclusive_until, truncated) = if span > cap {
        (
            Some(from.saturating_add(i64::try_from(cap).unwrap_or(i64::MAX))),
            true,
        )
    } else {
        (until, false)
    };

    // A moved item counts as a status change when the status differs
    // from the one that it left. A missing status is no status.
    let mut sql = Query::default();
    sql.bind(
        &format!(
            "SELECT (e.at-?)/{DAY_MS},\
             count(*) FILTER (WHERE e.kind='comment_added'),\
             count(*) FILTER (WHERE e.kind='item_moved' \
             AND (e.data::jsonb->>'from_status') \
             IS DISTINCT FROM (e.data::jsonb->'item'->>'status_id')) \
             FROM @.events e JOIN @.items i ON i.id=e.item_id \
             WHERE e.kind IN ('comment_added','item_moved')"
        ),
        start,
    );
    sql.bind(" AND e.seq>=?", from);
    if let Some(bound) = exclusive_until {
        sql.bind(" AND e.seq<?", bound);
    } else {
        sql.bind(" AND e.seq<=?", highest);
    }
    sql.bind(" AND e.at>=?", start);
    sql.bind(" AND e.at<?", end);
    sql.push(" AND ");
    filter.apply(&mut sql);
    sql.push(" GROUP BY 1");
    for row in &sql.rows(c)? {
        let (day, comments, moves): (i64, i64, i64) = (col(row, 0)?, col(row, 1)?, col(row, 2)?);
        if let Some(entry) = usize::try_from(day).ok().and_then(|d| series.get_mut(d)) {
            entry.comments = count_of(comments);
            entry.status_changes = count_of(moves);
        }
    }
    if !truncated {
        return Ok(None);
    }
    let walked_until = match exclusive_until
        .map(|bound| {
            c.opt(
                "SELECT at FROM @.events WHERE seq<$1 ORDER BY seq DESC LIMIT 1",
                &[&bound],
            )
        })
        .transpose()?
        .flatten()
    {
        Some(row) => col::<i64>(&row, 0)?,
        None => start,
    };
    Ok(Some(StatsTruncated {
        reason: StatsTruncation::EventCap,
        walked_until: Timestamp(walked_until),
    }))
}

/// The lowest and the highest `seq`, each by one seek on the key;
/// `None` when there is no event.
fn event_bounds(c: &mut Conn<'_, '_>) -> Result<Option<(i64, i64)>> {
    let mut seek = |sql: &str| -> Result<Option<i64>> {
        c.opt(sql, &[])?.map(|row| col::<i64>(&row, 0)).transpose()
    };
    let Some(lowest) = seek("SELECT seq FROM @.events ORDER BY seq ASC LIMIT 1")? else {
        return Ok(None);
    };
    let Some(highest) = seek("SELECT seq FROM @.events ORDER BY seq DESC LIMIT 1")? else {
        return Ok(None);
    };
    Ok(Some((lowest, highest)))
}

/// The first `seq` in `[low, high]` whose event is at or after `at`,
/// by a binary search that takes the events as sorted by `at`;
/// `None` when there is none.
fn first_at_or_after(
    c: &mut Conn<'_, '_>,
    at: i64,
    mut low: i64,
    mut high: i64,
) -> Result<Option<i64>> {
    let mut found: Option<i64> = None;
    while low <= high {
        let middle = i64::midpoint(low, high);
        let Some(row) = c.opt(
            "SELECT seq,at FROM @.events WHERE seq>=$1 ORDER BY seq LIMIT 1",
            &[&middle],
        )?
        else {
            break;
        };
        let (seq, event_at): (i64, i64) = (col(&row, 0)?, col(&row, 1)?);
        if event_at >= at {
            found = Some(found.map_or(seq, |best| best.min(seq)));
            match middle.checked_sub(1) {
                Some(prev) => high = prev,
                None => break,
            }
        } else {
            match seq.checked_add(1) {
                Some(next) => low = next,
                None => break,
            }
        }
    }
    Ok(found)
}
