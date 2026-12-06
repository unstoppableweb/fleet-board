//! `board task|project query` and `board task list --filter`: the filter
//! language run by the daemon's `query_items`. The CLI sends
//! the filter text; the daemon parses, resolves and evaluates it. The CLI
//! never evaluates a predicate itself.

use anyhow::Result;
use board_client::{Client, ClientError};
use board_core::filter::{self, Condition, FilterExpr, FilterField, FilterOp, QueryOrder, Term};
use board_core::limits::MAX_FILTER_TEXT_BYTES;
use board_core::{
    AgentLookup, AgentState, BoardRef, ItemKind, ItemRef, ItemSort, Label, LabelRef, PageToken,
    StatusRef,
};
use board_protocol::rpc::{
    BoardInfo, GetBoardMethod, GetBoardParams, GetBoardViewMethod, GetBoardViewParams,
    GetItemMethod, GetItemParams, ParseFilterParams, QueryItemsMethod, QueryItemsParams,
    QueryItemsResult, RequestBody,
};
use board_protocol::{ApiError, ErrorCode};
use serde::Deserialize as _;
use serde_json::{Value, json};

use crate::App;
use crate::args::{Command, Item, Page, QueryArgs, Task};

/// The most boards one query names (`-b/--board`); the daemon's limit too.
const MAX_BOARDS: usize = 200;

/// `board task query` and `board project query`.
pub(crate) async fn run(app: &App, client: &Client, kind: ItemKind, args: QueryArgs) -> Result<u8> {
    let QueryArgs {
        filter,
        all_boards,
        order,
        limit,
        after,
        explain,
    } = args;
    let boards = checked_scope(app, all_boards, order)?;
    // Before the slug lookup of `rank`: a daemon without `query` is
    // `unsupported`, also when a slug is missing. `--explain` needs only
    // `parse_filter`, which `explain` checks.
    if !explain {
        require_query(client)?;
    }
    if order.is_some_and(QueryOrder::needs_one_board) {
        refuse_rank_across(client, &boards).await?;
    }
    if explain {
        return crate::filter::explain(app, client, filter, boards, all_boards).await;
    }
    let text = match filter {
        Some(raw) => filter_text(raw).await?,
        None => String::new(),
    };
    let result = client
        .call::<QueryItemsMethod>(QueryItemsParams {
            boards,
            all_boards,
            kind,
            filter: Some(text.clone()),
            filter_expr: None,
            order,
            limit,
            today: first_page_today(after.as_deref()),
            after: after.map(PageToken),
            // CLI-1 sends no grouping; grouped pages are CLI-2.
            group_by: None,
            sub_group_by: None,
            group: None,
            sub_group: None,
        })
        .await?;
    let page = flat_page(client, result, &text).await?;
    if app.json {
        println!("{}", serde_json::to_string(&page)?);
    } else {
        crate::output::render(client, &page, "query").await;
    }
    Ok(0)
}

/// The `today` of a query: on the first page, this machine's local date, so
/// `due:overdue`, `due:soon` and the rows' due marks use one date. A later
/// page sends none: its token carries the first page's date, and the daemon
/// refuses another one. A local date more than one day from the daemon's UTC
/// date is the daemon's `invalid_request`.
fn first_page_today(after: Option<&str>) -> Option<board_core::DueDate> {
    after
        .is_none()
        .then(crate::args::local_today)
        .and_then(Result::ok)
}

