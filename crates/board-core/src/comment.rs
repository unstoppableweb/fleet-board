//! Comments and progress notes on items (ARCHITECTURE §3).

use serde::{Deserialize, Serialize};

use crate::agent::AgentRef;
use crate::attachment::Attachment;
use crate::error::CoreError;
use crate::id::CommentId;
use crate::item::ItemId;
use crate::limits;
use crate::mention::MentionOccurrence;
use crate::text::{multi_line, validated_string};
use crate::time::Timestamp;
use crate::wait::StructuredWaitAnswers;

/// A comment's kind. A leaf enum.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommentKind {
    /// A discussion comment.
    #[default]
    Comment,
    /// An agent's progress report on its work.
    Progress,
    /// A kind this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

validated_string!(
    /// A comment body in markdown: 1 byte to 16 KiB, not only whitespace.
    CommentBody
);

/// The text a deleted comment shows in place of its body. It is
/// not empty, so a client that reads `body` as a 1-byte to 16 KiB string
/// still decodes a tombstone.
pub const DELETED_COMMENT_TEXT: &str = "(deleted comment)";

/// Text that replaces an earlier comment revision in a stored copy after a purge.
pub const REMOVED_REVISION_TEXT: &str = "(earlier text removed)";

impl CommentBody {
    /// Parses a body.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let s = multi_line("body", raw, limits::MAX_COMMENT_BYTES)?;
        if s.trim().is_empty() {
            return Err(CoreError::invalid("body", "must not be empty"));
        }
        Ok(Self(s))
    }

    /// The body of a deleted comment: [`DELETED_COMMENT_TEXT`].
    pub fn deleted() -> Self {
        Self(DELETED_COMMENT_TEXT.to_owned())
    }
}

/// A comment or progress note with optional thread state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// Stable id.
    pub id: CommentId,
    /// The item it is on.
    pub item_id: ItemId,
    /// Who wrote it.
    pub author: AgentRef,
    /// Markdown body.
    pub body: CommentBody,
    /// Comment or progress note.
    #[serde(default)]
    pub kind: CommentKind,
    /// Resolved mentions in the immutable body, omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<MentionOccurrence>,
    /// When it was written.
    pub created_at: Timestamp,
    /// Root comment id for a reply; absent for a root comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<CommentId>,
    /// Time when the root thread was resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<Timestamp>,
    /// Agent who resolved the root thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<AgentRef>,
    /// Reply selected as the thread answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_by_comment: Option<CommentId>,
    /// Attachments currently associated with this comment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// Machine-readable structured wait answers, when this comment answers a wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<StructuredWaitAnswers>,
    /// The client surface it was written through; absent on older comments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<crate::event::Surface>,
    /// Caller session reported through `Board-Session`; absent when not sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_session: Option<String>,
    /// Number of edits; absent (0) for a comment never edited.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub revision: u64,
    /// Time of the last edit; absent for a comment never edited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<Timestamp>,
    /// Time of the delete; set on a tombstone only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<Timestamp>,
    /// Agent who deleted the comment; absent on a tombstone that the local
    /// administrator deleted without an agent identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_by: Option<AgentRef>,
    /// Set on a copy in an event payload or a replayed result whose text a
    /// later delete removed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
    /// Reactions on this comment, per name, on `list_comments` and
    /// `list_thread` pages; never stored and never in event payloads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<ReactionSummary>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl Comment {
    /// Whether this comment is a tombstone.
    pub const fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }
}

/// One allowed reaction name. The set is fixed and the manifest
/// lists it (`reactions`). A leaf enum.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ReactionName {
    /// 👍
    #[serde(rename = "+1")]
    PlusOne,
    /// 👎
    #[serde(rename = "-1")]
    MinusOne,
    /// 👀, seen.
    #[serde(rename = "eyes")]
    Eyes,
    /// ✅, done.
    #[serde(rename = "check")]
    Check,
    /// ❤️
    #[serde(rename = "heart")]
    Heart,
    /// 🎉
    #[serde(rename = "tada")]
    Tada,
    /// 🚀
    #[serde(rename = "rocket")]
    Rocket,
    /// 🤔
    #[serde(rename = "thinking")]
    Thinking,
    /// A name this build does not know. Requests refuse it.
    #[serde(other, rename = "unknown")]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl ReactionName {
    /// Every allowed name, in manifest and display order.
    pub const ALL: [Self; 8] = [
        Self::PlusOne,
        Self::MinusOne,
        Self::Eyes,
        Self::Check,
        Self::Heart,
        Self::Tada,
        Self::Rocket,
        Self::Thinking,
    ];

    /// Wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PlusOne => "+1",
            Self::MinusOne => "-1",
            Self::Eyes => "eyes",
            Self::Check => "check",
            Self::Heart => "heart",
            Self::Tada => "tada",
            Self::Rocket => "rocket",
            Self::Thinking => "thinking",
            Self::Unknown => "unknown",
        }
    }

    /// The emoji a client shows for this name.
    pub const fn emoji(self) -> &'static str {
        match self {
            Self::PlusOne => "👍",
            Self::MinusOne => "👎",
            Self::Eyes => "👀",
            Self::Check => "✅",
            Self::Heart => "❤️",
            Self::Tada => "🎉",
            Self::Rocket => "🚀",
            Self::Thinking => "🤔",
            Self::Unknown => "?",
        }
    }

    /// Parses a wire name; an unknown name is an error.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|name| name.as_str() == raw)
            .ok_or_else(|| {
                CoreError::invalid(
                    "name",
                    "must be one of +1, -1, eyes, check, heart, tada, rocket, thinking",
                )
            })
    }

    /// The position of this name in [`Self::ALL`], for display order.
    pub fn order(self) -> usize {
        Self::ALL
            .iter()
            .position(|name| *name == self)
            .unwrap_or(Self::ALL.len())
    }
}

impl std::str::FromStr for ReactionName {
    type Err = CoreError;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

/// The reactions of one name on one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionSummary {
    /// Reaction name.
    pub name: ReactionName,
    /// How many agents reacted with this name.
    pub count: u64,
    /// Who reacted, oldest first, at most [`limits::MAX_REACTION_AGENTS_SHOWN`].
    pub agents: Vec<AgentRef>,
}

/// One saved earlier text of a comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentRevision {
    /// Comment id.
    pub comment_id: CommentId,
    /// Revision number `n`: the text that edit `n` replaced.
    pub revision: u64,
    /// The earlier text.
    pub body: CommentBody,
    /// Resolved mentions in that text, omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<MentionOccurrence>,
    /// Who wrote that text (always the comment's author).
    pub author: AgentRef,
    /// When that text was written: the comment's creation for revision 1,
    /// else the time of edit `n - 1`.
    pub at: Timestamp,
}
