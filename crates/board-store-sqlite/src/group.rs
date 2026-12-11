//! Grouped `query_items` and `facet_counts`.
//!
//! - **Counts.** One statement counts every group of one level:
//!   `SELECT key, COUNT(*) FROM items WHERE status_id IN (…) AND <filter>
//!   GROUP BY key`. The status list holds the statuses that the conditions on
//!   the status alone allow, as in the segment walk. The statement does not
//!   repeat those conditions for each row. A label group is a `LEFT JOIN` on its member
//!   labels, so a card with two member labels counts in both groups. A
//!   sub-grouping counts the pairs with one more statement.
//! - **Status keys.** `status`, `status_category` and `board` count by
//!   `status_id` and fold the counts through the status list. Without other
//!   conditions such a count reads only the `items_column` index.
//! - **Pages.** Each non-empty group's first page is the query with the
//!   group's condition added ([`Grouping::key_condition`]), one statement (or
//!   one segment walk) per group, never one per item.
//! - **One snapshot.** The store runs every statement in one read
//!   transaction, so the totals, the pages and the cursor agree. A scoped
//!   read (`query_groups_in_scope`, `facet_counts_in_scope`) also reads the
//!   catalog in that transaction.
//! - **One budget.** A grouped read and `facet_counts` have the time budget
//!   and the query permit of a `query_items` page ([`crate::budget`]). They
//!   check the deadline before each count statement ([`Step::GroupCount`],
//!   [`Step::FacetCount`]) and before each group's first page
//!   ([`Step::GroupPage`]). Each page also checks the deadline at its own
//!   steps.

use std::collections::{HashMap, HashSet};

use board_core::{
    AgentId, PageRequest, Priority, StoreId,
    filter::{
        FacetCounts, FacetValue, GroupedPage, Grouping, ItemGroup, NONE_KEY, ResolvedCondition,
        ResolvedFilter, ResolvedTerm, other_filters,
    },
    limits::{MAX_QUERY_GROUPS, MAX_QUERY_SUB_GROUPS},
};
use board_store::{FilterQuery, GroupQuery, StoreError};
use rusqlite::{Connection, types::Value};

use crate::budget::{Deadline, Step};
use crate::query::{self, BoardScope, Compile, Scope, Segment, Sql};
use crate::{Result, db};

/// Most ids one name lookup binds.
const LOOKUP_CHUNK: usize = 500;

/// The category order of the `status_category` groups.
const CATEGORY_ORDER: [&str; 6] = ["backlog", "queued", "active", "review", "blocked", "done"];

/// Counts by key tuple (one key for each level).
type Counts = HashMap<Vec<String>, u64>;

/// A group of one level, in the group order: its key and display name.
type GroupValue = (String, Option<String>);

/// Where a project or parent sits in the group order, and its title.
#[derive(Debug)]
struct Place {
    title: String,
    slug: String,
    board: String,
    number: i64,
}

impl Place {
    /// The sort key: board slug, board id, number. An item not found sorts first.
    fn key(place: Option<&Self>) -> Option<(&str, &str, i64)> {
        place.map(|p| (p.slug.as_str(), p.board.as_str(), p.number))
    }
}

/// The SQL expression a level groups on, before the fold to group keys.
fn key_column(grouping: &Grouping, alias: &str) -> String {
    match grouping {
        Grouping::Status | Grouping::StatusCategory | Grouping::Board => "items.status_id".into(),
        Grouping::Owner => "items.owner".into(),
        Grouping::Priority => "items.priority".into(),
        Grouping::Project => "items.project_id".into(),
        Grouping::Parent => "items.parent_id".into(),
        Grouping::LabelGroup { .. } => format!("{alias}.label_id"),
    }
}

/// The group key of a stored status category: the category, or `unknown`
/// for one that this build does not know (a newer build wrote it). So all of
/// them fold into one `unknown` group, as [`Grouping::keys_of`] places their
/// cards.
fn category_key(stored: &str) -> String {
    if CATEGORY_ORDER.contains(&stored) {
        stored.to_owned()
    } else {
        "unknown".to_owned()
    }
}

