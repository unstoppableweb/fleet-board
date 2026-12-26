//! `query_items`: a resolved filter compiled to SQL,
//! with keyset paging over each order's full key.
//!
//! - **The compile.** Each term becomes one SQL expression. Every value is a
//!   bound parameter: no value is ever written into the SQL text.
//! - **Rank and unified orders** walk *segments*, as `get_board_view` and
//!   the unified column always did. A segment is one status (for `unified`,
//!   one priority of one status), read in rank order from `items_column` or
//!   `items_status_priority`. The conditions on the status alone (`status`,
//!   `status-category`, `board`) select the segments, so a status that cannot
//!   match is never read. The other conditions filter the rows of each
//!   segment.
//! - **The other orders** are one statement: `ORDER BY key, id` with a
//!   keyset predicate after the token's key (`completed` reads two ranges).
//!   Migrations `0030` and `0031` index every key (see
//!   `docs/perf/query-items-plan.md`).
//! - **The small set.** A selective filter (for example a rare owner) has
//!   few matches, but the walk and the keyed range read every row that the
//!   filter rejects. So a page first counts the entries of the index of a
//!   filter condition. The count stops after a cap ([`small_set`]). At or
//!   below the cap, the page reads only those rows. It sorts them with the
//!   same key, the same keyset predicate and the same token. Above the cap,
//!   the page uses the walk or the keyed range.
//! - **The time budget** ([`crate::budget`]) stops a page that runs too long.
//! - **Tokens** hold values, not identities: a renamed board, a deleted
//!   status or a moved card still compares.

use std::cmp::{Ordering, Reverse};
use std::collections::BTreeSet;

use board_core::{
    BoardId, ItemCard, Page, PageRequest, PageToken, PullRequestRef, RepoRef, StoreId,
    filter::{
        Direction, FilterField, FilterOp, QueryOrder, ResolvedCondition, ResolvedTerm,
        ResolvedValues,
    },
};
use board_store::{CatalogQuery, FilterQuery, ScopeCatalog, StoreError};
use rusqlite::{Connection, OptionalExtension, types::Value};

use crate::{
    Result,
    budget::{Deadline, Step},
    db,
};

/// The SQL function that applies #27's title criterion
/// ([`board_core::TitleQuery::matches`]) in a `WHERE` clause.
const TITLE_FUNCTION: &str = "board_title_contains";

/// Most parameters one statement binds. A status name or a label resolves to
/// one id per board in scope. A large filter over many boards can grow past
/// what SQLite accepts, so such a filter is `Invalid`.
const MAX_BOUND_VALUES: usize = 16_000;

/// The priorities in the unified order: urgent first, unknown last.
const UNIFIED_LEVELS: [i64; 6] = [4, 3, 2, 1, 0, -1];

/// Registers the SQL functions `query_items` needs on a read connection.
pub(crate) fn register_functions(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;
    conn.create_scalar_function(
        TITLE_FUNCTION,
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            // The criterion is parsed once per statement (SQLite's auxiliary data).
            let query = ctx.get_or_create_aux(1, |raw| -> std::result::Result<_, BoxError> {
                Ok(board_core::TitleQuery::parse(raw.as_str()?)?)
            })?;
            let title = ctx
                .get_raw(0)
                .as_str()
                .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
            Ok(query.matches(title))
        },
    )
    .map_err(db::error)
}

/// Where the compiled SQL reads a condition's columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// An `items` row (aliased `items`).
    Item,
    /// A `statuses` row (aliased `s`), for the conditions on the status alone.
    Status,
}

/// What a compile needs besides the terms.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Compile {
    /// Where the columns are read.
    scope: Scope,
    /// The time `stale` counts back from.
    now: i64,
    /// The priority column as the compile writes it. When the order is not
    /// by priority, it is `+items.priority`: the unary `+` keeps a priority
    /// predicate (rarely selective) out of SQLite's index choice, so the
    /// page walks the order's index and stops at the limit, instead of
    /// sorting every card of the matching priorities.
    priority: &'static str,
    member: Option<board_core::AgentId>,
}

impl Compile {
    /// A compile for a count statement (`group::counts`).
    /// A count walks no order, so a priority predicate may seek: a count
    /// with `priority>=high` reads only those priorities of each status
    /// from `items_status_priority_owner_rank` or `items_status_priority`,
    /// not the whole status range.
    ///
    /// Only when every term is on the status or on the priority (#195
    /// R1-D01): another condition (a project, a parent, an owner, a label)
    /// can have a more selective index of its own, and a priority seek would
    /// take SQLite's choice away from it. Such a count keeps the unary `+`.
    pub(crate) fn for_counts(scope: Scope, query: &FilterQuery) -> Self {
        let on_priority = |condition: &ResolvedCondition| condition.field == FilterField::Priority;
        let status_or_priority = query.filter.all.iter().all(|term| {
            status_level(term)
                || match term {
                    ResolvedTerm::Condition(condition) => on_priority(condition),
                    ResolvedTerm::Any { any } => any.iter().all(on_priority),
                }
        });
        let base = Self::new(scope, query);
        if status_or_priority {
            Self {
                priority: "items.priority",
                ..base
            }
        } else {
            base
        }
    }

    pub(crate) fn new(scope: Scope, query: &FilterQuery) -> Self {
        let by_priority = matches!(query.order, QueryOrder::Priority(_));
        Self {
            scope,
            now: query.now.0,
            member: None,
            priority: if by_priority {
                "items.priority"
            } else {
                "+items.priority"
            },
        }
    }

    pub(crate) fn for_member(mut self, member: Option<board_core::AgentId>) -> Self {
        self.member = member;
        self
    }
}

/// SQL text and its bound values, built together so they stay in step.
#[derive(Debug, Default)]
pub(crate) struct Sql {
    pub(crate) text: String,
    pub(crate) values: Vec<Value>,
}

impl Sql {
    pub(crate) fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    fn bind(&mut self, value: impl Into<Value>) {
        self.values.push(value.into());
    }

    /// `(?,?,…)` with each value bound, or `None` when the list is empty.
    pub(crate) fn list<T: Into<Value>>(
        &mut self,
        values: impl IntoIterator<Item = T>,
    ) -> Option<String> {
        let mut text = String::from("(");
        for (index, value) in values.into_iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            text.push('?');
            self.bind(value);
        }
        text.push(')');
        (text.len() > 2).then_some(text)
    }
}

fn unsupported(condition: &ResolvedCondition) -> StoreError {
    StoreError::Invalid(format!(
        "filter: {:?} does not take {:?} with these values",
        condition.field, condition.op
    ))
}

/// Whether a term reads only the status (and so its board): such terms
/// select segments in the rank and unified orders.
pub(crate) fn status_level(term: &ResolvedTerm) -> bool {
    let on_status = |c: &ResolvedCondition| {
        matches!(
            c.field,
            FilterField::Status | FilterField::StatusCategory | FilterField::Board
        )
    };
    match term {
        ResolvedTerm::Condition(condition) => on_status(condition),
        ResolvedTerm::Any { any } => any.iter().all(on_status),
    }
}

/// Appends ` AND (term)` for each term that `keep` accepts.
pub(crate) fn compile_terms(
    terms: &[ResolvedTerm],
    compile: Compile,
    keep: impl Fn(&ResolvedTerm) -> bool,
    sql: &mut Sql,
) -> Result<()> {
    for term in terms.iter().filter(|term| keep(term)) {
        sql.push(" AND ");
        match term {
            ResolvedTerm::Condition(condition) => condition_sql(condition, compile, sql)?,
            ResolvedTerm::Any { any } => {
                sql.push("(");
                for (index, condition) in any.iter().enumerate() {
                    if index > 0 {
                        sql.push(" OR ");
                    }
                    condition_sql(condition, compile, sql)?;
                }
                sql.push(")");
            }
        }
    }
    Ok(())
}

