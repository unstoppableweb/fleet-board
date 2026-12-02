//! Additive push-delivery and turn-boundary hook RPCs (protocol 3).

use board_core::{AgentLookup, CoreError, Cursor, Message, Seq};
use serde::{Deserialize, Serialize};

/// Test one configured channel; an absent agent selects the authenticated caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDeliveryParams {
    /// Administrator-selected target; agent credentials may only select themselves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLookup>,
    /// Channel id returned on the agent profile.
    pub channel: String,
}

/// Result of one worker-executed probe. No transport output or secret is returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDeliveryResult {
    /// Tested channel id.
    pub channel: String,
    /// Outcome of this attempt.
    pub outcome: TestDeliveryOutcome,
    /// Board-log cursor observed after recording a successful probe.
    pub cursor: Cursor,
    /// Probes are never replayed.
    pub replayed: bool,
    /// The `fleet` executable the daemon runs, for a fleet channel (absent
    /// for other kinds, or when no `fleet` was found at daemon start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fleet_bin: Option<String>,
    /// Why the attempt failed, when it did (`reason` `unauthorized_caller`
    /// comes with `outcome` `dead`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<board_core::DeliveryFailure>,
}

/// Receiver-independent attempt classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestDeliveryOutcome {
    /// The receiver accepted the notification.
    Delivered,
    /// A transient failure; a normal outbox batch would retry.
    Retrying,
    /// A permanent refusal.
    Dead,
}

/// Read-only shadow-mode report: per topic and urgency,
/// how many notices were sent and how many their recipient acted on.
/// Local administrator only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReportParams {
    /// Count only the notices about this board.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<board_core::BoardRef>,
    /// Count only the notices created at or after this time (Unix
    /// milliseconds); absent counts every retained message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<board_core::Timestamp>,
}

/// Fetch unread messages beyond this harness session's private cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxHookParams {
    /// Opaque harness session identity, scoped to the authenticated agent.
    pub session: String,
    /// Optional informational harness label (`claude`, `codex`, `cursor`, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// At most 20 messages; defaults to 20.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

impl InboxHookParams {
    /// Validates bounded input before reading storage.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_session(&self.session)?;
        if self.limit.is_some_and(|limit| !(1..=20).contains(&limit)) {
            return Err(CoreError::invalid("limit", "must be between 1 and 20"));
        }
        if self
            .harness
            .as_ref()
            .is_some_and(|h| h.len() > 64 || h.chars().any(char::is_control))
        {
            return Err(CoreError::invalid(
                "harness",
                "must be at most 64 characters without controls",
            ));
        }
        Ok(())
    }
}

/// A fetch changes neither read state nor the session cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxHookResult {
    /// Unread full messages in private sequence order, ready for untrusted framing.
    pub messages: Vec<Message>,
    /// Acknowledge this sequence only after successfully writing hook output.
    pub through: Seq,
}

/// Acknowledge successfully printed messages, without marking them read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckInboxHookParams {
    /// The same harness session used in the fetch.
    pub session: String,
    /// Last printed message's private sequence.
    pub through: Seq,
}

impl AckInboxHookParams {
    /// Validates the session identity.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_session(&self.session)
    }
}

/// Session cursor after acknowledging hook output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AckInboxHookResult {
    /// Monotonic session cursor.
    pub through: Seq,
    /// Board-log cursor associated with this transaction.
    pub cursor: Cursor,
    /// Private-stream cursor including `hook_acknowledged` when advanced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbox_cursor: Option<Cursor>,
    /// Whether an idempotent acknowledgement was replayed.
    pub replayed: bool,
}

fn validate_session(session: &str) -> Result<(), CoreError> {
    if session.is_empty() || session.len() > 256 || session.chars().any(char::is_control) {
        return Err(CoreError::invalid(
            "session",
            "expected 1-256 bytes without controls",
        ));
    }
    Ok(())
}