/// The group key of a status for a grouping on the status, else `None`.
fn status_key(grouping: &Grouping, segment: &Segment) -> Option<String> {
    match grouping {
        Grouping::Status => Some(segment.status.clone()),
        Grouping::StatusCategory => Some(category_key(&segment.category)),
        Grouping::Board => Some(segment.board.clone()),
        _ => None,
    }
}

/// Counts the items a query matches for each key tuple of `levels` (no
/// levels: one total under the empty tuple). One statement.
fn counts(
    conn: &Connection,
    query: &FilterQuery,
    member: Option<AgentId>,
    statuses: &[Segment],
    levels: &[&Grouping],
    deadline: &Deadline,
    step: Step,
) -> Result<Counts> {
    let mut sql = Sql::default();
    let columns: Vec<String> = levels
        .iter()
        .enumerate()
        .map(|(index, grouping)| key_column(grouping, &format!("g{index}")))
        .collect();
    sql.push("SELECT ");
    for column in &columns {
        sql.push(column);
        sql.push(",");
    }
    sql.push("COUNT(*) FROM items");
    for (index, grouping) in levels.iter().enumerate() {
        if let Grouping::LabelGroup { members, .. } = grouping {
            let alias = format!("g{index}");
            sql.push(&format!(
                " LEFT JOIN item_labels {alias} ON {alias}.item_id=items.id AND "
            ));
            match sql.list(members.iter().map(ToString::to_string)) {
                Some(list) => sql.push(&format!("{alias}.label_id IN {list}")),
                None => sql.push("0"),
            }
        }
    }
    let Some(list) = sql.list(statuses.iter().map(|segment| segment.status.clone())) else {
        return Ok(Counts::new());
    };
    sql.push(&format!(" WHERE items.status_id IN {list}"));
    query::compile_terms(
        &query.filter.all,
        Compile::for_counts(Scope::Item, query).for_member(member),
        |term| !query::status_level(term),
        &mut sql,
    )?;
    if !levels.is_empty() {
        let positions: Vec<String> = (1..=levels.len()).map(|n| n.to_string()).collect();
        sql.push(" GROUP BY ");
        sql.push(&positions.join(","));
    }
    query::check_bound(&sql)?;
    deadline.check(step, conn)?;

    let by_status: HashMap<&str, &Segment> = statuses
        .iter()
        .map(|segment| (segment.status.as_str(), segment))
        .collect();
    let width = levels.len();
    let mut statement = conn.prepare_cached(&sql.text).map_err(db::error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(sql.values), |row| {
            let mut raw = Vec::with_capacity(width);
            for index in 0..width {
                raw.push(row.get::<_, Value>(index)?);
            }
            Ok((raw, row.get::<_, i64>(width)?))
        })
        .map_err(db::error)?;
    let mut counts = Counts::new();
    for row in rows {
        let (raw, count) = row.map_err(db::error)?;
        let mut key = Vec::with_capacity(width);
        for (value, grouping) in raw.into_iter().zip(levels) {
            key.push(match (value, grouping) {
                (Value::Null, _) => NONE_KEY.to_owned(),
                (Value::Integer(level), Grouping::Priority) => {
                    Priority::from_level(level).as_str().to_owned()
                }
                (Value::Text(status), grouping) if grouping.on_status() => by_status
                    .get(status.as_str())
                    .and_then(|segment| status_key(grouping, segment))
                    .ok_or_else(|| StoreError::Internal("a count outside the statuses".into()))?,
                (Value::Text(text), _) => text,
                _ => return Err(StoreError::Internal("unexpected group key type".into())),
            });
        }
        *counts.entry(key).or_default() += u64::try_from(count).map_err(db::invalid)?;
    }
    Ok(counts)
}