/// A single-valued column: `is`/`any_of` hold when the value is in the set,
/// `is_not`/`none_of` when it is not (an absent value is in no set),
/// `empty`/`not_empty` test presence. The same rules as `filter::eval`.
fn single<T: Into<Value>>(
    column: &str,
    op: FilterOp,
    values: impl IntoIterator<Item = T>,
    condition: &ResolvedCondition,
    sql: &mut Sql,
) -> Result<()> {
    match op {
        FilterOp::Is | FilterOp::AnyOf | FilterOp::Prefix => match sql.list(values) {
            Some(list) => sql.push(&format!("{column} IN {list}")),
            None => sql.push("0"),
        },
        FilterOp::IsNot | FilterOp::NoneOf => match sql.list(values) {
            Some(list) => sql.push(&format!("({column} IS NULL OR {column} NOT IN {list})")),
            None => sql.push("1"),
        },
        FilterOp::Empty => sql.push(&format!("{column} IS NULL")),
        FilterOp::NotEmpty => sql.push(&format!("{column} IS NOT NULL")),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// A set in a child table (`table`, aliased `t`, joined on `t.{item}`).
///
/// - `is` and `any_of` hold when the item has any of the values.
/// - `is_not` and `none_of` hold when it has none of them.
/// - `empty` and `not_empty` test whether it has a row.
fn set<T: Into<Value>>(
    table: &str,
    item: &str,
    column: &str,
    op: FilterOp,
    values: impl IntoIterator<Item = T>,
    condition: &ResolvedCondition,
    sql: &mut Sql,
) -> Result<()> {
    let any_of = |list: Option<String>| match list {
        Some(list) => format!(
            "EXISTS(SELECT 1 FROM {table} t WHERE t.{item}=items.id AND t.{column} IN {list})"
        ),
        None => "0".to_owned(),
    };
    match op {
        FilterOp::Is | FilterOp::AnyOf => {
            let text = any_of(sql.list(values));
            sql.push(&text);
        }
        FilterOp::IsNot | FilterOp::NoneOf => {
            let text = any_of(sql.list(values));
            sql.push(&format!("NOT {text}"));
        }
        FilterOp::Empty => sql.push(&format!(
            "NOT EXISTS(SELECT 1 FROM {table} t WHERE t.{item}=items.id)"
        )),
        FilterOp::NotEmpty => sql.push(&format!(
            "EXISTS(SELECT 1 FROM {table} t WHERE t.{item}=items.id)"
        )),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

fn flag(
    expression: &str,
    op: FilterOp,
    condition: &ResolvedCondition,
    sql: &mut Sql,
) -> Result<()> {
    match op {
        FilterOp::True => sql.push(expression),
        FilterOp::False => sql.push(&format!("NOT ({expression})")),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

fn time(column: &str, condition: &ResolvedCondition, sql: &mut Sql) -> Result<()> {
    match (condition.op, &condition.values) {
        (FilterOp::Before, ResolvedValues::Times(times)) => {
            let bound = times.first().ok_or_else(|| unsupported(condition))?;
            sql.push(&format!("{column}<?"));
            sql.bind(*bound);
        }
        (FilterOp::After, ResolvedValues::Times(times)) => {
            let bound = times.first().ok_or_else(|| unsupported(condition))?;
            sql.push(&format!("{column}>?"));
            sql.bind(*bound);
        }
        (FilterOp::Empty, ResolvedValues::None) => sql.push(&format!("{column} IS NULL")),
        (FilterOp::NotEmpty, ResolvedValues::None) => sql.push(&format!("{column} IS NOT NULL")),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

fn strings<T: ToString>(values: &[T]) -> impl Iterator<Item = String> + '_ {
    values.iter().map(ToString::to_string)
}

fn enum_texts<T: serde::Serialize>(values: &[T]) -> Result<Vec<String>> {
    values.iter().map(db::enum_text).collect()
}

/// One condition as one SQL expression (no leading `AND`).
fn condition_sql(condition: &ResolvedCondition, compile: Compile, sql: &mut Sql) -> Result<()> {
    let Compile {
        scope,
        now,
        priority,
        member,
    } = compile;
    let op = condition.op;
    let none: [String; 0] = [];
    if scope == Scope::Status
        && !matches!(
            condition.field,
            FilterField::Status | FilterField::StatusCategory | FilterField::Board
        )
    {
        return Err(StoreError::Internal(
            "a status scope compiles only status conditions".into(),
        ));
    }
    match (condition.field, &condition.values) {
        (FilterField::Status, ResolvedValues::Statuses(ids)) => {
            let column = if scope == Scope::Status {
                "s.id"
            } else {
                "items.status_id"
            };
            single(column, op, strings(ids), condition, sql)
        }
        (FilterField::StatusCategory, ResolvedValues::Categories(categories)) => {
            let texts = enum_texts(categories)?;
            if scope == Scope::Status {
                return single("s.category", op, texts, condition, sql);
            }
            // The category is the status's: a small set of status ids.
            let negated = match op {
                FilterOp::Is | FilterOp::AnyOf => false,
                FilterOp::IsNot | FilterOp::NoneOf => true,
                _ => return Err(unsupported(condition)),
            };
            match sql.list(texts) {
                Some(list) => sql.push(&format!(
                    "items.status_id {}IN (SELECT id FROM statuses WHERE category IN {list})",
                    if negated { "NOT " } else { "" }
                )),
                None => sql.push(if negated { "1" } else { "0" }),
            }
            Ok(())
        }
        (FilterField::Board, ResolvedValues::Boards(ids)) => {
            let column = if scope == Scope::Status {
                "s.board_id"
            } else {
                "items.board_id"
            };
            single(column, op, strings(ids), condition, sql)
        }
        (FilterField::Owner, ResolvedValues::Agents(ids)) => {
            single("items.owner", op, strings(ids), condition, sql)
        }
        (FilterField::Creator, ResolvedValues::Agents(ids)) => {
            single("items.created_by", op, strings(ids), condition, sql)
        }
        (FilterField::WaitingOn, ResolvedValues::Agents(_) | ResolvedValues::None) => {
            let ids = match &condition.values {
                ResolvedValues::Agents(ids) => ids.as_slice(),
                _ => &[],
            };
            set(
                "(SELECT item_id,agent_id FROM item_waits WHERE state='active')",
                "item_id",
                "agent_id",
                op,
                strings(ids),
                condition,
                sql,
            )
        }
        (FilterField::Owner | FilterField::Creator, ResolvedValues::None) => {
            let column = match condition.field {
                FilterField::Owner => "items.owner",
                _ => "items.created_by",
            };
            single(column, op, none, condition, sql)
        }
        (FilterField::Subscriber, ResolvedValues::Agents(ids)) => set(
            "item_subscribers",
            "item",
            "agent",
            op,
            strings(ids),
            condition,
            sql,
        ),
        (FilterField::Mentioned, ResolvedValues::Agents(ids)) => set(
            "mentions",
            "item",
            "agent",
            op,
            strings(ids),
            condition,
            sql,
        ),
        (FilterField::Favorite, ResolvedValues::Agents(ids)) if op == FilterOp::Is => {
            let [agent] = ids.as_slice() else {
                return Err(unsupported(condition));
            };
            if member.is_some_and(|reader| reader != *agent) {
                return Err(unsupported(condition));
            }
            sql.push("EXISTS(SELECT 1 FROM favorites WHERE agent=? AND item=items.id)");
            sql.bind(agent.to_string());
            Ok(())
        }
        (FilterField::Subscriber, ResolvedValues::None) => set(
            "item_subscribers",
            "item",
            "agent",
            op,
            none,
            condition,
            sql,
        ),
        (FilterField::Mentioned, ResolvedValues::None) => {
            set("mentions", "item", "agent", op, none, condition, sql)
        }
        (FilterField::Project | FilterField::Parent, values) => {
            let column = if condition.field == FilterField::Project {
                "items.project_id"
            } else {
                "items.parent_id"
            };
            match values {
                ResolvedValues::Items(ids) => single(column, op, strings(ids), condition, sql),
                ResolvedValues::None => single(column, op, none, condition, sql),
                _ => Err(unsupported(condition)),
            }
        }
        (FilterField::Priority, ResolvedValues::Priorities(levels)) => {
            let levels: Vec<i64> = levels.iter().map(|p| p.level()).collect();
            match op {
                FilterOp::AtLeast | FilterOp::AtMost => {
                    let bound = levels.first().ok_or_else(|| unsupported(condition))?;
                    sql.push(&format!(
                        "{priority}{}?",
                        if op == FilterOp::AtLeast { ">=" } else { "<=" }
                    ));
                    sql.bind(*bound);
                    Ok(())
                }
                _ => single(priority, op, levels, condition, sql),
            }
        }
        // `priority:none` is the `none` level (the column is never NULL).
        (FilterField::Priority, ResolvedValues::None) => {
            match op {
                FilterOp::Empty => sql.push(&format!("{priority}=0")),
                FilterOp::NotEmpty => sql.push(&format!("{priority}<>0")),
                _ => return Err(unsupported(condition)),
            }
            Ok(())
        }
        // An estimate: NULL is "not estimated". A NULL compares as
        // unknown, so `>=` and `<=` never match an item with no estimate.
        (FilterField::Estimate, values) => {
            let points: Vec<i64> = match values {
                ResolvedValues::Estimates(points) => points.iter().map(|p| i64::from(*p)).collect(),
                ResolvedValues::None => Vec::new(),
                _ => return Err(unsupported(condition)),
            };
            match op {
                FilterOp::AtLeast | FilterOp::AtMost => {
                    let bound = points.first().ok_or_else(|| unsupported(condition))?;
                    sql.push(&format!(
                        "items.estimate{}?",
                        if op == FilterOp::AtLeast { ">=" } else { "<=" }
                    ));
                    sql.bind(*bound);
                    Ok(())
                }
                _ => single("items.estimate", op, points, condition, sql),
            }
        }
        // A due date: NULL is "no due date", and a NULL compares as
        // unknown, so no value and no comparison matches it. `overdue` and
        // `soon` also need no completion time (the item is not completed).
        (FilterField::Due, values) => {
            use board_core::filter::DueValue;
            let dues: &[DueValue] = match values {
                ResolvedValues::Dues(dues) => dues,
                ResolvedValues::None => &[],
                _ => return Err(unsupported(condition)),
            };
            match op {
                FilterOp::AtLeast | FilterOp::AtMost => {
                    let bound = dues
                        .first()
                        .and_then(|v| v.day())
                        .ok_or_else(|| unsupported(condition))?;
                    sql.push(&format!(
                        "items.due{}?",
                        if op == FilterOp::AtLeast { ">=" } else { "<=" }
                    ));
                    sql.bind(bound.to_string());
                }
                FilterOp::Empty => sql.push("items.due IS NULL"),
                FilterOp::NotEmpty => sql.push("items.due IS NOT NULL"),
                FilterOp::Is | FilterOp::AnyOf | FilterOp::IsNot | FilterOp::NoneOf => {
                    let negated = matches!(op, FilterOp::IsNot | FilterOp::NoneOf);
                    if dues.is_empty() {
                        sql.push(if negated { "1" } else { "0" });
                        return Ok(());
                    }
                    // `NOT COALESCE(..., 0)`: an item with no due date is in
                    // the negation (the OR is NULL for it, not false).
                    sql.push(if negated { "NOT COALESCE((" } else { "(" });
                    for (at, value) in dues.iter().enumerate() {
                        if at > 0 {
                            sql.push(" OR ");
                        }
                        match value {
                            DueValue::Day { date } => {
                                sql.push("items.due=?");
                                sql.bind(date.to_string());
                            }
                            DueValue::Overdue { today } => {
                                sql.push("(items.due<? AND items.completed_at IS NULL)");
                                sql.bind(today.to_string());
                            }
                            DueValue::Soon { from, to } => {
                                sql.push(
                                    "(items.due BETWEEN ? AND ? AND items.completed_at IS NULL)",
                                );
                                sql.bind(from.to_string());
                                sql.bind(to.to_string());
                            }
                        }
                    }
                    sql.push(if negated { "),0)" } else { ")" });
                }
                _ => return Err(unsupported(condition)),
            }
            Ok(())
        }
        (FilterField::Label, values) => {
            let slots: &[Vec<board_core::LabelId>] = match values {
                ResolvedValues::Labels(slots) => slots,
                ResolvedValues::None => &[],
                _ => return Err(unsupported(condition)),
            };
            let union: BTreeSet<String> = slots.iter().flatten().map(ToString::to_string).collect();
            let has = |sql: &mut Sql, ids: Vec<String>| match sql.list(ids) {
                Some(list) => format!(
                    "EXISTS(SELECT 1 FROM item_labels t WHERE t.item_id=items.id AND t.label_id IN {list})"
                ),
                None => "0".to_owned(),
            };
            match op {
                FilterOp::IncludesAny => {
                    let text = has(sql, union.into_iter().collect());
                    sql.push(&text);
                }
                FilterOp::IncludesNone => {
                    let text = has(sql, union.into_iter().collect());
                    sql.push(&format!("NOT {text}"));
                }
                FilterOp::IncludesAll => {
                    if slots.is_empty() {
                        sql.push("1");
                    }
                    for (index, slot) in slots.iter().enumerate() {
                        if index > 0 {
                            sql.push(" AND ");
                        }
                        let text = has(sql, slot.iter().map(ToString::to_string).collect());
                        sql.push(&text);
                    }
                }
                FilterOp::Empty => {
                    sql.push("NOT EXISTS(SELECT 1 FROM item_labels t WHERE t.item_id=items.id)");
                }
                FilterOp::NotEmpty => {
                    sql.push("EXISTS(SELECT 1 FROM item_labels t WHERE t.item_id=items.id)");
                }
                _ => return Err(unsupported(condition)),
            }
            Ok(())
        }
        (FilterField::Blocked, ResolvedValues::None) => {
            flag(blocked_expression(member), op, condition, sql)?;
            if let Some(member) = member {
                sql.bind(member.to_string());
            }
            Ok(())
        }
        (FilterField::HasPr, ResolvedValues::None) => flag(
            "EXISTS(SELECT 1 FROM item_pull_requests t WHERE t.item=items.id)",
            op,
            condition,
            sql,
        ),
        (FilterField::HasAttachments, ResolvedValues::None) => {
            flag("items.attachment_count>0", op, condition, sql)
        }
        (FilterField::HasSubtasks, ResolvedValues::None) => {
            flag("COALESCE(items.child_count,0)>0", op, condition, sql)
        }
        (FilterField::Pr, ResolvedValues::PullRequests(refs)) => {
            let mut matches = Vec::with_capacity(refs.len());
            for raw in refs {
                let pr = PullRequestRef::parse(raw).map_err(db::invalid)?;
                matches.push("(t.owner=? AND t.repo=? AND t.number=?)");
                sql.bind(pr.owner().to_owned());
                sql.bind(pr.repo().to_owned());
                sql.bind(i64::from(pr.number()));
            }
            pull_requests(&matches, op, condition, sql)
        }
        (FilterField::Repo, ResolvedValues::Repos(repos)) => {
            let mut matches = Vec::with_capacity(repos.len());
            for raw in repos {
                let repo = RepoRef::parse(raw).map_err(db::invalid)?;
                matches.push("(t.owner=? AND t.repo=?)");
                sql.bind(repo.owner().to_owned());
                sql.bind(repo.repo().to_owned());
            }
            pull_requests(&matches, op, condition, sql)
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
            sql.push("EXISTS(SELECT 1 FROM item_fields t WHERE t.item=items.id AND t.key=?");
            sql.bind(key.to_owned());
            if matches!(
                op,
                FilterOp::Is | FilterOp::AnyOf | FilterOp::IsNot | FilterOp::NoneOf
            ) {
                if wanted.iter().any(|v| v.contains('\0')) {
                    return Err(StoreError::Invalid("field value contains NUL".into()));
                }
                match sql.list(wanted.iter().cloned()) {
                    Some(list) => sql.push(&format!(" AND t.value IN {list}")),
                    None => sql.push(" AND 0"),
                }
            }
            sql.push(")");
            Ok(())
        }
        (FilterField::Title, ResolvedValues::Text(texts)) if op == FilterOp::Contains => {
            let text = texts.first().ok_or_else(|| unsupported(condition))?;
            // Validated here, so a bad criterion is `Invalid`, not a SQL error.
            board_core::TitleQuery::parse(text).map_err(db::invalid)?;
            sql.push(&format!("{TITLE_FUNCTION}(items.title,?)"));
            sql.bind(text.clone());
            Ok(())
        }
        (FilterField::Created, _) => time("items.created_at", condition, sql),
        (FilterField::Updated, _) => time("items.updated_at", condition, sql),
        (FilterField::StatusChanged, _) => time("items.status_changed_at", condition, sql),
        (FilterField::Completed, _) => time("items.completed_at", condition, sql),
        (FilterField::Stale, ResolvedValues::Seconds(secs)) if op == FilterOp::LongerThan => {
            // The existing `stale_for_secs` rule: an owned item whose owner
            // activity is older than the cutoff.
            let span = i64::try_from(*secs)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000);
            sql.push(
                "(items.owner IS NOT NULL AND items.owner_active_at IS NOT NULL AND items.owner_active_at<?)",
            );
            sql.bind(now.saturating_sub(span));
            Ok(())
        }
        (FilterField::OwnerState, ResolvedValues::OwnerStates(states)) => {
            let negated = match op {
                FilterOp::Is | FilterOp::AnyOf => false,
                FilterOp::IsNot | FilterOp::NoneOf => true,
                _ => return Err(unsupported(condition)),
            };
            match sql.list(enum_texts(states)?) {
                Some(list) => sql.push(&format!(
                    "{}EXISTS(SELECT 1 FROM agents a WHERE a.id=items.owner AND a.state IN {list})",
                    if negated { "NOT " } else { "" }
                )),
                None => sql.push(if negated { "1" } else { "0" }),
            }
            Ok(())
        }
        _ => Err(unsupported(condition)),
    }
}

/// Pull-request membership: `matches` are the bound alternatives.
fn pull_requests(
    matches: &[&str],
    op: FilterOp,
    condition: &ResolvedCondition,
    sql: &mut Sql,
) -> Result<()> {
    let exists = if matches.is_empty() {
        "0".to_owned()
    } else {
        format!(
            "EXISTS(SELECT 1 FROM item_pull_requests t WHERE t.item=items.id AND ({}))",
            matches.join(" OR ")
        )
    };
    match op {
        FilterOp::Is | FilterOp::AnyOf => sql.push(&exists),
        FilterOp::IsNot | FilterOp::NoneOf => sql.push(&format!("NOT {exists}")),
        _ => return Err(unsupported(condition)),
    }
    Ok(())
}

/// One column of a keyed order.
#[derive(Debug, Clone, Copy)]
struct KeyColumn {
    /// What `ORDER BY` and the keyset predicate compare.
    compare: &'static str,
    /// What the row returns for the token.
    select: &'static str,
    /// Descending.
    desc: bool,
    /// The token holds text (else an integer).
    text: bool,
    /// The first key of the order, compared with a collation. SQLite reads
    /// no index range for a row value with a collation. So the keyset also
    /// bounds this key alone (`k>=?`), and a later page seeks to its token.
    seek: bool,
}

const fn column(compare: &'static str, select: &'static str, desc: bool, text: bool) -> KeyColumn {
    KeyColumn {
        compare,
        select,
        desc,
        text,
        seek: false,
    }
}

/// The key of a keyed order, ending with the item id.
fn key_columns(order: QueryOrder, driver: Option<&Driver>) -> Option<Vec<KeyColumn>> {
    let (main, direction) = match order {
        QueryOrder::Rank | QueryOrder::Unified => return None,
        QueryOrder::Priority(d) => ("items.priority", d),
        QueryOrder::Created(d) => ("items.created_at", d),
        QueryOrder::Updated(d) => ("items.updated_at", d),
        QueryOrder::StatusChanged(d) => ("items.status_changed_at", d),
        QueryOrder::Title(d) => ("items.title", d),
        QueryOrder::Completed(d) => ("items.completed_at", d),
        QueryOrder::Estimate(d) => ("items.estimate", d),
        QueryOrder::Due(d) => ("items.due", d),
        QueryOrder::Waiting(d) => match driver {
            Some(Driver::Merge { .. }) => {
                let desc = d == Direction::Desc;
                return Some(vec![
                    column("w.since", "w.since", desc, false),
                    column("w.item_id", "w.item_id", desc, true),
                ]);
            }
            Some(Driver::Waits(_)) => ("small.wait_since", d),
            _ => return None,
        },
    };
    let desc = direction == Direction::Desc;
    let id = column("items.id", "items.id", desc, true);
    Some(match order {
        QueryOrder::Title(_) => vec![
            KeyColumn {
                seek: true,
                ..column("items.title COLLATE NOCASE", "items.title", desc, true)
            },
            id,
        ],
        // Not complete (not estimated) comes last in both directions. The
        // token holds these three values. The page reads two index ranges
        // ([`nulls_last`]).
        QueryOrder::Completed(_) | QueryOrder::Estimate(_) | QueryOrder::Due(_) => {
            let (missing, value) = match order {
                QueryOrder::Completed(_) => (
                    "(items.completed_at IS NULL)",
                    "COALESCE(items.completed_at,0)",
                ),
                // The due date is text: an empty text keeps one type in the token.
                QueryOrder::Due(_) => ("(items.due IS NULL)", "COALESCE(items.due,'')"),
                _ => ("(items.estimate IS NULL)", "COALESCE(items.estimate,0)"),
            };
            // The due date is text (`YYYY-MM-DD`), so its token value is too.
            let text = matches!(order, QueryOrder::Due(_));
            vec![
                column(missing, missing, false, false),
                column(value, value, desc, text),
                id,
            ]
        }
        _ => vec![column(main, main, desc, false), id],
    })
}

fn invalid_token() -> StoreError {
    StoreError::Invalid("page token does not belong to this query's order".into())
}

/// Decodes a page token as a JSON array.
fn token_values(page: &PageRequest) -> Result<Option<Vec<serde_json::Value>>> {
    page.after
        .as_ref()
        .map(|token| serde_json::from_str(&token.0).map_err(|_| invalid_token()))
        .transpose()
}

fn encode(values: &[serde_json::Value]) -> Result<PageToken> {
    db::encode(&values).map(PageToken)
}

/// A page's cards and next token. The caller adds the cursor.
pub(crate) type CardPage = (Vec<ItemCard>, Option<PageToken>);

/// Lists the cards a [`FilterQuery`] matches (`query_items`). The page
/// stops with `QueryBudget` at `deadline` (see [`crate::budget`]). A filter
/// condition with an index that matches `small_set_cap` entries or fewer
/// selects the page's rows ([`small_set`]).
pub(crate) fn query_items(
    conn: &Connection,
    timeline: StoreId,
    query: &FilterQuery,
    page: &PageRequest,
    deadline: &Deadline,
    small_set_cap: usize,
    member: Option<board_core::AgentId>,
) -> Result<Page<ItemCard>> {
    query.validate(page)?;
    let boards = scope(conn, query, member)?;
    let (items, next) = cards(conn, query, &boards, page, deadline, small_set_cap)?;
    Ok(Page {
        items,
        next,
        cursor: db::head(conn, timeline)?,
    })
}

#[derive(Debug)]
pub(crate) struct BoardScope {
    boards: BTreeSet<BoardId>,
    pub(crate) member: Option<board_core::AgentId>,
}

pub(crate) fn blocked_expression(member: Option<board_core::AgentId>) -> &'static str {
    if member.is_some() {
        "EXISTS(SELECT 1 FROM task_deps d JOIN items target ON target.id=d.depends_on
         JOIN statuses status ON status.id=target.status_id
         JOIN board_members grant_row ON grant_row.board_id=target.board_id AND grant_row.agent_id=?
         WHERE d.task=items.id AND status.category!='done')"
    } else {
        "items.open_deps>0"
    }
}

/// The explicit board list and a separate membership restriction.
pub(crate) fn scope(
    conn: &Connection,
    query: &FilterQuery,
    member: Option<board_core::AgentId>,
) -> Result<BoardScope> {
    let boards: BTreeSet<BoardId> = query.boards.iter().copied().collect();
    // Only the existence (and membership when scoped) of each board.
    // The page decodes no board record.
    if let Some(member) = member {
        let mut exists = conn
            .prepare_cached(
                "SELECT 1 FROM boards b \
                 JOIN board_members bm ON bm.board_id=b.id AND bm.agent_id=?2 \
                 WHERE b.id=?1",
            )
            .map_err(db::error)?;
        let member_s = member.to_string();
        for board in &boards {
            if !exists
                .exists(rusqlite::params![board.to_string(), &member_s])
                .map_err(db::error)?
            {
                return Err(StoreError::NotFound { what: "board" });
            }
        }
    } else {
        let mut exists = conn
            .prepare_cached("SELECT 1 FROM boards WHERE id=?")
            .map_err(db::error)?;
        for board in &boards {
            if !exists.exists([board.to_string()]).map_err(db::error)? {
                return Err(StoreError::NotFound { what: "board" });
            }
        }
    }
    Ok(BoardScope { boards, member })
}

/// One page of the cards a query matches, after `page.after`, with no
/// validation (the caller validated the request). The page stops with
/// `QueryBudget` at `deadline`. A filter condition with an index that
/// matches `small_set_cap` entries or fewer selects the page's rows
/// ([`small_set`]).
pub(crate) fn cards(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
    page: &PageRequest,
    deadline: &Deadline,
    small_set_cap: usize,
) -> Result<CardPage> {
    let driver = page_driver(conn, query, small_set_cap, deadline)?;
    let (mut items, next) = match (key_columns(query.order, driver.as_ref()), &driver) {
        (Some(keys), _) => keyed(conn, query, boards, &keys, page, deadline, driver.as_ref()),
        (None, Some(driver)) => small_segments(conn, query, boards, page, deadline, driver),
        (None, None) => segments(conn, query, boards, page, deadline),
    }?;
    crate::milestones::project_milestones(conn, &mut items)?;
    if let Some(member) = boards.member {
        crate::queries::redact_card_links(conn, &mut items, member)?;
        deadline.check(Step::Segment, conn)?;
    }
    Ok((items, next))
}

/// Waiting order uses a small set or seeks in `item_waits_active_agent_since`
/// for each recipient of the first qualifying term.
fn page_driver(
    conn: &Connection,
    query: &FilterQuery,
    small_set_cap: usize,
    deadline: &Deadline,
) -> Result<Option<Driver>> {
    if let Some(driver) = small_set(conn, query, small_set_cap, deadline)? {
        return Ok(Some(driver));
    }
    Ok(above_cap_driver(query))
}

fn above_cap_driver(query: &FilterQuery) -> Option<Driver> {
    if !query.order.needs_waiting_on() {
        return None;
    }
    Driver::merge(query)
}

pub(crate) fn check_bound(sql: &Sql) -> Result<()> {
    if sql.values.len() > MAX_BOUND_VALUES {
        return Err(StoreError::Invalid(
            "filter: too many values once names are resolved over the scope; narrow the boards or the filter".into(),
        ));
    }
    Ok(())
}

fn scope_sql(column: &str, scope: &BoardScope, sql: &mut Sql) {
    if let Some(list) = sql.list(scope.boards.iter().map(ToString::to_string)) {
        sql.push(&format!(" AND {column} IN {list}"));
    }
    if let Some(member) = scope.member {
        sql.push(&format!(
            " AND {column} IN (SELECT board_id FROM board_members WHERE agent_id=?)"
        ));
        sql.bind(member.to_string());
    }
}

/// A keyed order: `ORDER BY key, id`, after the token's key. One statement,
/// except for `completed` and `estimate` (two, see [`nulls_last`]). With a `driver`, each
/// statement reads only the rows of the small set: the key, the keyset
/// predicate and the token do not change.
fn keyed(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
    keys: &[KeyColumn],
    page: &PageRequest,
    deadline: &Deadline,
    driver: Option<&Driver>,
) -> Result<CardPage> {
    let tag = query.order.to_string();
    let after = match token_values(page)? {
        None => None,
        Some(values) => {
            let (first, rest) = values.split_first().ok_or_else(invalid_token)?;
            if first.as_str() != Some(tag.as_str()) || rest.len() != keys.len() {
                return Err(invalid_token());
            }
            let mut bound = Vec::with_capacity(keys.len());
            for (value, key) in rest.iter().zip(keys) {
                bound.push(match (value, key.text) {
                    (serde_json::Value::String(text), true) => Value::Text(text.clone()),
                    (serde_json::Value::Number(n), false) => {
                        Value::Integer(n.as_i64().ok_or_else(invalid_token)?)
                    }
                    _ => return Err(invalid_token()),
                });
            }
            Some(bound)
        }
    };
    let limit = usize::try_from(page.limit).map_err(db::invalid)?;
    let range = Range {
        conn,
        query,
        boards,
        select: keys,
        deadline,
        driver,
        skip: implied_term(query, driver),
    };
    let rows = match query.order {
        QueryOrder::Completed(direction) => nulls_last(
            &range,
            "items.completed_at",
            direction == Direction::Desc,
            after.as_deref(),
            limit + 1,
        )?,
        QueryOrder::Estimate(direction) => nulls_last(
            &range,
            "items.estimate",
            direction == Direction::Desc,
            after.as_deref(),
            limit + 1,
        )?,
        QueryOrder::Due(direction) => nulls_last(
            &range,
            "items.due",
            direction == Direction::Desc,
            after.as_deref(),
            limit + 1,
        )?,
        _ => range.read(Step::Keyed, "", keys, after, limit + 1)?,
    };
    let more = rows.len() > limit;
    let mut items = Vec::with_capacity(limit);
    let mut last_key = None;
    for (card, category, key) in rows.into_iter().take(limit) {
        items.push(card_with_category(&card, category)?);
        last_key = Some(key);
    }
    let next = match last_key {
        Some(key) if more => {
            let mut values = vec![serde_json::Value::String(tag)];
            for value in key {
                values.push(match value {
                    Value::Integer(n) => serde_json::Value::from(n),
                    Value::Text(text) => serde_json::Value::String(text),
                    _ => return Err(StoreError::Internal("unexpected sort key type".into())),
                });
            }
            Some(encode(&values)?)
        }
        _ => None,
    };
    Ok((items, next))
}

/// A row of a keyed order: the card, its status category and its token key.
type KeyedRow = (String, String, Vec<Value>);

/// What every range of a keyed page shares: the scope, the filter, the
/// columns each row returns for the token, the page's deadline and the
/// small set, if the page has one.
struct Range<'a> {
    conn: &'a Connection,
    query: &'a FilterQuery,
    boards: &'a BoardScope,
    select: &'a [KeyColumn],
    deadline: &'a Deadline,
    driver: Option<&'a Driver>,
    /// A top-level term that the driver holds, left out of the statement
    /// ([`implied_term`]).
    skip: Option<usize>,
}

impl Range<'_> {
    /// Reads at most `want` rows that match the filter and `predicate`, in
    /// the order of `order`, after `after` (values of `order`). The range
    /// first checks the deadline at `step` ([`Step::SmallSet`] for a small
    /// set).
    fn read(
        &self,
        step: Step,
        predicate: &str,
        order: &[KeyColumn],
        after: Option<Vec<Value>>,
        want: usize,
    ) -> Result<Vec<KeyedRow>> {
        let step = match self.driver {
            Some(Driver::Merge { .. }) | None => step,
            Some(_) => Step::SmallSet,
        };
        if let Some(Driver::Merge { agents }) = self.driver {
            // Each read is merged into the page at once, so the page keeps
            // at most `want` rows plus one read's `want`, never all reads.
            let mut rows = Vec::new();
            for agent in agents {
                let sql = self.statement(predicate, order, after.clone(), want, Some(agent))?;
                rows = merge(rows, self.rows(step, &sql)?, order, want);
            }
            return Ok(rows);
        }
        let sql = self.statement(predicate, order, after, want, None)?;
        self.rows(step, &sql)
    }

    /// The rows of one statement of [`Range::read`], after a deadline check
    /// at `step`.
    fn rows(&self, step: Step, sql: &Sql) -> Result<Vec<KeyedRow>> {
        self.deadline.check(step, self.conn)?;
        let mut statement = self.conn.prepare_cached(&sql.text).map_err(db::error)?;
        let width = self.select.len();
        let rows = statement
            .query_map(rusqlite::params_from_iter(sql.values.iter()), |row| {
                let card: String = row.get(0)?;
                let category: String = row.get(1)?;
                let mut key = Vec::with_capacity(width);
                for index in 0..width {
                    key.push(row.get::<_, Value>(index + 2)?);
                }
                Ok((card, category, key))
            })
            .map_err(db::error)?;
        rows.map(|row| row.map_err(db::error)).collect()
    }

    /// The statement of [`Range::read`]: the rows that match the filter and
    /// `predicate`, in the order of `order`, after `after`, at most `want`.
    /// With a driver, it reads only the driver's rows. With `agent` (one
    /// read of [`Driver::Merge`]), only the waits on that agent.
    fn statement(
        &self,
        predicate: &str,
        order: &[KeyColumn],
        after: Option<Vec<Value>>,
        want: usize,
        agent: Option<&str>,
    ) -> Result<Sql> {
        let mut sql = Sql::default();
        sql.push("SELECT items.card,(SELECT category FROM statuses WHERE id=items.status_id)");
        for key in self.select {
            sql.push(",");
            sql.push(key.select);
        }
        match self.driver {
            None => sql.push(" FROM items"),
            Some(driver) => driver.from(&mut sql),
        }
        let skipped = self.skip.map(|index| &self.query.filter.all[index]);
        sql.push(" WHERE items.kind=?");
        sql.bind(db::enum_text(&self.query.kind)?);
        scope_sql("items.board_id", self.boards, &mut sql);
        compile_terms(
            &self.query.filter.all,
            Compile::new(Scope::Item, self.query).for_member(self.boards.member),
            |term| skipped.is_none_or(|skip| !std::ptr::eq(skip, term)),
            &mut sql,
        )?;
        if let Some(agent) = agent {
            sql.push(" AND w.state='active' AND w.agent_id=?");
            sql.bind(agent.to_owned());
            if let Some(Driver::Merge { agents }) = self.driver
                && let Some(others) = sql.list(
                    agents
                        .iter()
                        .filter(|other| other.as_str() != agent)
                        .cloned(),
                )
            {
                sql.push(&format!(
                    " AND NOT EXISTS(SELECT 1 FROM item_waits earlier INDEXED BY item_waits_active_item \
                     WHERE earlier.item_id=w.item_id AND earlier.state='active' AND earlier.agent_id IN {others} \
                     AND (earlier.since,earlier.wait_id)<(w.since,w.wait_id))"
                ));
            }
        }
        sql.push(predicate);
        if let Some(after) = after {
            sql.push(" AND ");
            keyset(order, after, &mut sql);
        }
        sql.push(" ORDER BY ");
        let columns: Vec<String> = order
            .iter()
            .map(|key| format!("{}{}", key.compare, if key.desc { " DESC" } else { "" }))
            .collect();
        sql.push(&columns.join(","));
        sql.push(" LIMIT ?");
        sql.bind(i64::try_from(want).map_err(db::invalid)?);
        check_bound(&sql)?;
        Ok(sql)
    }
}

/// The query plan (`EXPLAIN QUERY PLAN` detail lines) of the first statement
/// of a keyed `query_items` page, through the page's own driver choice
/// ([`page_driver`]) with a small-set cap of `small_set_cap`. With `after`
/// (values of the order's key), the statement continues after that token,
/// as a later page does. For tests (`test-support`): a plan check asserts
/// the access path of a page shape.
#[cfg(feature = "test-support")]
pub(crate) fn keyed_page_plan(
    conn: &Connection,
    query: &FilterQuery,
    small_set_cap: usize,
    after: Option<Vec<Value>>,
) -> Result<Vec<String>> {
    let boards = BoardScope {
        boards: query.boards.iter().copied().collect(),
        member: None,
    };
    let deadline = Deadline::start(std::time::Duration::from_secs(60), None);
    let driver = page_driver(conn, query, small_set_cap, &deadline)?;
    let keys = key_columns(query.order, driver.as_ref())
        .ok_or_else(|| StoreError::Invalid("a keyed order is needed".into()))?;
    let range = Range {
        conn,
        query,
        boards: &boards,
        select: &keys,
        deadline: &deadline,
        driver: driver.as_ref(),
        skip: implied_term(query, driver.as_ref()),
    };
    let agent = match driver.as_ref() {
        Some(Driver::Merge { agents }) => agents.first().map(String::as_str),
        _ => None,
    };
    let sql = range.statement("", &keys, after, 51, agent)?;
    let mut statement = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", sql.text))
        .map_err(db::error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(sql.values), |row| {
            row.get::<_, String>(3)
        })
        .map_err(db::error)?;
    rows.map(|row| row.map_err(db::error)).collect()
}

/// The first `want` rows of two runs of a [`Driver::Merge`] page, both in
/// the order of `order`: the page so far and one agent's read. The reads
/// are disjoint (only the first selected wait contributes), so merging each read into the
/// page in turn gives the page. Each step keeps at most `want` rows and does
/// no sort. The keys of the waiting order are an integer and the id (text),
/// which SQLite compares as Rust does.
fn merge(
    page: Vec<KeyedRow>,
    read: Vec<KeyedRow>,
    order: &[KeyColumn],
    want: usize,
) -> Vec<KeyedRow> {
    let mut merged = Vec::with_capacity(want.min(page.len() + read.len()));
    let mut page = page.into_iter().peekable();
    let mut read = read.into_iter().peekable();
    while merged.len() < want {
        let from_page = match (page.peek(), read.peek()) {
            (Some((_, _, a)), Some((_, _, b))) => key_order(a, b, order).is_le(),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        merged.extend(if from_page { page.next() } else { read.next() });
    }
    merged
}

/// The order of two token keys under `order` (each column's direction).
fn key_order(a: &[Value], b: &[Value], order: &[KeyColumn]) -> std::cmp::Ordering {
    order
        .iter()
        .zip(a.iter().zip(b))
        .map(|(key, (a, b))| {
            let ordering = compare_values(a, b);
            if key.desc {
                ordering.reverse()
            } else {
                ordering
            }
        })
        .find(|ordering| ordering.is_ne())
        .unwrap_or(std::cmp::Ordering::Equal)
}

/// SQLite's order of two values of a sort key: NULL, then numbers, then
/// text (binary), then blobs. The merge reads integer and text keys only;
/// it does not compare an integer with a real.
fn compare_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    fn class(value: &Value) -> u8 {
        match value {
            Value::Null => 0,
            Value::Integer(_) | Value::Real(_) => 1,
            Value::Text(_) => 2,
            Value::Blob(_) => 3,
        }
    }
    match (a, b) {
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Real(a), Value::Real(b)) => a.total_cmp(b),
        (Value::Text(a), Value::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
        (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
        _ => class(a).cmp(&class(b)),
    }
}

/// The `completed` and `estimate` orders (a nullable `main` column, its
/// missing values last in both directions) read two ranges of their index
/// (`items_kind_completed` or `items_kind_estimate`: `kind, main, id`), or of
/// the board-scoped one for one board:
///
/// 1. The cards with a value, by `(main, id)` in the order's direction.
/// 2. Then the cards with no value, by `id` in the order's direction.
///
/// So each page seeks to its token. One mixed-direction key (missing last
/// in both directions) has no index range. The token keeps the three values
/// of the key: `[missing, main or 0, id]`. The deadline steps are
/// [`Step::CompletedDone`] and [`Step::CompletedOpen`] for both orders.
fn nulls_last(
    range: &Range<'_>,
    main: &'static str,
    desc: bool,
    after: Option<&[Value]>,
    want: usize,
) -> Result<Vec<KeyedRow>> {
    let id = column("items.id", "items.id", desc, true);
    // The due date is text; the other orders here are integers.
    let set = [column(main, main, desc, main == "items.due"), id];
    // Where the token is: before both ranges, in the first one (at
    // `(value, id)`) or in the second one (at `id`).
    let (after_set, after_unset) = match after {
        None => (Some(None), None),
        Some([Value::Integer(0), at, item]) => (Some(Some(vec![at.clone(), item.clone()])), None),
        Some([Value::Integer(1), _, item]) => (None, Some(vec![item.clone()])),
        Some(_) => return Err(invalid_token()),
    };
    // With a token, the row value `(value, id)` is never true for a NULL
    // value. Without `IS NOT NULL`, SQLite then picks the board-scoped index
    // for one board.
    let mut rows = match after_set {
        Some(None) => range.read(
            Step::CompletedDone,
            &format!(" AND {main} IS NOT NULL"),
            &set,
            None,
            want,
        )?,
        Some(after) => range.read(Step::CompletedDone, "", &set, after, want)?,
        None => Vec::new(),
    };
    if rows.len() < want {
        rows.extend(range.read(
            Step::CompletedOpen,
            &format!(" AND {main} IS NULL"),
            &[id],
            after_unset,
            want - rows.len(),
        )?);
    }
    Ok(rows)
}

/// The keyset predicate "after `after` in the order of `keys`": one
/// row-value comparison, an index range. Every key of a range has one
/// direction (`completed` and `estimate` read two ranges for that reason).
fn keyset(keys: &[KeyColumn], after: Vec<Value>, sql: &mut Sql) {
    let desc = keys.first().is_some_and(|key| key.desc);
    debug_assert!(
        keys.iter().all(|key| key.desc == desc),
        "one row-value comparison needs one direction for every key"
    );
    if let (Some(first), Some(value)) = (keys.first(), after.first())
        && first.seek
    {
        sql.push(&format!(
            "{}{}? AND ",
            first.compare,
            if desc { "<=" } else { ">=" }
        ));
        sql.bind(value.clone());
    }
    let columns: Vec<&str> = keys.iter().map(|key| key.compare).collect();
    let marks = vec!["?"; keys.len()].join(",");
    let op = if desc { "<" } else { ">" };
    sql.push(&format!("({}){op}({marks})", columns.join(",")));
    sql.values.extend(after);
}

fn card_with_category(card: &str, category: String) -> Result<ItemCard> {
    let mut card: ItemCard = db::decode(card)?;
    card.status_category =
        Some(serde_json::from_value(serde_json::Value::String(category)).map_err(db::json_error)?);
    Ok(card)
}

/// A status a segment walk reads, with the order's board and status keys.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    /// The board's slug.
    pub(crate) slug: String,
    /// The board's id.
    pub(crate) board: String,
    position: i64,
    /// The status's id.
    pub(crate) status: String,
    /// The status's category, as stored.
    pub(crate) category: String,
    /// The status's name.
    pub(crate) name: String,
}

/// Where a segment sits in the order: `(Reverse(priority), slug, board,
/// position, status)`. The rank order uses one priority and one board.
type SegmentKey<'a> = (Reverse<i64>, &'a str, &'a str, i64, &'a str);

/// A segment-walk token: the segment key, then the last card's rank and id.
struct SegmentToken {
    level: i64,
    slug: String,
    board: String,
    position: i64,
    status: String,
    rank: String,
    id: String,
}

impl SegmentToken {
    fn key(&self) -> SegmentKey<'_> {
        (
            Reverse(self.level),
            &self.slug,
            &self.board,
            self.position,
            &self.status,
        )
    }

    /// The unified order keeps `get_unified_column`'s token:
    /// `[level, slug, board, position, status, rank, id]`. The rank order's
    /// is `["rank", position, status, rank, id]`.
    fn decode(order: QueryOrder, page: &PageRequest) -> Result<Option<Self>> {
        let Some(values) = token_values(page)? else {
            return Ok(None);
        };
        let text = |index: usize| -> Result<String> {
            values
                .get(index)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(invalid_token)
        };
        let int = |index: usize| -> Result<i64> {
            values
                .get(index)
                .and_then(serde_json::Value::as_i64)
                .ok_or_else(invalid_token)
        };
        Ok(Some(match order {
            QueryOrder::Unified if values.len() == 7 => Self {
                level: int(0)?,
                slug: text(1)?,
                board: text(2)?,
                position: int(3)?,
                status: text(4)?,
                rank: text(5)?,
                id: text(6)?,
            },
            QueryOrder::Rank if values.len() == 5 && text(0)? == "rank" => Self {
                level: 0,
                slug: String::new(),
                board: String::new(),
                position: int(1)?,
                status: text(2)?,
                rank: text(3)?,
                id: text(4)?,
            },
            _ => return Err(invalid_token()),
        }))
    }

    fn encode(&self, order: QueryOrder) -> Result<PageToken> {
        use serde_json::Value as J;
        let values = if order == QueryOrder::Rank {
            vec![
                J::from("rank"),
                J::from(self.position),
                J::from(self.status.as_str()),
                J::from(self.rank.as_str()),
                J::from(self.id.as_str()),
            ]
        } else {
            vec![
                J::from(self.level),
                J::from(self.slug.as_str()),
                J::from(self.board.as_str()),
                J::from(self.position),
                J::from(self.status.as_str()),
                J::from(self.rank.as_str()),
                J::from(self.id.as_str()),
            ]
        };
        encode(&values)
    }
}

