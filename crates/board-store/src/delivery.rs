//! Backend-neutral durable delivery leases and hook fetches.
use board_core::{AgentRef, DeliveryChannel, DeliveryPayload, Message, MessageId, Seq, Timestamp};
use serde::{Deserialize, Serialize};

/// A batch is dead once it has spent this long failing. Intervals that ended
/// in a wait (`DeliveryOutcome::Wait`) do not count.
pub const BATCH_FAILING_LIMIT_MS: i64 = 3_600_000;
/// A degraded channel is probed this long after its previous probe.
pub const CHANNEL_PROBE_INTERVAL_MS: i64 = 900_000;
/// The longest delay before a waiting batch is tried again.
pub const WAIT_BACKOFF_CAP_MS: i64 = 300_000;
/// Ids of delivery channels the worker cannot admit now (for example, a
/// channel that still has a child process running). The store neither returns
/// nor leases their batches and ignores their due times; their rows stay as
/// they are and come back once a later snapshot leaves the channel out.
pub type ChannelExclusion = std::collections::BTreeSet<String>;
/// Frozen batch, including its stable payload and receiver idempotency key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryBatch {
    /// Stable across retries and restarts.
    pub key: String,
    /// Channel snapshot.
    pub channel: DeliveryChannel,
    /// Recipient identity.
    pub agent: AgentRef,
    /// Frozen notification.
    pub payload: DeliveryPayload,
    /// Monotonic lease generation (starts at one).
    pub attempt: u32,
    /// Time of first attempt.
    pub created_at: Timestamp,
    /// Time this batch has spent failing so far, read from the outbox at
    /// claim time (never frozen): intervals that ended in a wait are
    /// excluded. The worker records it dead instead of attempting it once
    /// this reaches `BATCH_FAILING_LIMIT_MS`.
    #[serde(default)]
    pub failing_ms: u64,
}
/// Persisted result of one lease generation; no receiver output or secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Accepted.
    Delivered,
    /// Transient failure. The interval since the previous outcome (or the
    /// claim that froze the batch) counts as failing time; once the total
    /// reaches `BATCH_FAILING_LIMIT_MS` the store records the batch dead.
    Retry {
        /// Earliest next attempt (the store caps it at the remaining budget).
        next_at: Timestamp,
    },
    /// The receiver is reachable but not ready (fleet `state_mismatch`, exit
    /// 4): not a failure. The interval is not failing time, the channel's
    /// health and dead count are unchanged, and the wait counter grows.
    Wait {
        /// Earliest next attempt (at most `WAIT_BACKOFF_CAP_MS` away).
        next_at: Timestamp,
    },
    /// Permanently refused or exhausted.
    Dead,
    /// Part of the payload went out, then the attempt stopped (a delete
    /// committed while a process payload went to stdin): the receiver can act
    /// on the part it got. The store records the batch as `Dead` (health,
    /// counts, `delivery_failed`) and writes one [`DeliveryCut`] for each
    /// unread message of the batch, so no automatic delivery on that channel
    /// sends them again while they stay unread. The cuts go by the frozen
    /// message ids, so they hold also when the attempt no longer owns its
    /// rows (a repoint cancelled them, a re-arm cleared their batch, or a
    /// later attempt claimed them): then it writes the cuts and
    /// `delivery_failed`, marks dead the rows a retry or a later attempt
    /// holds, and leaves the health as it is. In the same write it stops
    /// each live copy of a cut message on the channel: a pending copy is
    /// cancelled, and so is another batch that holds one (its other
    /// messages go back to the channel). A write that records a cut raises
    /// [`crate::Store::redaction_generation`], so a later attempt stops at
    /// its last send check.
    Cut,
}
/// The record that an attempt on `channel_id` was cut while it sent
/// `message_id`. Ids and a time only: it never holds message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryCut {
    /// The channel the cut attempt used.
    pub channel_id: String,
    /// The unread message the attempt was sending.
    pub message_id: MessageId,
    /// When the store recorded the cut.
    pub cut_at: Timestamp,
}
/// A degraded channel the worker leased for one probe: a test delivery that
/// writes nothing to the inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelProbe {
    /// Owner of the channel.
    pub agent: AgentRef,
    /// Channel snapshot at claim time.
    pub channel: DeliveryChannel,
    /// The agent's harness reference (empty when it has none).
    pub session: String,
}

/// Unread messages beyond one harness session's cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookMessages {
    /// Ordered oldest first.
    pub messages: Vec<Message>,
    /// Last printed message position (or previous cursor when empty).
    pub through: Seq,
}