/// A flat query page as the CLI prints it: `{items, next: TOKEN|null,
/// cursor, filter: {canonical, conditions}}`. `query_items` returns no
/// filter, so `filter` is the board-core grammar's canonical form of `text`,
/// the text that the daemon ran; for text that only a newer daemon grammar
/// reads, it is the daemon's `parse_filter`, as the daemon's JSON.
async fn flat_page(client: &Client, result: QueryItemsResult, text: &str) -> Result<Value> {
    let filter = if let Ok(expr) = filter::parse(text) {
        json!({"canonical": filter::print(&expr), "conditions": expr.all})
    } else {
        let parsed = parse_filter_json(client, text).await?;
        // A reply of another shape is a protocol error.
        let (Some(canonical), Some(all)) = (
            parsed.get("canonical").filter(|value| value.is_string()),
            parsed
                .pointer("/filter/all")
                .filter(|value| value.is_array()),
        ) else {
            return Err(ClientError::Protocol(
                "invalid result for method `parse_filter`".to_owned(),
            )
            .into());
        };
        json!({"canonical": canonical, "conditions": all})
    };
    let mut page = serde_json::to_value(result)?;
    if page.get("next").is_none() {
        page["next"] = Value::Null;
    }
    page["filter"] = filter;
    Ok(page)
}

/// The daemon's `parse_filter` of `text`, with no scope, as JSON: a newer
/// daemon grammar can give a field or an op that the CLI's types do not
/// have, and a typed decode would then lose a page that the daemon ran.
async fn parse_filter_json(client: &Client, text: &str) -> Result<Value> {
    let body = RequestBody::ParseFilter(ParseFilterParams {
        text: text.to_owned(),
        boards: Vec::new(),
        all_boards: false,
    });
    Ok(client.call_body(body, None).await?)
}

/// A filter condition as the overlap check reads it: the field, the key,
/// and the condition's text for the refusal.
type FieldTerm = (FilterField, Option<String>, String);

/// The conditions of a parsed filter, groups flattened.
fn expr_fields(expr: &FilterExpr) -> Vec<FieldTerm> {
    expr.all
        .iter()
        .flat_map(|term| match term {
            Term::Condition(condition) => std::slice::from_ref(condition),
            Term::Any { any } => any.as_slice(),
        })
        .map(|condition| (condition.field, condition.key.clone(), one_term(condition)))
        .collect()
}

/// The conditions of a `parse_filter` structure (JSON) on a field that the
/// CLI's grammar knows, groups flattened. A field of a newer grammar is left
/// out: it is not the field of a `task list` flag. An op of a newer grammar
/// on a known field is kept, with the condition's JSON as its text: the
/// field decides an overlap, not the op.
fn known_fields(filter: &Value) -> Vec<FieldTerm> {
    let terms = filter["all"].as_array().into_iter().flatten();
    let conditions = terms.flat_map(|term| match term["any"].as_array() {
        Some(any) => any.iter().collect::<Vec<_>>(),
        None => vec![term],
    });
    conditions
        .filter_map(|condition| match Condition::deserialize(condition) {
            Ok(known) => Some((known.field, known.key.clone(), one_term(&known))),
            Err(_) => Some((
                FilterField::deserialize(&condition["field"]).ok()?,
                condition["key"].as_str().map(str::to_owned),
                condition.to_string(),
            )),
        })
        .collect()
}

