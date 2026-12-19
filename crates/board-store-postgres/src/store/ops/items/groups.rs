//! Grouped `query_items` and `facet_counts`.
//!
//! - One `GROUP BY` statement counts all groups at once.
//! - Status-based groupings (`status`, `status_category`, `board`) join
//!   the statuses table; counts fold through a pre-fetched status
//!   list as the SQLite store does with its segment walk.
//! - Every statement uses the `Query` builder (`$N` parameters) and
//!   reads in one REPEATABLE READ lease through `PgStore::lease`.
//! - `query_groups_in_scope` and `facet_counts_in_scope` read the
//!   scope catalog in the same transaction (see `store_impl.rs`).

use std::collections::{HashMap, HashSet};

use board_core::{
    AgentId, PageRequest, Priority, StoreId,
    filter::{
        FacetCounts, FacetValue, GroupedPage, Grouping, ItemGroup, NONE_KEY, ResolvedCondition,
        ResolvedFilter, ResolvedTerm, other_filters,
    },
    limits::{MAX_QUERY_GROUPS, MAX_QUERY_SUB_GROUPS},
};
use board_store::{FilterQuery, GroupQuery};

use super::query::{apply_status_terms, apply_terms, board_scope};
use super::{Query, query_items};
use crate::store::{
    Conn, Result,
    db::{col, enum_text, head, invalid},
};

/// Counts by key tuple (one key per grouping level).
type Counts = HashMap<Vec<String>, u64>;

/// One group value: its key and optional display name.
type GroupValue = (String, Option<String>);

/// Info about one status row, for status/board/category groupings.
struct StatusInfo {
    id: String,
    name: String,
    board_id: String,
    board_slug: String,
    category: String,
}

/// The category display order (backlog → done).
const CATEGORY_ORDER: [&str; 6] = ["backlog", "queued", "active", "review", "blocked", "done"];

/// The group key column expression for one grouping level.
/// `alias` is the `item_labels` join alias for `LabelGroup` levels.
fn key_col(grouping: &Grouping, alias: &str) -> String {
    match grouping {
        Grouping::Status => "s.id".to_owned(),
        Grouping::StatusCategory => "s.category".to_owned(),
        Grouping::Board => "i.board_id".to_owned(),
        Grouping::Owner => "i.owner".to_owned(),
        Grouping::Priority => "i.priority".to_owned(),
        Grouping::Project => "i.project_id".to_owned(),
        Grouping::Parent => "i.parent_id".to_owned(),
        Grouping::LabelGroup { .. } => format!("{alias}.label_id"),
    }
}

