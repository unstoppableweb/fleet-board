//! JSON Schemas for the string-shaped domain types (feature `json-schema`).
//!
//! The MCP tool surface (ADR 0002) derives each tool's input schema from the
//! wire types, so a schema cannot drift from what the daemon accepts. Types
//! with derived serde get a derived schema next to their definition; the types
//! here serialize as one string through a validating parser, so their schema
//! is a string with a description of the accepted spelling. Every one is
//! inlined: tool schemas carry no `$defs`.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};

/// A plain string schema with a description.
pub(crate) fn string(description: &str) -> Schema {
    json_schema!({ "type": "string", "description": description })
}

/// Implements an inlined string schema for a type that serializes as a string.
macro_rules! string_schema {
    ($($type:ty => $description:literal;)+) => {
        $(
            impl JsonSchema for $type {
                fn inline_schema() -> bool {
                    true
                }

                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed(stringify!($type))
                }

                fn json_schema(_: &mut SchemaGenerator) -> Schema {
                    string($description)
                }
            }
        )+
    };
}

string_schema! {
    crate::ItemId => "An item id: `tsk_…` (a task) or `prj_…` (a project).";
    crate::ItemRef => "An item: its id (`tsk_…` or `prj_…`), `board#number` (such as `web#42`), or `board/key`.";
    crate::BoardRef => "A board: its id (`brd_…`) or slug.";
    crate::StatusRef => "A status: its id (`sts_…`) or case-insensitive name.";
    crate::AgentLookup => "An agent: its id (`agt_…`) or name (`name` or `@name`).";
    crate::LabelRef => "A label: its id (`lbl_…`) or case-insensitive name.";
    crate::Cursor => "An opaque event cursor (`<store_id>.<seq>.<tag>`), as returned by an earlier call.";
    crate::FieldFilter => "An exact field match: `key=value`.";
    crate::LinkFilter => "An exact link match: `kind=target`.";
    crate::AgentName => "An agent name: `[a-z0-9][a-z0-9._-]{0,63}`.";
    crate::BoardSlug => "A board slug: `[a-z0-9][a-z0-9-]{0,39}`.";
    crate::Instructions => "Markdown orchestration instructions, at most 64 KiB.";
    crate::CommentBody => "A markdown comment, 1 byte to 16 KiB, not only whitespace.";
    crate::FieldKey => "A field key: `[a-z0-9][a-z0-9._-]{0,63}`.";
    crate::FieldValue => "A field value: 1-512 characters on one line.";
    crate::StatusMessage => "Markdown accompanying the change, at most 4 KiB; it is posted as a progress note.";
    crate::WaitingQuestion => "What the item is waiting on, in markdown, at most 2 KiB.";
    crate::ItemTitle => "An item title: 1-300 characters on one line.";
    crate::Description => "A markdown description, at most 64 KiB.";
    crate::ItemKey => "A client-chosen key, unique across a board's items (letters, digits and `/:._-`).";
    crate::filter::QueryOrder => "An order: rank (one board) or unified, each in one direction; or priority, estimate, due, created, updated, status_changed, title, completed or waiting (only with a `waiting:` condition that names agents), each with `_desc` for descending (`priority_desc`).";
    crate::filter::GroupBy => "A grouping: status, status_category, owner, priority, project, parent, board, or `label_group:<name>`.";
    crate::LinkTarget => "A link target, at most 2048 bytes on one line.";
    crate::MessageSubject => "A message subject: one line, at most 200 characters.";
    crate::MessageBody => "A markdown message body, at most 16 KiB.";
    crate::StatusName => "A status name: 1-80 characters on one line.";
    crate::LabelName => "A label name: one line, at most 64 characters, no commas.";
    crate::MilestoneName => "A milestone name: 1-80 characters on one line.";
    crate::Color => "A CSS hex color: `#rgb` or `#rrggbb`.";
    crate::RepoRef => "A GitHub repository: `owner/repo`.";
    crate::PullRequestRef => "A pull request: `owner/repo#number` or its GitHub URL.";
}