/// Reads display names for ids, in chunks: `select` has one `{}` for the
/// bound list and returns the id, then the sort fields.
fn lookup<T>(
    conn: &Connection,
    select: &str,
    ids: &[&String],
    mut read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<(String, T)>,
) -> Result<HashMap<String, T>> {
    let mut found = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(LOOKUP_CHUNK) {
        let mut sql = Sql::default();
        let Some(list) = sql.list(chunk.iter().map(|id| (*id).clone())) else {
            continue;
        };
        sql.push(&select.replace("{}", &list));
        let mut statement = conn.prepare(&sql.text).map_err(db::error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(sql.values), |row| read(row))
            .map_err(db::error)?;
        for row in rows {
            let (id, value) = row.map_err(db::error)?;
            found.insert(id, value);
        }
    }
    Ok(found)
}

/// The groups of one level in the group order. A grouping on the status
/// lists every value of `statuses`. Another grouping lists `keys` (the
/// non-empty values), with `none` last.
fn ordered(
    conn: &Connection,
    grouping: &Grouping,
    statuses: &[Segment],
    keys: &HashSet<String>,
) -> Result<Vec<GroupValue>> {
    let mut seen = HashSet::new();
    let none_last = |mut values: Vec<GroupValue>| {
        if keys.contains(NONE_KEY) {
            values.push((NONE_KEY.to_owned(), None));
        }
        values
    };
    let ids: Vec<&String> = keys.iter().filter(|key| *key != NONE_KEY).collect();
    Ok(match grouping {
        Grouping::Status => statuses
            .iter()
            .map(|segment| (segment.status.clone(), Some(segment.name.clone())))
            .collect(),
        Grouping::Board => statuses
            .iter()
            .filter(|segment| seen.insert(segment.board.clone()))
            .map(|segment| (segment.board.clone(), Some(segment.slug.clone())))
            .collect(),
        Grouping::StatusCategory => {
            let present: HashSet<&str> = statuses.iter().map(|s| s.category.as_str()).collect();
            let mut values: Vec<GroupValue> = CATEGORY_ORDER
                .iter()
                .filter(|category| present.contains(*category))
                .map(|category| ((*category).to_owned(), None))
                .collect();
            // Every category that this build does not know: one `unknown`
            // group, last.
            if present
                .iter()
                .any(|category| !CATEGORY_ORDER.contains(category))
            {
                values.push(("unknown".to_owned(), None));
            }
            values
        }
        Grouping::Priority => {
            // Urgent first, then unknown, then none last.
            let place = |key: &str| match key {
                NONE_KEY => i64::MIN,
                "unknown" => -1,
                key => Priority::ALL
                    .iter()
                    .find(|priority| priority.as_str() == key)
                    .map_or(-1, |priority| priority.level()),
            };
            let mut values: Vec<&String> = keys.iter().collect();
            values.sort_by_key(|key| std::cmp::Reverse(place(key)));
            values.into_iter().map(|key| (key.clone(), None)).collect()
        }
        Grouping::Owner => {
            let names = lookup(
                conn,
                "SELECT id,name FROM agents WHERE id IN {}",
                &ids,
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )?;
            let mut values: Vec<(String, Option<String>)> = ids
                .iter()
                .map(|id| ((*id).clone(), names.get(*id).cloned()))
                .collect();
            values.sort_by_cached_key(|(id, name)| {
                (name.as_deref().unwrap_or("").to_lowercase(), id.clone())
            });
            none_last(values)
        }
        Grouping::LabelGroup { .. } => {
            let names = lookup(
                conn,
                "SELECT id,name FROM labels WHERE id IN {}",
                &ids,
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )?;
            let mut values: Vec<(String, Option<String>)> = ids
                .iter()
                .map(|id| ((*id).clone(), names.get(*id).cloned()))
                .collect();
            values.sort_by_cached_key(|(id, name)| {
                (name.as_deref().unwrap_or("").to_lowercase(), id.clone())
            });
            none_last(values)
        }
        Grouping::Project | Grouping::Parent => {
            let found = lookup(
                conn,
                "SELECT i.id,i.title,b.slug,b.id,i.number FROM items i JOIN boards b ON b.id=i.board_id WHERE i.id IN {}",
                &ids,
                |row| {
                    Ok((
                        row.get(0)?,
                        Place {
                            title: row.get(1)?,
                            slug: row.get(2)?,
                            board: row.get(3)?,
                            number: row.get(4)?,
                        },
                    ))
                },
            )?;
            let mut values: Vec<(&String, Option<&Place>)> =
                ids.iter().map(|id| (*id, found.get(*id))).collect();
            values.sort_by(|(a_id, a), (b_id, b)| {
                Place::key(*a)
                    .cmp(&Place::key(*b))
                    .then_with(|| a_id.cmp(b_id))
            });
            none_last(
                values
                    .into_iter()
                    .map(|(id, place)| (id.clone(), place.map(|p| p.title.clone())))
                    .collect(),
            )
        }
    })
}

