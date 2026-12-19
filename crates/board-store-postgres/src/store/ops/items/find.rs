use board_core::{AgentId, BoardId, ItemCard, ItemSort, Page, PageRequest, PageToken, StoreId};
use board_store::{FindItemsQuery, FindItemsSelector, ItemSearch};
use serde::{Deserialize, Serialize};

use super::{Query, cards, relations};
use crate::store::{
    Conn, Result,
    db::{col, encode, enum_text, head, integer, invalid},
    ops::token,
};

/// Wraps `text` in `%...%` and escapes `\`, `%`, and `_` so LIKE treats
/// them as literals. Matches the GIN index on `lower(title COLLATE "default")`.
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

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
enum Pass {
    Preferred,
    Before,
    After,
}

/// Binds the criteria of a search as `WHERE` clauses. With `defer`, `kind`
/// and `owner_state` are left out: the caller reads them as a column and
/// checks them per row (see [`bare_title`]).
fn filter(
    sql: &mut Query,
    query: &FindItemsQuery,
    member: Option<AgentId>,
    defer: bool,
) -> Result<()> {
    if let Some(member) = member {
        sql.bind(" AND EXISTS(SELECT 1 FROM @.board_members bm WHERE bm.board_id=i.board_id AND bm.agent_id=?)", member.to_string());
    }
    if let Some(kind) = query.kind.filter(|_| !defer) {
        sql.bind(" AND i.kind=?", enum_text(&kind)?);
    }
    if let Some(cutoff) = query.active_before {
        sql.bind(
            " AND i.kind='task' AND i.owner IS NOT NULL AND i.owner_active_at<?",
            cutoff.0,
        );
    }
    if let Some(state) = query.owner_state.filter(|_| !defer) {
        sql.bind(
            " AND EXISTS(SELECT 1 FROM @.agents a WHERE a.id=i.owner AND a.state=?)",
            enum_text(&state)?,
        );
    }
    if let Some(selector) = &query.selector {
        let (owner, repo, number) = match selector {
            FindItemsSelector::PullRequest(pull) => {
                (pull.owner(), pull.repo(), Some(pull.number()))
            }
            FindItemsSelector::Repo(repository) => (repository.owner(), repository.repo(), None),
        };
        sql.bind(
            " AND i.id IN (SELECT item FROM @.item_pull_requests WHERE owner=?",
            owner.to_owned(),
        );
        sql.bind(" AND repo=?", repo.to_owned());
        if let Some(number) = number {
            sql.bind(" AND number=?", i64::from(number));
        }
        sql.push(")");
    }
    let search = &query.search;
    for field in &search.fields {
        sql.bind(
            " AND EXISTS(SELECT 1 FROM @.item_fields f WHERE f.item=i.id AND f.key=?",
            field.key.as_str().to_owned(),
        );
        sql.bind(" AND f.value=?)", field.value.as_str().to_owned());
    }
    if let Some(link) = &search.link {
        sql.bind(
            " AND EXISTS(SELECT 1 FROM @.item_links l WHERE l.item_id=i.id AND l.kind=?",
            link.kind.as_str().to_owned(),
        );
        sql.bind(" AND l.target=?)", link.target.as_str().to_owned());
    }
    if let Some(owner) = search.owner {
        sql.bind(" AND i.owner=?", owner.to_string());
    }
    if let Some(agent) = search.subscriber {
        sql.bind(
            " AND EXISTS(SELECT 1 FROM @.item_subscribers sub WHERE sub.item=i.id AND sub.agent=?)",
            agent.to_string(),
        );
    }
    if let Some(agent) = search.mentioned {
        sql.bind(
            " AND EXISTS(SELECT 1 FROM @.mentions m WHERE m.item=i.id AND m.agent=?)",
            agent.to_string(),
        );
    }
    if let Some(category) = search.category {
        sql.bind(" AND s.category=?", enum_text(&category)?);
    }
    if let Some(title) = &search.title {
        // Push the title filter into SQL so the GIN index on
        // lower(title COLLATE "default") can be used.
        sql.bind(
            r#" AND pg_catalog.lower(i.title COLLATE "default") LIKE pg_catalog.lower(?::pg_catalog.text COLLATE "default") ESCAPE '\'"#,
            like_pattern(title.as_str()),
        );
    }
    Ok(())
}

/// Whether a search is a title with no indexed criterion. Such a search
/// reads every item in `(board, number)` order. Like the SQLite store, it
/// checks `kind` and `owner_state` per row instead of in `WHERE`, so every
/// row read counts against the title budget.
fn bare_title(query: &FindItemsQuery) -> bool {
    let indexed = ItemSearch {
        title: None,
        ..query.search.clone()
    };
    query.search.title.is_some()
        && query.active_before.is_none()
        && query.selector.is_none()
        && indexed.is_empty()
}

