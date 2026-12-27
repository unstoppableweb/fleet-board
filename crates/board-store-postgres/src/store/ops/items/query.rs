//! `query_items`: a resolved filter compiled to one PostgreSQL
//! statement, with keyset paging over the full key of each order.
//!
//! - Every value is a bound parameter: no value is written into the
//!   SQL text. A list is one array parameter (`= ANY($n::text[])`).
//! - Text keys compare as `COLLATE "C"` (bytewise, as SQLite
//!   `BINARY`). The title order folds ASCII case only, as SQLite
//!   `NOCASE` does: `lower` of a `"C"` text changes ASCII only.
//!   Title substring search compares against `title_fold`, which
//!   stores the Rust Unicode-lowercase form.
//! - A token holds the values of the last card's key. The `unified`
//!   order has no tag. Every other order starts its token with its
//!   own name, so a token of another order is `Invalid`.
//! - The caller's read transaction holds the statement. Its
//!   `statement_timeout` is the time budget of the page.

use std::collections::BTreeSet;

use board_core::{
    AgentId, BoardId, ItemCard, LabelId, Page, PageRequest, PageToken, PullRequestRef, RepoRef,
    StoreId,
    filter::{
        Direction, DueValue, FilterField, FilterOp, QueryOrder, ResolvedCondition, ResolvedTerm,
        ResolvedValues,
    },
};
use board_store::{FilterQuery, StoreError};
use postgres::types::ToSql;

use super::{Query, cards, relations};
use crate::store::{
    Conn, Result,
    db::{col, encode, enum_text, head, invalid},
};

/// The key of a card that has no wait on a selected agent. A card of a
/// filtered page always has one, so this orders no real row.
const NO_WAIT: &str = "COALESCE(wt.since,9223372036854775807)";

/// One column of an order's key.
#[derive(Debug, Clone, Copy)]
struct Key {
    /// What `ORDER BY` and the keyset compare, and what a row
    /// returns for the token.
    expr: &'static str,
    /// Descending.
    desc: bool,
    /// The token holds text (else an integer).
    text: bool,
}

const fn int_key(expr: &'static str, desc: bool) -> Key {
    Key {
        expr,
        desc,
        text: false,
    }
}

const fn text_key(expr: &'static str, desc: bool) -> Key {
    Key {
        expr,
        desc,
        text: true,
    }
}

const ITEM_ID: &str = r#"i.id COLLATE "C""#;
const STATUS_ID: &str = r#"s.id COLLATE "C""#;
const RANK: &str = r#"i.rank COLLATE "C""#;
const BOARD_SLUG: &str = r#"b.slug COLLATE "C""#;
const BOARD_ID: &str = r#"b.id COLLATE "C""#;
const TITLE: &str = r#"lower(i.title COLLATE "C")"#;
const DUE: &str = r#"COALESCE(i.due,'') COLLATE "C""#;
const COMPLETED_MISSING: &str = "CASE WHEN i.completed_at IS NULL THEN 1::int8 ELSE 0::int8 END";
const ESTIMATE_MISSING: &str = "CASE WHEN i.estimate IS NULL THEN 1::int8 ELSE 0::int8 END";
const DUE_MISSING: &str = "CASE WHEN i.due IS NULL THEN 1::int8 ELSE 0::int8 END";

/// A key of a number column, then the item id, both in one direction.
fn keyed(expr: &'static str, desc: bool) -> Vec<Key> {
    vec![int_key(expr, desc), text_key(ITEM_ID, desc)]
}

/// A key where a missing value comes last in both directions: the
/// missing flag (ascending), the value (in the direction), then the id.
fn nulls_last(missing: &'static str, value: Key) -> Vec<Key> {
    vec![
        int_key(missing, false),
        value,
        text_key(ITEM_ID, value.desc),
    ]
}

/// The key of an order, ending with the item id.
fn keys(order: QueryOrder) -> Vec<Key> {
    let desc = |direction: Direction| direction == Direction::Desc;
    match order {
        QueryOrder::Rank => vec![
            int_key("s.position", false),
            text_key(STATUS_ID, false),
            text_key(RANK, false),
            text_key(ITEM_ID, false),
        ],
        QueryOrder::Unified => vec![
            int_key("i.priority", true),
            text_key(BOARD_SLUG, false),
            text_key(BOARD_ID, false),
            int_key("s.position", false),
            text_key(STATUS_ID, false),
            text_key(RANK, false),
            text_key(ITEM_ID, false),
        ],
        QueryOrder::Priority(d) => keyed("i.priority", desc(d)),
        QueryOrder::Created(d) => keyed("i.created_at", desc(d)),
        QueryOrder::Updated(d) => keyed("i.updated_at", desc(d)),
        QueryOrder::StatusChanged(d) => keyed("i.status_changed_at", desc(d)),
        QueryOrder::Waiting(d) => keyed(NO_WAIT, desc(d)),
        QueryOrder::Title(d) => vec![text_key(TITLE, desc(d)), text_key(ITEM_ID, desc(d))],
        QueryOrder::Completed(d) => nulls_last(
            COMPLETED_MISSING,
            int_key("COALESCE(i.completed_at,0)", desc(d)),
        ),
        QueryOrder::Estimate(d) => {
            nulls_last(ESTIMATE_MISSING, int_key("COALESCE(i.estimate,0)", desc(d)))
        }
        QueryOrder::Due(d) => nulls_last(DUE_MISSING, text_key(DUE, desc(d))),
    }
}

