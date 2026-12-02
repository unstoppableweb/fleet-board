//! Keeps the agent-facing skill `skills/board-mcp` in step with the MCP
//! tool registry (AGENTS.md: a change to the MCP tools updates the skill).
//!
//! Names only: every tool the server can list is mentioned in the skill, and
//! every `board_…` tool name the skill shows exists; the same for the event
//! types (`fleet_board.…`). A failure names the file to edit. Behavior
//! changes still need the prose re-read.

#![expect(
    clippy::expect_used,
    reason = "integration tests: a failed setup step should panic with its message"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use board_mcp::{Toolset, Toolsets};
use board_protocol::Manifest;

const SKILL_DIR: &str = "skills/board-mcp";

fn skill_files() -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        for entry in std::fs::read_dir(dir).expect("read skill dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                let text = std::fs::read_to_string(&path).expect("read skill file");
                out.push((path, text));
            }
        }
    }
    let mut files = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SKILL_DIR),
        &mut files,
    );
    files.sort();
    files
}

/// Every `board_…` word in `text`.
fn tool_words(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let mut words = BTreeSet::new();
    let mut start = 0;
    while let Some(found) = text[start..].find("board_") {
        let at = start + found;
        let boundary = at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
        let end = at
            + text[at..]
                .bytes()
                .take_while(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_'
                })
                .count();
        let word = &text[at..end];
        // `fleet_board.board_event` is an event type, not a tool.
        let event = text[..at].ends_with("fleet_board.");
        if boundary && !event && word.len() > "board_".len() && !word.ends_with('_') {
            words.insert(word.to_owned());
        }
        start = end.max(at + 1);
    }
    words
}

#[test]
fn skill_and_mcp_tools_agree() {
    let tools: BTreeSet<String> = board_mcp::tool_names(Toolsets::ALL, &Manifest::current())
        .into_iter()
        .map(str::to_owned)
        .collect();
    let toolsets: BTreeSet<String> = Toolset::ALL
        .iter()
        .map(|set| set.name().to_owned())
        .collect();
    let files = skill_files();
    assert!(!files.is_empty(), "{SKILL_DIR} has no markdown files");

    let mut problems = Vec::new();
    let mentioned: BTreeSet<String> = files
        .iter()
        .flat_map(|(_, text)| tool_words(text))
        .collect();
    for tool in tools.difference(&mentioned) {
        problems.push(format!(
            "tool `{tool}` is not mentioned anywhere under {SKILL_DIR}; add it to {SKILL_DIR}/references/tools.md"
        ));
    }
    for (path, text) in &files {
        for word in tool_words(text) {
            if !tools.contains(&word) && !toolsets.contains(&word) {
                problems.push(format!(
                    "{} names `{word}`, which is not an MCP tool or toolset; fix or remove it",
                    path.display()
                ));
            }
        }
    }
    let events: BTreeSet<String> = board_mcp::event_type_names()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let named: BTreeSet<String> = files
        .iter()
        .flat_map(|(_, text)| event_words(text))
        .collect();
    for event in events.difference(&named) {
        problems.push(format!(
            "event type `{event}` is not mentioned anywhere under {SKILL_DIR}; add it to the Events section of {SKILL_DIR}/SKILL.md"
        ));
    }
    for (path, text) in &files {
        for word in event_words(text) {
            if !events.contains(&word) {
                problems.push(format!(
                    "{} names `{word}`, which is not an MCP event type; fix or remove it",
                    path.display()
                ));
            }
        }
    }
    assert!(
        problems.is_empty(),
        "skills/board-mcp drifted:\n{}",
        problems.join("\n")
    );
}

/// Every `fleet_board.…` event type name in `text`.
fn event_words(text: &str) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    let mut start = 0;
    while let Some(found) = text[start..].find("fleet_board.") {
        let at = start + found;
        let end = at
            + "fleet_board.".len()
            + text[at + "fleet_board.".len()..]
                .bytes()
                .take_while(|byte| {
                    byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_'
                })
                .count();
        let word = &text[at..end];
        if word.len() > "fleet_board.".len() {
            words.insert(word.to_owned());
        }
        start = end;
    }
    words
}

#[test]
fn skill_frontmatter_names_the_skill() {
    let skill = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SKILL_DIR)
            .join("SKILL.md"),
    )
    .expect("skills/board-mcp/SKILL.md is missing");
    let mut lines = skill.lines();
    assert_eq!(
        lines.next(),
        Some("---"),
        "{SKILL_DIR}/SKILL.md needs frontmatter"
    );
    let front: Vec<&str> = lines.take_while(|line| *line != "---").collect();
    assert!(
        front.contains(&"name: board-mcp"),
        "frontmatter must say `name: board-mcp`"
    );
    assert!(
        front.iter().any(|line| line.starts_with("description:")),
        "frontmatter needs a `description:`"
    );
}

#[test]
fn the_tool_word_scanner_reads_names() {
    let words = tool_words("call `board_item_claim`, not board_* or my_board_x; board_admin.");
    assert_eq!(
        words.into_iter().collect::<Vec<_>>(),
        vec!["board_admin".to_owned(), "board_item_claim".to_owned()]
    );
}