/// Fetches all statuses for the boards in scope, in rank order.
/// Used for `Status`, `StatusCategory` and `Board` groupings.
fn fetch_status_infos(
    c: &mut Conn<'_, '_>,
    boards: &[String],
    query: &FilterQuery,
    member: Option<AgentId>,
) -> Result<Vec<StatusInfo>> {
    let mut sql = Query::new(
        "SELECT s.id,s.name,b.id,b.slug,s.category \
         FROM @.statuses s JOIN @.boards b ON b.id=s.board_id WHERE ",
    );
    sql.bind("s.kind=?", enum_text(&query.kind)?);
    if !boards.is_empty() {
        sql.bind(" AND s.board_id = ANY(?::text[])", boards.to_vec());
    }
    if let Some(m) = member {
        sql.bind(
            " AND s.board_id IN (SELECT board_id FROM @.board_members WHERE agent_id=?)",
            m.to_string(),
        );
    }
    apply_status_terms(&query.filter.all, &mut sql)?;
    sql.push(r#" ORDER BY b.slug COLLATE "C",b.id COLLATE "C",s.position ASC,s.id COLLATE "C""#);
    sql.rows(c)?
        .iter()
        .map(|row| {
            Ok(StatusInfo {
                id: col(row, 0)?,
                name: col(row, 1)?,
                board_id: col(row, 2)?,
                board_slug: col(row, 3)?,
                category: col(row, 4)?,
            })
        })
        .collect()
}

/// The group key a status maps to for a status-based grouping.
fn status_key_for(grouping: &Grouping, info: &StatusInfo) -> Option<String> {
    match grouping {
        Grouping::Status => Some(info.id.clone()),
        Grouping::StatusCategory => Some(if CATEGORY_ORDER.contains(&info.category.as_str()) {
            info.category.clone()
        } else {
            "unknown".to_owned()
        }),
        Grouping::Board => Some(info.board_id.clone()),
        _ => None,
    }
}

/// Counts items per key tuple (one key per level). No levels: one total.
/// Appends LEFT JOINs for `LabelGroup` levels.
fn counts(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    boards: &[String],
    member: Option<AgentId>,
    levels: &[&Grouping],
) -> Result<Counts> {
    let cols: Vec<String> = levels
        .iter()
        .enumerate()
        .map(|(i, g)| key_col(g, &format!("g{i}")))
        .collect();

    let mut sql = Query::new("SELECT ");
    for (i, expr) in cols.iter().enumerate() {
        if i > 0 {
            sql.push(",");
        }
        sql.push(expr);
    }
    if !cols.is_empty() {
        sql.push(",");
    }
    sql.push("COUNT(*) FROM @.items i JOIN @.statuses s ON s.id=i.status_id");

    for (i, grouping) in levels.iter().enumerate() {
        if let Grouping::LabelGroup { members, .. } = grouping {
            let alias = format!("g{i}");
            let ids: Vec<String> = members.iter().map(ToString::to_string).collect();
            if ids.is_empty() {
                sql.push(&format!(" LEFT JOIN @.item_labels {alias} ON FALSE"));
            } else {
                sql.bind(
                    &format!(
                        " LEFT JOIN @.item_labels {alias} ON \
                         {alias}.item_id=i.id AND {alias}.label_id = ANY(?::text[])"
                    ),
                    ids,
                );
            }
        }
    }

    sql.bind(" WHERE i.kind=?", enum_text(&query.kind)?);
    if !boards.is_empty() {
        sql.bind(" AND i.board_id = ANY(?::text[])", boards.to_vec());
    }
    if let Some(m) = member {
        sql.bind(
            " AND i.board_id IN (SELECT board_id FROM @.board_members WHERE agent_id=?)",
            m.to_string(),
        );
    }
    apply_terms(&query.filter.all, query.now.0, member, &mut sql)?;

    if !levels.is_empty() {
        let positions: Vec<String> = (1..=levels.len()).map(|n| n.to_string()).collect();
        sql.push(&format!(" GROUP BY {}", positions.join(",")));
    }

    let rows = sql.rows(c)?;
    let width = levels.len();
    let mut result = Counts::new();
    for row in &rows {
        let count: i64 = col(row, width)?;
        let count = u64::try_from(count).map_err(invalid)?;
        let mut key = Vec::with_capacity(width);
        for (i, grouping) in levels.iter().enumerate() {
            key.push(match grouping {
                Grouping::Priority => {
                    let level: i64 = col(row, i)?;
                    Priority::from_level(level).as_str().to_owned()
                }
                Grouping::StatusCategory => {
                    let raw: String = col(row, i)?;
                    if CATEGORY_ORDER.contains(&raw.as_str()) {
                        raw
                    } else {
                        "unknown".to_owned()
                    }
                }
                _ => {
                    let raw: Option<String> = col(row, i)?;
                    raw.unwrap_or_else(|| NONE_KEY.to_owned())
                }
            });
        }
        *result.entry(key).or_default() += count;
    }
    Ok(result)
}

/// One count with no levels: how many items the query matches in scope.
fn count_total(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    boards: &[String],
    member: Option<AgentId>,
) -> Result<u64> {
    Ok(counts(c, query, boards, member, &[])?
        .get(&Vec::<String>::new())
        .copied()
        .unwrap_or(0))
}

/// Looks up agent display names for a set of ids.
fn agent_names(c: &mut Conn<'_, '_>, ids: &[&String]) -> Result<HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let id_strs: Vec<String> = ids.iter().map(|s| (*s).clone()).collect();
    let mut sql = Query::default();
    sql.bind(
        "SELECT id,name FROM @.agents WHERE id = ANY(?::text[])",
        id_strs,
    );
    let mut names = HashMap::new();
    for row in &sql.rows(c)? {
        names.insert(col::<String>(row, 0)?, col::<String>(row, 1)?);
    }
    Ok(names)
}

/// Looks up label display names for a set of ids.
fn label_names(c: &mut Conn<'_, '_>, ids: &[&String]) -> Result<HashMap<String, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let id_strs: Vec<String> = ids.iter().map(|s| (*s).clone()).collect();
    let mut sql = Query::default();
    sql.bind(
        "SELECT id,name FROM @.labels WHERE id = ANY(?::text[])",
        id_strs,
    );
    let mut names = HashMap::new();
    for row in &sql.rows(c)? {
        names.insert(col::<String>(row, 0)?, col::<String>(row, 1)?);
    }
    Ok(names)
}

/// A project or parent item's display info (title, board slug, board id, number).
struct ItemPlace {
    title: String,
    board_slug: String,
    board_id: String,
    number: i64,
}