/// Whether every AND-ed term on the priority alone accepts the level (the
/// same rules as the compile and `filter::eval`). Other terms accept it.
fn level_allowed(terms: &[ResolvedTerm], level: i64) -> bool {
    let holds = |condition: &ResolvedCondition| {
        let levels: Vec<i64> = match &condition.values {
            ResolvedValues::Priorities(levels) => levels.iter().map(|p| p.level()).collect(),
            _ => Vec::new(),
        };
        match condition.op {
            FilterOp::AtLeast => levels.first().is_some_and(|bound| level >= *bound),
            FilterOp::AtMost => levels.first().is_some_and(|bound| level <= *bound),
            FilterOp::Is | FilterOp::AnyOf => levels.contains(&level),
            FilterOp::IsNot | FilterOp::NoneOf => !levels.contains(&level),
            FilterOp::Empty => level == 0,
            FilterOp::NotEmpty => level != 0,
            // An operator the compile refuses: keep the level, the compile reports it.
            _ => true,
        }
    };
    let on_priority = |c: &ResolvedCondition| c.field == FilterField::Priority;
    terms.iter().all(|term| match term {
        ResolvedTerm::Condition(condition) if on_priority(condition) => holds(condition),
        ResolvedTerm::Any { any } if any.iter().all(on_priority) => any.iter().any(holds),
        _ => true,
    })
}