/// A filter argument, with `-` read from stdin. A filter is at most
/// `MAX_FILTER_TEXT_BYTES`, so stdin is read to one byte more and no further:
/// a larger input exits 64 before the CLI keeps or parses all of it.
pub(crate) async fn filter_text(raw: String) -> Result<String> {
    use std::io::Read as _;
    if raw != "-" {
        return Ok(raw);
    }
    let bytes = tokio::task::spawn_blocking(|| {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(MAX_FILTER_TEXT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    })
    .await
    .map_err(anyhow::Error::from)?
    .map_err(|error| anyhow::Error::from(error).context("read stdin"))?;
    if bytes.len() > MAX_FILTER_TEXT_BYTES {
        // The error that the daemon gives for the same text as an argument.
        return Err(ApiError::with_details(
            ErrorCode::InvalidRequest,
            format!("A filter is at most {MAX_FILTER_TEXT_BYTES} bytes."),
            Some(json!({"position": MAX_FILTER_TEXT_BYTES, "expected": "a shorter filter"})),
            false,
        )
        .into());
    }
    String::from_utf8(bytes)
        .map_err(|_| ApiError::invalid_request("the filter on stdin is not UTF-8").into())
}

/// The checks of `task|project query` and `task list --filter` that need no
/// daemon. `main` runs them before it reads credentials and connects, so a
/// bad query exits 64 with no credentials and no daemon. This reads a
/// `task list --filter -` filter from stdin and puts its text in the command.
pub(crate) async fn preflight(app: &App, command: &mut Command) -> Result<()> {
    let (kind, item) = match command {
        Command::Task {
            command: Task::Item(item),
        } => (ItemKind::Task, item),
        Command::Project { command: item } => (ItemKind::Project, item),
        _ => return Ok(()),
    };
    if let Item::Query(args) = item {
        checked_scope(app, args.all_boards, args.order)?;
    } else if let Item::List {
        all_boards: false,
        filter: Some(filter),
        ..
    } = item
    {
        *filter = filter_text(std::mem::take(filter)).await?;
        checked_list(app, kind, item)?;
    }
    Ok(())
}

/// The boards of a query, with the `rank` order refused when the references
/// surely name more than one board: `--all-boards` or two ids (`scope` drops
/// repeats). A slug and an id, or a board's slug and its former slug (an
/// alias), can name one board, so `refuse_rank_across` checks them after the
/// connection.
fn checked_scope(app: &App, all_boards: bool, order: Option<QueryOrder>) -> Result<Vec<BoardRef>> {
    let boards = scope(app, all_boards)?;
    let ids = boards
        .iter()
        .filter(|board| matches!(board, BoardRef::Id(_)))
        .count();
    if (all_boards || ids > 1) && order.is_some_and(QueryOrder::needs_one_board) {
        return Err(rank_refused());
    }
    Ok(boards)
}

/// Refuses `rank` when the references that `checked_scope` let through name
/// two different boards. A board named by its slug, a former slug and its id
/// counts as one.
async fn refuse_rank_across(client: &Client, boards: &[BoardRef]) -> Result<()> {
    if boards.len() < 2 {
        return Ok(());
    }
    let mut ids = Vec::with_capacity(boards.len());
    for board in boards {
        let id = match board {
            BoardRef::Id(id) => *id,
            BoardRef::Slug(_) => {
                client
                    .call::<GetBoardMethod>(GetBoardParams {
                        board: board.clone(),
                    })
                    .await?
                    .board
                    .id
            }
        };
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if ids.len() > 1 {
        return Err(rank_refused());
    }
    Ok(())
}

/// The boards of a query: every readable board (`--all-boards`), or the
/// `-b/--board` boards (or `BOARD_SLUG`), at least one and at most 200.
fn scope(app: &App, all_boards: bool) -> Result<Vec<BoardRef>> {
    if all_boards {
        if app.board_explicit {
            return Err(crate::filter::two_scopes());
        }
        // `--all-boards` replaces a BOARD_SLUG default.
        return Ok(Vec::new());
    }
    let mut boards: Vec<BoardRef> = Vec::with_capacity(app.boards.len());
    for board in &app.boards {
        if !boards.contains(board) {
            boards.push(board.clone());
        }
    }
    if boards.is_empty() {
        // The usual "provide -b/--board or BOARD_SLUG" refusal.
        app.board()?;
    }
    if boards.len() > MAX_BOARDS {
        return Err(ApiError::invalid_request(format!(
            "a query names at most {MAX_BOARDS} boards with -b/--board; use --all-boards"
        ))
        .into());
    }
    Ok(boards)
}

fn rank_refused() -> anyhow::Error {
    ApiError::invalid_request("manual order exists only within one status column of one board")
        .into()
}

fn require_query(client: &Client) -> Result<()> {
    if client
        .welcome()
        .manifest
        .has_feature(board_protocol::feature::QUERY)
    {
        Ok(())
    } else {
        Err(ClientError::Unsupported("daemon does not support query; upgrade boardd".into()).into())
    }
}

/// A `task list --filter` command after its local checks.
struct ListQuery<'a> {
    board: BoardRef,
    terms: Vec<(&'static str, Condition)>,
    /// The filter text (`preflight` has read a `-` from stdin).
    text: &'a str,
    page: &'a Page,
}

/// The local checks of `task list [flags] --filter FILTER`: the task-only
/// flags, the sort, the board, the flags as filter terms, and a flag and a
/// filter term on the same field (when the CLI's grammar parses the filter).
fn checked_list<'a>(app: &App, kind: ItemKind, item: &'a Item) -> Result<ListQuery<'a>> {
    let Item::List {
        sort,
        filter: Some(text),
        page,
        project,
        parent,
        ..
    } = item
    else {
        anyhow::bail!("not a task list --filter command");
    };
    // The refusal of `list_items` (the path without --filter) for a project list.
    if kind == ItemKind::Project && (project.is_some() || parent.is_some()) {
        return Err(
            ApiError::invalid_request("project, parent and blocked are task-only filters").into(),
        );
    }
    if *sort == Some(ItemSort::Activity) {
        return Err(ApiError::invalid_request(
            "--sort activity does not work with --filter; use `task query --order` for the orders of a query",
        )
        .into());
    }
    let board = app.board()?;
    let terms = flag_terms(app, item)?;
    if !terms.is_empty()
        && let Ok(expr) = filter::parse(text)
    {
        refuse_overlap(&terms, &expr_fields(&expr))?;
    }
    Ok(ListQuery {
        board,
        terms,
        text,
        page,
    })
}