/// The query with extra conditions AND-ed to its filter.
fn narrowed(query: &FilterQuery, extra: &[ResolvedCondition]) -> FilterQuery {
    let mut all = query.filter.all.clone();
    all.extend(extra.iter().cloned().map(ResolvedTerm::Condition));
    FilterQuery {
        filter: ResolvedFilter { all },
        ..query.clone()
    }
}

/// Fills one group: its total, and its first page when it has items. A key
/// without a condition (`unknown`, a value of a newer build) gets no page.
#[expect(
    clippy::too_many_arguments,
    reason = "one group's read: the query, its scope, the page, the group, the deadline and the small-set cap"
)]
fn group(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
    page: &PageRequest,
    (key, name): GroupValue,
    total: u64,
    extra: Option<&[ResolvedCondition]>,
    deadline: &Deadline,
    small_set_cap: usize,
) -> Result<ItemGroup> {
    let (items, next) = match extra {
        Some(extra) if total > 0 => {
            deadline.check(Step::GroupPage, conn)?;
            query::cards(
                conn,
                &narrowed(query, extra),
                boards,
                page,
                deadline,
                small_set_cap,
            )?
        }
        _ => (Vec::new(), None),
    };
    Ok(ItemGroup {
        key,
        name,
        total,
        items,
        next,
        sub_groups: Vec::new(),
    })
}

/// A grouped `query_items`: every group's total and first page. Each first
/// page can read through the small set ([`query::cards`]).
pub(crate) fn query_groups(
    conn: &Connection,
    timeline: StoreId,
    request: &GroupQuery,
    page: &PageRequest,
    deadline: &Deadline,
    small_set_cap: usize,
    member: Option<AgentId>,
) -> Result<GroupedPage> {
    request.validate(page)?;
    let query = &request.query;
    let boards = query::scope(conn, query, member)?;
    let statuses = query::statuses(conn, query, &boards)?;
    let by = &request.group_by;
    let totals = counts(
        conn,
        query,
        member,
        &statuses,
        &[by],
        deadline,
        Step::GroupCount,
    )?;
    let keys: HashSet<String> = totals
        .keys()
        .filter_map(|key| key.first().cloned())
        .collect();
    let mut values = ordered(conn, by, &statuses, &keys)?;
    let mut truncated = values.len() > MAX_QUERY_GROUPS;
    values.truncate(MAX_QUERY_GROUPS);
    let total_of = |counts: &Counts, key: Vec<String>| counts.get(&key).copied().unwrap_or(0);

    let mut groups = Vec::with_capacity(values.len());
    let Some(sub) = &request.sub_group_by else {
        for value in values {
            let total = total_of(&totals, vec![value.0.clone()]);
            let condition = by.key_condition(&value.0).ok();
            groups.push(group(
                conn,
                query,
                &boards,
                page,
                value,
                total,
                condition.as_ref().map(std::slice::from_ref),
                deadline,
                small_set_cap,
            )?);
        }
        return Ok(GroupedPage {
            groups,
            truncated,
            cursor: db::head(conn, timeline)?,
        });
    };

    let pairs = counts(
        conn,
        query,
        member,
        &statuses,
        &[by, sub],
        deadline,
        Step::GroupCount,
    )?;
    let sub_keys: HashSet<String> = pairs.keys().filter_map(|key| key.get(1).cloned()).collect();
    let sub_values = ordered(conn, sub, &statuses, &sub_keys)?;
    let mut budget = MAX_QUERY_SUB_GROUPS;
    for (key, name) in values {
        let condition = by.key_condition(&key).ok();
        // Under a group on the status, a sub-grouping on the status lists the
        // values of the group's own statuses only.
        let allowed: Option<HashSet<String>> = (by.on_status() && sub.on_status()).then(|| {
            statuses
                .iter()
                .filter(|segment| status_key(by, segment).as_deref() == Some(key.as_str()))
                .filter_map(|segment| status_key(sub, segment))
                .collect()
        });
        let mut sub_groups = Vec::new();
        for value in &sub_values {
            let listed = match &allowed {
                Some(allowed) => allowed.contains(&value.0),
                None if sub.on_status() => true,
                None => pairs.contains_key(&vec![key.clone(), value.0.clone()]),
            };
            if !listed {
                continue;
            }
            if budget == 0 {
                truncated = true;
                break;
            }
            budget -= 1;
            let total = total_of(&pairs, vec![key.clone(), value.0.clone()]);
            let both = condition
                .clone()
                .zip(sub.key_condition(&value.0).ok())
                .map(|(group, sub_group)| [group, sub_group]);
            sub_groups.push(group(
                conn,
                query,
                &boards,
                page,
                value.clone(),
                total,
                both.as_ref().map(<[ResolvedCondition; 2]>::as_slice),
                deadline,
                small_set_cap,
            )?);
        }
        groups.push(ItemGroup {
            total: total_of(&totals, vec![key.clone()]),
            key,
            name,
            items: Vec::new(),
            next: None,
            sub_groups,
        });
    }
    Ok(GroupedPage {
        groups,
        truncated,
        cursor: db::head(conn, timeline)?,
    })
}