/// The statuses of the query's kind and scope that its conditions on the
/// status alone allow. They come in board slug, board id, status position
/// and status id order. No item can match outside them.
pub(crate) fn statuses(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
) -> Result<Vec<Segment>> {
    let mut select = Sql::default();
    select.push(
        "SELECT b.slug,b.id,s.position,s.id,s.category,s.name FROM statuses s JOIN boards b ON b.id=s.board_id WHERE s.kind=?",
    );
    select.bind(db::enum_text(&query.kind)?);
    scope_sql("s.board_id", boards, &mut select);
    compile_terms(
        &query.filter.all,
        Compile::new(Scope::Status, query),
        status_level,
        &mut select,
    )?;
    select.push(" ORDER BY b.slug COLLATE BINARY,b.id,s.position,s.id");
    check_bound(&select)?;
    let mut statement = conn.prepare_cached(&select.text).map_err(db::error)?;
    statement
        .query_map(rusqlite::params_from_iter(select.values), |row| {
            Ok(Segment {
                slug: row.get(0)?,
                board: row.get(1)?,
                position: row.get(2)?,
                status: row.get(3)?,
                category: row.get(4)?,
                name: row.get(5)?,
            })
        })
        .map_err(db::error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db::error)
}

/// The owner that a unified walk seeks on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnerSeek {
    /// One agent: `items.owner=?`.
    Agent(String),
    /// No owner: `items.owner IS NULL`.
    Nobody,
}

