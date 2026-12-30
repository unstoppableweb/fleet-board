//! Inbox RPC params, results, and the private stream envelope.

use std::collections::BTreeMap;

use board_core::{
    AgentLookup, BoardRef, CoreError, Cursor, InboxEvent, InboxEventBody, ItemRef, Message,
    MessageBody, MessageId, MessageSubject, MessageSummary, PageToken, Settings, StoreId, Topic,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
fn is_false(value: &bool) -> bool {
    !value
}

/// Parameters for `send_message`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageParams {
    /// Recipient agents, named by id or normalized name.
    pub recipients: Vec<AgentLookup>,
    /// Optional message subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<MessageSubject>,
    /// Markdown message body.
    pub body: MessageBody,
    /// The item the message is about, recorded as the message's `ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<ItemRef>,
    /// Mark the message urgent: an action item such as a failed gate, a
    /// risk or an owner relay. Only the agents in the
    /// `delivery.urgent_senders` setting may set it (also through the local
    /// administrator on their behalf); anyone else gets `forbidden` with
    /// reason `urgent_sender_required`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
}

impl SendMessageParams {
    /// Checks the recipient count before resolution in the daemon.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.recipients.is_empty() {
            return Err(CoreError::invalid(
                "recipients",
                "must include at least one agent",
            ));
        }
        if self.recipients.len() > board_core::limits::MAX_MESSAGE_RECIPIENTS {
            return Err(CoreError::invalid(
                "recipients",
                format!(
                    "at most {} recipients",
                    board_core::limits::MAX_MESSAGE_RECIPIENTS
                ),
            ));
        }
        Ok(())
    }
}

/// Result of sending one direct-message thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSent {
    /// Shared id for all recipient rows in this send.
    pub thread: MessageId,
    /// Per-recipient message ids.
    pub ids: Vec<MessageId>,
    /// Board-log cursor associated with the mutation.
    pub cursor: Cursor,
    /// Caller inbox cursor, present when the caller was a recipient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Parameters for `list_inbox`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListInboxParams {
    /// Return unread messages only.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unread_only: bool,
    /// Filter by notification topic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<Topic>,
    /// Filter by board id or slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardRef>,
    /// Filter by sender id or name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<AgentLookup>,
    /// Maximum messages to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque keyset page token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

impl ListInboxParams {
    /// Checks the keyset page limit.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_limit(self.limit, "limit")
    }
}

/// A keyset page of message metadata at the recipient's latest inbox cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPage {
    /// Messages in page order, without their bodies.
    pub items: Vec<MessageSummary>,
    /// Token for the next page, if one exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
    /// Latest inbox-stream cursor, including when this page is empty.
    pub cursor: Cursor,
    /// Unread notices cleared automatically by the caller's comments today (UTC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleared_by_answer_today: Option<u64>,
}

/// Parameters for `read_messages`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadMessagesParams {
    /// Message ids in the authenticated agent's inbox.
    pub ids: Vec<MessageId>,
}

/// Full messages returned by `read_messages` after marking them read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadMessagesResult {
    /// Full messages, including referenced instruction text when applicable.
    pub messages: Vec<Message>,
    /// Board-log cursor associated with the transaction.
    pub cursor: Cursor,
    /// Caller inbox cursor when its read state changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Parameters for `mark_read`; give ids or set `all: true`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkReadParams {
    /// Explicit message ids; absent when marking every unread message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ids: Option<Vec<MessageId>>,
    /// Mark all unread messages when true.
    #[serde(default, skip_serializing_if = "is_false")]
    pub all: bool,
}

impl MarkReadParams {
    /// Requires either explicit ids or `all: true`, but not both.
    pub fn validate(&self) -> Result<(), CoreError> {
        match (self.ids.is_some(), self.all) {
            (true, false) | (false, true) => Ok(()),
            (true, true) => Err(CoreError::invalid(
                "ids",
                "cannot be combined with all=true",
            )),
            (false, false) => Err(CoreError::invalid("ids", "provide ids or set all=true")),
        }
    }
}

/// Result of marking messages read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkReadResult {
    /// Ids whose read state changed.
    pub ids: Vec<MessageId>,
    /// Board-log cursor associated with the transaction.
    pub cursor: Cursor,
    /// Caller inbox cursor when its read state changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