/// `task list [flags] --filter FILTER`: the flags become filter terms, AND-ed
/// with the filter, and `query_items` runs the result on the list's board.
/// `main` runs `preflight` first. Returns the page, rendered with the verb
/// `query`.
pub(crate) async fn list(app: &App, client: &Client, kind: ItemKind, item: &Item) -> Result<Value> {
    let ListQuery {
        board,
        terms: flag_terms,
        text,
        page,
    } = checked_list(app, kind, item)?;
    require_query(client)?;
    // The lookup of the exact terms and the query are two reads: a status or
    // a label that changes between them can make a value name two entries.
    // The catalog is read again after the query; a change redoes both.
    for _ in 0..CATALOG_ROUNDS {
        let mut terms = flag_terms.clone();
        let seen = exact_terms(app, client, &board, kind, item, &mut terms).await?;
        // A filter the CLI's grammar rejects goes alone to the daemon's
        // `parse_filter` first: the daemon's error then points into the filter,
        // not into the flag terms after it (an unclosed quote would take them
        // in), and a newer daemon grammar still applies.
        if !terms.is_empty() && filter::parse(text).is_err() {
            let parsed = parse_filter_json(client, text).await?;
            refuse_overlap(&terms, &known_fields(&parsed["filter"]))?;
        }
        let flags_text = filter::print(&FilterExpr {
            all: terms
                .into_iter()
                .map(|(_, condition)| Term::Condition(condition))
                .collect(),
        });
        // The filter comes first, so the daemon's error positions point into it.
        let query_text = match (text.trim().is_empty(), flags_text.is_empty()) {
            (_, true) => text.to_owned(),
            (true, false) => flags_text,
            (false, false) => format!("{text} {flags_text}"),
        };
        let result = client
            .call::<QueryItemsMethod>(QueryItemsParams {
                boards: vec![board.clone()],
                all_boards: false,
                kind,
                filter: Some(query_text.clone()),
                filter_expr: None,
                order: None,
                limit: page.limit,
                today: first_page_today(page.after.as_deref()),
                after: page.after.clone().map(PageToken),
                group_by: None,
                sub_group_by: None,
                group: None,
                sub_group: None,
            })
            .await?;
        if seen.unchanged(client, &board).await? {
            return flat_page(client, result, &query_text).await;
        }
    }
    Err(ApiError::unavailable(
        "the board's statuses or labels kept changing during the query; retry",
        true,
    )
    .into())
}