/// A top-level `owner` condition that holds one agent (`is` or `any_of` with
/// one id) or no owner (`empty`), with its index in the filter. A group page
/// by owner adds such a condition. Any one of them can drive the seek: every
/// top-level term must hold. The walk leaves that term out of its residual
/// filter, because the seek holds it (#134): the rows and their order do not
/// change, and the owner is bound once.
fn owner_seek(query: &FilterQuery) -> Option<(usize, OwnerSeek)> {
    query
        .filter
        .all
        .iter()
        .enumerate()
        .find_map(|(index, term)| {
            let seek = match term {
                ResolvedTerm::Condition(ResolvedCondition {
                    field: FilterField::Owner,
                    op,
                    values,
                    ..
                }) => match (op, values) {
                    (FilterOp::Is | FilterOp::AnyOf, ResolvedValues::Agents(ids)) => {
                        match ids.as_slice() {
                            [id] => Some(OwnerSeek::Agent(id.to_string())),
                            _ => None,
                        }
                    }
                    // With no value, or with agent ids (the compiler writes
                    // both as IS NULL). Any other value type stays in the
                    // residual filter, where the compiler refuses it (#204
                    // R1-D01, R2-D01).
                    (FilterOp::Empty, ResolvedValues::None | ResolvedValues::Agents(_)) => {
                        Some(OwnerSeek::Nobody)
                    }
                    _ => None,
                },
                _ => None,
            };
            seek.map(|seek| (index, seek))
        })
}

