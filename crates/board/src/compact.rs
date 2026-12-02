//! Collapsed activity for `board task history --compact`
//! (ARCHITECTURE §5 "Collapsed activity"): runs of events between comments
//! fold into one summary row. The web feed (`store/feedGroups.ts`) follows
//! the same rules; the shared fixtures
//! (`tests/fixtures/activity-groups.json`) keep the two in step.

use serde::Serialize;
use serde_json::Value;

/// The summary's field names, in their fixed order.
const FIELD_ORDER: [&str; 19] = [
    "status",
    "priority",
    "estimate",
    "due date",
    "owner",
    "labels",
    "project",
    "parent",
    "title",
    "description",
    "pull requests",
    "links",
    "subscribers",
    "dependencies",
    "related tasks",
    "fields",
    "attachments",
    "board",
    "other details",
];

const OTHER: &str = "other details";

/// One row of the compact history: an event, or a group of collapsed events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Row {
    /// An event shown on its own (a comment, a kept event, a run of one).
    Event { seq: u64 },
    /// Two or more collapsible events in a row.
    Group {
        seqs: Vec<u64>,
        fields: Vec<&'static str>,
        summary: String,
    },
}

/// A change's or a legacy `fields` name, as the summary names it.
fn field_name(field: &str) -> &'static str {
    match field {
        "status" => "status",
        "priority" => "priority",
        "estimate" => "estimate",
        "due" => "due date",
        "owner" => "owner",
        "labels" => "labels",
        "project_id" | "project" => "project",
        "parent_id" | "parent" => "parent",
        "title" => "title",
        "description" => "description",
        "pull_requests" => "pull requests",
        "links" => "links",
        "subscribers" | "subscription_level" => "subscribers",
        "dependencies" | "dependents" | "open_deps" => "dependencies",
        "relations" => "related tasks",
        "fields" => "fields",
        "board" => "board",
        _ => OTHER,
    }
}

fn changes(event: &Value) -> Option<&Vec<Value>> {
    event["data"]["changes"].as_array()
}

fn changes_field(event: &Value, field: &str) -> bool {
    changes(event).is_some_and(|all| all.iter().any(|c| c["field"].as_str() == Some(field)))
}

/// Whether the event changed the item's status (a legacy one: its
/// `from_status` differs from the card's).
fn is_status_change(event: &Value) -> bool {
    if changes(event).is_some() {
        return changes_field(event, "status");
    }
    let data = &event["data"];
    matches!(
        event["kind"].as_str(),
        Some("item_moved" | "item_claimed" | "item_released")
    ) && data["from_status"]
        .as_str()
        .is_some_and(|from| Some(from) != data["item"]["status_id"].as_str())
}

/// Events that stay rows and split a run, but for the latest status change.
fn stays_visible(event: &Value) -> bool {
    let data = &event["data"];
    let kind = event["kind"].as_str().unwrap_or_default();
    kind == "item_created"
        || (is_status_change(event)
            && data["message"]
                .as_str()
                .is_some_and(|message| !message.trim().is_empty()))
        || match changes(event) {
            Some(_) => changes_field(event, "waiting_on"),
            None => data["fields"].as_array().is_some_and(|fields| {
                fields
                    .iter()
                    .any(|field| field.as_str() == Some("waiting_on"))
            }),
        }
        || (data["reason"].as_str() == Some("marked_duplicate")
            && matches!(kind, "item_moved" | "item_released"))
        || (kind == "relations_changed"
            && !matches!(data["reason"].as_str(), Some("related" | "unrelated")))
}

/// The summary names of one event's changes.
fn event_fields(event: &Value) -> Vec<&'static str> {
    let data = &event["data"];
    let mut names: Vec<&'static str> = Vec::new();
    let mut add = |name: &'static str| {
        if !names.contains(&name) {
            names.push(name);
        }
    };
    let kind = event["kind"].as_str().unwrap_or_default();
    match kind {
        "item_claimed" | "item_released" | "owner_changed" => add("owner"),
        "subscribers_changed" => add("subscribers"),
        "attachment_added" | "attachment_removed" => add("attachments"),
        "relations_changed" => add("related tasks"),
        "item_board_changed" => add("board"),
        "description_revisions_purged" => add("description"),
        "item_updated" | "item_moved" => {}
        _ => add(OTHER),
    }
    if let Some(all) = changes(event) {
        for field in all.iter().filter_map(|c| c["field"].as_str()) {
            if field != "mentions" {
                add(field_name(field));
            }
        }
    } else if let ("item_updated", Some(fields)) = (kind, data["fields"].as_array()) {
        for field in fields {
            add(field_name(field.as_str().unwrap_or_default()));
        }
    } else if kind == "item_moved" {
        add(if is_status_change(event) {
            "status"
        } else {
            OTHER
        });
    }
    if names.is_empty() {
        names.push(OTHER);
    }
    names
}

