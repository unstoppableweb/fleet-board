//! Stable event envelope used by polling, item history and SSE (§4–5).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use board_core::{
    AgentId, BoardId, Cursor, Event, EventBody, EventVia, ItemId, Seq, StoreId, Timestamp,
};

/// Forward-compatible outer shape of one event on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Resume cursor for this event.
    pub cursor: Cursor,
    /// Monotonic event sequence number.
    pub seq: Seq,
    /// Time the event was written.
    pub at: Timestamp,
    /// Actor responsible for the event.
    #[serde(default)]
    pub actor: Option<AgentId>,
    /// Agent name denormalized when the event was written.
    #[serde(default)]
    pub actor_name: String,
    /// Parent identity of the actor at write time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_parent: Option<AgentId>,
    /// Authority used to make the change, when distinct from the event actor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<EventVia>,
    /// The client surface the write came through (feature
    /// `event.surface`): `cli`, `web`, `mcp`, `hook` or `api`; absent on older events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<board_core::Surface>,
    /// Caller session reported through `Board-Session` (feature
    /// `event.client_session`); absent when not sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_session: Option<String>,
    /// Board affected, absent for daemon-wide events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<BoardId>,
    /// Item affected, when the event concerns one item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemId>,
    /// Event kind as a string so newer kinds remain skippable.
    pub kind: String,
    /// Set when a comment delete or a revision purge rewrote this event's
    /// stored payload; seq, kind, actor and time are unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub redacted: bool,
    /// Kind-specific payload retained as generic JSON.
    pub data: Value,
}

impl EventEnvelope {
    /// Converts a committed core event into its stable wire envelope.
    pub fn from_event(store_id: StoreId, event: &Event) -> Self {
        let encoded = serde_json::to_value(&event.body).unwrap_or(Value::Null);
        let data = encoded.get("data").cloned().unwrap_or(Value::Null);
        Self {
            cursor: Cursor {
                store_id,
                seq: event.seq,
                tag: event.tag,
            },
            seq: event.seq,
            at: event.at,
            actor: event.actor,
            actor_name: event.actor_name.clone(),
            actor_parent: event.actor_parent,
            via: event.via,
            surface: event.surface,
            client_session: event.client_session.clone(),
            board: event.board,
            item: event.item,
            kind: event.body.kind().as_str().to_owned(),
            redacted: event.redacted,
            data,
        }
    }

    /// Projects an authorized hosted event without historical dependency totals.
    pub fn from_hosted_event(store_id: StoreId, event: &Event) -> Self {
        let mut envelope = Self::from_event(store_id, event);
        if let Some(card) = envelope.data.get_mut("item").and_then(Value::as_object_mut) {
            card.remove("dep_count");
            card.remove("open_deps");
            envelope.data["dependency_counts_omitted"] = Value::Bool(true);
        }
        if let Some(fields) = envelope
            .data
            .get_mut("fields")
            .and_then(Value::as_array_mut)
        {
            fields.retain(|field| !matches!(field.as_str(), Some("dep_count" | "open_deps")));
        }
        envelope
    }

    /// Decodes a known event body, returning None for unknown future kinds.
    pub fn body(&self) -> Result<Option<EventBody>, serde_json::Error> {
        EventBody::decode(&self.kind, self.data.clone())
    }
}