/// The rank and unified orders: a walk over status (and priority) segments.
///
/// The conditions on the status alone pick the segments (statuses times
/// boards rows, never items). Each segment is one index range in rank order,
/// read from the token until the page has `limit + 1` cards. A page reads its
/// own rows, the rows the other conditions reject, and one probe per empty
/// segment. It needs no sort.
fn segments(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
    page: &PageRequest,
    deadline: &Deadline,
) -> Result<CardPage> {
    let unified = query.order == QueryOrder::Unified;
    let after = SegmentToken::decode(query.order, page)?;
    let segments = statuses(conn, query, boards)?;

    // A unified walk filtered on one owner (or on no owner) seeks on it in
    // each segment, so it reads only that owner's rows (migration `0040`).
    let seek = if unified { owner_seek(query) } else { None };
    // The other conditions, compiled once and bound per segment. The seek's
    // own owner term is left out: the seek holds it, so the walk binds the
    // owner once (#134, #191 R2-D01).
    let seek_term = seek.as_ref().map(|(index, _)| &query.filter.all[*index]);
    let mut residual = Sql::default();
    compile_terms(
        &query.filter.all,
        Compile::new(Scope::Item, query).for_member(boards.member),
        |term| !status_level(term) && !seek_term.is_some_and(|seek| std::ptr::eq(seek, term)),
        &mut residual,
    )?;
    let seek = seek.map(|(_, seek)| seek);
    let text = if unified {
        let (index, owner) = match &seek {
            Some(OwnerSeek::Agent(_)) => ("items_status_priority_owner_rank", " AND items.owner=?"),
            Some(OwnerSeek::Nobody) => (
                "items_status_priority_owner_rank",
                " AND items.owner IS NULL",
            ),
            None => ("items_status_priority", ""),
        };
        format!(
            "SELECT card FROM items INDEXED BY {index} \
             WHERE items.status_id=? AND items.priority=?{owner} AND (items.rank,items.id)>(?,?){} \
             ORDER BY items.rank,items.id LIMIT ?",
            residual.text
        )
    } else {
        format!(
            "SELECT card FROM items INDEXED BY items_column \
             WHERE items.status_id=? AND (items.rank,items.id)>(?,?){} \
             ORDER BY items.rank,items.id LIMIT ?",
            residual.text
        )
    };
    // The fixed binds: the status, the priority level, the rank and the id of
    // the token and the limit, plus the owner when the walk seeks on one.
    let fixed = 5 + usize::from(matches!(seek, Some(OwnerSeek::Agent(_))));
    if residual.values.len() + fixed > MAX_BOUND_VALUES {
        return Err(StoreError::Invalid(
            "filter: too many values once names are resolved over the scope; narrow the boards or the filter".into(),
        ));
    }
    let mut items_statement = conn.prepare_cached(&text).map_err(db::error)?;

    let limit = usize::try_from(page.limit).map_err(db::invalid)?;
    let mut cards: Vec<(ItemCard, i64, usize)> = Vec::with_capacity(limit + 1);
    // A priority level that the filter's priority terms reject has no card
    // to read: its segments are skipped, not read and rejected row by row.
    let levels: Vec<i64> = if unified {
        UNIFIED_LEVELS
            .into_iter()
            .filter(|level| level_allowed(&query.filter.all, *level))
            .collect()
    } else {
        vec![0]
    };
    'levels: for level in levels {
        for (index, segment) in segments.iter().enumerate() {
            let here: SegmentKey<'_> = if unified {
                (
                    Reverse(level),
                    &segment.slug,
                    &segment.board,
                    segment.position,
                    &segment.status,
                )
            } else {
                (Reverse(0), "", "", segment.position, &segment.status)
            };
            // Within the token's own segment, only cards after its (rank, id).
            let (rank, id) = match &after {
                None => ("", ""),
                Some(token) => match here.cmp(&token.key()) {
                    Ordering::Less => continue,
                    Ordering::Equal => (token.rank.as_str(), token.id.as_str()),
                    Ordering::Greater => ("", ""),
                },
            };
            // Many short statements must not go past the budget either.
            deadline.check(Step::Segment, conn)?;
            let wanted = i64::try_from(limit + 1 - cards.len()).map_err(db::invalid)?;
            let mut values: Vec<Value> = Vec::with_capacity(residual.values.len() + fixed);
            values.push(segment.status.clone().into());
            if unified {
                values.push(level.into());
            }
            if let Some(OwnerSeek::Agent(owner)) = &seek {
                values.push(owner.clone().into());
            }
            values.push(rank.to_owned().into());
            values.push(id.to_owned().into());
            values.extend(residual.values.iter().cloned());
            values.push(wanted.into());
            let rows = items_statement
                .query_map(rusqlite::params_from_iter(values), |row| {
                    row.get::<_, String>(0)
                })
                .map_err(db::error)?;
            for row in rows {
                let card = card_with_category(&row.map_err(db::error)?, segment.category.clone())?;
                cards.push((card, level, index));
            }
            if cards.len() > limit {
                break 'levels;
            }
        }
    }
    let more = cards.len() > limit;
    cards.truncate(limit);
    let next = match cards.last() {
        Some((card, level, index)) if more => {
            let segment = segments
                .get(*index)
                .ok_or_else(|| StoreError::Internal("segment out of range".into()))?;
            let token = SegmentToken {
                level: *level,
                slug: segment.slug.clone(),
                board: segment.board.clone(),
                position: segment.position,
                status: segment.status.clone(),
                rank: card.rank.as_str().to_owned(),
                id: card.id.to_string(),
            };
            Some(token.encode(query.order)?)
        }
        _ => None,
    };
    Ok((cards.into_iter().map(|(card, _, _)| card).collect(), next))
}

/// The first top-level term of a waiting-order filter that limits the rows
/// to waits on agents (the rule of `FilterQuery::validate`): a `waiting:`
/// condition with `is` or `any_of`, or an OR group of only such conditions.
/// Its index in the filter and its agents, sorted and without duplicates.
fn waiting_term(query: &FilterQuery) -> Option<(usize, Vec<String>)> {
    let agents = |condition: &board_core::filter::ResolvedCondition| match (
        condition.field,
        condition.op,
        &condition.values,
    ) {
        (FilterField::WaitingOn, FilterOp::Is | FilterOp::AnyOf, ResolvedValues::Agents(ids))
            if !ids.is_empty() =>
        {
            Some(strings(ids).collect::<Vec<_>>())
        }
        _ => None,
    };
    query
        .filter
        .all
        .iter()
        .enumerate()
        .find_map(|(index, term)| {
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
            Some((index, values))
        })
}

/// The driver enforces the first waiting term when its recipient set matches.
fn implied_term(query: &FilterQuery, driver: Option<&Driver>) -> Option<usize> {
    let values = match driver {
        Some(Driver::Waits(values)) => values,
        Some(Driver::Merge { agents }) => agents,
        _ => return None,
    };
    let (index, agents) = waiting_term(query)?;
    let mut driven = values.clone();
    driven.sort();
    driven.dedup();
    (driven == agents).then_some(index)
}

/// The index that selects the rows of a small set ([`small_set`]).
#[derive(Debug)]
enum Driver {
    /// A one-column index of `items`, read for the counted values only
    /// (`column IN (…)`).
    Column {
        index: &'static str,
        column: &'static str,
        values: Vec<String>,
    },
    /// `item_labels_label (label_id, item_id)`: the items with one of these
    /// labels or more. The read reads an item with two of them one time.
    Labels(Vec<String>),
    /// `item_waits_active_agent_since (agent_id, since, item_id, wait_id)`:
    /// active waits on one of these agents.
    Waits(Vec<String>),
    /// `item_waits_active_agent_since` for each of these agents (sorted, no
    /// duplicate): reads at most `limit + 1` waits per agent in key order from
    /// its token and merges them without sorting.
    Merge { agents: Vec<String> },
    /// The caller's range of the `favorites(agent,item)` primary key.
    Favorites(board_core::AgentId),
}

