//! Human output is intentionally terse; JSON output bypasses this module.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;

use board_client::Client;
use board_core::BoardRef;
use board_core::Timestamp;
pub(crate) use board_core::text::escape_terminal_text as safe_text;
use board_core::text::needs_terminal_escape as needs_escape;
use board_protocol::EventEnvelope;
use board_protocol::rpc::{GetBoardMethod, GetBoardParams};
use serde_json::Value;

/// The warning for a name the daemon did not resolve. The escape hint only for a name nobody
/// has (`unknown`): a `disabled` or over-`limit` name was meant as a mention, so escaping it
/// is not the fix.
fn unresolved_warning(name: &str, reason: &str) -> String {
    let hint = if reason == "unknown" {
        " (escape with \\@ or backticks)"
    } else {
        ""
    };
    format!("warning: unresolved mention @{name} ({reason}); it stays plain text{hint}")
}

fn text(value: &Value, key: &str) -> String {
    let value = value
        .get(key)
        .filter(|v| !v.is_null())
        .map_or_else(String::new, |v| {
            v.as_str().map_or_else(|| v.to_string(), str::to_owned)
        });
    safe_text(&value)
}

fn last_seen(presence: &Value) -> String {
    presence
        .get("last_seen_at")
        .and_then(Value::as_i64)
        .map_or_else(|| "never".to_owned(), age)
}

/// How long ago `at` (unix ms) was: `now`, `5m ago`, `2h ago` or `3d ago`.
fn age(at: i64) -> String {
    let elapsed = Timestamp::now().0.saturating_sub(at).max(0) / 1_000;
    match elapsed {
        0..60 => "now".to_owned(),
        60..3_600 => format!("{}m ago", elapsed / 60),
        3_600..86_400 => format!("{}h ago", elapsed / 3_600),
        _ => format!("{}d ago", elapsed / 86_400),
    }
}

/// The short delivery mark of an agent or member `delivery` summary:
/// `reachable` or `unreachable (degraded)`, then
/// `last delivered 5m ago` or `last failed 2h ago`. `None` when the daemon
/// sent no summary (the caller may not see it, or an older daemon).
pub(crate) fn delivery_mark(delivery: &Value) -> Option<String> {
    let delivery = delivery.as_object()?;
    let reachable = delivery.get("reachable").and_then(Value::as_bool)?;
    let reach = if reachable {
        "reachable".to_owned()
    } else {
        let state = match delivery.get("state").and_then(Value::as_str) {
            Some("no_channel") => "no channel".to_owned(),
            Some("inactive") => "disabled or expired".to_owned(),
            Some(state) => safe_text(state),
            None => "unknown".to_owned(),
        };
        format!("unreachable ({state})")
    };
    let mut last_part = String::new();
    if let Some(last) = delivery.get("last").filter(|last| last.is_object())
        && let Some(at) = last.get("at").and_then(Value::as_i64)
    {
        let result = match last.get("result").and_then(Value::as_str) {
            Some("delivered") => "delivered",
            Some("failed") => "failed",
            _ => "finished",
        };
        let when = match age(at).as_str() {
            "now" => "just now".to_owned(),
            other => other.to_owned(),
        };
        last_part = format!(", last {result} {when}");
    }
    Some(format!("{reach}{last_part}"))
}

/// ` delivery: <mark>` for the end of a list line, or nothing.
fn delivery_suffix(delivery: &Value) -> String {
    delivery_mark(delivery).map_or_else(String::new, |mark| format!(" delivery: {mark}"))
}

fn expiry(agent: &Value) -> String {
    let Some(at) = agent.get("expires_at").and_then(Value::as_i64) else {
        return "-".to_owned();
    };
    let millis = at.saturating_sub(Timestamp::now().0);
    if millis <= 0 {
        return "expired".to_owned();
    }
    let mut seconds = millis.saturating_add(999) / 1_000;
    let mut parts = Vec::new();
    for (unit, width) in [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)] {
        let amount = seconds / width;
        if amount > 0 {
            parts.push(format!("{amount}{unit}"));
            seconds %= width;
            if parts.len() == 2 {
                break;
            }
        }
    }
    format!("in {}", parts.join(""))
}

pub(crate) fn render_agent_list(items: &[Value]) {
    println!("NAME ID KIND STATE LAST SEEN PARENT EXPIRES");
    for agent in items {
        let presence = &agent["presence"];
        let state = text(presence, "state");
        let parent = text(&agent["parent"], "name");
        println!(
            "{} {} {} {} {} {} {}{}",
            text(agent, "name"),
            text(agent, "id"),
            text(agent, "kind"),
            if state.is_empty() { "-" } else { &state },
            last_seen(presence),
            if parent.is_empty() { "-" } else { &parent },
            expiry(agent),
            delivery_suffix(&agent["delivery"]),
        );
    }
}

async fn board_info(client: &Client, item: &Value) -> Option<Value> {
    let board: BoardRef = item.get("board_id")?.as_str()?.parse().ok()?;
    serde_json::to_value(
        client
            .call::<GetBoardMethod>(GetBoardParams { board })
            .await
            .ok()?,
    )
    .ok()
}

fn pull_requests(item: &Value) -> String {
    item.get("pull_requests")
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|refs| !refs.is_empty())
        .map_or_else(String::new, |refs| format!(" prs: {refs}"))
}

fn owner_label(item: &Value) -> String {
    let Some(owner) = item.get("owner").filter(|owner| owner.is_object()) else {
        return String::new();
    };
    let mut label = format!(" @{}", text(owner, "name"));
    if let Some(at) = item["owner_active_at"].as_i64() {
        let elapsed = Timestamp::now().0.saturating_sub(at).max(0) / 1_000;
        let age = if elapsed < 60 {
            "now".to_owned()
        } else if elapsed < 3_600 {
            format!("{}m ago", elapsed / 60)
        } else if elapsed < 86_400 {
            format!("{}h ago", elapsed / 3_600)
        } else {
            format!("{}d ago", elapsed / 86_400)
        };
        label.push_str(" active ");
        label.push_str(&age);
    }
    label
}

/// `raw` as one shell word that bash and zsh read back exactly: single-quoted,
/// or, when `raw` holds a character that [`safe_text`] escapes (a title-sorted
/// cursor can hold a direction control), `$'…'` with that character as
/// `\xHH` bytes, so the terminal shows it visibly and a pasted command still
/// sends the exact token.
pub(crate) fn shell_quote(raw: &str) -> String {
    use std::fmt::Write as _;
    if !raw.chars().any(needs_escape) {
        return format!("'{}'", raw.replace('\'', "'\\''"));
    }
    let mut word = String::from("$'");
    for c in raw.chars() {
        if needs_escape(c) {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                let _ = write!(word, "\\x{byte:02x}");
            }
        } else {
            if matches!(c, '\\' | '\'') {
                word.push('\\');
            }
            word.push(c);
        }
    }
    word.push('\'');
    word
}

