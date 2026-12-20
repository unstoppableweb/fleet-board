//! Backend-neutral inbox commands, snapshots and committed event feed.

use crate::FeedError;
use board_core::{
    AgentId, BoardId, InboxEvent, Message, MessageBody, MessageId, MessageRef, MessageSubject,
    Page, Topic,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::broadcast;

/// Validated direct-message content and resolved recipient ids.
#[derive(Debug, Clone)]
pub struct SendMessage {
    /// At most 100 distinct active recipients.
    pub recipients: Vec<AgentId>,
    /// Optional subject.
    pub subject: Option<MessageSubject>,
    /// Markdown message content.
    pub body: MessageBody,
    /// What the message is about (its board and item), if anything.
    pub reference: Option<MessageRef>,
    /// Marks the message urgent. Only the local
    /// administrator and the agents named in `delivery.urgent_senders` may
    /// set it; anyone else gets `forbidden` (`urgent_sender_required`).
    pub urgent: bool,
}

/// Server-side inbox filters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxFilter {
    /// Include only unread rows.
    pub unread_only: bool,
    /// Notification topic.
    pub topic: Option<Topic>,
    /// Referenced board.
    pub board: Option<BoardId>,
    /// Direct sender.
    pub sender: Option<AgentId>,
}

/// Inbox list and the recipient's private stream head.
pub type InboxPage = Page<Message>;

/// Unread counters, including the overflow digest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxCounts {
    /// Transactionally maintained total unread messages.
    pub unread: u64,
    /// Counts by notification topic (direct messages have no topic).
    pub by_topic: std::collections::BTreeMap<String, u64>,
}

/// A committed direct-message fanout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSent {
    /// Thread shared by every recipient's copy.
    pub thread: MessageId,
    /// The newly written message ids.
    pub ids: Vec<MessageId>,
}

/// A subscriber to committed private events; consumers must filter recipient.
#[derive(Debug)]
pub struct InboxFeed {
    receiver: broadcast::Receiver<Arc<InboxEvent>>,
}
impl InboxFeed {
    /// Creates a feed from a bounded broadcast receiver.
    pub fn new(receiver: broadcast::Receiver<Arc<InboxEvent>>) -> Self {
        Self { receiver }
    }
    /// Receives the next committed event.
    pub async fn recv(&mut self) -> Result<Arc<InboxEvent>, FeedError> {
        self.receiver.recv().await.map_err(|e| match e {
            broadcast::error::RecvError::Lagged(n) => FeedError::Lagged(n),
            broadcast::error::RecvError::Closed => FeedError::Closed,
        })
    }

    /// Drains up to `max` buffered committed events without blocking.
    pub fn drain_ready(&mut self, max: usize) -> crate::DrainStatus {
        let mut saw = false;
        for _ in 0..max {
            match self.receiver.try_recv() {
                Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => saw = true,
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => {
                    return if saw {
                        crate::DrainStatus::Changed
                    } else {
                        crate::DrainStatus::Idle
                    };
                }
            }
        }
        crate::DrainStatus::Overflow
    }
}