impl Driver {
    /// The values that a small-set read binds beyond the present path's
    /// statement. Each driver binds its counted values once more, in its
    /// `FROM` clause.
    fn extra_bound(&self) -> usize {
        match self {
            Self::Column { values, .. } | Self::Labels(values) | Self::Waits(values) => {
                values.len()
            }
            Self::Merge { .. } => 0,
            Self::Favorites(_) => 1,
        }
    }

    /// The merge of the waits of the agents that a waiting-order filter
    /// names ([`waiting_term`]). Every card that the filter matches waits on
    /// one of these agents, so the reads hold the page. `None` when no term
    /// qualifies (validation refuses that). Each read leaves out the waiting
    /// term ([`implied_term`]) and binds each selected recipient once, with no more
    /// values than the walk: the driver needs no bound-value check.
    fn merge(query: &FilterQuery) -> Option<Self> {
        waiting_term(query).map(|(_, agents)| Self::Merge { agents })
    }

    /// The candidates of a filter, in the filter's order. Only a condition
    /// of the top-level AND can select the rows: every match must satisfy
    /// it. A condition in an OR group cannot, so such a group uses the walk.
    ///
    /// - `owner`, `creator`, `waiting`, `parent` and `project` with `is`,
    ///   `any_of` or a prefix (a list of ids): `items_owner`,
    ///   `items_created_by`, `item_waits_active_agent_since`, `items_parent` and
    ///   `items_project`.
    /// - `label` with `includes_any` (the union of its labels) or
    ///   `includes_all` (each group of the condition): `item_labels_label`.
    /// - `favorite:me`: one agent's range across both item kinds.
    ///
    /// Negated and `empty` conditions are never candidates: they match
    /// most rows.
    fn candidates(query: &FilterQuery) -> Vec<Self> {
        let mut candidates = Vec::new();
        for term in &query.filter.all {
            let ResolvedTerm::Condition(condition) = term else {
                continue;
            };
            let listed = matches!(
                condition.op,
                FilterOp::Is | FilterOp::AnyOf | FilterOp::Prefix
            );
            let column = |index, column, values: Vec<String>| {
                (!values.is_empty()).then_some(Self::Column {
                    index,
                    column,
                    values,
                })
            };
            match (condition.field, &condition.values) {
                (FilterField::Owner, ResolvedValues::Agents(ids)) if listed => {
                    candidates.extend(column("items_owner", "owner", strings(ids).collect()));
                }
                (FilterField::Creator, ResolvedValues::Agents(ids)) if listed => {
                    candidates.extend(column(
                        "items_created_by",
                        "created_by",
                        strings(ids).collect(),
                    ));
                }
                (FilterField::WaitingOn, ResolvedValues::Agents(ids)) if listed => {
                    let values: Vec<String> = strings(ids).collect();
                    if !values.is_empty() {
                        candidates.push(Self::Waits(values));
                    }
                }
                (FilterField::Favorite, ResolvedValues::Agents(ids))
                    if condition.op == FilterOp::Is =>
                {
                    if let [agent] = ids.as_slice() {
                        candidates.push(Self::Favorites(*agent));
                    }
                }
                (FilterField::Parent, ResolvedValues::Items(ids)) if listed => {
                    candidates.extend(column("items_parent", "parent_id", strings(ids).collect()));
                }
                (FilterField::Project, ResolvedValues::Items(ids)) if listed => {
                    candidates.extend(column(
                        "items_project",
                        "project_id",
                        strings(ids).collect(),
                    ));
                }
                (FilterField::Label, ResolvedValues::Labels(slots)) => match condition.op {
                    FilterOp::IncludesAny => {
                        let union: BTreeSet<String> =
                            slots.iter().flatten().map(ToString::to_string).collect();
                        if !union.is_empty() {
                            candidates.push(Self::Labels(union.into_iter().collect()));
                        }
                    }
                    FilterOp::IncludesAll => candidates.extend(
                        slots
                            .iter()
                            .filter(|slot| !slot.is_empty())
                            .map(|slot| Self::Labels(strings(slot).collect())),
                    ),
                    _ => {}
                },
                _ => {}
            }
        }
        candidates
    }

    /// Counts the index entries of this driver, but reads at most `want` of
    /// them.
    fn count(&self, conn: &Connection, want: usize) -> Result<usize> {
        let mut sql = Sql::default();
        let limit = i64::try_from(want).unwrap_or(i64::MAX);
        let (index, table, column, extra_where, values) = match self {
            Self::Column {
                index,
                column,
                values,
            } => (*index, "items", *column, "", values),
            Self::Labels(values) => ("item_labels_label", "item_labels", "label_id", "", values),
            Self::Waits(values) => (
                "item_waits_active_agent_since",
                "item_waits",
                "agent_id",
                "state='active' AND ",
                values,
            ),
            Self::Favorites(agent) => {
                return conn
                    .prepare_cached(
                        "SELECT count(*) FROM (SELECT 1 FROM favorites WHERE agent=? LIMIT ?)",
                    )
                    .map_err(db::error)?
                    .query_row((agent.to_string(), limit), |row| row.get(0))
                    .map_err(db::error)
                    .and_then(|count: i64| usize::try_from(count).map_err(db::invalid));
            }
            Self::Merge { .. } => {
                return Err(StoreError::Internal(
                    "a seek is not a small-set candidate".into(),
                ));
            }
        };
        let list = sql
            .list(values.iter().cloned())
            .ok_or_else(|| StoreError::Internal("a small-set driver has no value".into()))?;
        sql.push(&format!(
            "SELECT count(*) FROM (SELECT 1 FROM {table} INDEXED BY {index} WHERE {extra_where}{column} IN {list} LIMIT ?)"
        ));
        sql.bind(limit);
        check_bound(&sql)?;
        let count: i64 = conn
            .prepare_cached(&sql.text)
            .map_err(db::error)?
            .query_row(rusqlite::params_from_iter(sql.values), |row| row.get(0))
            .map_err(db::error)?;
        usize::try_from(count).map_err(db::invalid)
    }

    /// Appends the `FROM` clause of a small-set read. The rows of `items`
    /// come only from the range that the probe counted. A subquery that
    /// holds only the counted values reads that range, and `CROSS JOIN`
    /// keeps it as the outer loop. So another condition on the same column
    /// (for example a second `owner IN (…)` with a common owner) can never
    /// become the index range. Each item is then one lookup by its row id
    /// or its primary key.
    fn from(&self, sql: &mut Sql) {
        match self {
            Self::Column {
                index,
                column,
                values,
            } => {
                let list = sql.list(values.iter().cloned()).unwrap_or_default();
                sql.push(&format!(
                    " FROM (SELECT rowid AS small_row FROM items INDEXED BY {index} \
                     WHERE {column} IN {list}) small CROSS JOIN items ON items.rowid=small.small_row"
                ));
            }
            Self::Labels(values) => {
                let list = sql.list(values.iter().cloned()).unwrap_or_default();
                sql.push(&format!(
                    " FROM (SELECT DISTINCT item_id FROM item_labels INDEXED BY item_labels_label \
                     WHERE label_id IN {list}) small CROSS JOIN items ON items.id=small.item_id"
                ));
            }
            Self::Waits(values) => {
                let list = sql.list(values.iter().cloned()).unwrap_or_default();
                sql.push(&format!(
                    " FROM (SELECT item_id,MIN(since) AS wait_since \
                     FROM item_waits INDEXED BY item_waits_active_agent_since \
                     WHERE state='active' AND agent_id IN {list} GROUP BY item_id) small \
                     CROSS JOIN items ON items.id=small.item_id"
                ));
            }
            Self::Merge { .. } => sql.push(
                " FROM item_waits w INDEXED BY item_waits_active_agent_since \
                 CROSS JOIN items ON items.id=w.item_id",
            ),
            Self::Favorites(agent) => {
                sql.push(
                    " FROM (SELECT item FROM favorites WHERE agent=?) small \
                          CROSS JOIN items ON items.id=small.item",
                );
                sql.bind(agent.to_string());
            }
        }
    }
}

/// A generous upper bound of the values that one statement of the page
/// binds: three for each resolved value and four for each condition (a
/// pull request binds its owner, repository and number), the scope's
/// boards, and a few fixed parameters (the kind, a token, the limit).
fn bound_estimate(query: &FilterQuery) -> usize {
    use board_core::filter::ResolvedValues as V;
    let count = |values: &V| match values {
        V::None => 0,
        V::Seconds(_) => 1,
        V::Labels(slots) => slots.iter().map(Vec::len).sum(),
        V::Statuses(v) => v.len(),
        V::Categories(v) => v.len(),
        V::Agents(v) => v.len(),
        V::Items(v) => v.len(),
        V::Boards(v) => v.len(),
        V::Priorities(v) => v.len(),
        V::Estimates(v) => v.len(),
        // A `soon` binds two dates.
        V::Dues(v) => v.len() * 2,
        V::OwnerStates(v) => v.len(),
        V::Times(v) => v.len(),
        V::PullRequests(v) | V::Repos(v) | V::FieldValues(v) | V::Text(v) => v.len(),
    };
    let conditions = query.filter.all.iter().flat_map(|term| match term {
        ResolvedTerm::Condition(condition) => std::slice::from_ref(condition).iter(),
        ResolvedTerm::Any { any } => any.iter(),
    });
    let (values, terms) = conditions.fold((0usize, 0usize), |(values, terms), condition| {
        (values.saturating_add(count(&condition.values)), terms + 1)
    });
    values
        .saturating_mul(3)
        .saturating_add(terms.saturating_mul(4))
        .saturating_add(query.boards.len())
        .saturating_add(16)
}

/// Whether a small-set read with `driver` stays inside the bound-value limit
/// ([`MAX_BOUND_VALUES`]). When it does not, the page uses the present path,
/// which binds the driver's values only once: a filter that the present path
/// accepts never fails because of the small set.
fn small_set_fits(query: &FilterQuery, driver: &Driver) -> bool {
    bound_estimate(query).saturating_add(driver.extra_bound()) <= MAX_BOUND_VALUES
}

/// For each small-set candidate of `query`, in the filter's order, whether
/// its read stays inside the bound-value limit ([`small_set_fits`]). The
/// probe skips a candidate that does not fit. For tests (`test-support`).
#[cfg(feature = "test-support")]
pub(crate) fn small_set_candidates_fit(query: &FilterQuery) -> Vec<bool> {
    Driver::candidates(query)
        .iter()
        .map(|driver| small_set_fits(query, driver))
        .collect()
}