/// A card's board slug and status name, from its board's info.
fn slug_and_status(item: &Value, board: Option<&Value>) -> (String, String) {
    let slug = board
        .map(|b| text(&b["board"], "slug"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| text(item, "board_id"));
    let statuses = if item["kind"] == "project" {
        "project_statuses"
    } else {
        "task_statuses"
    };
    let status = board
        .and_then(|b| b[statuses].as_array())
        .and_then(|s| s.iter().find(|s| s["id"] == item["status_id"]))
        .map_or_else(|| text(item, "status_id"), |s| text(s, "name"));
    (slug, status)
}

/// A query row: `slug#n [priority] status · owner · title`,
/// then the marks of a list line (estimate, due, pull requests, blocked,
/// waiting), with the due mark against the page's `today`.
fn query_line(item: &Value, board: Option<&Value>, today: Option<board_core::DueDate>) -> String {
    let (slug, status) = slug_and_status(item, board);
    let owner = owner_label(item);
    let owner = owner.trim_start();
    format!(
        "{slug}#{} [{}] {status} · {} · {}{}",
        text(item, "number"),
        text(item, "priority"),
        if owner.is_empty() { "unowned" } else { owner },
        text(item, "title"),
        marks(item, board, "", today)
    )
}

fn item_line(item: &Value, board: Option<&Value>) -> String {
    let (slug, status) = slug_and_status(item, board);
    format!(
        "{slug}#{} {} [{status}]{}",
        text(item, "number"),
        text(item, "title"),
        marks(
            item,
            board,
            &owner_label(item),
            crate::args::local_today().ok()
        )
    )
}

/// The marks after a card line's status: estimate, due (against `today`),
/// `owner` (as `owner_label` gives it, or empty), pull requests, blocked and
/// waiting.
fn marks(
    item: &Value,
    board: Option<&Value>,
    owner: &str,
    today: Option<board_core::DueDate>,
) -> String {
    let prs = pull_requests(item);
    let blocked = item
        .get("open_deps")
        .and_then(Value::as_u64)
        .filter(|count| *count > 0)
        .map_or_else(String::new, |count| format!(" blocked by {count}"));
    let waiting = if let Some(waits) = item["waits"].as_array() {
        let mut summary = String::new();
        for entry in waits {
            let expired = if entry["target_expired"] == true {
                " (expired)"
            } else {
                ""
            };
            let asker = entry.get("asker").map_or_else(String::new, |agent| {
                format!(" (asked by @{})", text(agent, "name"))
            });
            let _ = write!(
                summary,
                " waiting on @{}{expired}{asker} [{}]: {}",
                text(&entry["agent"], "name"),
                text(entry, "wait_id"),
                entry["question_count"].as_u64().map_or_else(
                    || text(entry, "question_preview"),
                    |count| format!("{count} structured question(s)")
                )
            );
        }
        summary
    } else {
        legacy_wait(item)
    };
    let estimate = estimate_label(item, board.map(|b| &b["board"]));
    let due = due_label(item, today);
    let mut marks = format!("{estimate}{due}{owner}{prs}{blocked}{waiting}");
    for name in ["icon", "color"] {
        if let Some(value) = item[name].as_str() {
            let _ = write!(marks, " {name}={value}");
        }
    }
    marks
}

fn legacy_wait(item: &Value) -> String {
    item.get("waiting_on")
        .filter(|agent| agent.is_object())
        .map_or_else(String::new, |agent| {
            let expired = if agent["presence"]["state"].as_str() == Some("expired") {
                " (expired)"
            } else {
                ""
            };
            let asker = item
                .get("waiting_by")
                .filter(|agent| agent.is_object())
                .map_or_else(String::new, |agent| {
                    format!(" (asked by @{})", text(agent, "name"))
                });
            let question = item
                .get("waiting_questions")
                .and_then(Value::as_array)
                .filter(|questions| !questions.is_empty())
                .map_or_else(
                    || text(item, "waiting_question"),
                    |questions| format!("{} structured question(s)", questions.len()),
                );
            format!(
                " waiting on @{}{expired}{asker}: {question}",
                text(agent, "name")
            )
        })
}

/// " est M" or " est 3": the item's estimate, labelled by its
/// board's scale, only while the scale is on. A value off the scale (a scale
/// change keeps it) shows its points; anything malformed shows nothing.
fn estimate_label(item: &Value, board: Option<&Value>) -> String {
    let estimate = item
        .get("estimate")
        .and_then(Value::as_u64)
        .and_then(|points| u8::try_from(points).ok())
        .and_then(|points| board_core::Estimate::try_from(points).ok());
    let scale = board
        .and_then(|board| board["estimate_scale"].as_str())
        .map_or(board_core::EstimateScale::Off, |name| {
            board_core::EstimateScale::parse(name).unwrap_or(board_core::EstimateScale::Unknown)
        });
    match estimate {
        Some(estimate) if scale.is_on() => format!(" est {}", scale.label(estimate)),
        _ => String::new(),
    }
}

/// " due 2026-11-20", with " (overdue)" or " (due soon)" against
/// `today`: this machine's local date, or a query page's `today`. A completed item (one with
/// `completed_at`) gets no mark, as in Linear. Anything malformed shows nothing.
fn due_label(item: &Value, today: Option<board_core::DueDate>) -> String {
    let Some(due) = item
        .get("due")
        .and_then(Value::as_str)
        .and_then(|raw| board_core::DueDate::parse(raw).ok())
    else {
        return String::new();
    };
    let completed = item.get("completed_at").is_some_and(|at| !at.is_null());
    let mark = match today.map(|today| due.mark(today)) {
        Some(board_core::DueMark::Overdue) if !completed => " (overdue)",
        Some(board_core::DueMark::Soon) if !completed => " (due soon)",
        _ => "",
    };
    format!(" due {due}{mark}")
}

fn dependency_ref_label(item: &Value) -> String {
    let number = text(item, "number");
    item.get("board")
        .filter(|board| board.is_object())
        .map_or_else(
            || format!("#{number}"),
            |board| format!("{}#{number}", text(board, "slug")),
        )
}

fn item_field_lines(item: &Value) -> Vec<String> {
    item["fields"]
        .as_object()
        .into_iter()
        .flat_map(|fields| fields.iter())
        .map(|(key, value)| {
            format!(
                "  {}={}",
                safe_text(key),
                safe_text(value.as_str().unwrap_or(""))
            )
        })
        .collect()
}

fn board_appearance(board: &Value) -> String {
    let mut suffix = String::new();
    for field in ["icon", "color"] {
        if let Some(value) = board[field].as_str() {
            suffix.push_str(" · ");
            suffix.push_str(field);
            suffix.push(' ');
            suffix.push_str(&safe_text(value));
        }
    }
    suffix
}

fn format_milestone_counts(counts: &Value) -> String {
    let scope = counts["scope"].as_u64().unwrap_or(0);
    let started = counts["started"].as_u64().unwrap_or(0);
    let completed = counts["completed"].as_u64().unwrap_or(0);
    let pct = if scope == 0 {
        0
    } else {
        (u128::from(completed) * 100 + u128::from(scope) / 2) / u128::from(scope)
    };
    format!("{completed}/{scope} done, {started} started, {pct}%")
}

fn render_milestone(value: &Value, verb: &str) -> bool {
    match verb {
        "milestones" => {
            if let Some(rows) = value["milestones"].as_array() {
                for row in rows {
                    let milestone = &row["milestone"];
                    println!(
                        "{} {} ({})",
                        text(milestone, "id"),
                        text(milestone, "name"),
                        format_milestone_counts(&row["counts"])
                    );
                }
            }
            if let Some(unassigned) = value.get("unassigned").filter(|u| u.is_object()) {
                println!("No milestone ({})", format_milestone_counts(unassigned));
            }
            true
        }
        "milestone" => {
            let milestone = &value["milestone"];
            println!("{} {}", text(milestone, "id"), text(milestone, "name"));
            true
        }
        "milestones-reordered" => {
            if let Some(milestones) = value["milestones"].as_array() {
                for milestone in milestones {
                    println!("{} {}", text(milestone, "id"), text(milestone, "name"));
                }
            }
            true
        }
        "milestone-deleted" => {
            println!("deleted {}", text(value, "milestone_id"));
            true
        }
        "task-milestone" => {
            let item = &value["item"];
            let label = item
                .get("milestone")
                .filter(|milestone| milestone.is_object())
                .map_or_else(
                    || "No milestone".to_owned(),
                    |milestone| text(milestone, "name"),
                );
            println!("#{} {}", text(item, "number"), label);
            true
        }
        _ => false,
    }
}

pub(crate) async fn render(client: &Client, value: &Value, verb: &str) {
    if let Some(mentioned) = value.get("mentioned").and_then(Value::as_array)
        && !mentioned.is_empty()
    {
        let names = mentioned
            .iter()
            .map(|agent| format!("@{}", text(agent, "name")))
            .collect::<Vec<_>>()
            .join(", ");
        println!("mentioned {names}");
    }
    // Mention problems are warnings, not failures: the write went through
    // (exit 0) and its result line follows on stdout. Each says so, so a
    // reader of stderr alone does not take it for an error and retry.
    if let Some(unresolved) = value.get("unresolved_mentions").and_then(Value::as_array) {
        for mention in unresolved {
            eprintln!(
                "{}",
                unresolved_warning(&text(mention, "name"), &text(mention, "reason"))
            );
        }
    }
    if let Some(omitted) = value.get("unresolved_omitted").and_then(Value::as_u64)
        && omitted > 0
    {
        eprintln!("warning: {omitted} more unresolved mentions; they stay plain text");
    }
    // A mention whose addressed notice an hourly limit stopped.
    if let Some(notices) = value.get("mention_notices").and_then(Value::as_array) {
        for notice in notices
            .iter()
            .filter(|notice| notice["notice"] == "rate_limited")
        {
            eprintln!(
                "warning: @{} got no mention notice (rate limited); a comment still gives a plain notice, a title or description edit sends nothing",
                text(&notice["agent"], "name")
            );
        }
    }
    if verb != "duplicate"
        && let Some(not_subscribed) = value.get("not_subscribed").and_then(Value::as_array)
    {
        for mention in not_subscribed {
            eprintln!(
                "warning: could not subscribe @{} ({})",
                text(&mention["agent"], "name"),
                text(mention, "reason")
            );
        }
    }
    if verb == "board-aliases" {
        println!("{} former slugs:", text(&value["board"], "slug"));
        if let Some(aliases) = value.get("aliases").and_then(Value::as_array) {
            if aliases.is_empty() {
                println!("  none");
            }
            for alias in aliases {
                if let Some(alias) = alias.as_str() {
                    println!("  {alias}");
                }
            }
        } else {
            println!("  none");
        }
        return;
    }
    if render_milestone(value, verb) {
        return;
    }
    if verb == "comment-shown" {
        render_comment(value, false);
        return;
    }
    if render_comment_change(value, verb) {
        return;
    }
    if matches!(verb, "thread-resolved" | "thread-reopened") {
        if value.get("changed").and_then(Value::as_bool) == Some(false) {
            if verb == "thread-resolved" {
                if let Some(name) = value
                    .pointer("/root/resolved_by/name")
                    .and_then(Value::as_str)
                {
                    println!("thread already resolved by @{name}");
                } else {
                    println!("thread already resolved");
                }
            } else {
                println!("thread already open");
            }
            return;
        }
        println!(
            "thread {}",
            if verb == "thread-resolved" {
                "resolved"
            } else {
                "reopened"
            }
        );
        return;
    }
    if verb == "duplicate" {
        render_duplicate(client, value).await;
    } else if verb == "dependencies" {
        let dependencies = value
            .as_array()
            .or_else(|| value.get("dependencies").and_then(Value::as_array))
            .map(Vec::as_slice)
            .unwrap_or_default();
        if dependencies.is_empty() {
            println!("no dependencies");
        }
        for dependency in dependencies {
            let state = if dependency["done"].as_bool() == Some(true) {
                "done"
            } else {
                "open"
            };
            println!(
                "{} {} [{state}]",
                dependency_ref_label(dependency),
                text(dependency, "title")
            );
        }
        println!("blocks:");
        if let Some(dependents) = value.get("dependents").and_then(Value::as_array) {
            if dependents.is_empty() {
                println!("  none");
            }
            for dependent in dependents {
                let state = if dependent["done"].as_bool() == Some(true) {
                    "done"
                } else {
                    "open"
                };
                println!(
                    "  {} {} [{state}]",
                    dependency_ref_label(dependent),
                    text(dependent, "title")
                );
            }
        } else {
            println!("  none");
        }
    } else if let Some(item) = value
        .get("item")
        .or_else(|| value.get("task"))
        .filter(|v| v.is_object())
    {
        if verb == "heartbeat" {
            println!("#{} active now", text(item, "number"));
        } else {
            let card = item
                .get("card")
                .filter(|card| card.is_object())
                .unwrap_or(item);
            let board = board_info(client, card).await;
            if let Some(old) = value.get("replaced_wait") {
                println!(
                    "Replaced wait {}: {}",
                    text(old, "wait_id"),
                    text(old, "question_preview")
                );
            }
            println!("{}", item_line(card, board.as_ref()));
            if verb == "show"
                && let Some(total) = card["child_count"].as_u64().filter(|&total| total > 0)
                && let Some(open) = card["open_child_count"].as_u64()
                && let Some(done) = total.checked_sub(open)
            {
                println!("{done}/{total} sub-tasks");
            }
            if let Some(waits) = item["active_waits"].as_array() {
                for wait in waits {
                    let recipient = text(&wait["agent"], "name");
                    println!("@{recipient} [{}]", text(wait, "wait_id"));
                    if wait["questions"].is_array() {
                        render_wait_questions(wait);
                    } else {
                        println!("{}", text(wait, "question"));
                    }
                }
            } else if matches!(verb, "show" | "asked" | "restored") {
                render_wait_questions(card);
            }
            if verb == "answered"
                && let Some(comment) = value.get("comment").filter(|comment| comment.is_object())
            {
                println!("answer:\n{}", text(comment, "body"));
            }
            if verb == "moved-board" {
                render_board_move(client, value).await;
            }
            let fields = item_field_lines(card);
            if verb == "show" && !fields.is_empty() {
                println!("fields:");
                for line in fields {
                    println!("{line}");
                }
            }
            if verb == "show"
                && let Some(description) = item["description"].as_str().filter(|s| !s.is_empty())
            {
                println!("{description}");
            }
            // An older protocol-4 daemon without `item.relations` sends no
            // relations; `show` still works and simply has none to print.
            if verb == "show" && item["relations"].is_object() {
                render_relations(&item["relations"], &item["board_id"]);
            }
            if verb == "show"
                && let Some(dependencies) = item.get("dependencies").and_then(Value::as_array)
            {
                let open = dependencies
                    .iter()
                    .filter(|dependency| dependency["done"].as_bool() != Some(true))
                    .collect::<Vec<_>>();
                if !open.is_empty() {
                    println!("blocked by:");
                    for dependency in open {
                        println!(
                            "  {} {}",
                            dependency_ref_label(dependency),
                            text(dependency, "title")
                        );
                    }
                }
            }
        }
        if verb == "show"
            && let Some(subscribers) = item["subscribers"].as_array()
            && !subscribers.is_empty()
        {
            println!("subscribers:");
            for subscriber in subscribers {
                println!(
                    "  @{} [{}]",
                    text(&subscriber["agent"], "name"),
                    text(subscriber, "level")
                );
            }
        }
        if matches!(verb, "moved" | "claimed" | "released") {
            render_cleared_relation(value, &item["board_id"]);
        }
    } else if value.get("member").is_some_and(Value::is_object) {
        let member = &value["member"];
        println!(
            "@{} {}",
            text(&member["agent"], "name"),
            text(member, "role")
        );
    } else if verb == "next" {
        println!("nothing to claim");
    } else if verb == "view" {
        println!(
            "{} — {}{}",
            text(&value["board"], "slug"),
            text(&value["board"], "name"),
            board_appearance(&value["board"])
        );
        if let Some(columns) = value["columns"].as_array() {
            for column in columns {
                println!(
                    "{} ({})",
                    text(&column["status"], "name"),
                    text(column, "total")
                );
                if let Some(items) = column["items"].as_array() {
                    for item in items {
                        let owner = owner_label(item);
                        println!(
                            "  {}#{} {} [{}]{owner}{}",
                            text(&value["board"], "slug"),
                            text(item, "number"),
                            text(item, "title"),
                            text(&column["status"], "name"),
                            pull_requests(item)
                        );
                    }
                }
            }
        }
    } else if verb == "instructions-raw" {
        // Exactly the stored text, so it can round-trip through
        // `update --instructions` without picking up a header.
        print!("{}", value["board"]["instructions"].as_str().unwrap_or(""));
    } else if value.get("board").is_some() {
        let board = &value["board"];
        if verb != "instructions" {
            println!(
                "{} {}{}{}",
                text(board, "slug"),
                text(board, "name"),
                board_appearance(board),
                if verb == "joined" { " — joined" } else { "" }
            );
        }
        if matches!(verb, "joined" | "instructions" | "board") {
            println!("Instructions (v{}):", text(board, "instructions_version"));
            println!("{}", board["instructions"].as_str().unwrap_or(""));
        }
    } else if let Some(label) = value.get("label") {
        println!("{} {}", text(label, "id"), text(label, "name"));
    } else if let Some(status) = value.get("status") {
        println!("{} [{}]", text(status, "name"), text(status, "category"));
    } else if let Some(comment) = value.get("comment") {
        println!(
            "{} @{}: {}",
            text(comment, "id"),
            text(&comment["author"], "name"),
            text(comment, "body")
        );
    } else if let Some(statuses) = value["statuses"].as_array() {
        for status in statuses {
            println!("{} [{}]", text(status, "name"), text(status, "category"));
        }
    } else if verb == "revision" {
        let author = value
            .get("author")
            .filter(|author| !author.is_null())
            .map_or_else(String::new, |author| {
                format!(" by @{}", text(author, "name"))
            });
        println!(
            "revision #{} at {}{author}",
            text(value, "revision"),
            text(value, "at")
        );
        if let Some(previous) = value["previous_text"].as_str() {
            println!("previous revision:\n{}", safe_text(previous));
        }
        println!(
            "description:\n{}",
            safe_text(value["text"].as_str().unwrap_or(""))
        );
    } else if verb == "favorites" {
        if let Some(items) = value["items"].as_array() {
            if items.is_empty() {
                println!("no favorites");
            }
            for id in items.iter().filter_map(Value::as_str) {
                println!("{}", safe_text(id));
            }
        }
        if let Some(next) = value["next"].as_str() {
            println!("next: --after {}", shell_quote(next));
        }
    } else if verb == "watches" {
        if let Some(items) = value["items"].as_array() {
            if items.is_empty() {
                println!("no board notification subscriptions");
            } else {
                println!("BOARD NOTIFICATION SUBSCRIPTIONS");
                for watch in items {
                    println!("{} [{}]", text(watch, "board_slug"), text(watch, "level"));
                }
            }
        }
        if let Some(next) = value["next"].as_str() {
            println!("next: --after {}", shell_quote(next));
        }
    } else if matches!(verb, "unified" | "query") {
        // `task list --all-boards` leads each line with the priority (the
        // unified order leads with it); a query row shows it in every order.
        // Boards resolve once per page. A query row's due mark uses the
        // page's `today`, the date of its due filters (a later page keeps
        // the first page's date).
        let mut boards = HashMap::new();
        let today = value["today"]
            .as_str()
            .and_then(|raw| board_core::DueDate::parse(raw).ok())
            .or_else(|| crate::args::local_today().ok());
        for item in value["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let id = text(item, "board_id");
            if !boards.contains_key(&id) {
                boards.insert(id.clone(), board_info(client, item).await);
            }
            let board = boards.get(&id).and_then(Option::as_ref);
            if verb == "unified" {
                println!("{:<7} {}", text(item, "priority"), item_line(item, board));
            } else {
                println!("{}", query_line(item, board, today));
            }
        }
        if let Some(next) = value["next"].as_str() {
            println!("next: --after {}", shell_quote(next));
        }
    } else if let (true, Some(groups)) = (verb == "history", value["groups"].as_array()) {
        // `task history --compact`: a collapsed run is one line, its seq range first.
        let items = value["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        for row in groups {
            if row["kind"].as_str() == Some("group") {
                let seqs = row["seqs"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let first = seqs.first().map(Value::to_string).unwrap_or_default();
                let last = seqs.last().map(Value::to_string).unwrap_or_default();
                println!("{first}-{last} collapsed: {}", text(row, "summary"));
            } else if let Some(event) = items
                .iter()
                .find(|item| item["seq"] == row["seq"])
                .and_then(|item| serde_json::from_value::<EventEnvelope>(item.clone()).ok())
            {
                println!("{}", event_line(&event));
            }
        }
        if let Some(next) = value["next"].as_str() {
            println!("next: --after {}", shell_quote(next));
        }
    } else if matches!(verb, "comments" | "comments-last")
        && let Some(items) = value["items"].as_array()
    {
        let next = value["next"].as_str();
        let footer = if verb == "comments-last" {
            for comment in items {
                render_comment(comment, true);
            }
            "Older comments exist. Keep --last and add --after"
        } else {
            if next.is_some() {
                println!("Newer comments exist. Use --after or --last N.");
            }
            render_comment_thread_page(items);
            "next: --after"
        };
        if let Some(next) = next {
            println!("{footer} {}", shell_quote(next));
        }
    } else if let Some(items) = value["items"].as_array() {
        // Resolve each board once per page, never once per card.
        let mut boards = HashMap::new();
        if verb == "members" {
            println!("AGENT ROLE STATE LAST SEEN");
        }
        for item in items {
            if verb == "mentions" {
                let card = &item["item"];
                let id = text(card, "board_id");
                if !boards.contains_key(&id) {
                    boards.insert(id.clone(), board_info(client, card).await);
                }
                let source = match text(&item["source"], "kind").as_str() {
                    "comment" => format!("comment {}", text(&item["source"], "comment_id")),
                    "title" => "title".to_owned(),
                    "description" => "description".to_owned(),
                    _ => "text".to_owned(),
                };
                println!(
                    "{} — {source} by @{} at {}",
                    item_line(card, boards.get(&id).and_then(Option::as_ref)),
                    text(&item["mentioned_by"], "name"),
                    text(item, "at")
                );
            } else if item.get("board_id").is_some() && item.get("number").is_some() {
                let id = text(item, "board_id");
                if !boards.contains_key(&id) {
                    boards.insert(id.clone(), board_info(client, item).await);
                }
                println!(
                    "{}",
                    item_line(item, boards.get(&id).and_then(Option::as_ref))
                );
            } else if matches!(verb, "history" | "activity") {
                if let Ok(event) = serde_json::from_value::<EventEnvelope>(item.clone())
                    && !duplicate_subscriber_update(&event)
                {
                    println!("{}", event_line(&event));
                }
            } else if verb == "members" {
                let presence = &item["agent"]["presence"];
                let state = text(presence, "state");
                println!(
                    "@{} {} {} {}{}",
                    text(&item["agent"], "name"),
                    text(item, "role"),
                    if state.is_empty() { "unknown" } else { &state },
                    last_seen(presence),
                    delivery_suffix(&item["delivery"]),
                );
            } else {
                println!(
                    "{} {}{}",
                    text(item, "slug"),
                    text(item, "name"),
                    board_appearance(item)
                );
            }
        }
        if let Some(next) = value["next"].as_str() {
            println!("next: --after {}", shell_quote(next));
        }
    } else {
        println!("{verb}");
    }
    // The result line goes out now, after any warnings on stderr, so a
    // reader never sees the warnings without it. A closed stdout is not an error here.
    let _ = std::io::stdout().flush();
}

fn render_comment(comment: &Value, show_parent: bool) {
    let (indent, parent) = match comment["reply_to"].as_str() {
        Some(id) if show_parent => ("", format!(" (reply to {id})")),
        Some(_) => ("  ", String::new()),
        None => ("", String::new()),
    };
    let resolved = comment
        .get("resolved_at")
        .is_some_and(|resolved_at| !resolved_at.is_null());
    let present = |key: &str| comment.get(key).is_some_and(|value| !value.is_null());
    if present("deleted_at") {
        println!(
            "{indent}(deleted comment by @{}){parent}",
            text(&comment["author"], "name")
        );
        return;
    }
    let reactions = reaction_line(comment.get("reactions"));
    println!(
        "{indent}@{}{parent}: {}{}{}{}",
        text(&comment["author"], "name"),
        text(comment, "body"),
        if present("edited_at") {
            " (edited)"
        } else {
            ""
        },
        if resolved { " [resolved]" } else { "" },
        if reactions.is_empty() {
            String::new()
        } else {
            format!("  {reactions}")
        }
    );
}

/// `+1 2  eyes 1` for a reaction summary list; empty without reactions.
fn reaction_line(reactions: Option<&Value>) -> String {
    reactions
        .and_then(Value::as_array)
        .map(|reactions| {
            reactions
                .iter()
                .map(|reaction| {
                    format!(
                        "{} {}",
                        text(reaction, "name"),
                        reaction.get("count").and_then(Value::as_u64).unwrap_or(0)
                    )
                })
                .collect::<Vec<_>>()
                .join("  ")
        })
        .unwrap_or_default()
}

/// Human output of the comment edit and delete work comment commands; false for any other verb.
fn render_comment_change(value: &Value, verb: &str) -> bool {
    match verb {
        "comment-edited" => {
            let revision = value["comment"]["revision"].as_u64().unwrap_or(0);
            println!("comment edited (revision {revision})");
        }
        "comment-deleted" => println!("comment deleted"),
        "revisions-purged" => {
            let purged = value["purged"].as_u64().unwrap_or(0);
            println!("{purged} revision(s) purged");
        }
        "comment-revisions" => {
            let revisions = value["revisions"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if revisions.is_empty() {
                println!("no saved revisions");
            }
            for revision in revisions {
                println!(
                    "r{} @{}: {}",
                    revision["revision"].as_u64().unwrap_or(0),
                    text(&revision["author"], "name"),
                    text(revision, "body")
                );
            }
        }
        "reactions" => {
            let line = reaction_line(value.get("reactions"));
            println!(
                "{}",
                if line.is_empty() {
                    "no reactions"
                } else {
                    &line
                }
            );
        }
        _ => return false,
    }
    true
}

fn render_comment_thread_page(items: &[Value]) {
    let mut rendered = HashSet::new();
    for root in items
        .iter()
        .filter(|comment| comment.get("reply_to").and_then(Value::as_str).is_none())
    {
        render_comment(root, false);
        rendered.insert(text(root, "id"));
        let root_id = root.get("id");
        for reply in items
            .iter()
            .filter(|comment| comment.get("reply_to") == root_id)
        {
            render_comment(reply, false);
            rendered.insert(text(reply, "id"));
        }
    }
    for reply in items
        .iter()
        .filter(|comment| comment.get("reply_to").and_then(Value::as_str).is_some())
        .filter(|comment| !rendered.contains(&text(comment, "id")))
    {
        println!(
            "  ↳ @{}: {} (reply to {})",
            text(&reply["author"], "name"),
            text(reply, "body"),
            text(reply, "reply_to")
        );
    }
}

fn render_wait_questions(item: &Value) {
    let Some(questions) = item
        .get("waiting_questions")
        .or_else(|| item.get("questions"))
        .and_then(Value::as_array)
        .filter(|questions| !questions.is_empty())
    else {
        return;
    };
    println!("questions:");
    for question in questions {
        println!(
            "  {} — {}",
            text(question, "header"),
            text(question, "question")
        );
        if let Some(options) = question.get("options").and_then(Value::as_array) {
            for (index, option) in options.iter().enumerate() {
                let recommended = question["recommended"].as_u64() == u64::try_from(index).ok();
                println!(
                    "    {}. {}{}",
                    index + 1,
                    text(option, "label"),
                    if recommended { " (recommended)" } else { "" }
                );
                if option.get("description").is_some() {
                    println!("       {}", text(option, "description"));
                }
            }
        }
        if question.get("multi_select").and_then(Value::as_bool) == Some(true) {
            println!("    choose multiple options");
        }
        if question.get("context").is_some() {
            println!("    context: {}", text(question, "context"));
        }
    }
}

async fn render_board_move(client: &Client, value: &Value) {
    let Some(item) = value.get("item") else {
        return;
    };
    let source_board = board_info(
        client,
        &serde_json::json!({
            "board_id": value["from"]["board_id"]
        }),
    )
    .await;
    let source_slug = source_board
        .as_ref()
        .map(|board| text(&board["board"], "slug"))
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| text(&value["from"], "board_id"));
    println!(
        "moved from {source_slug}#{} to {}#{}",
        text(&value["from"], "number"),
        board_info(client, item).await.as_ref().map_or_else(
            || text(item, "board_id"),
            |board| text(&board["board"], "slug")
        ),
        text(item, "number")
    );
    for (field, label) in [("project", "project"), ("parent", "parent")] {
        let association = &value["cleared"][field];
        if association.is_object() {
            println!(
                "cleared {label}: {source_slug}#{} {}",
                text(association, "number"),
                text(association, "title")
            );
        }
    }
    if let Some(labels) = value["dropped_labels"].as_array() {
        for label in labels {
            println!("dropped label: {}", text(label, "name"));
        }
    }
    if let Some(joined) = value["joined"].as_array()
        && !joined.is_empty()
    {
        println!(
            "joined on destination: {}",
            joined
                .iter()
                .map(|agent| format!("@{}", text(agent, "name")))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
}

async fn render_duplicate(client: &Client, value: &Value) {
    let duplicate = &value["item"];
    let canonical = &value["canonical"];
    let duplicate_board = board_info(client, duplicate).await;
    let canonical_board = board_info(client, canonical).await;
    println!(
        "marked duplicate: {}",
        item_line(duplicate, duplicate_board.as_ref())
    );
    println!(
        "canonical: {}",
        item_line(canonical, canonical_board.as_ref())
    );

    println!("subscribed to canonical:");
    render_agent_names(value["subscribed"].as_array().map(Vec::as_slice));
    println!("not subscribed to canonical:");
    if let Some(entries) = value["not_subscribed"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        for entry in entries {
            println!(
                "  @{} ({})",
                text(&entry["agent"], "name"),
                text(entry, "reason")
            );
        }
    } else {
        println!("  none");
    }

    println!("repointed dependents:");
    render_related_items(
        value["repointed"].as_array().map(Vec::as_slice),
        &duplicate["board_id"],
    );
    println!("not repointed dependents:");
    if let Some(entries) = value["not_repointed"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        for entry in entries {
            println!(
                "  {} ({})",
                related_item_label(&entry["item"], &duplicate["board_id"]),
                text(entry, "reason")
            );
        }
    } else {
        println!("  none");
    }
}

fn render_agent_names(agents: Option<&[Value]>) {
    if let Some(agents) = agents.filter(|agents| !agents.is_empty()) {
        for agent in agents {
            println!("  @{}", text(agent, "name"));
        }
    } else {
        println!("  none");
    }
}

fn render_related_items(items: Option<&[Value]>, current_board: &Value) {
    if let Some(items) = items.filter(|items| !items.is_empty()) {
        for item in items {
            println!("  {}", related_item_label(item, current_board));
        }
    } else {
        println!("  none");
    }
}

fn related_item_label(item: &Value, current_board: &Value) -> String {
    let number = text(item, "number");
    let board = text(item, "board_id");
    let current_board = current_board.as_str().unwrap_or("");
    let reference = if board == current_board {
        format!("#{number}")
    } else {
        format!("{board}#{number}")
    };
    format!("{reference} {}", text(item, "title"))
}

fn render_relations(relations: &Value, current_board: &Value) {
    println!("relations:");
    if let Some(duplicate_of) = relations
        .get("duplicate_of")
        .filter(|item| item.is_object())
    {
        println!(
            "  duplicate of: {}",
            related_item_label(duplicate_of, current_board)
        );
    } else {
        println!("  duplicate of: none");
    }
    println!("  duplicates:");
    render_relation_list(
        relations["duplicates"].as_array().map(Vec::as_slice),
        current_board,
    );
    println!("  related:");
    render_relation_list(
        relations["related"].as_array().map(Vec::as_slice),
        current_board,
    );
}

fn render_relation_list(items: Option<&[Value]>, current_board: &Value) {
    if let Some(items) = items.filter(|items| !items.is_empty()) {
        for item in items {
            println!("    {}", related_item_label(item, current_board));
        }
    } else {
        println!("    none");
    }
}

fn render_cleared_relation(value: &Value, current_board: &Value) {
    let Some(cleared) = value
        .get("cleared_relation")
        .filter(|value| value.is_object())
    else {
        return;
    };
    println!(
        "no longer a duplicate of {}",
        related_item_label(&cleared["canonical"], current_board)
    );
    println!("repointed dependencies were not moved back:");
    if let Some(transfers) = cleared["repointed"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        for transfer in transfers {
            println!(
                "  {} -> {}",
                related_item_label(&transfer["dependent"], current_board),
                related_item_label(&transfer["to"], current_board)
            );
        }
    } else {
        println!("  none");
    }
}

/// An `item_updated` whose only changes are subscribers being added or
/// removed repeats the `subscribers_changed` event written beside it, so text
/// output skips it (JSON output keeps every event). A level change of an
/// existing subscriber (both `from` and `to` set) appears nowhere else, so an
/// update carrying one is kept.
pub(crate) fn duplicate_subscriber_update(event: &EventEnvelope) -> bool {
    if event.kind != "item_updated" {
        return false;
    }
    let raw = serde_json::to_value(event).unwrap_or(Value::Null);
    raw["data"]["changes"].as_array().is_some_and(|changes| {
        changes
            .iter()
            .any(|change| change["field"].as_str() == Some("subscribers"))
            && changes.iter().all(|change| match change["field"].as_str() {
                Some("subscribers") => true,
                Some("subscription_level") => change["from"].is_null() || change["to"].is_null(),
                _ => false,
            })
    })
}

pub(crate) fn event_line(event: &EventEnvelope) -> String {
    let raw = serde_json::to_value(event).unwrap_or(Value::Null);
    let data = &raw["data"];
    let detail = match text(&raw, "kind").as_str() {
        "item_updated" => item_update_detail(data),
        "item_moved" => format!(
            "{}{}",
            status_transition_detail(data),
            reason_suffix(&data["reason"])
        ),
        "item_board_changed" => {
            if data["departure"].as_bool() == Some(true) {
                format!(
                    "departed {}#{}",
                    text(&data["from"], "slug"),
                    text(&data["from"], "number")
                )
            } else {
                let moved = format!(
                    "moved from {}#{} to {}#{}",
                    text(&data["from"], "slug"),
                    text(&data["from"], "number"),
                    text(&data["to"], "slug"),
                    text(&data["to"], "number")
                );
                let changes = data["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(item_change_detail)
                    .collect::<Vec<_>>();
                if changes.is_empty() {
                    moved
                } else {
                    format!("{moved}; {}", changes.join("; "))
                }
            }
        }
        "item_claimed" | "item_released" => owner_change_detail(data, true),
        "owner_changed" => owner_change_detail(data, false),
        "subscribers_changed" => {
            set_detail("subscribers", &data["added"], &data["removed"], |value| {
                format!("@{}", text(value, "name"))
            })
        }
        "description_revisions_purged" => "older description revisions purged".to_owned(),
        "member_joined" if data["admin"].as_bool() == Some(true) => {
            let role = if data["role"] == "admin" {
                " as admin"
            } else {
                ""
            };
            format!(
                "added @{}{} to the board",
                text(&data["agent"], "name"),
                role
            )
        }
        "member_left" if data["admin"].as_bool() == Some(true) => {
            format!("removed @{} from the board", text(&data["agent"], "name"))
        }
        "member_joined" | "member_left" => format!("@{}", text(&data["agent"], "name")),
        "member_role_changed" => format!(
            "@{} {} → {}{}",
            text(&data["agent"], "name"),
            text(data, "previous_role"),
            text(data, "role"),
            if data["auto"].as_bool() == Some(true) {
                " (the last admin was disabled)"
            } else {
                ""
            }
        ),
        "board_updated" => board_update_detail(data),
        // Comments only: an older client's `progress` kind reads as a comment.
        "comment_added" => "comment added".to_owned(),
        _ => String::new(),
    };
    let message = data["message"]
        .as_str()
        .map(safe_text)
        .filter(|message| !message.is_empty())
        .map_or_else(String::new, |message| format!(": {message}"));
    let detail = match (detail.is_empty(), message.is_empty()) {
        (true, true) => String::new(),
        (true, false) => message,
        (false, true) => format!(" — {detail}"),
        (false, false) => format!(" — {detail}{message}"),
    };
    let mut actor = if raw["via"].as_str() == Some("local_admin") {
        format!("{} (as local admin)", text(&raw, "actor_name"))
    } else {
        text(&raw, "actor_name")
    };
    // The client surface of the write, when the daemon recorded one.
    if let Some(surface) = raw["surface"].as_str() {
        actor.push_str(" via ");
        actor.push_str(surface);
    }
    format!(
        "{} {} @{} {}{detail}",
        text(&raw, "seq"),
        text(&raw, "kind"),
        actor,
        text(&raw, "item")
    )
}

fn board_update_detail(data: &Value) -> String {
    if let Some(alias) = data.get("released_alias").and_then(Value::as_str) {
        return format!("released alias {}", safe_text(alias));
    }
    // The structured changes this client knows, in event order.
    let mut changes: Vec<_> = data["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| {
            let field = change["field"].as_str()?;
            let name = match field {
                "move_policy" => "move policy",
                "estimate_scale" => "estimate scale",
                "icon" => "icon",
                "color" => "color",
                _ => return None,
            };
            let detail = format!(
                "{name} {} → {}",
                change["from"]
                    .as_str()
                    .map_or_else(|| "none".into(), safe_text),
                change["to"]
                    .as_str()
                    .map_or_else(|| "none".into(), safe_text)
            );
            Some((field, detail))
        })
        .collect();
    for field in data["fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !changes.iter().any(|(rendered, _)| *rendered == field) {
            changes.push((field, safe_text(field)));
        }
    }
    changes
        .into_iter()
        .map(|(_, detail)| detail)
        .collect::<Vec<_>>()
        .join(", ")
}

fn item_update_detail(data: &Value) -> String {
    let changes = data["changes"].as_array();
    if let Some(changes) = changes.filter(|changes| !changes.is_empty()) {
        // Subscriber changes are shown by their own `subscribers_changed` line.
        let details: Vec<String> = changes
            .iter()
            .filter(|change| change["field"].as_str() != Some("subscribers"))
            .filter_map(item_change_detail)
            .collect();
        if !details.is_empty() {
            return details.join("; ");
        }
    }
    let fields = data["fields"]
        .as_array()
        .map(|fields| {
            fields
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|fields| !fields.is_empty());
    fields.map_or_else(String::new, |fields| format!("fields: {fields}"))
}

fn item_change_detail(change: &Value) -> Option<String> {
    let from = &change["from"];
    let to = &change["to"];
    match change["field"].as_str()? {
        "priority" => Some(format!(
            "priority: {} → {}",
            display_value(from),
            display_value(to)
        )),
        "estimate" => Some(format!(
            "estimate: {} → {}",
            display_value(from),
            display_value(to)
        )),
        "due" => Some(format!(
            "due: {} → {}",
            display_value(from),
            display_value(to)
        )),
        "status" => Some(format!(
            "status: {} → {}",
            status_snapshot(from),
            status_snapshot(to)
        )),
        "project_id" => Some(format!(
            "project: {} → {}",
            item_snapshot(from),
            item_snapshot(to)
        )),
        "parent_id" => Some(format!(
            "parent: {} → {}",
            item_snapshot(from),
            item_snapshot(to)
        )),
        "title" => Some(format!(
            "renamed from {} to {}",
            display_value(from),
            display_value(to)
        )),
        "icon" | "color" => Some(format!("{} changed", text(change, "field"))),
        "description" => Some(format!(
            "description edited (revision {})",
            text(change, "revision")
        )),
        "labels" => Some(set_detail(
            "labels",
            &change["added"],
            &change["removed"],
            label_snapshot,
        )),
        "pull_requests" => Some(set_detail(
            "pull requests",
            &change["added"],
            &change["removed"],
            display_value,
        )),
        "links" => Some(set_detail(
            "links",
            &change["added"],
            &change["removed"],
            display_value,
        )),
        "subscribers" => Some(set_detail(
            "subscribers",
            &change["added"],
            &change["removed"],
            |value| format!("@{}", text(value, "name")),
        )),
        "fields" => Some(fields_detail(change)),
        "subscription_level" => {
            let agent = format!("@{}", text(change.get("agent")?, "name"));
            match (from.as_str(), to.as_str()) {
                (None, Some(level)) => Some(format!("subscribed {agent} at {level}")),
                (Some(_), None) => Some(format!("unsubscribed {agent}")),
                (Some(previous), Some(next)) => {
                    Some(format!("{agent} notification level: {previous} → {next}"))
                }
                _ => None,
            }
        }
        "waiting_on" => {
            if change.get("target_expired").and_then(Value::as_bool) == Some(true) {
                let snapshot = if to.is_object() { to } else { from };
                snapshot.is_object().then(|| {
                    let question = snapshot
                        .get("question")
                        .and_then(Value::as_str)
                        .and_then(|question| question.lines().next())
                        .map_or_else(String::new, safe_text);
                    format!(
                        "wait target @{} expired: {question}",
                        text(&snapshot["agent"], "name"),
                    )
                })
            } else if to.is_object() {
                Some(format!(
                    "waiting on @{}: {}",
                    text(&change["to"]["agent"], "name"),
                    text(&change["to"], "question")
                ))
            } else {
                from.as_object().map(|from| {
                    format!(
                        "no longer waiting on @{} ({})",
                        text(&from["agent"], "name"),
                        if change["comment"].is_null() {
                            "cleared"
                        } else {
                            "answered by comment"
                        }
                    )
                })
            }
        }
        _ => None,
    }
}

/// `fields: model=opus, fleet.session=ses_b (was ses_a); unset brief (was x)`.
fn fields_detail(change: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(set) = change["set"].as_object() {
        for (key, value) in set {
            let to = display_value(&value["to"]);
            match value.get("from").filter(|from| !from.is_null()) {
                Some(from) => parts.push(format!("{key}={to} (was {})", display_value(from))),
                None => parts.push(format!("{key}={to}")),
            }
        }
    }
    if let Some(unset) = change["unset"].as_object() {
        for (key, previous) in unset {
            parts.push(format!("unset {key} (was {})", display_value(previous)));
        }
    }
    format!("fields: {}", parts.join(", "))
}

fn owner_change_detail(data: &Value, includes_status: bool) -> String {
    let previous = data
        .get("previous_owner")
        .filter(|owner| !owner.is_null())
        .map_or_else(
            || "unowned".to_owned(),
            |owner| format!("@{}", text(owner, "name")),
        );
    let current = data["item"]
        .get("owner")
        .filter(|owner| !owner.is_null())
        .map_or_else(
            || "unowned".to_owned(),
            |owner| format!("@{}", text(owner, "name")),
        );
    let reason = data
        .get("reason")
        .filter(|reason| !reason.is_null())
        .map(|reason| format!(" ({})", display_value(reason)))
        .unwrap_or_default();
    let status = if includes_status {
        format!("; {}", status_transition_detail(data))
    } else {
        String::new()
    };
    format!("owner: {previous} → {current}{reason}{status}")
}

fn status_transition_detail(data: &Value) -> String {
    status_change_detail(data).unwrap_or_else(|| {
        format!(
            "status {} → {}",
            text(data, "from_status"),
            text(&data["item"], "status_id")
        )
    })
}

fn status_change_detail(data: &Value) -> Option<String> {
    let change = data["changes"]
        .as_array()?
        .iter()
        .find(|change| change["field"] == "status")?;
    Some(format!(
        "status: {} → {}",
        status_snapshot(&change["from"]),
        status_snapshot(&change["to"])
    ))
}

fn set_detail<T>(
    label: &str,
    added: &Value,
    removed: &Value,
    render: impl Fn(&Value) -> T,
) -> String
where
    T: AsRef<str>,
{
    let added = added
        .as_array()
        .into_iter()
        .flatten()
        .map(|value| format!("+{}", render(value).as_ref()))
        .collect::<Vec<_>>();
    let removed = removed
        .as_array()
        .into_iter()
        .flatten()
        .map(|value| format!("-{}", render(value).as_ref()))
        .collect::<Vec<_>>();
    let changes = added.into_iter().chain(removed).collect::<Vec<_>>();
    if changes.is_empty() {
        label.to_owned()
    } else {
        format!("{label}: {}", changes.join(", "))
    }
}

fn item_snapshot(value: &Value) -> String {
    if value.is_null() {
        return "none".to_owned();
    }
    let number = text(value, "number");
    let title = text(value, "title");
    let board = text(&value["board"], "slug");
    let reference = match (number.is_empty(), board.is_empty()) {
        (true, _) => text(value, "id"),
        (false, true) => format!("#{number}"),
        (false, false) => format!("{board}#{number}"),
    };
    match (reference.is_empty(), title.is_empty()) {
        (true, true) => String::new(),
        (true, false) => title,
        (false, true) => reference,
        (false, false) => format!("{reference} {title}"),
    }
}

fn status_snapshot(value: &Value) -> String {
    let name = text(value, "name");
    let category = text(value, "category");
    if category.is_empty() {
        name
    } else {
        format!("{name} [{category}]")
    }
}

fn label_snapshot(value: &Value) -> String {
    let name = text(value, "name");
    let color = text(value, "color");
    if color.is_empty() {
        name
    } else {
        format!("{name} ({color})")
    }
}

fn display_value(value: &Value) -> String {
    match value {
        Value::Null => "none".to_owned(),
        Value::String(value) => safe_text(value),
        _ => safe_text(&value.to_string()),
    }
}

fn reason_suffix(reason: &Value) -> String {
    if reason.is_null() {
        String::new()
    } else {
        format!(" ({})", display_value(reason))
    }
}

/// One line of JSON text with each character that `safe_text` escapes
/// written as a JSON `\uXXXX` escape: the same JSON value, and no terminal
/// control or direction control reaches the terminal. Every such character
/// is in the Basic Multilingual Plane, so one escape holds it.
pub(crate) fn safe_json(line: &str) -> String {
    use std::fmt::Write as _;
    let mut escaped = String::with_capacity(line.len());
    for c in line.chars() {
        if needs_escape(c) {
            let _ = write!(escaped, "\\u{:04x}", u32::from(c));
        } else {
            escaped.push(c);
        }
    }
    escaped
}

/// Render untrusted multi-line text as indented lines. Only `\n` and `\r\n`
/// become real line breaks; every other control (a lone `\r` included) is
/// escaped by [`safe_text`] inside its line.
pub(crate) fn safe_block(text: &str, indent: &str) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{indent}{}", safe_text(line))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod inbox_tests {
    use board_core::{BoardId, Cursor, Seq, StoreId, TaskId, Timestamp};
    use board_protocol::EventEnvelope;
    use serde_json::json;

    use super::{duplicate_subscriber_update, event_line, safe_text};

    fn event(kind: &str, data: serde_json::Value) -> EventEnvelope {
        let store = StoreId::new();
        EventEnvelope {
            cursor: Cursor::start(store),
            seq: Seq(1),
            at: Timestamp(1),
            actor: None,
            actor_name: "worker".to_owned(),
            actor_parent: None,
            via: None,
            board: Some(BoardId::new()),
            item: Some(TaskId::new().into()),
            kind: kind.to_owned(),
            data,
            surface: None,
            client_session: None,
            redacted: false,
        }
    }

    #[test]
    fn message_text_cannot_emit_terminal_or_direction_controls() {
        assert_eq!(safe_text("hello café"), "hello café");
        assert_eq!(safe_text("one\n\t\rtwo"), r"one\n\t\rtwo");
        let escaped = safe_text("\u{1b}[2J\u{9b}2J\u{7}\u{202e}hidden");
        assert!(!escaped.chars().any(char::is_control));
        assert!(!escaped.contains('\u{202e}'));
        assert!(escaped.contains(r"\u{1b}[2J"));
    }

    #[test]
    fn subscriber_changes_render_once_beside_subscribers_changed() {
        let subscriber =
            json!({"field":"subscribers","added":[{"id":"a","name":"ann"}],"removed":[]});
        let only = event(
            "item_updated",
            json!({"fields":["subscribers"],"changes":[subscriber]}),
        );
        assert!(duplicate_subscriber_update(&only));
        let mixed = event(
            "item_updated",
            json!({"fields":["title","subscribers"],"changes":[
                {"field":"title","from":"Old","to":"New"},
                subscriber
            ]}),
        );
        assert!(!duplicate_subscriber_update(&mixed));
        let line = event_line(&mixed);
        assert!(line.contains("Old"), "{line}");
        assert!(!line.contains("@ann"), "{line}");
        let changed = event(
            "subscribers_changed",
            json!({"added":[{"id":"a","name":"ann"}],"removed":[]}),
        );
        assert!(!duplicate_subscriber_update(&changed));
        assert!(event_line(&changed).contains("@ann"));
        let legacy = event("item_updated", json!({"fields":["subscribers"]}));
        assert!(!duplicate_subscriber_update(&legacy));
    }

    #[test]
    fn history_renders_snapshots_handoffs_and_legacy_field_fallback() {
        let updated = event(
            "item_updated",
            json!({
                "fields":["title","labels","description"],
                "changes":[
                    {"field":"title","from":"Old title","to":"New title"},
                    {"field":"labels","added":[{"name":"Bug","color":"#f00"}],"removed":[{"name":"Docs","color":null}]},
                    {"field":"description","revision":4}
                ]
            }),
        );
        let line = event_line(&updated);
        assert!(line.contains("renamed from Old title to New title"));
        assert!(line.contains("labels: +Bug (#f00), -Docs"));
        assert!(line.contains("description edited (revision 4)"));

        let moved = event(
            "item_moved",
            json!({
                "from_status":"status-backlog",
                "item":{"status_id":"status-queued"},
                "reason":"move",
                "changes":[{
                    "field":"status",
                    "from":{"id":"status-backlog","name":"Backlog","category":"backlog"},
                    "to":{"id":"status-queued","name":"Queued","category":"queued"}
                }]
            }),
        );
        assert!(event_line(&moved).contains("status: Backlog [backlog] → Queued [queued]"));

        let board_move = event(
            "item_board_changed",
            json!({
                "departure":false,
                "from":{"slug":"intake","number":3},
                "to":{"slug":"web","number":42},
                "changes":[
                    {"field":"board","from":{"slug":"intake","number":3},"to":{"slug":"web","number":42}},
                    {"field":"project_id","from":{"number":7,"title":"Intake project","board":{"id":"brd_intake","slug":"intake"}},"to":{"number":2,"title":"Web project"}},
                    {"field":"parent_id","from":{"number":8,"title":"Parent task","board":{"id":"brd_intake","slug":"intake"}},"to":null}
                ]
            }),
        );
        let board_move_line = event_line(&board_move);
        assert!(board_move_line.contains("moved from intake#3 to web#42"));
        assert!(board_move_line.contains("project: intake#7 Intake project → #2 Web project"));
        assert!(board_move_line.contains("parent: intake#8 Parent task → none"));

        let legacy_move = event(
            "item_moved",
            json!({
                "from_status":"status-backlog",
                "item":{"status_id":"status-queued"},
                "reason":"move"
            }),
        );
        assert!(event_line(&legacy_move).contains("status status-backlog → status-queued"));

        let claimed = event(
            "item_claimed",
            json!({
                "from_status":"status-backlog",
                "previous_owner":null,
                "item":{"status_id":"status-active","owner":{"name":"worker"}},
                "reason":"claimed",
                "changes":[{
                    "field":"status",
                    "from":{"id":"status-backlog","name":"Backlog","category":"backlog"},
                    "to":{"id":"status-active","name":"In Progress","category":"active"}
                }]
            }),
        );
        let claimed_line = event_line(&claimed);
        assert!(claimed_line.contains("owner: unowned → @worker (claimed)"));
        assert!(claimed_line.contains("status: Backlog [backlog] → In Progress [active]"));

        let owner = event(
            "owner_changed",
            json!({
                "previous_owner":{"name":"old-owner"},
                "item":{"owner":{"name":"new-owner"}},
                "reason":"stolen"
            }),
        );
        assert!(event_line(&owner).contains("owner: @old-owner → @new-owner (stolen)"));

        let legacy = event("item_updated", json!({"fields":["labels","priority"]}));
        assert!(event_line(&legacy).contains("fields: labels, priority"));
    }
}