/// One value of a token key.
#[derive(Debug)]
enum Bound {
    Int(i64),
    Text(String),
}

fn bind_value(sql: &mut Query, clause: &str, value: &Bound) {
    match value {
        Bound::Int(number) => sql.bind(clause, *number),
        Bound::Text(text) => sql.bind(clause, text.clone()),
    }
}

fn invalid_token() -> StoreError {
    StoreError::Invalid("page token does not belong to this query's order".into())
}

/// The key values of a page token, checked against the order's key.
fn after_values(page: &PageRequest, keys: &[Key], tag: Option<&str>) -> Result<Option<Vec<Bound>>> {
    let Some(token) = &page.after else {
        return Ok(None);
    };
    let values: Vec<serde_json::Value> =
        serde_json::from_str(&token.0).map_err(|_| invalid_token())?;
    let rest = match (tag, values.split_first()) {
        (None, _) => values.as_slice(),
        (Some(tag), Some((first, rest))) if first.as_str() == Some(tag) => rest,
        _ => return Err(invalid_token()),
    };
    if rest.len() != keys.len() {
        return Err(invalid_token());
    }
    let mut bound = Vec::with_capacity(keys.len());
    for (value, key) in rest.iter().zip(keys) {
        bound.push(match (value, key.text) {
            (serde_json::Value::String(text), true) => {
                if text.contains('\0') {
                    return Err(invalid_token());
                }
                Bound::Text(text.clone())
            }
            (serde_json::Value::Number(number), false) => {
                Bound::Int(number.as_i64().ok_or_else(invalid_token)?)
            }
            _ => return Err(invalid_token()),
        });
    }
    Ok(Some(bound))
}

/// The token of the page that follows `row`.
fn next_token(row: &postgres::Row, keys: &[Key], tag: Option<&str>) -> Result<PageToken> {
    let mut values: Vec<serde_json::Value> = tag.map(serde_json::Value::from).into_iter().collect();
    for (index, key) in keys.iter().enumerate() {
        // The card and the status category come first.
        let at = index + 2;
        values.push(if key.text {
            serde_json::Value::String(col::<String>(row, at)?)
        } else {
            serde_json::Value::from(col::<i64>(row, at)?)
        });
    }
    encode(&values).map(PageToken)
}

/// The keyset predicate "after `after` in the order of `keys`". Keys of
/// one direction are one row comparison (an index range). Keys of
/// mixed directions (`unified`, and the orders whose missing values
/// come last) are the same test, written key by key.
fn keyset(keys: &[Key], after: &[Bound], sql: &mut Query) {
    let uniform = keys
        .first()
        .is_some_and(|first| keys.iter().all(|key| key.desc == first.desc));
    if uniform {
        let desc = keys.first().is_some_and(|first| first.desc);
        let columns: Vec<&str> = keys.iter().map(|key| key.expr).collect();
        sql.push(&format!(
            "({}){}(",
            columns.join(","),
            if desc { "<" } else { ">" }
        ));
        for (index, value) in after.iter().enumerate() {
            bind_value(sql, if index == 0 { "?" } else { ",?" }, value);
        }
        sql.push(")");
        return;
    }
    sql.push("(");
    for (at, (key, value)) in keys.iter().zip(after).enumerate() {
        if at > 0 {
            sql.push(" OR ");
        }
        sql.push("(");
        for (earlier, equal) in keys.iter().zip(after).take(at) {
            bind_value(sql, &format!("{}=? AND ", earlier.expr), equal);
        }
        let op = if key.desc { "<" } else { ">" };
        bind_value(sql, &format!("{}{op}?", key.expr), value);
        sql.push(")");
    }
    sql.push(")");
}

/// What the compile needs besides the term.
#[derive(Debug, Clone, Copy)]
struct Ctx {
    /// The time `stale` counts back from.
    now: i64,
    /// The member who reads, for a hosted read.
    member: Option<AgentId>,
}

fn unsupported(condition: &ResolvedCondition) -> StoreError {
    StoreError::Invalid(format!(
        "filter: {:?} does not take {:?} with these values",
        condition.field, condition.op
    ))
}

