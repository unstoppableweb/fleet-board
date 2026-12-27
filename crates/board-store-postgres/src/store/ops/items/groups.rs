//! Grouped `query_items` and `facet_counts`.
//!
//! - Status-based groupings (`status`, `status_category`, `board`) derive
//!   their group order from `statuses`/`boards` in SQL rank order, cap at
//!   `MAX_QUERY_GROUPS`, and aggregate counts only for kept groups.
//! - Non-status groupings (`owner`, `label_group`, `project`, `parent`,
//!   `priority`) join display metadata, `GROUP BY`, `ORDER BY`, and
//!   `LIMIT (MAX_QUERY_GROUPS + 1)` directly in SQL so intermediate
//!   groups and metadata lookups stay bounded.
//! - Two-level `sub_group_by` constrains pair counts to the kept primary
//!   groups and bounds non-status sub-group queries in SQL to
//!   `MAX_QUERY_SUB_GROUPS + 1`.
//! - Each non-empty group page reuses `query::query_cards` inside the
//!   validated scope and reads `head` a single time per call.
//! - Every statement uses the `Query` builder (`$N` parameters) and
//!   reads in one REPEATABLE READ lease through `PgStore::lease`.
//! - `query_groups_in_scope` and `facet_counts_in_scope` read the
//!   scope catalog in the same transaction (see `store_impl.rs`).

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
};

use board_core::{
    AgentId, PageRequest, Priority, StoreId,
    filter::{
        FacetCounts, FacetValue, GroupedPage, Grouping, ItemGroup, NONE_KEY, ResolvedCondition,
        ResolvedFilter, ResolvedTerm, other_filters,
    },
    limits::{MAX_QUERY_GROUPS, MAX_QUERY_SUB_GROUPS},
};
use board_store::{FilterQuery, GroupQuery};

use super::Query;
use super::query::{apply_status_terms, apply_terms, board_scope, query_cards};
use crate::store::{
    Conn, Result,
    db::{col, enum_text, head, invalid},
};

/// One group value: its key and optional display name.
type GroupValue = (String, Option<String>);

/// Sub-group entries grouped by their primary key.
type SubPairs = HashMap<String, Vec<(GroupValue, u64)>>;

/// Info about one status row, for status/board/category groupings.
struct StatusInfo {
    id: String,
    name: String,
    board_id: String,
    board_slug: String,
    category: String,
}

/// The category display order (backlog -> done).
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