/// "a", "a and b", "a, b and c".
fn list(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn group(run: &[&Value]) -> Row {
    let named: Vec<&'static str> = run.iter().flat_map(|event| event_fields(event)).collect();
    let fields: Vec<&'static str> = FIELD_ORDER
        .iter()
        .copied()
        .filter(|name| named.contains(name))
        .collect();
    Row::Group {
        seqs: run.iter().map(|event| seq(event)).collect(),
        summary: format!("{} events: changed {}", run.len(), list(&fields)),
        fields,
    }
}

fn seq(event: &Value) -> u64 {
    event["seq"].as_u64().unwrap_or_default()
}

/// The compact rows of a history page (`item_history`'s items, oldest
/// first): runs of two or more collapsible events become groups.
pub(crate) fn group_history(events: &[&Value]) -> Vec<Row> {
    let latest_status = events
        .iter()
        .rev()
        .find(|event| is_status_change(event))
        .map(|event| seq(event));
    let mut rows = Vec::new();
    let mut run: Vec<&Value> = Vec::new();
    let flush = |run: &mut Vec<&Value>, rows: &mut Vec<Row>| {
        if run.len() >= 2 {
            rows.push(group(run));
        } else {
            rows.extend(run.iter().map(|event| Row::Event { seq: seq(event) }));
        }
        run.clear();
    };
    for event in events {
        if event["kind"].as_str() == Some("comment_added")
            || Some(seq(event)) == latest_status
            || stays_visible(event)
        {
            flush(&mut run, &mut rows);
            rows.push(Row::Event { seq: seq(event) });
        } else {
            run.push(event);
        }
    }
    flush(&mut run, &mut rows);
    rows
}

/// `item:version` of an event's card, when it carries one.
fn card_key(event: &Value) -> Option<String> {
    let item = event["item"].as_str()?;
    let version = event["data"]["item"]["version"].as_u64()?;
    Some(format!("{item}:{version}"))
}

/// The feed's events of a history page, as the web feed keeps them
/// (`mergeFeed`): no bookkeeping or liveness events, no `item_updated` that
/// only echoes a `subscribers_changed`, no `subscribers_changed` whose write's
/// `item_updated` carries the level, no departure row of a board move.
fn feed_events(items: &[Value]) -> Vec<&Value> {
    let leveled: Vec<String> = items
        .iter()
        .filter(|event| {
            event["kind"].as_str() == Some("item_updated")
                && changes_field(event, "subscription_level")
        })
        .filter_map(card_key)
        .collect();
    items
        .iter()
        .filter(|event| {
            let kind = event["kind"].as_str().unwrap_or_default();
            let echo = kind == "item_updated"
                && changes(event).is_some_and(|all| {
                    !all.is_empty()
                        && all
                            .iter()
                            .all(|c| c["field"].as_str() == Some("subscribers"))
                });
            let paired = kind == "subscribers_changed"
                && card_key(event).is_some_and(|key| leveled.contains(&key));
            let departure =
                kind == "item_board_changed" && event["data"]["departure"].as_bool() == Some(true);
            !matches!(kind, "item_counters" | "owner_activity") && !echo && !paired && !departure
        })
        .collect()
}

/// The compact rows of an `item_history` result (its `items`).
pub(crate) fn history_groups(history: &Value) -> Vec<Row> {
    let items = history["items"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    group_history(&feed_events(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shared fixtures: the web feed's grouping reads the same file
    /// (`store/feedGroups.test.ts`).
    #[test]
    fn groups_the_shared_fixtures() {
        let doc: Value =
            serde_json::from_str(include_str!("../tests/fixtures/activity-groups.json"))
                .expect("fixtures parse");
        let cases = doc["cases"].as_array().expect("cases");
        assert_ne!(cases.len(), 0, "no fixture cases");
        for case in cases {
            let events: Vec<&Value> = case["events"].as_array().expect("events").iter().collect();
            let rows = serde_json::to_value(group_history(&events)).expect("rows serialize");
            assert_eq!(rows, case["rows"], "{}", case["name"]);
        }
    }
}