/// The small-set probe. For each candidate of the filter
/// ([`Driver::candidates`]), the page counts the index entries, but reads at
/// most `cap + 1` of them. The first candidate with `cap` entries or fewer
/// selects the page's rows.
///
/// - **The order** never changes: the filter's terms in order. Inside a `label`
///   condition with `includes_all`, its label groups come in order.
/// - **The probe cap:** the page counts at most
///   [`board_core::limits::QUERY_SMALL_SET_PROBES`] (8) candidates. A
///   candidate that [`small_set_fits`] skips is not a count: it reads
///   nothing. So the probe reads at most about 8 × 1,001 index entries.
/// - When no counted candidate has `cap` entries or fewer, the page uses
///   the walk or the keyed range. This is not an error.
///
/// The first candidate that fits is enough: it bounds the read to `cap`
/// rows, and the sort of `cap` rows costs little. A search for the smallest
/// candidate costs one more count for each other candidate.
///
/// The page checks the deadline before each count ([`Step::SmallSetProbe`]).
fn small_set(
    conn: &Connection,
    query: &FilterQuery,
    cap: usize,
    deadline: &Deadline,
) -> Result<Option<Driver>> {
    let fitting = Driver::candidates(query)
        .into_iter()
        .filter(|driver| {
            !query.order.needs_waiting_on() || implied_term(query, Some(driver)).is_some()
        })
        .filter(|driver| small_set_fits(query, driver));
    for driver in fitting.take(board_core::limits::QUERY_SMALL_SET_PROBES) {
        deadline.check(Step::SmallSetProbe, conn)?;
        if driver.count(conn, cap.saturating_add(1))? <= cap {
            return Ok(Some(driver));
        }
    }
    Ok(None)
}

/// The rank and unified orders for a small set: one statement that reads
/// the rows of the driver's index and sorts them with the walk's full key.
///
/// - `unified`: the priority (urgent first, unknown last), the board slug
///   (`BINARY`), the board id, the status position, the status id, the rank
///   and the id. Only the walk's priorities ([`UNIFIED_LEVELS`]).
/// - `rank`: the status position, the status id, the rank and the id.
///
/// The conditions select rows as in the walk. The conditions on the status
/// alone apply to the status row. The other conditions apply to the item.
/// The keyset predicate is the token's full key in one row value. So a
/// token from the walk continues here, and a token from here continues in
/// the walk.
fn small_segments(
    conn: &Connection,
    query: &FilterQuery,
    boards: &BoardScope,
    page: &PageRequest,
    deadline: &Deadline,
    driver: &Driver,
) -> Result<CardPage> {
    let unified = query.order == QueryOrder::Unified;
    let after = SegmentToken::decode(query.order, page)?;
    let limit = usize::try_from(page.limit).map_err(db::invalid)?;

    let mut sql = Sql::default();
    sql.push(
        "SELECT items.card,s.category,items.priority,b.slug,b.id,s.position,s.id,items.rank,items.id",
    );
    driver.from(&mut sql);
    sql.push(
        " CROSS JOIN statuses s ON s.id=items.status_id CROSS JOIN boards b ON b.id=s.board_id \
         WHERE s.kind=?",
    );
    sql.bind(db::enum_text(&query.kind)?);
    scope_sql("s.board_id", boards, &mut sql);
    compile_terms(
        &query.filter.all,
        Compile::new(Scope::Status, query),
        status_level,
        &mut sql,
    )?;
    compile_terms(
        &query.filter.all,
        Compile::new(Scope::Item, query).for_member(boards.member),
        |term| !status_level(term),
        &mut sql,
    )?;
    let key = if unified {
        let levels: Vec<String> = UNIFIED_LEVELS.iter().map(ToString::to_string).collect();
        sql.push(&format!(" AND items.priority IN ({})", levels.join(",")));
        "-items.priority,b.slug COLLATE BINARY,b.id,s.position,s.id,items.rank,items.id"
    } else {
        "s.position,s.id,items.rank,items.id"
    };
    if let Some(token) = after {
        if unified {
            sql.push(&format!(" AND ({key})>(?,?,?,?,?,?,?)"));
            sql.bind(token.level.saturating_neg());
            sql.bind(token.slug);
            sql.bind(token.board);
        } else {
            sql.push(&format!(" AND ({key})>(?,?,?,?)"));
        }
        sql.bind(token.position);
        sql.bind(token.status);
        sql.bind(token.rank);
        sql.bind(token.id);
    }
    sql.push(&format!(" ORDER BY {key} LIMIT ?"));
    sql.bind(i64::try_from(limit + 1).map_err(db::invalid)?);
    check_bound(&sql)?;

    deadline.check(Step::SmallSet, conn)?;
    let mut statement = conn.prepare_cached(&sql.text).map_err(db::error)?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(sql.values), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                SegmentToken {
                    level: row.get(2)?,
                    slug: row.get(3)?,
                    board: row.get(4)?,
                    position: row.get(5)?,
                    status: row.get(6)?,
                    rank: row.get(7)?,
                    id: row.get(8)?,
                },
            ))
        })
        .map_err(db::error)?;
    let mut cards = Vec::with_capacity(limit);
    let mut last = None;
    let mut more = false;
    for row in rows {
        let (card, category, key) = row.map_err(db::error)?;
        if cards.len() == limit {
            more = true;
            break;
        }
        cards.push(card_with_category(&card, category)?);
        last = Some(key);
    }
    let next = match last {
        Some(key) if more => Some(key.encode(query.order)?),
        _ => None,
    };
    Ok((cards, next))
}

/// A board that the agent has not joined reads as a missing board: the same
/// `NotFound`, with no board id.
fn ungranted_board(error: StoreError) -> StoreError {
    match error {
        StoreError::Conflict(board_core::ConflictReason::NotAMember { .. }) => {
            StoreError::NotFound { what: "board" }
        }
        error => error,
    }
}

/// Reads a filter's catalog in one read transaction ([`board_store::Store::filter_catalog`]).
///
/// It reads only the columns that the catalog holds. It decodes no board,
/// status or label record:
///
/// - a board: the id and the slug
/// - a status: the id and the name
/// - a label: the id, the name and the group
pub(crate) fn filter_catalog(conn: &Connection, query: &CatalogQuery) -> Result<ScopeCatalog> {
    use board_core::filter::{CatalogBoard, CatalogLabel, CatalogStatus};
    let mut catalog = ScopeCatalog::default();
    match &query.boards {
        None => {
            let sql = if query.member.is_some() {
                "SELECT b.id,b.slug FROM board_members m JOIN boards b ON b.id=m.board_id \
                 WHERE m.agent_id=? ORDER BY b.slug COLLATE BINARY"
            } else {
                "SELECT id,slug FROM boards ORDER BY slug COLLATE BINARY"
            };
            let mut statement = conn.prepare_cached(sql).map_err(db::error)?;
            let rows = statement
                .query_map(
                    rusqlite::params_from_iter(query.member.map(|member| member.to_string())),
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .map_err(db::error)?;
            for row in rows {
                let (id, slug) = row.map_err(db::error)?;
                catalog.boards.push(CatalogBoard {
                    id: id.parse().map_err(db::invalid)?,
                    slug,
                });
            }
        }
        Some(references) => {
            for reference in references {
                let board = scope_board(conn, reference)?;
                // A board named two times (or by slug and id) is one board.
                if catalog.boards.iter().all(|known| known.id != board.id) {
                    if let Some(member) = query.member {
                        db::require_board_member(conn, board.id, member)
                            .map_err(ungranted_board)?;
                    }
                    catalog.boards.push(board);
                }
            }
        }
    }
    if let Some(member) = query.member {
        let default_board = match catalog.boards.as_slice() {
            [board] => Some(board_core::BoardRef::Id(board.id)),
            _ => None,
        };
        for name in &query.item_names {
            let Ok(reference) =
                board_core::ItemRef::parse_with_default(name, default_board.as_ref())
            else {
                continue;
            };
            match crate::queries::hosted_item(conn, &reference, member) {
                Ok(item) => {
                    catalog.items.insert(name.clone(), item);
                }
                Err(StoreError::NotFound { .. } | StoreError::Invalid(_)) => {}
                Err(error) => return Err(error),
            }
        }
    }
    if query.statuses {
        let mut statement = conn
            .prepare_cached(
                "SELECT id,name FROM statuses WHERE board_id=? AND kind=? ORDER BY position,id",
            )
            .map_err(db::error)?;
        let kinds = [
            db::enum_text(&board_core::ItemKind::Task)?,
            db::enum_text(&board_core::ItemKind::Project)?,
        ];
        for board in &catalog.boards {
            for kind in &kinds {
                let rows = statement
                    .query_map([board.id.to_string(), kind.clone()], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(db::error)?;
                for row in rows {
                    let (id, name) = row.map_err(db::error)?;
                    catalog.statuses.push(CatalogStatus {
                        id: id.parse().map_err(db::invalid)?,
                        name,
                    });
                }
            }
        }
    }
    if query.labels {
        let mut statement = conn
            .prepare_cached(
                "SELECT id,name,group_id FROM labels WHERE board_id=? ORDER BY name_fold,id",
            )
            .map_err(db::error)?;
        for board in &catalog.boards {
            let rows = statement
                .query_map([board.id.to_string()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })
                .map_err(db::error)?;
            for row in rows {
                let (id, name, group) = row.map_err(db::error)?;
                catalog.labels.push(CatalogLabel {
                    id: id.parse().map_err(db::invalid)?,
                    name,
                    group: group
                        .map(|group| group.parse())
                        .transpose()
                        .map_err(db::invalid)?,
                });
            }
        }
    }
    Ok(catalog)
}

/// The id and current slug of a board reference: an id, a current slug or a
/// former slug (an alias, #101), as `queries::resolve_board` resolves it.
/// One statement reads it, so a concurrent rename never makes both lookups
/// miss. It decodes no board record.
fn scope_board(
    conn: &Connection,
    reference: &board_core::BoardRef,
) -> Result<board_core::filter::CatalogBoard> {
    let (sql, key) = match reference {
        board_core::BoardRef::Id(id) => ("SELECT id,slug FROM boards WHERE id=?1", id.to_string()),
        board_core::BoardRef::Slug(slug) => (
            "SELECT id,slug FROM boards WHERE id=COALESCE(
                (SELECT id FROM boards WHERE slug=?1),
                (SELECT board_id FROM board_aliases WHERE slug=?1))",
            slug.as_str().to_owned(),
        ),
    };
    let row: Option<(String, String)> = conn
        .prepare_cached(sql)
        .map_err(db::error)?
        .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
        .map_err(db::error)?;
    let (id, slug) = row.ok_or(StoreError::NotFound { what: "board" })?;
    Ok(board_core::filter::CatalogBoard {
        id: id.parse().map_err(db::invalid)?,
        slug,
    })
}