/// Wraps `text` in `%...%` and escapes `\`, `%`, and `_` so LIKE treats
/// them as literals. Matches the GIN index on `title_fold`.
fn like_pattern(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 4);
    out.push('%');
    for ch in text.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn strings<T: ToString>(values: &[T]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

fn enum_texts<T: serde::Serialize>(values: &[T]) -> Result<Vec<String>> {
    values.iter().map(enum_text).collect()
}

/// A single-valued column (`cast` is the SQL type of its values).
/// `is` and `any_of` hold when the value is in the set. `is_not` and
/// `none_of` hold when it is not (an absent value is in no set).
/// `empty` and `not_empty` test presence. These are the rules of
/// `filter::eval`.
fn single<T>(
    column: &str,
    cast: &str,
    op: FilterOp,
    values: Vec<T>,
    condition: &ResolvedCondition,
    sql: &mut Query,
) -> Result<()>
where
    T: ToSql + Sync + Send + 'static,
{
    match op {
        FilterOp::Is | FilterOp::AnyOf | FilterOp::Prefix => {
            sql.bind(&format!("{column} = ANY(?::{cast}[])"), values);
        }
        FilterOp::IsNot | FilterOp::NoneOf => sql.bind(
            &format!("({column} IS NULL OR {column} <> ALL(?::{cast}[]))"),
            values,
        ),
        FilterOp::Empty => sql.push(&format!("{column} IS NULL")),
        FilterOp::NotEmpty => sql.push(&format!("{column} IS NOT NULL")),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// A child table of agents: its item column and its agent column.
#[derive(Debug, Clone, Copy)]
struct Link {
    table: &'static str,
    item: &'static str,
    agent: &'static str,
    /// Only the rows of an active wait.
    active: bool,
}

const SUBSCRIBERS: Link = Link {
    table: "item_subscribers",
    item: "item",
    agent: "agent",
    active: false,
};
const MENTIONS: Link = Link {
    table: "mentions",
    item: "item",
    agent: "agent",
    active: false,
};
const WAITS: Link = Link {
    table: "item_waits",
    item: "item_id",
    agent: "agent_id",
    active: true,
};

/// A set of agents in a child table.
///
/// - `is` and `any_of` hold when the item has any of the values.
/// - `is_not` and `none_of` hold when it has none of them.
/// - `empty` and `not_empty` test whether it has a row.
fn set(
    link: Link,
    op: FilterOp,
    values: Vec<String>,
    condition: &ResolvedCondition,
    sql: &mut Query,
) -> Result<()> {
    let Link {
        table,
        item,
        agent,
        active,
    } = link;
    let state = if active { " AND t.state='active'" } else { "" };
    let rows = format!("FROM @.{table} t WHERE t.{item}=i.id{state}");
    match op {
        FilterOp::Is | FilterOp::AnyOf => sql.bind(
            &format!("EXISTS(SELECT 1 {rows} AND t.{agent} = ANY(?::text[]))"),
            values,
        ),
        FilterOp::IsNot | FilterOp::NoneOf => sql.bind(
            &format!("NOT EXISTS(SELECT 1 {rows} AND t.{agent} = ANY(?::text[]))"),
            values,
        ),
        FilterOp::Empty => sql.push(&format!("NOT EXISTS(SELECT 1 {rows})")),
        FilterOp::NotEmpty => sql.push(&format!("EXISTS(SELECT 1 {rows})")),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// A true or false test of a card: the expression, or its negation.
fn flag(expression: &str, op: FilterOp, condition: &ResolvedCondition) -> Result<String> {
    match op {
        FilterOp::True => Ok(expression.to_owned()),
        FilterOp::False => Ok(format!("NOT ({expression})")),
        _ => Err(unsupported(condition)),
    }
}

fn time(column: &str, condition: &ResolvedCondition, sql: &mut Query) -> Result<()> {
    match (condition.op, &condition.values) {
        (FilterOp::Before, ResolvedValues::Times(times)) => {
            let bound = times.first().ok_or_else(|| unsupported(condition))?;
            sql.bind(&format!("{column}<?"), *bound);
        }
        (FilterOp::After, ResolvedValues::Times(times)) => {
            let bound = times.first().ok_or_else(|| unsupported(condition))?;
            sql.bind(&format!("{column}>?"), *bound);
        }
        (FilterOp::Empty, ResolvedValues::None) => sql.push(&format!("{column} IS NULL")),
        (FilterOp::NotEmpty, ResolvedValues::None) => {
            sql.push(&format!("{column} IS NOT NULL"));
        }
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// The first bound of an `at_least` or `at_most` test, as the operator.
fn bound_op(op: FilterOp) -> &'static str {
    if op == FilterOp::AtLeast { ">=" } else { "<=" }
}

/// `EXISTS` of a label of `ids` on the item.
fn has_label(sql: &mut Query, ids: Vec<String>) {
    sql.bind(
        "EXISTS(SELECT 1 FROM @.item_labels t WHERE t.item_id=i.id AND t.label_id = ANY(?::text[]))",
        ids,
    );
}

/// Pull request membership: each alternative is an owner, a
/// repository and (for a pull request) a number. `is` and `any_of`
/// hold when the item has any of them, `is_not` and `none_of` when it
/// has none.
fn pull_requests(
    alternatives: Vec<(String, String, Option<i64>)>,
    op: FilterOp,
    condition: &ResolvedCondition,
    sql: &mut Query,
) -> Result<()> {
    let negated = match op {
        FilterOp::Is | FilterOp::AnyOf => false,
        FilterOp::IsNot | FilterOp::NoneOf => true,
        _ => return Err(unsupported(condition)),
    };
    if alternatives.is_empty() {
        sql.push(if negated { "TRUE" } else { "FALSE" });
        return Ok(());
    }
    sql.push(if negated { "NOT " } else { "" });
    sql.push("EXISTS(SELECT 1 FROM @.item_pull_requests t WHERE t.item=i.id AND (");
    for (at, (owner, repo, number)) in alternatives.into_iter().enumerate() {
        if at > 0 {
            sql.push(" OR ");
        }
        sql.bind("(t.owner=?", owner);
        sql.bind(" AND t.repo=?", repo);
        if let Some(number) = number {
            sql.bind(" AND t.number=?", number);
        }
        sql.push(")");
    }
    sql.push("))");
    Ok(())
}

/// A due date test. A missing due date matches no value and no
/// comparison, but it is in every negation.
fn due(condition: &ResolvedCondition, dues: &[DueValue], sql: &mut Query) -> Result<()> {
    let op = condition.op;
    match op {
        FilterOp::AtLeast | FilterOp::AtMost => {
            let bound = dues
                .first()
                .and_then(|value| value.day())
                .ok_or_else(|| unsupported(condition))?;
            sql.bind(&format!("i.due{}?", bound_op(op)), bound.to_string());
        }
        FilterOp::Empty => sql.push("i.due IS NULL"),
        FilterOp::NotEmpty => sql.push("i.due IS NOT NULL"),
        FilterOp::Is | FilterOp::AnyOf | FilterOp::IsNot | FilterOp::NoneOf => {
            let negated = matches!(op, FilterOp::IsNot | FilterOp::NoneOf);
            if dues.is_empty() {
                sql.push(if negated { "TRUE" } else { "FALSE" });
                return Ok(());
            }
            // `NOT COALESCE(..., FALSE)`: an item with no due date is
            // in the negation (the OR is NULL for it, not false).
            sql.push(if negated { "NOT COALESCE((" } else { "(" });
            for (at, value) in dues.iter().enumerate() {
                if at > 0 {
                    sql.push(" OR ");
                }
                match value {
                    DueValue::Day { date } => sql.bind("i.due=?", date.to_string()),
                    DueValue::Overdue { today } => {
                        sql.bind("(i.due<?", today.to_string());
                        sql.push(" AND i.completed_at IS NULL)");
                    }
                    DueValue::Soon { from, to } => {
                        sql.bind("(i.due BETWEEN ?", from.to_string());
                        sql.bind(" AND ?", to.to_string());
                        sql.push(" AND i.completed_at IS NULL)");
                    }
                }
            }
            sql.push(if negated { "),FALSE)" } else { ")" });
        }
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// A label test over the slots of the condition: each slot is a set of
/// labels (a label, or a group and its members).
fn labels(condition: &ResolvedCondition, slots: &[Vec<LabelId>], sql: &mut Query) -> Result<()> {
    let union: BTreeSet<String> = slots.iter().flatten().map(ToString::to_string).collect();
    match condition.op {
        FilterOp::IncludesAny => has_label(sql, union.into_iter().collect()),
        FilterOp::IncludesNone => {
            sql.push("NOT ");
            has_label(sql, union.into_iter().collect());
        }
        FilterOp::IncludesAll => {
            if slots.is_empty() {
                sql.push("TRUE");
            }
            for (at, slot) in slots.iter().enumerate() {
                if at > 0 {
                    sql.push(" AND ");
                }
                has_label(sql, strings(slot));
            }
        }
        FilterOp::Empty => {
            sql.push("NOT EXISTS(SELECT 1 FROM @.item_labels t WHERE t.item_id=i.id)");
        }
        FilterOp::NotEmpty => {
            sql.push("EXISTS(SELECT 1 FROM @.item_labels t WHERE t.item_id=i.id)");
        }
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// One condition as one SQL expression (no leading `AND`).
fn condition_sql(condition: &ResolvedCondition, ctx: Ctx, sql: &mut Query) -> Result<()> {
    let Ctx { now, member } = ctx;
    let op = condition.op;
    match (condition.field, &condition.values) {
        (FilterField::Status, ResolvedValues::Statuses(ids)) => {
            single("i.status_id", "text", op, strings(ids), condition, sql)
        }
        (FilterField::StatusCategory, ResolvedValues::Categories(categories)) => single(
            "s.category",
            "text",
            op,
            enum_texts(categories)?,
            condition,
            sql,
        ),
        (FilterField::Board, ResolvedValues::Boards(ids)) => {
            single("i.board_id", "text", op, strings(ids), condition, sql)
        }
        (FilterField::Owner, ResolvedValues::Agents(ids)) => {
            single("i.owner", "text", op, strings(ids), condition, sql)
        }
        (FilterField::Creator, ResolvedValues::Agents(ids)) => {
            single("i.created_by", "text", op, strings(ids), condition, sql)
        }
        (FilterField::Owner | FilterField::Creator, ResolvedValues::None) => {
            let column = if condition.field == FilterField::Owner {
                "i.owner"
            } else {
                "i.created_by"
            };
            single(column, "text", op, Vec::<String>::new(), condition, sql)
        }
        (FilterField::WaitingOn, ResolvedValues::Agents(ids)) => {
            set(WAITS, op, strings(ids), condition, sql)
        }
        (FilterField::WaitingOn, ResolvedValues::None) => {
            set(WAITS, op, Vec::new(), condition, sql)
        }
        (FilterField::Subscriber, ResolvedValues::Agents(ids)) => {
            set(SUBSCRIBERS, op, strings(ids), condition, sql)
        }
        (FilterField::Subscriber, ResolvedValues::None) => {
            set(SUBSCRIBERS, op, Vec::new(), condition, sql)
        }
        (FilterField::Mentioned, ResolvedValues::Agents(ids)) => {
            set(MENTIONS, op, strings(ids), condition, sql)
        }
        (FilterField::Mentioned, ResolvedValues::None) => {
            set(MENTIONS, op, Vec::new(), condition, sql)
        }
        (FilterField::Favorite, ResolvedValues::Agents(ids)) if op == FilterOp::Is => {
            let [agent] = ids.as_slice() else {
                return Err(unsupported(condition));
            };
            // A member reads only their own favorites.
            if member.is_some_and(|reader| reader != *agent) {
                return Err(unsupported(condition));
            }
            sql.bind(
                "EXISTS(SELECT 1 FROM @.favorites f WHERE f.agent=? AND f.item=i.id)",
                agent.to_string(),
            );
            Ok(())
        }
        (FilterField::Project | FilterField::Parent, values) => {
            let column = if condition.field == FilterField::Project {
                "i.project_id"
            } else {
                "i.parent_id"
            };
            match values {
                ResolvedValues::Items(ids) => {
                    single(column, "text", op, strings(ids), condition, sql)
                }
                ResolvedValues::None => {
                    single(column, "text", op, Vec::<String>::new(), condition, sql)
                }
                _ => Err(unsupported(condition)),
            }
        }
        (FilterField::Priority, ResolvedValues::Priorities(levels)) => {
            let levels: Vec<i64> = levels.iter().map(|p| p.level()).collect();
            match op {
                FilterOp::AtLeast | FilterOp::AtMost => {
                    let bound = *levels.first().ok_or_else(|| unsupported(condition))?;
                    sql.bind(&format!("i.priority{}?", bound_op(op)), bound);
                    Ok(())
                }
                _ => single("i.priority", "int8", op, levels, condition, sql),
            }
        }
        // `priority:none` is the `none` level (never NULL).
        (FilterField::Priority, ResolvedValues::None) => {
            match op {
                FilterOp::Empty => sql.push("i.priority=0"),
                FilterOp::NotEmpty => sql.push("i.priority<>0"),
                _ => return Err(unsupported(condition)),
            }
            Ok(())
        }
        // An estimate: NULL is "not estimated". A NULL compares as
        // unknown, so `>=` and `<=` never match an unestimated item.
        (FilterField::Estimate, values) => {
            let points: Vec<i64> = match values {
                ResolvedValues::Estimates(points) => points.iter().map(|p| i64::from(*p)).collect(),
                ResolvedValues::None => Vec::new(),
                _ => return Err(unsupported(condition)),
            };
            match op {
                FilterOp::AtLeast | FilterOp::AtMost => {
                    let bound = *points.first().ok_or_else(|| unsupported(condition))?;
                    sql.bind(&format!("i.estimate{}?", bound_op(op)), bound);
                    Ok(())
                }
                _ => single("i.estimate", "int8", op, points, condition, sql),
            }
        }
        (FilterField::Due, values) => {
            let dues: &[DueValue] = match values {
                ResolvedValues::Dues(dues) => dues,
                ResolvedValues::None => &[],
                _ => return Err(unsupported(condition)),
            };
            due(condition, dues, sql)
        }
        (FilterField::Label, values) => {
            let slots: &[Vec<LabelId>] = match values {
                ResolvedValues::Labels(slots) => slots,
                ResolvedValues::None => &[],
                _ => return Err(unsupported(condition)),
            };
            labels(condition, slots, sql)
        }
        (FilterField::Blocked, ResolvedValues::None) => {
            // A member counts only the dependencies on boards they have
            // joined. Else the stored count of open dependencies.
            if let Some(member) = member {
                let blocked = flag(
                    "EXISTS(SELECT 1 FROM @.task_deps d JOIN @.items target ON target.id=d.depends_on \
                     JOIN @.statuses st ON st.id=target.status_id \
                     JOIN @.board_members grant_row ON grant_row.board_id=target.board_id \
                     AND grant_row.agent_id=? \
                     WHERE d.task=i.id AND st.category<>'done')",
                    op,
                    condition,
                )?;
                sql.bind(&blocked, member.to_string());
            } else {
                sql.push(&flag("i.open_deps>0", op, condition)?);
            }
            Ok(())
        }
        (FilterField::HasPr, ResolvedValues::None) => {
            sql.push(&flag(
                "EXISTS(SELECT 1 FROM @.item_pull_requests t WHERE t.item=i.id)",
                op,
                condition,
            )?);
            Ok(())
        }
        (FilterField::HasAttachments, ResolvedValues::None) => {
            sql.push(&flag("i.attachment_count>0", op, condition)?);
            Ok(())
        }
        (FilterField::HasSubtasks, ResolvedValues::None) => {
            sql.push(&flag("COALESCE(i.child_count,0)>0", op, condition)?);
            Ok(())
        }
        (FilterField::Pr, ResolvedValues::PullRequests(refs)) => {
            let mut alternatives = Vec::with_capacity(refs.len());
            for raw in refs {
                let pr = PullRequestRef::parse(raw).map_err(invalid)?;
                alternatives.push((
                    pr.owner().to_owned(),
                    pr.repo().to_owned(),
                    Some(i64::from(pr.number())),
                ));
            }
            pull_requests(alternatives, op, condition, sql)
        }
        (FilterField::Repo, ResolvedValues::Repos(repos)) => {
            let mut alternatives = Vec::with_capacity(repos.len());
            for raw in repos {
                let repo = RepoRef::parse(raw).map_err(invalid)?;
                alternatives.push((repo.owner().to_owned(), repo.repo().to_owned(), None));
            }
            pull_requests(alternatives, op, condition, sql)
        }
        (FilterField::Field, values) => {
            let key = condition
                .key
                .as_deref()
                .ok_or_else(|| unsupported(condition))?;
            if key.contains('\0') {
                return Err(StoreError::Invalid("field key contains NUL".into()));
            }
            let wanted: &[String] = match values {
                ResolvedValues::FieldValues(values) => values,
                ResolvedValues::None => &[],
                _ => return Err(unsupported(condition)),
            };
            let negated = match op {
                FilterOp::Is | FilterOp::AnyOf | FilterOp::NotEmpty => false,
                FilterOp::IsNot | FilterOp::NoneOf | FilterOp::Empty => true,
                _ => return Err(unsupported(condition)),
            };
            sql.push(if negated { "NOT " } else { "" });
            sql.bind(
                "EXISTS(SELECT 1 FROM @.item_fields t WHERE t.item=i.id AND t.key=?",
                key.to_owned(),
            );
            if matches!(
                op,
                FilterOp::Is | FilterOp::AnyOf | FilterOp::IsNot | FilterOp::NoneOf
            ) {
                if wanted.iter().any(|v| v.contains('\0')) {
                    return Err(StoreError::Invalid("field value contains NUL".into()));
                }
                sql.bind(" AND t.value = ANY(?::text[])", wanted.to_vec());
            }
            sql.push(")");
            Ok(())
        }
        (FilterField::Title, ResolvedValues::Text(texts)) if op == FilterOp::Contains => {
            let text = texts.first().ok_or_else(|| unsupported(condition))?;
            if text.contains('\0') {
                return Err(StoreError::Invalid("title filter contains NUL".into()));
            }
            // Validated here, so a bad criterion is `Invalid`, not a
            // SQL error.
            board_core::TitleQuery::parse(text).map_err(invalid)?;
            // LIKE with an escaped pattern lets pg_trgm's GIN index on
            // title_fold accelerate the search. The pattern is lowercased
            // by the Rust runtime to match how title_fold is stored.
            sql.bind(
                r"i.title_fold LIKE ? ESCAPE E'\\'",
                like_pattern(&text.to_lowercase()),
            );
            Ok(())
        }
        (FilterField::Created, _) => time("i.created_at", condition, sql),
        (FilterField::Updated, _) => time("i.updated_at", condition, sql),
        (FilterField::StatusChanged, _) => time("i.status_changed_at", condition, sql),
        (FilterField::Completed, _) => time("i.completed_at", condition, sql),
        (FilterField::Stale, ResolvedValues::Seconds(secs)) if op == FilterOp::LongerThan => {
            // The `stale_for_secs` rule: an owned item whose owner
            // activity is older than the cutoff.
            let span = i64::try_from(*secs)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000);
            sql.bind(
                "(i.owner IS NOT NULL AND i.owner_active_at IS NOT NULL AND i.owner_active_at<?)",
                now.saturating_sub(span),
            );
            Ok(())
        }
        (FilterField::OwnerState, ResolvedValues::OwnerStates(states)) => {
            let negated = match op {
                FilterOp::Is | FilterOp::AnyOf => false,
                FilterOp::IsNot | FilterOp::NoneOf => true,
                _ => return Err(unsupported(condition)),
            };
            sql.bind(
                &format!(
                    "{}EXISTS(SELECT 1 FROM @.agents a WHERE a.id=i.owner AND a.state = ANY(?::text[]))",
                    if negated { "NOT " } else { "" }
                ),
                enum_texts(states)?,
            );
            Ok(())
        }
        _ => Err(unsupported(condition)),
    }
}

/// Appends ` AND (term)` for each term of the filter.
fn terms(filter: &[ResolvedTerm], ctx: Ctx, sql: &mut Query) -> Result<()> {
    for term in filter {
        sql.push(" AND (");
        match term {
            ResolvedTerm::Condition(condition) => condition_sql(condition, ctx, sql)?,
            ResolvedTerm::Any { any } if any.is_empty() => sql.push("FALSE"),
            ResolvedTerm::Any { any } => {
                for (at, condition) in any.iter().enumerate() {
                    if at > 0 {
                        sql.push(" OR ");
                    }
                    sql.push("(");
                    condition_sql(condition, ctx, sql)?;
                    sql.push(")");
                }
            }
        }
        sql.push(")");
    }
    Ok(())
}

/// The first top-level term of a waiting-order filter that limits the
/// rows to waits on agents (the rule of `FilterQuery::validate`): a
/// `waiting:` condition with `is` or `any_of`, or an OR group of only
/// such conditions. Its agents, sorted and without duplicates.
fn waiting_agents(query: &FilterQuery) -> Option<Vec<String>> {
    let agents =
        |condition: &ResolvedCondition| match (condition.field, condition.op, &condition.values) {
            (
                FilterField::WaitingOn,
                FilterOp::Is | FilterOp::AnyOf,
                ResolvedValues::Agents(ids),
            ) if !ids.is_empty() => Some(strings(ids)),
            _ => None,
        };
    query.filter.all.iter().find_map(|term| {
        let mut values: Vec<String> = match term {
            ResolvedTerm::Condition(condition) => agents(condition)?,
            ResolvedTerm::Any { any } if !any.is_empty() => {
                let mut all = Vec::new();
                for condition in any {
                    all.extend(agents(condition)?);
                }
                all
            }
            ResolvedTerm::Any { .. } => return None,
        };
        values.sort();
        values.dedup();
        Some(values)
    })
}

/// The distinct boards of the scope, as ids. A board that does not
/// exist is `NotFound`. With a `member`, a board the member has not
/// joined is also `NotFound`.
fn scope(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    member: Option<AgentId>,
) -> Result<Vec<String>> {
    let boards: BTreeSet<BoardId> = query.boards.iter().copied().collect();
    let ids: Vec<String> = boards.iter().map(ToString::to_string).collect();
    if ids.is_empty() {
        return Ok(ids);
    }
    let (sql, params): (&str, &[&(dyn ToSql + Sync)]) = if let Some(ref m) = member {
        (
            "SELECT count(*) FROM @.boards b \
             JOIN @.board_members bm ON bm.board_id=b.id AND bm.agent_id=$2 \
             WHERE b.id = ANY($1::text[])",
            &[&ids, &m.to_string()],
        )
    } else {
        (
            "SELECT count(*) FROM @.boards WHERE id = ANY($1::text[])",
            &[&ids],
        )
    };
    let found: i64 = col(&c.row(sql, params)?, 0)?;
    if found != i64::try_from(ids.len()).map_err(invalid)? {
        return Err(StoreError::NotFound { what: "board" });
    }
    Ok(ids)
}

/// Exposes the board scope check for sibling modules.
pub(super) fn board_scope(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    member: Option<AgentId>,
) -> Result<Vec<String>> {
    scope(c, query, member)
}

/// Compiles one status-level condition (`status`, `status-category`, or
/// `board`) against `statuses s`.
fn status_condition_sql(condition: &ResolvedCondition, sql: &mut Query) -> Result<()> {
    match (condition.field, &condition.values) {
        (FilterField::Status, ResolvedValues::Statuses(ids)) => {
            single("s.id", "text", condition.op, strings(ids), condition, sql)
        }
        (FilterField::StatusCategory, ResolvedValues::Categories(categories)) => single(
            "s.category",
            "text",
            condition.op,
            enum_texts(categories)?,
            condition,
            sql,
        ),
        (FilterField::Board, ResolvedValues::Boards(ids)) => single(
            "s.board_id",
            "text",
            condition.op,
            strings(ids),
            condition,
            sql,
        ),
        _ => Err(unsupported(condition)),
    }
}

/// Appends status-level filter terms (`status`, `status-category`, `board`)
/// onto a query over `statuses s JOIN boards b`.
pub(super) fn apply_status_terms(filter: &[ResolvedTerm], sql: &mut Query) -> Result<()> {
    let on_status = |c: &ResolvedCondition| {
        matches!(
            c.field,
            FilterField::Status | FilterField::StatusCategory | FilterField::Board
        )
    };
    for term in filter {
        match term {
            ResolvedTerm::Condition(condition) if on_status(condition) => {
                sql.push(" AND (");
                status_condition_sql(condition, sql)?;
                sql.push(")");
            }
            ResolvedTerm::Any { any } if any.iter().all(on_status) => {
                sql.push(" AND (");
                if any.is_empty() {
                    sql.push("FALSE");
                } else {
                    for (at, condition) in any.iter().enumerate() {
                        if at > 0 {
                            sql.push(" OR ");
                        }
                        sql.push("(");
                        status_condition_sql(condition, sql)?;
                        sql.push(")");
                    }
                }
                sql.push(")");
            }
            _ => {}
        }
    }
    Ok(())
}

/// Exposes the filter terms compiler for sibling modules.
pub(super) fn apply_terms(
    filter: &[board_core::filter::ResolvedTerm],
    now: i64,
    member: Option<AgentId>,
    sql: &mut super::Query,
) -> Result<()> {
    terms(filter, Ctx { now, member }, sql)
}

/// Lists the cards a [`FilterQuery`] matches (`query_items`) in one
/// read transaction. With a `member`, the page reads only the boards
/// that the member has joined and redacts the links of its cards.
pub(in crate::store) fn query_items(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    query: &FilterQuery,
    page: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<ItemCard>> {
    query.validate(page)?;
    let boards = scope(c, query, member)?;
    let (mut items, next) = query_cards(c, query, &boards, page, member)?;
    super::milestones::project_milestones(c, &mut items)?;
    Ok(Page {
        items,
        next,
        cursor: head(c, store)?,
    })
}

/// Runs the card page query in an already-validated board scope without
/// re-checking `scope` or reading `head`. Used by `query_items` and
/// `groups::query_groups`.
pub(super) fn query_cards(
    c: &mut Conn<'_, '_>,
    query: &FilterQuery,
    boards: &[String],
    page: &PageRequest,
    member: Option<AgentId>,
) -> Result<(Vec<ItemCard>, Option<PageToken>)> {
    let keys = keys(query.order);
    let unified = query.order == QueryOrder::Unified;
    let tag = (!unified).then(|| query.order.to_string());
    let after = after_values(page, &keys, tag.as_deref())?;
    let limit = usize::try_from(page.limit).map_err(invalid)?;

    let mut sql = Query::new("SELECT i.card,s.category");
    for key in &keys {
        sql.push(",");
        sql.push(key.expr);
    }
    sql.push(" FROM @.items i JOIN @.statuses s ON s.id=i.status_id");
    if unified {
        sql.push(" JOIN @.boards b ON b.id=i.board_id");
    }
    if query.order.needs_waiting_on() {
        // The earliest active wait on one of the agents of the filter.
        let agents = waiting_agents(query)
            .ok_or_else(|| invalid("waiting order needs a waiting-on filter"))?;
        sql.bind(
            " LEFT JOIN LATERAL (SELECT min(w.since) AS since FROM @.item_waits w \
             WHERE w.item_id=i.id AND w.state='active' AND w.agent_id = ANY(?::text[])) wt ON TRUE",
            agents,
        );
    }
    sql.bind(" WHERE i.kind=?", enum_text(&query.kind)?);
    if !boards.is_empty() {
        sql.bind(" AND i.board_id = ANY(?::text[])", boards.to_vec());
    }
    if let Some(member) = member {
        sql.bind(
            " AND i.board_id IN (SELECT board_id FROM @.board_members WHERE agent_id=?)",
            member.to_string(),
        );
    }
    let ctx = Ctx {
        now: query.now.0,
        member,
    };
    terms(&query.filter.all, ctx, &mut sql)?;
    if let Some(after) = &after {
        sql.push(" AND ");
        keyset(&keys, after, &mut sql);
    }
    let order: Vec<String> = keys
        .iter()
        .map(|key| format!("{}{}", key.expr, if key.desc { " DESC" } else { "" }))
        .collect();
    sql.push(&format!(" ORDER BY {}", order.join(",")));
    sql.bind(" LIMIT ?", i64::try_from(limit + 1).map_err(invalid)?);

    let mut rows = sql.rows(c)?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let mut items = cards(&rows)?;
    let next = match rows.last() {
        Some(row) if more => Some(next_token(row, &keys, tag.as_deref())?),
        _ => None,
    };
    if let Some(member) = member {
        relations::redact(c, &mut items, member)?;
    }
    Ok((items, next))
}

#[cfg(test)]
mod tests {
    use super::like_pattern;

    #[test]
    fn like_pattern_escapes_metacharacters() {
        assert_eq!(like_pattern("\\"), "%\\\\%");
        assert_eq!(like_pattern("%"), "%\\%%");
        assert_eq!(like_pattern("_"), "%\\_%");
        assert_eq!(like_pattern("100%"), "%100\\%%");
        assert_eq!(like_pattern("a_b"), "%a\\_b%");
        assert_eq!(like_pattern("foo\\bar"), "%foo\\\\bar%");
    }

    #[test]
    fn like_pattern_preserves_non_ascii() {
        assert_eq!(like_pattern("Équipe"), "%Équipe%");
        assert_eq!(like_pattern("übersicht"), "%übersicht%");
    }
}