/// How many times `task list --filter` looks up its exact terms and queries
/// while the board's statuses or labels change under it.
const CATALOG_ROUNDS: usize = 3;

/// What the lookup of the exact terms read: the id and name of the board's
/// statuses of both kinds, and the id, name and group of its labels, each only
/// when a flag asked for it.
#[derive(Default)]
struct Catalog {
    statuses: Option<Vec<(String, String)>>,
    labels: Option<Vec<(String, String, Option<String>)>>,
}

impl Catalog {
    /// Whether the board still has what the lookup read.
    async fn unchanged(&self, client: &Client, board: &BoardRef) -> Result<bool> {
        if let Some(before) = &self.statuses
            && status_snapshot(&read_statuses(client, board).await?) != *before
        {
            return Ok(false);
        }
        if let Some(before) = &self.labels
            && label_snapshot(&read_labels(client, board).await?) != *before
        {
            return Ok(false);
        }
        Ok(true)
    }
}

/// The id and name of each status of both kinds.
fn status_snapshot(info: &BoardInfo) -> Vec<(String, String)> {
    info.task_statuses
        .iter()
        .chain(&info.project_statuses)
        .map(|status| (status.id.to_string(), status.name.to_string()))
        .collect()
}

/// The id, name and group of each label.
fn label_snapshot(labels: &[Label]) -> Vec<(String, String, Option<String>)> {
    labels
        .iter()
        .map(|label| {
            (
                label.id.to_string(),
                label.name.to_string(),
                label.group.as_ref().map(ToString::to_string),
            )
        })
        .collect()
}

/// The board's statuses of both kinds.
async fn read_statuses(client: &Client, board: &BoardRef) -> Result<BoardInfo> {
    Ok(client
        .call::<GetBoardMethod>(GetBoardParams {
            board: board.clone(),
        })
        .await?)
}

/// Every label of the board, in one read: the board view returns the whole
/// list from one snapshot, so a label that is renamed between two pages
/// cannot be skipped.
async fn read_labels(client: &Client, board: &BoardRef) -> Result<Vec<Label>> {
    let view = client
        .call::<GetBoardViewMethod>(GetBoardViewParams {
            board: board.clone(),
            kind: ItemKind::Task,
            per_status: Some(1),
        })
        .await?;
    Ok(view.labels)
}