/// Looks up project/parent display info for a set of item ids.
fn item_places(c: &mut Conn<'_, '_>, ids: &[&String]) -> Result<HashMap<String, ItemPlace>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let id_strs: Vec<String> = ids.iter().map(|s| (*s).clone()).collect();
    let mut sql = Query::default();
    sql.bind(
        "SELECT i.id,i.title,b.slug,b.id COLLATE \"C\",i.number \
         FROM @.items i JOIN @.boards b ON b.id=i.board_id \
         WHERE i.id = ANY(?::text[])",
        id_strs,
    );
    let mut places = HashMap::new();
    for row in &sql.rows(c)? {
        places.insert(
            col::<String>(row, 0)?,
            ItemPlace {
                title: col(row, 1)?,
                board_slug: col(row, 2)?,
                board_id: col(row, 3)?,
                number: col(row, 4)?,
            },
        );
    }
    Ok(places)
}

/// Groups of one level in display order. A grouping on the status uses
/// `status_infos`; others query the DB.
fn ordered(
    c: &mut Conn<'_, '_>,
    grouping: &Grouping,
    status_infos: &[StatusInfo],
    keys: &HashSet<String>,
) -> Result<Vec<GroupValue>> {
    let none_last = |mut values: Vec<GroupValue>| -> Vec<GroupValue> {
        if keys.contains(NONE_KEY) {
            values.push((NONE_KEY.to_owned(), None));
        }
        values
    };
    let non_none_ids: Vec<&String> = keys.iter().filter(|k| *k != NONE_KEY).collect();

    Ok(match grouping {
        Grouping::Status => status_infos
            .iter()
            .map(|s| (s.id.clone(), Some(s.name.clone())))
            .collect(),

        Grouping::Board => {
            let mut seen = HashSet::new();
            status_infos
                .iter()
                .filter(|s| seen.insert(s.board_id.clone()))
                .map(|s| (s.board_id.clone(), Some(s.board_slug.clone())))
                .collect()
        }

        Grouping::StatusCategory => {
            let present: HashSet<&str> = status_infos.iter().map(|s| s.category.as_str()).collect();
            let mut values: Vec<GroupValue> = CATEGORY_ORDER
                .iter()
                .filter(|cat| present.contains(**cat))
                .map(|cat| ((*cat).to_owned(), None))
                .collect();
            if present.iter().any(|cat| !CATEGORY_ORDER.contains(cat)) {
                values.push(("unknown".to_owned(), None));
            }
            values
        }

        Grouping::Priority => {
            let place = |key: &str| -> i64 {
                if key == NONE_KEY {
                    return i64::MIN;
                }
                if key == "unknown" {
                    return -1;
                }
                Priority::ALL
                    .iter()
                    .find(|p| p.as_str() == key)
                    .map_or(-1, |p| p.level())
            };
            let mut sorted: Vec<&String> = keys.iter().collect();
            sorted.sort_by_key(|key| std::cmp::Reverse(place(key)));
            sorted.into_iter().map(|key| (key.clone(), None)).collect()
        }

        Grouping::Owner => {
            let names = agent_names(c, &non_none_ids)?;
            let mut values: Vec<GroupValue> = non_none_ids
                .iter()
                .map(|id| ((*id).clone(), names.get(*id).cloned()))
                .collect();
            values.sort_by_cached_key(|(id, name)| {
                (name.as_deref().unwrap_or("").to_lowercase(), id.clone())
            });
            none_last(values)
        }

        Grouping::LabelGroup { .. } => {
            let names = label_names(c, &non_none_ids)?;
            let mut values: Vec<GroupValue> = non_none_ids
                .iter()
                .map(|id| ((*id).clone(), names.get(*id).cloned()))
                .collect();
            values.sort_by_cached_key(|(id, name)| {
                (name.as_deref().unwrap_or("").to_lowercase(), id.clone())
            });
            none_last(values)
        }

        Grouping::Project | Grouping::Parent => {
            let places = item_places(c, &non_none_ids)?;
            let mut values: Vec<(&String, Option<&ItemPlace>)> = non_none_ids
                .iter()
                .map(|id| (*id, places.get(*id)))
                .collect();
            values.sort_by(|(a_id, a), (b_id, b)| {
                let a_key = a.map(|p| (p.board_slug.as_str(), p.board_id.as_str(), p.number));
                let b_key = b.map(|p| (p.board_slug.as_str(), p.board_id.as_str(), p.number));
                a_key.cmp(&b_key).then_with(|| a_id.cmp(b_id))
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

struct GroupCtx<'a> {
    store: StoreId,
    query: &'a FilterQuery,
    page: &'a PageRequest,
    member: Option<AgentId>,
}

/// Fills one group: its total and first page (when it has items and a
/// valid key condition). No sub-groups.
fn group(
    c: &mut Conn<'_, '_>,
    ctx: &GroupCtx<'_>,
    (key, name): GroupValue,
    total: u64,
    extra: Option<&[ResolvedCondition]>,
) -> Result<ItemGroup> {
    let (items, next) = match extra {
        Some(extra) if total > 0 => {
            let narrow = narrowed(ctx.query, extra);
            let result = query_items(c, ctx.store, &narrow, ctx.page, ctx.member)?;
            (result.items, result.next)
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

/// Grouped `query_items`: every group's total and first page.
pub(in crate::store) fn query_groups(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    request: &GroupQuery,
    page: &PageRequest,
    member: Option<AgentId>,
) -> Result<GroupedPage> {
    request.validate(page)?;
    let query = &request.query;
    let boards = board_scope(c, query)?;
    let by = &request.group_by;

    let status_infos = if by.on_status()
        || request
            .sub_group_by
            .as_ref()
            .is_some_and(Grouping::on_status)
    {
        fetch_status_infos(c, &boards, query, member)?
    } else {
        Vec::new()
    };

    let totals = counts(c, query, &boards, member, &[by])?;
    let keys: HashSet<String> = totals
        .keys()
        .filter_map(|key| key.first().cloned())
        .collect();
    let mut values = ordered(c, by, &status_infos, &keys)?;
    let mut truncated = values.len() > MAX_QUERY_GROUPS;
    values.truncate(MAX_QUERY_GROUPS);

    let total_of = |counts: &Counts, key: Vec<String>| counts.get(&key).copied().unwrap_or(0);

    let gctx = GroupCtx {
        store,
        query,
        page,
        member,
    };
    let mut groups = Vec::with_capacity(values.len());
    let Some(sub) = &request.sub_group_by else {
        for value in values {
            let total = total_of(&totals, vec![value.0.clone()]);
            let condition = by.key_condition(&value.0).ok();
            groups.push(group(
                c,
                &gctx,
                value,
                total,
                condition.as_ref().map(std::slice::from_ref),
            )?);
        }
        return Ok(GroupedPage {
            groups,
            truncated,
            cursor: head(c, store)?,
        });
    };

    let pairs = counts(c, query, &boards, member, &[by, sub])?;
    let sub_keys: HashSet<String> = pairs.keys().filter_map(|key| key.get(1).cloned()).collect();
    let sub_values = ordered(c, sub, &status_infos, &sub_keys)?;
    let mut budget = MAX_QUERY_SUB_GROUPS;

    for (key, name) in values {
        let condition = by.key_condition(&key).ok();
        let allowed: Option<HashSet<String>> = (by.on_status() && sub.on_status()).then(|| {
            status_infos
                .iter()
                .filter(|s| status_key_for(by, s).as_deref() == Some(key.as_str()))
                .filter_map(|s| status_key_for(sub, s))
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
                .map(|(g, s)| [g, s]);
            sub_groups.push(group(
                c,
                &gctx,
                value.clone(),
                total,
                both.as_ref().map(<[ResolvedCondition; 2]>::as_slice),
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
        cursor: head(c, store)?,
    })
}

/// Counts items per value of `property` under the other filters,
/// with the full-filter total and the total the filters hide.
pub(in crate::store) fn facet_counts(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    query: &FilterQuery,
    property: &Grouping,
    member: Option<AgentId>,
) -> Result<FacetCounts> {
    query.validate(&PageRequest {
        limit: 1,
        after: None,
    })?;
    let boards = board_scope(c, query)?;
    let others = FilterQuery {
        filter: other_filters(&query.filter, property),
        ..query.clone()
    };

    let status_infos = if property.on_status() {
        fetch_status_infos(c, &boards, &others, member)?
    } else {
        Vec::new()
    };

    let by_value = counts(c, &others, &boards, member, &[property])?;
    let keys: HashSet<String> = by_value
        .keys()
        .filter_map(|key| key.first().cloned())
        .collect();

    let mut values: Vec<FacetValue> = ordered(c, property, &status_infos, &keys)?
        .into_iter()
        .map(|(key, name)| FacetValue {
            count: by_value.get(&vec![key.clone()]).copied().unwrap_or(0),
            key,
            name,
        })
        .collect();
    let truncated = values.len() > MAX_QUERY_GROUPS;
    values.truncate(MAX_QUERY_GROUPS);

    let matched = count_total(c, query, &boards, member)?;
    let empty_query = FilterQuery {
        filter: ResolvedFilter::default(),
        ..query.clone()
    };
    let in_scope = count_total(c, &empty_query, &boards, member)?;

    Ok(FacetCounts {
        values,
        total: matched,
        hidden_by_filters: in_scope.saturating_sub(matched),
        truncated,
        cursor: head(c, store)?,
    })
}