/// The items a query matches, in one count.
fn total(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
    deadline: &Deadline,
) -> Result<u64> {
    let statuses = query::statuses(conn, query, boards)?;
    Ok(counts(
        conn,
        query,
        boards.member,
        &statuses,
        &[],
        deadline,
        Step::FacetCount,
    )?
    .get(&Vec::new())
    .copied()
    .unwrap_or(0))
}

/// `facet_counts`: the count for each value of `property` under the other
/// filters, the full filter's total and the total it hides.
pub(crate) fn facet_counts(
    conn: &Connection,
    timeline: StoreId,
    query: &FilterQuery,
    property: &Grouping,
    deadline: &Deadline,
    member: Option<AgentId>,
) -> Result<FacetCounts> {
    query.validate(&PageRequest {
        limit: 1,
        after: None,
    })?;
    let boards = query::scope(conn, query, member)?;
    let others = FilterQuery {
        filter: other_filters(&query.filter, property),
        ..query.clone()
    };
    let statuses = query::statuses(conn, &others, &boards)?;
    let by_value = counts(
        conn,
        &others,
        member,
        &statuses,
        &[property],
        deadline,
        Step::FacetCount,
    )?;
    let keys: HashSet<String> = by_value
        .keys()
        .filter_map(|key| key.first().cloned())
        .collect();
    let mut values: Vec<FacetValue> = ordered(conn, property, &statuses, &keys)?
        .into_iter()
        .map(|(key, name)| FacetValue {
            count: by_value.get(&vec![key.clone()]).copied().unwrap_or(0),
            key,
            name,
        })
        .collect();
    let truncated = values.len() > MAX_QUERY_GROUPS;
    values.truncate(MAX_QUERY_GROUPS);
    let matched = total(conn, query, &boards, deadline)?;
    let everything = FilterQuery {
        filter: ResolvedFilter::default(),
        ..query.clone()
    };
    let in_scope = total(conn, &everything, &boards, deadline)?;
    Ok(FacetCounts {
        values,
        total: matched,
        hidden_by_filters: in_scope.saturating_sub(matched),
        truncated,
        cursor: db::head(conn, timeline)?,
    })
}