/// The `--status`, `--project`, `--parent` and `--label` terms made to select
/// what `task list` without `--filter` selects. A status must be one of the
/// board's statuses of `kind`, with the same error, and goes as a value that
/// names that status only (`exact_value`). A project or parent reference
/// becomes the item's id after the same kind check and with the same errors.
/// A label becomes a value that names that label only: a filter term on a
/// label group also matches the group's member labels (by name or by id), so
/// a group label that has members is refused, not widened.
async fn exact_terms(
    app: &App,
    client: &Client,
    board: &BoardRef,
    kind: ItemKind,
    item: &Item,
    terms: &mut [(&'static str, Condition)],
) -> Result<Catalog> {
    let Item::List {
        status,
        project,
        parent,
        label,
        ..
    } = item
    else {
        return Ok(Catalog::default());
    };
    let mut seen = Catalog::default();
    let mut status = match status {
        Some(status) => {
            let (value, statuses) = checked_status(client, board, kind, status).await?;
            seen.statuses = Some(statuses);
            Some(value)
        }
        None => None,
    };
    for (name, condition) in terms {
        let value = match (*name, project, parent, label) {
            ("--status", ..) => match status.take() {
                Some(value) => value,
                None => continue,
            },
            ("--project", Some(raw), _, _) => {
                checked_ref(
                    app,
                    client,
                    raw,
                    ItemKind::Project,
                    "expected a project item reference",
                )
                .await?
            }
            ("--parent", _, Some(raw), _) => {
                checked_ref(
                    app,
                    client,
                    raw,
                    ItemKind::Task,
                    "expected a task reference",
                )
                .await?
            }
            ("--label", _, _, Some(label)) => {
                let (value, labels) =
                    exact_label(client, board, label, &one_term(condition)).await?;
                seen.labels = Some(labels);
                value
            }
            _ => continue,
        };
        condition.values = vec![value];
    }
    Ok(seen)
}

/// The filter value of a `--status` that names one of the board's statuses
/// of `kind` (see `exact_value`). Refuses a status that names none, with the
/// error of `list_items` (the path without --filter): the filter language
/// resolves a status of either kind, so a project status on a task list
/// would give an empty page, not an error.
async fn checked_status(
    client: &Client,
    board: &BoardRef,
    kind: ItemKind,
    status: &StatusRef,
) -> Result<(String, Vec<(String, String)>)> {
    let info = read_statuses(client, board).await?;
    let statuses = match kind {
        ItemKind::Project => &info.project_statuses,
        _ => &info.task_statuses,
    };
    // The match of `list_items`' status lookup: the id, or the name in any ASCII case.
    let found = statuses
        .iter()
        .find(|candidate| match status {
            StatusRef::Id(id) => candidate.id == *id,
            StatusRef::Name(name) => candidate.name.as_str().eq_ignore_ascii_case(name.as_str()),
        })
        .ok_or_else(|| ApiError::not_found("status not found"))?;
    // The match of the filter language: the name in any ASCII case, or the id.
    let hits = |value: &str| {
        info.task_statuses
            .iter()
            .chain(&info.project_statuses)
            .filter(|s| s.name.as_str().eq_ignore_ascii_case(value) || s.id.to_string() == value)
            .count()
    };
    let value = exact_value([found.id.to_string(), found.name.to_string()], hits)
        .ok_or_else(|| ambiguous("--status", &status.to_string(), "status"))?;
    Ok((value, status_snapshot(&info)))
}

/// The first of `candidates` (an entry's id, then its name) that the filter
/// language resolves to one entry only: it resolves a status or a label by
/// its name OR its id, so an id that is also the name of another entry would
/// select both. `hits` counts the entries that a value resolves to.
fn exact_value(
    candidates: impl IntoIterator<Item = String>,
    hits: impl Fn(&str) -> usize,
) -> Option<String> {
    candidates.into_iter().find(|value| hits(value) == 1)
}

/// The refusal of a flag whose entry has no value that names it alone.
fn ambiguous(flag: &str, value: &str, what: &str) -> anyhow::Error {
    ApiError::invalid_request(format!(
        "{flag} {value} with --filter: the filter language matches a {what} by name or id, and another {what} is named like this {what}'s id and its name; use task list without --filter"
    ))
    .into()
}

/// The id of the item that `raw` names, refused with `wrong` (the text of
/// `list_items`) when it is not of `kind`.
async fn checked_ref(
    app: &App,
    client: &Client,
    raw: &str,
    kind: ItemKind,
    wrong: &str,
) -> Result<String> {
    let card = client
        .call::<GetItemMethod>(GetItemParams {
            item: app.item(raw)?,
        })
        .await?
        .item
        .card;
    if card.kind != kind {
        return Err(ApiError::invalid_request(wrong).into());
    }
    Ok(ItemRef::Id(card.id).to_string())
}

/// The board label that `label` names, as a filter value that matches that
/// label only (see `exact_value`). Refuses a label that names none, with the
/// error of `list_items` (the path without --filter): the filter language
/// would match the text as another label's name.
async fn exact_label(
    client: &Client,
    board: &BoardRef,
    label: &LabelRef,
    term: &str,
) -> Result<(String, Vec<(String, String, Option<String>)>)> {
    let labels = read_labels(client, board).await?;
    let Some(found) = labels.iter().find(|candidate| match label {
        LabelRef::Id(id) => candidate.id == *id,
        LabelRef::Name(name) => candidate.name.fold() == name.fold(),
    }) else {
        return Err(ApiError::not_found("label; run board label create not found").into());
    };
    // A label that joins the group between this read and the query is caught
    // by the second read of the catalog (`Catalog::unchanged`).
    if labels
        .iter()
        .any(|member| member.group.as_ref() == Some(&found.id))
    {
        return Err(ApiError::invalid_request(format!(
            "--label {label} with --filter names a label group: the filter language matches a group's member labels too; use {term} in the filter for the group and its members, or task list without --filter for the group label alone"
        ))
        .into());
    }
    // The match of the filter language: the name in Unicode lowercase, or the id.
    let hits = |value: &str| {
        let folded = value.to_lowercase();
        labels
            .iter()
            .filter(|l| l.name.fold() == folded || l.id.to_string() == value)
            .count()
    };
    // A name `none` is the filter language's "no labels", never the name.
    let candidates = [found.id.to_string(), found.name.to_string()]
        .into_iter()
        .filter(|value| !is_none_keyword(value));
    let value = exact_value(candidates, hits)
        .ok_or_else(|| ambiguous("--label", &label.to_string(), "label"))?;
    Ok((value, label_snapshot(&labels)))
}

/// Each `task list` flag as one condition, with the flag's name.
fn flag_terms(app: &App, item: &Item) -> Result<Vec<(&'static str, Condition)>> {
    let Item::List {
        status,
        owner,
        unowned,
        mine,
        subscribed,
        project,
        label,
        parent,
        blocked,
        unblocked,
        pull_request,
        repo,
        field,
        stale,
        owner_state,
        ..
    } = item
    else {
        return Ok(Vec::new());
    };
    let is = |field, value: String| Condition {
        field,
        key: None,
        op: FilterOp::Is,
        values: vec![value],
    };
    let flag = |field, op| Condition {
        field,
        key: None,
        op,
        values: Vec::new(),
    };
    let mut terms = Vec::new();
    if let Some(status) = status {
        terms.push(("--status", is(FilterField::Status, status.to_string())));
    }
    if let Some(owner) = owner {
        // The filter language reads `@me` as the caller, not an agent named me.
        if matches!(owner, AgentLookup::Name(name) if name.to_string().eq_ignore_ascii_case("me")) {
            return Err(ApiError::invalid_request(
                "--owner me with --filter would select the caller: in the filter language @me is the caller; use owner:@me in the filter (or --mine) for the caller, or the agent's id (agt_...) for an agent named me",
            )
            .into());
        }
        terms.push(("--owner", is(FilterField::Owner, owner.to_string())));
    }
    if *unowned {
        terms.push(("--unowned", flag(FilterField::Owner, FilterOp::Empty)));
    }
    if *mine {
        terms.push(("--mine", is(FilterField::Owner, "@me".to_owned())));
    }
    if *subscribed {
        terms.push((
            "--subscribed",
            is(FilterField::Subscriber, "@me".to_owned()),
        ));
    }
    if let Some(project) = project {
        terms.push((
            "--project",
            is(FilterField::Project, app.item(project)?.to_string()),
        ));
    }
    if let Some(label) = label {
        let label = label.to_string();
        if is_none_keyword(&label) {
            return Err(ApiError::invalid_request(
                "--label none with --filter would select cards with no labels: in the filter language none means \"empty\"; use label:none in the filter for that, or the label's id (lbl_...) for a label named none",
            )
            .into());
        }
        terms.push(("--label", is(FilterField::Label, label)));
    }
    if let Some(parent) = parent {
        terms.push((
            "--parent",
            is(FilterField::Parent, app.item(parent)?.to_string()),
        ));
    }
    if *blocked {
        terms.push(("--blocked", flag(FilterField::Blocked, FilterOp::True)));
    }
    if *unblocked {
        terms.push(("--unblocked", flag(FilterField::Blocked, FilterOp::False)));
    }
    if let Some(pull_request) = pull_request {
        terms.push(("--pr", is(FilterField::Pr, pull_request.to_string())));
    }
    if let Some(repo) = repo {
        terms.push(("--repo", is(FilterField::Repo, repo.to_string())));
    }
    for field in field {
        let value = field.value.to_string();
        if is_none_keyword(&value) {
            return Err(ApiError::invalid_request(format!(
                "--field {key}=none with --filter would select cards where {key} is not set: in the filter language none means \"empty\"; use field.{key}:none in the filter for that, or task list without --filter to match the value none",
                key = field.key
            ))
            .into());
        }
        terms.push((
            "--field",
            Condition {
                field: FilterField::Field,
                key: Some(field.key.to_string()),
                op: FilterOp::Is,
                values: vec![value],
            },
        ));
    }
    if let Some(stale) = *stale {
        let duration = minutes_text(stale).ok_or_else(|| {
            ApiError::invalid_request(
                "--stale with --filter takes whole minutes (30m, 2h, 1d): the filter language has minute resolution (no seconds), and the CLI does not round a cutoff; use task list without --filter for seconds",
            )
        })?;
        terms.push((
            "--stale",
            Condition {
                field: FilterField::Stale,
                key: None,
                op: FilterOp::LongerThan,
                values: vec![duration],
            },
        ));
    }
    if let Some(state) = owner_state {
        let state = match state {
            AgentState::Active => "active",
            AgentState::Disabled => "disabled",
            AgentState::Unknown => {
                return Err(
                    ApiError::invalid_request("--owner-state is active or disabled").into(),
                );
            }
        };
        terms.push((
            "--owner-state",
            is(FilterField::OwnerState, state.to_owned()),
        ));
    }
    Ok(terms)
}

/// Whether a flag value is the filter language's `none` (any case), which
/// on `label` and `field.KEY` means "empty", not the value.
fn is_none_keyword(value: &str) -> bool {
    value.eq_ignore_ascii_case("none")
}

/// A duration in the filter language's largest whole unit (`m`, `h`, `d`,
/// `w`), `0m` for zero, or `None` for a duration that is not whole minutes.
fn minutes_text(secs: u64) -> Option<String> {
    if secs == 0 {
        return Some("0m".to_owned());
    }
    [(604_800, 'w'), (86_400, 'd'), (3_600, 'h'), (60, 'm')]
        .into_iter()
        .find(|(unit, _)| secs.is_multiple_of(*unit))
        .map(|(unit, name)| format!("{}{name}", secs / unit))
}

/// Whether a field has one value on an item, so a flag and a filter term on
/// it would contradict or repeat each other rather than narrow.
fn single_valued(field: FilterField) -> bool {
    matches!(
        field,
        FilterField::Status
            | FilterField::Owner
            | FilterField::Project
            | FilterField::Parent
            | FilterField::Blocked
            | FilterField::Field
            | FilterField::Stale
            | FilterField::OwnerState
    )
}

/// Refuses a flag and a filter term on the same single-valued field, naming
/// both, before the query.
fn refuse_overlap(terms: &[(&'static str, Condition)], fields: &[FieldTerm]) -> Result<()> {
    for (field, key, term) in fields {
        if !single_valued(*field) {
            continue;
        }
        if let Some((name, _)) = terms
            .iter()
            .find(|(_, flag)| flag.field == *field && flag.key == *key)
        {
            return Err(ApiError::invalid_request(format!(
                "{name} and the filter term {term} both set the same field; use one of them"
            ))
            .into());
        }
    }
    Ok(())
}

/// One condition in canonical text, through the grammar's one printer.
fn one_term(condition: &Condition) -> String {
    filter::print(&FilterExpr {
        all: vec![Term::Condition(condition.clone())],
    })
}