fn source(
    query: &FindItemsQuery,
    member: Option<AgentId>,
    recipient: AgentId,
    by_wait: bool,
) -> Result<Query> {
    let mut sql = Query::new("SELECT i.card,s.category");
    if by_wait {
        if query.sort == ItemSort::Waiting {
            sql.push(",w.since");
        }
        sql.bind(
            " FROM @.item_waits w JOIN @.items i ON i.id=w.item_id \
            JOIN @.statuses s ON s.id=i.status_id WHERE w.state='active' AND w.agent_id=?",
            recipient.to_string(),
        );
    } else {
        sql.bind(" FROM @.items i JOIN @.statuses s ON s.id=i.status_id \
            WHERE EXISTS(SELECT 1 FROM @.item_waits w WHERE w.item_id=i.id AND w.agent_id=? AND w.state='active')", recipient.to_string());
    }
    filter(&mut sql, query, member, false)?;
    Ok(sql)
}

fn ordered(
    c: &mut Conn<'_, '_>,
    query: &FindItemsQuery,
    request: &PageRequest,
    mut sql: Query,
) -> Result<(Vec<ItemCard>, Option<PageToken>)> {
    if query.search.title.is_some() {
        return Err(invalid(
            "title orders by board and number; it does not combine with sort activity",
        ));
    }
    let waiting = query.sort == ItemSort::Waiting;
    if waiting {
        if let Some((since, id)) = token::<(i64, String)>(request)? {
            sql.bind(" AND (w.since,w.item_id)>(?", since);
            sql.bind(",?)", id);
        }
        sql.push(" ORDER BY w.since,w.item_id");
    } else {
        const KEY: &str =
            "(i.owner_active_at IS NULL),COALESCE(i.owner_active_at,9223372036854775807),i.id";
        if let Some((unowned, at, id)) = token::<(bool, i64, String)>(request)? {
            sql.bind(&format!(" AND ({KEY})>(?"), unowned);
            sql.bind(",?", at);
            sql.bind(",?)", id);
        }
        sql.push(&format!(" ORDER BY {KEY}"));
    }
    sql.bind(" LIMIT ?", i64::from(request.limit) + 1);
    let mut rows = sql.rows(c)?;
    let more = rows.len() > usize::try_from(request.limit).map_err(invalid)?;
    if more {
        rows.pop();
    }
    let found = cards(&rows)?;
    let next = match (more, rows.last(), found.last()) {
        (true, Some(row), Some(card)) => Some(PageToken(if waiting {
            encode(&(col::<i64>(row, 2)?, card.id.to_string()))?
        } else {
            encode(&(
                card.owner_active_at.is_none(),
                card.owner_active_at.map_or(i64::MAX, |time| time.0),
                card.id.to_string(),
            ))?
        })),
        _ => None,
    };
    Ok((found, next))
}

/// Source query for non-waiting searches: items joined to their status.
/// With `defer`, a third column says whether a row passes the `kind` and
/// `owner_state` criteria, which are then not in `WHERE`.
fn general_source(query: &FindItemsQuery, member: Option<AgentId>, defer: bool) -> Result<Query> {
    let mut sql = Query::new("SELECT i.card,s.category");
    if defer {
        sql.push(",(TRUE");
        if let Some(state) = query.owner_state {
            sql.bind(
                " AND EXISTS(SELECT 1 FROM @.agents a WHERE a.id=i.owner AND a.state=?)",
                enum_text(&state)?,
            );
        }
        if let Some(kind) = query.kind {
            sql.bind(" AND i.kind=?", enum_text(&kind)?);
        }
        sql.push(")");
    }
    sql.push(" FROM @.items i JOIN @.statuses s ON s.id=i.status_id WHERE 1=1");
    filter(&mut sql, query, member, defer)?;
    Ok(sql)
}

