//! `board filter parse`: the filter language checked by the
//! daemon's one parser. The CLI never parses filters itself; it sends the
//! text and prints what `parse_filter` returns.

use anyhow::Result;
use board_client::{Client, ClientError};
use board_core::BoardRef;
use board_core::filter::{self, Condition, FilterExpr, PredicateClass, Term};
use board_protocol::{
    ApiError,
    rpc::{ParseFilterMethod, ParseFilterParams, ParseFilterResult},
};

use crate::App;
use crate::args::Filter;

pub(crate) async fn run(app: &App, client: &Client, command: Filter) -> Result<u8> {
    let Filter::Parse { filter, all_boards } = command;
    if all_boards && app.board_explicit {
        return Err(two_scopes());
    }
    // `--all-boards` replaces a BOARD_SLUG default; otherwise the boards in
    // scope (explicit or BOARD_SLUG) resolve names, and none means syntax only.
    let boards = if all_boards {
        Vec::new()
    } else {
        app.boards.clone()
    };
    explain(app, client, filter, boards, all_boards).await
}

/// The refusal of `--all-boards` next to an explicit `-b/--board`.
pub(crate) fn two_scopes() -> anyhow::Error {
    ApiError::invalid_request("choose one scope: -b/--board BOARD (repeatable) or --all-boards")
        .into()
}

/// Sends `filter` (`-` reads stdin) to `parse_filter` with a scope and prints
/// the result: `board filter parse`, and `board task query --explain`.
pub(crate) async fn explain(
    app: &App,
    client: &Client,
    filter: Option<String>,
    boards: Vec<BoardRef>,
    all_boards: bool,
) -> Result<u8> {
    if !client.welcome().manifest.has_method("parse_filter") {
        return Err(ClientError::Unsupported("daemon does not support parse_filter".into()).into());
    }
    let text = match filter {
        Some(raw) => crate::query::filter_text(raw).await?,
        None => String::new(),
    };
    let scoped = all_boards || !boards.is_empty();
    let result = client
        .call::<ParseFilterMethod>(ParseFilterParams {
            text,
            boards,
            all_boards,
        })
        .await?;
    if app.json {
        println!("{}", serde_json::to_string(&result)?);
    } else {
        render(&result, scoped, all_boards);
    }
    Ok(0)
}

/// Prints the filter for a terminal: the filter text (from stdin too) can
/// hold terminal and direction controls, so it goes through `safe_text`.
fn render(result: &ParseFilterResult, scoped: bool, all_boards: bool) {
    use crate::output::safe_text;
    if result.filter.all.is_empty() {
        println!("filter: (no conditions)");
    } else {
        println!("filter: {}", safe_text(&result.canonical));
    }
    // `classes` lists every condition in order, groups included.
    let mut classes = result.classes.iter();
    let mut line = |indent: &str, condition: &Condition| {
        let class = match classes.next() {
            Some(PredicateClass::Card) => "card",
            Some(PredicateClass::Server) => "server",
            None => "-",
        };
        println!("{indent}{class:<7}{}", safe_text(&one(condition)));
    };
    for term in &result.filter.all {
        match term {
            Term::Condition(condition) => line("  ", condition),
            Term::Any { any } => {
                println!("  any of:");
                for condition in any {
                    line("    ", condition);
                }
            }
        }
    }
    println!(
        "scope: {}",
        match (scoped, all_boards) {
            (false, _) => "syntax only (pass -b or --all-boards to resolve names)",
            (true, true) => "names resolved on every readable board",
            (true, false) => "names resolved on the given boards",
        }
    );
}

/// One condition in canonical text, through the grammar's one printer.
fn one(condition: &Condition) -> String {
    // `print` takes a whole filter; the clone builds a one-condition filter
    // (at most MAX_FILTER_CONDITIONS per call, for display only).
    filter::print(&FilterExpr {
        all: vec![Term::Condition(condition.clone())],
    })
}