/// Unread inbox counts, kept transactionally by the store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCounts {
    /// Total unread messages, including an overflow digest.
    pub unread: u64,
    /// Notification totals by topic; direct messages have no topic.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_topic: BTreeMap<String, u64>,
}

/// Empty parameters for `inbox_counts`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCountsParams {}

/// Parameters for `inbox_after`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxAfterParams {
    /// Resume from this recipient-private cursor.
    pub after: Cursor,
    /// Maximum inbox events to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl InboxAfterParams {
    /// Checks the private event batch limit.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_limit(self.limit, "limit")
    }
}

/// Wire envelope for one private inbox event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxEventEnvelope {
    /// Cursor for this event within the recipient's inbox log.
    pub cursor: Cursor,
    /// Monotonic event sequence number.
    pub seq: board_core::Seq,
    /// Time the event was written.
    pub at: board_core::Timestamp,
    /// Event kind as a string so newer kinds remain skippable.
    pub kind: String,
    /// Set when a comment delete or a revision purge rewrote this event's
    /// stored payload (feature `comment.delete`); absent otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
    /// Kind-specific payload retained as generic JSON.
    pub data: Value,
}

impl InboxEventEnvelope {
    /// Builds a wire envelope using the store id and event's private cursor.
    pub fn from_event(store_id: StoreId, event: &InboxEvent) -> Self {
        let encoded = serde_json::to_value(&event.body).unwrap_or(Value::Null);
        let data = encoded.get("data").cloned().unwrap_or(Value::Null);
        let cursor = Cursor {
            store_id,
            seq: event.seq,
            tag: event.tag,
        };
        Self {
            cursor,
            seq: event.seq,
            at: event.at,
            kind: event.body.kind().to_owned(),
            redacted: event.redacted,
            data,
        }
    }

    /// Decodes a known private event body, returning `None` for future kinds.
    pub fn body(&self) -> Result<Option<InboxEventBody>, serde_json::Error> {
        InboxEventBody::decode(&self.kind, self.data.clone())
    }
}

/// An ordered batch of private inbox events.
///
/// `inbox_after` skips stored rows of a kind that the daemon does not know
/// (a newer boardd wrote them), and counts only returned events toward the
/// limit. One call reads at most a scan cap of stored rows (1,000).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxEventBatch {
    /// Recipient-only events in sequence order.
    pub events: Vec<InboxEventEnvelope>,
    /// The cursor of the last stored row that the call read, returned or
    /// skipped; the requested cursor when it read none. An empty batch can
    /// so carry an advanced cursor (it skipped only unknown rows): resume
    /// from it, and no row is read twice.
    pub cursor: Cursor,
    /// More rows may follow at once: the call stopped at the limit or at the
    /// scan cap, not at the end of the stream (feature `inbox.more`). Poll
    /// again from `cursor` without a wait. Absent (`false`) when the call
    /// read to the end, or from a daemon without the feature.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

/// Empty parameters for `get_settings`.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetSettingsParams {}

/// Settings at a consistent board-log snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsResult {
    /// Current daemon-wide settings.
    pub settings: Settings,
    /// Board-log cursor associated with this snapshot.
    pub cursor: Cursor,
}

/// Parameters for `set_settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetSettingsParams {
    /// The settings to change; absent fields keep their current value.
    pub settings: board_core::SettingsPatch,
}

impl SetSettingsParams {
    /// Checks the setting bounds before applying them.
    pub fn validate(&self) -> Result<(), CoreError> {
        self.settings.validate()
    }
}

/// Result of changing daemon-wide settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsWritten {
    /// Current daemon-wide settings.
    pub settings: Settings,
    /// Cursor of the settings event or observed no-op snapshot.
    pub cursor: Cursor,
    /// Caller inbox cursor when the mutation also notified the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Whether an earlier idempotent result was replayed.
    pub replayed: bool,
}

fn validate_limit(limit: Option<u32>, field: &'static str) -> Result<(), CoreError> {
    if let Some(limit) = limit
        && !(1..=board_core::limits::MAX_PAGE_LIMIT).contains(&limit)
    {
        return Err(CoreError::invalid(
            field,
            format!(
                "must be between 1 and {}",
                board_core::limits::MAX_PAGE_LIMIT
            ),
        ));
    }
    Ok(())
}