/// Rank-ordered scan: `(board, number)` keyset paging with an optional
/// preferred-board pass, and a title budget when a title criterion is set.
/// `build` gives a fresh source query for each range read. With `deferred`,
/// the third column of a row says whether it passes the criteria that the
/// source left out of `WHERE`; every row read counts against the budget.
fn scan(
    c: &mut Conn<'_, '_>,
    query: &FindItemsQuery,
    request: &PageRequest,
    keys: (&str, &str),
    deferred: bool,
    build: impl Fn() -> Result<Query>,
) -> Result<(Vec<ItemCard>, Option<PageToken>)> {
    let (board_key, number_key) = keys;
    let search = &query.search;
    let passes: &[Option<Pass>] = if query.prefer_board.is_some() {
        &[Some(Pass::Preferred), Some(Pass::Before), Some(Pass::After)]
    } else {
        &[None]
    };
    let mut after = if query.prefer_board.is_some() {
        token::<(Pass, BoardId, u64)>(request)?
            .map(|(pass, board, number)| (Some(pass), board, number))
    } else {
        token::<(BoardId, u64)>(request)?.map(|(board, number)| (None, board, number))
    };
    let limit = usize::try_from(request.limit).map_err(invalid)?;
    let mut budget = board_core::limits::TITLE_SCAN_BUDGET;
    let mut found = Vec::new();
    let mut last_match = None;
    for &pass in passes {
        if after.is_some_and(|(start, _, _)| start > pass) {
            continue;
        }
        let mut resume = after.take().filter(|(start, _, _)| *start == pass);
        loop {
            let mut sql = build()?;
            if let Some((part, preferred)) = pass.zip(query.prefer_board) {
                let op = match part {
                    Pass::Preferred => "=",
                    Pass::Before => "<",
                    Pass::After => ">",
                };
                sql.bind(&format!(" AND {board_key}{op}?"), preferred.to_string());
            }
            if let Some((_, board, number)) = resume {
                sql.bind(
                    &format!(" AND ({board_key},{number_key})>(?"),
                    board.to_string(),
                );
                sql.bind(",?)", integer(number)?);
            }
            let wanted = if search.title.is_some() {
                budget.min(128)
            } else {
                limit + 1 - found.len()
            };
            sql.bind(
                &format!(" ORDER BY {board_key},{number_key} LIMIT ?"),
                i64::try_from(wanted).map_err(invalid)?,
            );
            let rows = sql.rows(c)?;
            for (row, card) in rows.iter().zip(cards(&rows)?) {
                let position = (pass, card.board_id, card.number);
                resume = Some(position);
                let passes_deferred = !deferred || col::<bool>(row, 2)?;
                if passes_deferred
                    && search
                        .title
                        .as_ref()
                        .is_none_or(|title| title.matches(card.title.as_str()))
                {
                    if found.len() == limit {
                        return Ok((found, last_match.map(rank_token).transpose()?));
                    }
                    last_match = Some(position);
                    found.push(card);
                }
                if search.title.is_some() {
                    budget -= 1;
                    if budget == 0 {
                        return Ok((found, Some(rank_token(position)?)));
                    }
                }
            }
            if rows.len() < wanted {
                break;
            }
        }
    }
    Ok((found, None))
}

fn rank_token((pass, board, number): (Option<Pass>, BoardId, u64)) -> Result<PageToken> {
    match pass {
        Some(part) => encode(&(part, board, number)),
        None => encode(&(board, number)),
    }
    .map(PageToken)
}

/// Rank-ordered scan for searches without `waiting_on`.
fn general_ranked(
    c: &mut Conn<'_, '_>,
    query: &FindItemsQuery,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<(Vec<ItemCard>, Option<PageToken>)> {
    let defer = bare_title(query);
    scan(c, query, request, ("i.board_id", "i.number"), defer, || {
        general_source(query, member, defer)
    })
}

/// Rank-ordered scan for searches with `waiting_on`.
fn ranked(
    c: &mut Conn<'_, '_>,
    query: &FindItemsQuery,
    request: &PageRequest,
    member: Option<AgentId>,
    recipient: AgentId,
) -> Result<(Vec<ItemCard>, Option<PageToken>)> {
    let search = &query.search;
    let by_wait = query.selector.is_none()
        && query.active_before.is_none()
        && query.owner_state.is_none()
        && search.fields.is_empty()
        && search.link.is_none()
        && search.owner.is_none()
        && search.subscriber.is_none()
        && search.category.is_none()
        && search.mentioned.is_none();
    let keys = if by_wait {
        ("w.board_id", "w.item_number")
    } else {
        ("i.board_id", "i.number")
    };
    scan(c, query, request, keys, false, || {
        source(query, member, recipient, by_wait)
    })
}

pub(in crate::store) fn find_items(
    c: &mut Conn<'_, '_>,
    store: StoreId,
    query: &FindItemsQuery,
    request: &PageRequest,
    member: Option<AgentId>,
) -> Result<Page<ItemCard>> {
    query.validate()?;
    if let Some((board, agent)) = query.prefer_board.zip(member) {
        crate::store::ops::require_member(c, board, agent).map_err(super::read::hidden)?;
    }
    let (mut items, next) = if let Some(recipient) = query.search.waiting_on {
        match query.sort {
            ItemSort::Rank => ranked(c, query, request, member, recipient)?,
            ItemSort::Activity | ItemSort::Waiting => ordered(
                c,
                query,
                request,
                source(query, member, recipient, query.sort == ItemSort::Waiting)?,
            )?,
        }
    } else {
        match query.sort {
            ItemSort::Rank => general_ranked(c, query, request, member)?,
            ItemSort::Activity => {
                ordered(c, query, request, general_source(query, member, false)?)?
            }
            ItemSort::Waiting => return Err(invalid("sort waiting requires waiting_on")),
        }
    };
    if let Some(agent) = member {
        relations::redact(c, &mut items, agent)?;
    }
    Ok(Page {
        items,
        next,
        cursor: head(c, store)?,
    })
}