/// Appends the LEFT JOIN for a `LabelGroup` level (if applicable).
fn push_label_join(sql: &mut Query, grouping: &Grouping, alias: &str) {
    if let Grouping::LabelGroup { members, .. } = grouping {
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

/// Appends display-metadata LEFT JOINs for a non-status grouping level
/// (`Owner`, `LabelGroup`, `Project`, `Parent`).
fn push_meta_join(sql: &mut Query, grouping: &Grouping, key_expr: &str, prefix: &str) {
    match grouping {
        Grouping::Owner => {
            sql.push(&format!(
                " LEFT JOIN @.agents {prefix}a ON {prefix}a.id={key_expr}"
            ));
        }
        Grouping::LabelGroup { .. } => {
            sql.push(&format!(
                " LEFT JOIN @.labels {prefix}l ON {prefix}l.id={key_expr}"
            ));
        }
        Grouping::Project | Grouping::Parent => {
            sql.push(&format!(
                " LEFT JOIN @.items {prefix}p ON {prefix}p.id={key_expr} \
                 LEFT JOIN @.boards {prefix}pb ON {prefix}pb.id={prefix}p.board_id"
            ));
        }
        _ => {}
    }
}

/// Appends common `WHERE` filter clauses for `items i JOIN statuses s`.
fn push_item_where(
    sql: &mut Query,
    query: &FilterQuery,
    boards: &[String],
    member: Option<AgentId>,
) -> Result<()> {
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
    apply_terms(&query.filter.all, query.now.0, member, sql)
}

/// Appends a `WHERE` constraint keeping only `kept` values of `grouping`.
fn push_kept_filter(sql: &mut Query, grouping: &Grouping, key_expr: &str, kept: &[String]) {
    if kept.is_empty() {
        sql.push(" AND FALSE");
        return;
    }
    match grouping {
        Grouping::Priority => {
            let include_unknown = kept.iter().any(|k| k == "unknown");
            let levels: Vec<i64> = kept
                .iter()
                .filter_map(|k| {
                    Priority::ALL
                        .iter()
                        .find(|p| p.as_str() == k)
                        .map(|p| p.level())
                })
                .collect();
            match (include_unknown, levels.is_empty()) {
                (false, true) => sql.push(" AND FALSE"),
                (false, false) => {
                    sql.bind(&format!(" AND {key_expr} = ANY(?::bigint[])"), levels);
                }
                (true, true) => {
                    sql.push(&format!(" AND NOT ({key_expr} BETWEEN 0 AND 4)"));
                }
                (true, false) => {
                    sql.push(" AND (");
                    sql.bind(&format!("{key_expr} = ANY(?::bigint[]) OR NOT ("), levels);
                    sql.push(&format!("{key_expr} BETWEEN 0 AND 4))"));
                }
            }
        }
        Grouping::StatusCategory => {
            // Known categories plus optional "unknown" catch-all (at most 7).
            let include_unknown = kept.iter().any(|k| k == "unknown");
            if include_unknown {
                let known: Vec<String> = kept.iter().filter(|k| *k != "unknown").cloned().collect();
                let all_known: Vec<String> =
                    CATEGORY_ORDER.iter().map(|c| (*c).to_owned()).collect();
                sql.push(" AND (");
                if known.is_empty() {
                    sql.bind(&format!("NOT ({key_expr} = ANY(?::text[]))"), all_known);
                } else {
                    sql.bind(&format!("{key_expr} = ANY(?::text[]) OR NOT ("), known);
                    sql.bind(&format!("{key_expr} = ANY(?::text[]))"), all_known);
                }
                sql.push(")");
            } else {
                sql.bind(&format!(" AND {key_expr} = ANY(?::text[])"), kept.to_vec());
            }
        }
        _ => {
            let has_none = kept.iter().any(|k| k == NONE_KEY);
            let non_none: Vec<String> = kept.iter().filter(|k| *k != NONE_KEY).cloned().collect();
            match (has_none, non_none.is_empty()) {
                (true, true) => sql.push(&format!(" AND {key_expr} IS NULL")),
                (false, false) => {
                    sql.bind(&format!(" AND {key_expr} = ANY(?::text[])"), non_none);
                }
                (true, false) => {
                    sql.bind(
                        &format!(" AND ({key_expr} IS NULL OR {key_expr} = ANY(?::text[]))"),
                        non_none,
                    );
                }
                (false, true) => sql.push(" AND FALSE"),
            }
        }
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

/// Ordered group values derived from `status_infos` for a status-based grouping.
fn status_group_values(grouping: &Grouping, status_infos: &[StatusInfo]) -> Vec<GroupValue> {
    match grouping {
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
        _ => Vec::new(),
    }
}

/// One count with no levels: how many items the query matches in scope.
fn count_total(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    boards: &[String],
    member: Option<AgentId>,
) -> Result<u64> {
    let mut sql =
        Query::new("SELECT COUNT(*) FROM @.items i JOIN @.statuses s ON s.id=i.status_id");
    push_item_where(&mut sql, query, boards, member)?;
    let rows = sql.rows(c)?;
    let count: i64 = rows
        .first()
        .map(|row| col(row, 0))
        .transpose()?
        .unwrap_or(0);
    u64::try_from(count).map_err(invalid)
}

/// Counts items for a status-based grouping restricted to `kept` keys.
fn count_kept_status_groups(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    boards: &[String],
    member: Option<AgentId>,
    grouping: &Grouping,
    kept: &[String],
) -> Result<HashMap<String, u64>> {
    if kept.is_empty() {
        return Ok(HashMap::new());
    }
    let expr = key_col(grouping, "g0");
    let mut sql = Query::new(&format!(
        "SELECT {expr},COUNT(*) FROM @.items i JOIN @.statuses s ON s.id=i.status_id"
    ));
    push_item_where(&mut sql, query, boards, member)?;
    push_kept_filter(&mut sql, grouping, &expr, kept);
    sql.push(" GROUP BY 1");
    let mut totals = HashMap::new();
    for row in &sql.rows(c)? {
        let raw: String = col(row, 0)?;
        let key = if matches!(grouping, Grouping::StatusCategory)
            && !CATEGORY_ORDER.contains(&raw.as_str())
        {
            "unknown".to_owned()
        } else {
            raw
        };
        let count = u64::try_from(col::<i64>(row, 1)?).map_err(invalid)?;
        *totals.entry(key).or_default() += count;
    }
    Ok(totals)
}

/// Returns up to `max_groups` ordered `(GroupValue, total)` rows plus a
/// `truncated` flag. Status groupings cap via `status_infos` and aggregate
/// only kept keys; non-status groupings join metadata, `ORDER BY`, and
/// `LIMIT (max_groups + 1)` directly in SQL.
fn counted_groups(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    boards: &[String],
    member: Option<AgentId>,
    grouping: &Grouping,
    status_infos: &[StatusInfo],
    max_groups: usize,
) -> Result<(Vec<(GroupValue, u64)>, bool)> {
    if grouping.on_status() {
        let mut values = status_group_values(grouping, status_infos);
        let truncated = values.len() > max_groups;
        values.truncate(max_groups);
        let kept: Vec<String> = values.iter().map(|(k, _)| k.clone()).collect();
        let totals = count_kept_status_groups(c, query, boards, member, grouping, &kept)?;
        let out = values
            .into_iter()
            .map(|value| {
                let total = totals.get(&value.0).copied().unwrap_or(0);
                (value, total)
            })
            .collect();
        return Ok((out, truncated));
    }

    let expr = key_col(grouping, "g0");
    let (select_cols, group_by, order_by, has_name) = match grouping {
        Grouping::Priority => (
            format!(
                "CASE WHEN {expr} BETWEEN 0 AND 4 THEN {expr} ELSE -1 END,\
                 CASE WHEN {expr} BETWEEN 1 AND 4 THEN {expr}+1 WHEN {expr}=0 THEN 0 ELSE 1 END,\
                 COUNT(*)"
            ),
            "1,2",
            "2 DESC".to_owned(),
            false,
        ),
        Grouping::Owner => (
            format!("{expr},m0a.name,COUNT(*)"),
            "1,2",
            // AgentName is validated lowercase ASCII; inner COLLATE "C" keeps
            // lower() locale-independent even on raw rows.
            format!(
                "({expr} IS NULL) ASC,\
                 pg_catalog.lower(COALESCE(m0a.name,'') COLLATE \"C\") COLLATE \"C\" ASC,\
                 {expr} COLLATE \"C\" ASC"
            ),
            true,
        ),
        Grouping::LabelGroup { .. } => (
            format!("{expr},m0l.name,m0l.name_fold,COUNT(*)"),
            "1,2,3",
            format!(
                "({expr} IS NULL) ASC,\
                 COALESCE(m0l.name_fold,'') COLLATE \"C\" ASC,\
                 {expr} COLLATE \"C\" ASC"
            ),
            true,
        ),
        Grouping::Project | Grouping::Parent => (
            format!("{expr},m0p.title,COUNT(*)"),
            "1,2,m0p.id,m0pb.slug,m0pb.id,m0p.number",
            format!(
                "({expr} IS NULL) ASC,\
                 (m0p.id IS NOT NULL) ASC,\
                 m0pb.slug COLLATE \"C\" ASC,\
                 m0pb.id COLLATE \"C\" ASC,\
                 m0p.number ASC,\
                 {expr} COLLATE \"C\" ASC"
            ),
            true,
        ),
        _ => unreachable!("status groupings handled above"),
    };

    let mut sql = Query::new(&format!(
        "SELECT {select_cols} FROM @.items i JOIN @.statuses s ON s.id=i.status_id"
    ));
    push_label_join(&mut sql, grouping, "g0");
    push_meta_join(&mut sql, grouping, &expr, "m0");
    push_item_where(&mut sql, query, boards, member)?;
    sql.push(&format!(" GROUP BY {group_by} ORDER BY {order_by}"));
    sql.bind(" LIMIT ?", i64::try_from(max_groups + 1).map_err(invalid)?);

    let mut rows = sql.rows(c)?;
    let truncated = rows.len() > max_groups;
    rows.truncate(max_groups);

    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let (key, name, count_idx) = if matches!(grouping, Grouping::Priority) {
            // col0=norm_level, col1=order_key, col2=COUNT
            let level: i64 = col(row, 0)?;
            (Priority::from_level(level).as_str().to_owned(), None, 2)
        } else {
            let raw: Option<String> = col(row, 0)?;
            let key = raw.unwrap_or_else(|| NONE_KEY.to_owned());
            let name = if has_name && key != NONE_KEY {
                col::<Option<String>>(row, 1)?
            } else {
                None
            };
            // LabelGroup has name_fold as extra col between name and COUNT.
            let count_idx = if matches!(grouping, Grouping::LabelGroup { .. }) {
                3
            } else {
                2
            };
            (key, name, count_idx)
        };
        let total = u64::try_from(col::<i64>(row, count_idx)?).map_err(invalid)?;
        out.push(((key, name), total));
    }
    Ok((out, truncated))
}

/// Counts `(primary, sub)` pairs restricted to `kept_primary` keys for a
/// non-status `sub` grouping. Joins `sub`'s display metadata and orders
/// `(primary rank, sub display order)` with `LIMIT (MAX_QUERY_SUB_GROUPS + 1)`
/// so PostgreSQL never materializes unbounded subgroup pairs or metadata.
fn counted_sub_pairs(
    c: &mut Conn<'_, '_>,
    ctx: &GroupCtx<'_>,
    levels: (&Grouping, &Grouping),
    kept_primary: &[String],
) -> Result<(SubPairs, bool)> {
    let (by, sub) = levels;
    let (query, boards, member) = (ctx.query, ctx.boards, ctx.member);
    if kept_primary.is_empty() {
        return Ok((HashMap::new(), false));
    }
    let k0 = key_col(by, "g0");
    let k1 = key_col(sub, "g1");
    let select_k0 = if matches!(by, Grouping::Priority) {
        format!("CASE WHEN {k0} BETWEEN 0 AND 4 THEN {k0} ELSE -1 END")
    } else if matches!(by, Grouping::StatusCategory) {
        format!(
            "CASE WHEN {k0} = ANY(ARRAY['backlog','queued','active','review','blocked','done']) \
             THEN {k0} ELSE 'unknown' END"
        )
    } else {
        k0.clone()
    };

    // Primary group display rank map (CASE expression for SQL ordering).
    let primary_rank_expr = |sql: &mut Query| -> String {
        if matches!(by, Grouping::Priority) {
            // Order: urgent > high > medium > low > unknown > none (DESC).
            sql.push(&format!(
                "CASE WHEN ({select_k0}) BETWEEN 1 AND 4 THEN ({select_k0})+1 \
                 WHEN ({select_k0})=0 THEN 0 ELSE 1 END DESC"
            ));
            String::new()
        } else {
            let mut case = String::from("CASE");
            for (idx, key) in kept_primary.iter().enumerate() {
                if key == NONE_KEY {
                    let _ = write!(case, " WHEN ({select_k0}) IS NULL THEN {idx}");
                } else {
                    sql.push(&case);
                    case.clear();
                    sql.bind(&format!(" WHEN ({select_k0})=? THEN {idx}"), key.clone());
                }
            }
            let _ = write!(case, " ELSE {} END", kept_primary.len());
            sql.push(&case);
            String::new()
        }
    };

    let (select_sub, group_sub, order_sub, has_sub_name) = match sub {
        Grouping::Status | Grouping::Board | Grouping::StatusCategory => {
            (k1.clone(), "2".to_owned(), String::new(), false)
        }
        Grouping::Priority => (
            format!(
                "CASE WHEN {k1} BETWEEN 0 AND 4 THEN {k1} ELSE -1 END,\
                 CASE WHEN {k1} BETWEEN 1 AND 4 THEN {k1}+1 WHEN {k1}=0 THEN 0 ELSE 1 END"
            ),
            "2,3".to_owned(),
            "3 DESC".to_owned(),
            false,
        ),
        Grouping::Owner => (
            format!("{k1},m1a.name"),
            "2,3".to_owned(),
            // AgentName is validated lowercase ASCII; inner COLLATE "C" keeps
            // lower() locale-independent even on raw rows.
            format!(
                "({k1} IS NULL) ASC,\
                 pg_catalog.lower(COALESCE(m1a.name,'') COLLATE \"C\") COLLATE \"C\" ASC,\
                 {k1} COLLATE \"C\" ASC"
            ),
            true,
        ),
        Grouping::LabelGroup { .. } => (
            format!("{k1},m1l.name,m1l.name_fold"),
            "2,3,4".to_owned(),
            format!(
                "({k1} IS NULL) ASC,\
                 COALESCE(m1l.name_fold,'') COLLATE \"C\" ASC,\
                 {k1} COLLATE \"C\" ASC"
            ),
            true,
        ),
        Grouping::Project | Grouping::Parent => (
            format!("{k1},m1p.title"),
            "2,3,m1p.id,m1pb.slug,m1pb.id,m1p.number".to_owned(),
            format!(
                "({k1} IS NULL) ASC,\
                 (m1p.id IS NOT NULL) ASC,\
                 m1pb.slug COLLATE \"C\" ASC,\
                 m1pb.id COLLATE \"C\" ASC,\
                 m1p.number ASC,\
                 {k1} COLLATE \"C\" ASC"
            ),
            true,
        ),
    };

    let mut sql = Query::new(&format!(
        "SELECT {select_k0},{select_sub},COUNT(*) FROM @.items i JOIN @.statuses s ON s.id=i.status_id"
    ));
    push_label_join(&mut sql, by, "g0");
    push_label_join(&mut sql, sub, "g1");
    push_meta_join(&mut sql, sub, &k1, "m1");
    push_item_where(&mut sql, query, boards, member)?;
    push_kept_filter(&mut sql, by, &k0, kept_primary);
    sql.push(&format!(" GROUP BY 1,{group_sub}"));

    sql.push(" ORDER BY ");
    let direct = primary_rank_expr(&mut sql);
    if !direct.is_empty() {
        sql.push(&direct);
    }
    sql.push(&format!(",{order_sub}"));
    sql.bind(
        " LIMIT ?",
        i64::try_from(MAX_QUERY_SUB_GROUPS + 1).map_err(invalid)?,
    );

    let mut rows = sql.rows(c)?;
    let truncated = rows.len() > MAX_QUERY_SUB_GROUPS;
    rows.truncate(MAX_QUERY_SUB_GROUPS);

    let mut by_primary: HashMap<String, Vec<(GroupValue, u64)>> = HashMap::new();
    for row in &rows {
        let p_key = match by {
            Grouping::Priority => Priority::from_level(col::<i64>(row, 0)?)
                .as_str()
                .to_owned(),
            Grouping::StatusCategory => {
                let raw: String = col(row, 0)?;
                if CATEGORY_ORDER.contains(&raw.as_str()) {
                    raw
                } else {
                    "unknown".to_owned()
                }
            }
            _ => col::<Option<String>>(row, 0)?.unwrap_or_else(|| NONE_KEY.to_owned()),
        };
        let (s_key, s_name, count_idx) = match sub {
            Grouping::Priority => (
                // col1=norm_level, col2=order_key, col3=COUNT
                Priority::from_level(col::<i64>(row, 1)?)
                    .as_str()
                    .to_owned(),
                None,
                3,
            ),
            Grouping::StatusCategory => {
                let raw: String = col(row, 1)?;
                let key = if CATEGORY_ORDER.contains(&raw.as_str()) {
                    raw
                } else {
                    "unknown".to_owned()
                };
                (key, None, 2)
            }
            Grouping::Status | Grouping::Board => (
                col::<Option<String>>(row, 1)?.unwrap_or_else(|| NONE_KEY.to_owned()),
                None,
                2,
            ),
            _ => {
                let key = col::<Option<String>>(row, 1)?.unwrap_or_else(|| NONE_KEY.to_owned());
                let name = if has_sub_name && key != NONE_KEY {
                    col::<Option<String>>(row, 2)?
                } else {
                    None
                };
                // LabelGroup has name_fold as extra col between name and COUNT.
                let count_idx = if matches!(sub, Grouping::LabelGroup { .. }) {
                    4
                } else {
                    3
                };
                (key, name, count_idx)
            }
        };
        let total = u64::try_from(col::<i64>(row, count_idx)?).map_err(invalid)?;
        let entries = by_primary.entry(p_key).or_default();
        if let Some(existing) = entries.iter_mut().find(|((k, _), _)| *k == s_key) {
            existing.1 += total;
        } else {
            entries.push(((s_key, s_name), total));
        }
    }
    Ok((by_primary, truncated))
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
    query: &'a FilterQuery,
    boards: &'a [String],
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
            query_cards(c, &narrow, ctx.boards, ctx.page, ctx.member)?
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

/// Normalized text SQL expression for any grouping level so a row's value
/// matches the Rust-computed group key string in `UNNEST(pk, sk)` pair joins.
fn normalized_key_expr(grouping: &Grouping, alias: &str) -> String {
    match grouping {
        Grouping::Status => "s.id".to_owned(),
        Grouping::Board => "i.board_id".to_owned(),
        Grouping::StatusCategory => {
            "CASE WHEN s.category = ANY(ARRAY['backlog','queued','active','review','blocked','done']) \
             THEN s.category ELSE 'unknown' END"
                .to_owned()
        }
        Grouping::Priority => {
            "CASE i.priority WHEN 4 THEN 'urgent' WHEN 3 THEN 'high' WHEN 2 THEN 'medium' \
             WHEN 1 THEN 'low' WHEN 0 THEN 'none' ELSE 'unknown' END"
                .to_owned()
        }
        Grouping::Owner => format!("COALESCE(i.owner,'{NONE_KEY}')"),
        Grouping::Project => format!("COALESCE(i.project_id,'{NONE_KEY}')"),
        Grouping::Parent => format!("COALESCE(i.parent_id,'{NONE_KEY}')"),
        Grouping::LabelGroup { .. } => format!("COALESCE({alias}.label_id,'{NONE_KEY}')"),
    }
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
    let boards = board_scope(c, query, member)?;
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

    let (primary, mut truncated) = counted_groups(
        c,
        query,
        &boards,
        member,
        by,
        &status_infos,
        MAX_QUERY_GROUPS,
    )?;

    let gctx = GroupCtx {
        query,
        boards: &boards,
        page,
        member,
    };
    let mut groups = Vec::with_capacity(primary.len());
    let Some(sub) = &request.sub_group_by else {
        for (value, total) in primary {
            let condition = by.key_condition(&value.0).ok();
            groups.push(group(
                c,
                &gctx,
                value,
                total,
                condition.as_ref().map(std::slice::from_ref),
            )?);
        }
        hydrate_groups(c, &mut groups)?;
        return Ok(GroupedPage {
            groups,
            truncated,
            cursor: head(c, store)?,
        });
    };

    if sub.on_status() {
        // Build the exact eligible (p_key, s_key) pairs in Rust first, in
        // primary display order. For by.on_status() restrict each primary to
        // its own status values. Take at most MAX_QUERY_SUB_GROUPS total pairs.
        // Set truncated=true only when another eligible pair exists after the
        // budget is exhausted (and never when primary is empty).
        let all_sub_values = status_group_values(sub, &status_infos);
        let mut p_keys: Vec<String> = Vec::new();
        let mut s_keys: Vec<String> = Vec::new();
        let mut planned_by_primary: HashMap<String, Vec<GroupValue>> = HashMap::new();
        let mut budget = MAX_QUERY_SUB_GROUPS;

        'plan: for ((p_key, _), _) in &primary {
            let allowed: HashSet<String> = if by.on_status() {
                status_infos
                    .iter()
                    .filter(|s| status_key_for(by, s).as_deref() == Some(p_key.as_str()))
                    .filter_map(|s| status_key_for(sub, s))
                    .collect()
            } else {
                HashSet::new()
            };
            for sv in &all_sub_values {
                if by.on_status() && !allowed.contains(&sv.0) {
                    continue;
                }
                if budget == 0 {
                    truncated = true;
                    break 'plan;
                }
                budget -= 1;
                p_keys.push(p_key.clone());
                s_keys.push(sv.0.clone());
                planned_by_primary
                    .entry(p_key.clone())
                    .or_default()
                    .push(sv.clone());
            }
        }

        // Run one bounded SQL query over exactly the planned pairs via
        // UNNEST. Skip entirely when no pairs were planned (empty primary).
        let pairs_map: SubPairs = if p_keys.is_empty() {
            HashMap::new()
        } else {
            let norm_pk = normalized_key_expr(by, "g0");
            let norm_sk = normalized_key_expr(sub, "g1");
            let mut sql = Query::new(
                "SELECT want.pk,want.sk,COUNT(*) \
                 FROM @.items i JOIN @.statuses s ON s.id=i.status_id",
            );
            push_label_join(&mut sql, by, "g0");
            sql.push(" JOIN UNNEST(");
            sql.bind("?::text[],", p_keys);
            sql.bind(
                &format!("?::text[]) AS want(pk,sk) ON {norm_pk}=want.pk AND {norm_sk}=want.sk"),
                s_keys,
            );
            push_item_where(&mut sql, query, &boards, member)?;
            sql.bind(
                " GROUP BY 1,2 LIMIT ?",
                i64::try_from(MAX_QUERY_SUB_GROUPS).map_err(invalid)?,
            );
            let mut result: SubPairs = HashMap::new();
            for row in &sql.rows(c)? {
                let p_key: String = col(row, 0)?;
                let s_key: String = col(row, 1)?;
                let count = u64::try_from(col::<i64>(row, 2)?).map_err(invalid)?;
                result
                    .entry(p_key)
                    .or_default()
                    .push(((s_key, None), count));
            }
            result
        };

        for ((key, name), total) in primary {
            let condition = by.key_condition(&key).ok();
            let pair_totals: HashMap<&str, u64> = pairs_map
                .get(&key)
                .map(|entries| entries.iter().map(|((k, _), t)| (k.as_str(), *t)).collect())
                .unwrap_or_default();
            let sub_values_for_this = planned_by_primary.get(&key).cloned().unwrap_or_default();
            let mut sub_groups = Vec::new();
            for (s_key, s_name) in sub_values_for_this {
                let sub_total = pair_totals.get(s_key.as_str()).copied().unwrap_or(0);
                let both = condition
                    .clone()
                    .zip(sub.key_condition(&s_key).ok())
                    .map(|(g, s)| [g, s]);
                sub_groups.push(group(
                    c,
                    &gctx,
                    (s_key, s_name),
                    sub_total,
                    both.as_ref().map(<[ResolvedCondition; 2]>::as_slice),
                )?);
            }
            groups.push(ItemGroup {
                total,
                key,
                name,
                items: Vec::new(),
                next: None,
                sub_groups,
            });
        }
    } else {
        let kept_primary: Vec<String> = primary.iter().map(|((k, _), _)| k.clone()).collect();
        let (mut pairs, pairs_truncated) = counted_sub_pairs(c, &gctx, (by, sub), &kept_primary)?;
        if pairs_truncated {
            truncated = true;
        }
        let mut budget = MAX_QUERY_SUB_GROUPS;
        for ((key, name), total) in primary {
            let condition = by.key_condition(&key).ok();
            let mut sub_groups = Vec::new();
            for (value, sub_total) in pairs.remove(&key).unwrap_or_default() {
                if budget == 0 {
                    truncated = true;
                    break;
                }
                budget -= 1;
                let both = condition
                    .clone()
                    .zip(sub.key_condition(&value.0).ok())
                    .map(|(g, s)| [g, s]);
                sub_groups.push(group(
                    c,
                    &gctx,
                    value,
                    sub_total,
                    both.as_ref().map(<[ResolvedCondition; 2]>::as_slice),
                )?);
            }
            groups.push(ItemGroup {
                total,
                key,
                name,
                items: Vec::new(),
                next: None,
                sub_groups,
            });
        }
    }

    hydrate_groups(c, &mut groups)?;
    Ok(GroupedPage {
        groups,
        truncated,
        cursor: head(c, store)?,
    })
}

fn hydrate_groups(c: &mut Conn<'_, '_>, groups: &mut [ItemGroup]) -> Result<()> {
    super::milestones::project_milestones(
        c,
        groups.iter_mut().flat_map(|g| {
            g.items
                .iter_mut()
                .chain(g.sub_groups.iter_mut().flat_map(|s| &mut s.items))
        }),
    )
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
    let boards = board_scope(c, query, member)?;
    let others = FilterQuery {
        filter: other_filters(&query.filter, property),
        ..query.clone()
    };

    let status_infos = if property.on_status() {
        fetch_status_infos(c, &boards, &others, member)?
    } else {
        Vec::new()
    };

    let (counted, truncated) = counted_groups(
        c,
        &others,
        &boards,
        member,
        property,
        &status_infos,
        MAX_QUERY_GROUPS,
    )?;
    let values: Vec<FacetValue> = counted
        .into_iter()
        .map(|((key, name), count)| FacetValue { key, name, count })
        .collect();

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
