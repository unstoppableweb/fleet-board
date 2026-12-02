//! Recipient-private subscribe-before-replay streaming.
use board_core::{AgentId, Cursor, InboxEvent};
use board_store::{FeedError, InboxFeed, Store, StoreError};
use futures::{Stream, stream};
use std::{collections::VecDeque, sync::Arc};

/// One private stream item.
#[derive(Debug)]
pub enum InboxHubItem {
    /// A committed event for the authenticated recipient.
    Event(Arc<InboxEvent>),
    /// Re-list the inbox, then resume at this cursor.
    Reset(Cursor),
}

/// Subscribes synchronously before any snapshot read or replay.
/// Each item is paired with the redaction generation that the stream checked
/// when it handed the item off (see `EventHub::subscribe_tagged`).
pub(crate) fn subscribe(
    store: Arc<dyn Store>,
    agent: AgentId,
    resume: Option<Cursor>,
) -> impl Stream<Item = (u64, InboxHubItem)> + Send + 'static {
    let feed = store.inbox_feed();
    let state = Subscription {
        store,
        agent,
        feed,
        cursor: resume,
        initialized: false,
        replay: VecDeque::new(),
        generation: 0,
        done: false,
    };
    stream::unfold(state, |mut state| async move {
        state
            .next()
            .await
            .map(|item| ((state.generation, item), state))
    })
}
struct Subscription {
    store: Arc<dyn Store>,
    agent: AgentId,
    feed: InboxFeed,
    cursor: Option<Cursor>,
    initialized: bool,
    replay: VecDeque<Arc<InboxEvent>>,
    /// The store's finished redaction generation, noted before the last
    /// replay read.
    generation: u64,
    done: bool,
}
impl Subscription {
    async fn next(&mut self) -> Option<InboxHubItem> {
        if self.done {
            return None;
        }
        if !self.initialized {
            self.initialized = true;
            if self.cursor.is_none() {
                self.cursor = match self.store.inbox_head(self.agent).await {
                    Ok(c) => Some(c),
                    Err(e) => {
                        self.fail(&e);
                        return None;
                    }
                };
            }
        }
        loop {
            if !self.replay.is_empty()
                && self.store.redaction_generation().started != self.generation
            {
                // A comment delete or purge began to commit after this page
                // was read: read it again once it settles.
                self.generation = crate::hub::settled_generation(self.store.as_ref()).await;
                self.replay.clear();
                continue;
            }
            if let Some(event) = self.replay.pop_front() {
                self.cursor = Some(Cursor {
                    store_id: self.store.store_id(),
                    seq: event.seq,
                    tag: event.tag,
                });
                return Some(InboxHubItem::Event(event));
            }
            let cursor = self.cursor?;
            self.generation = self.store.redaction_generation().finished;
            match self.store.inbox_after(self.agent, &cursor, 500).await {
                Ok(events) if !events.is_empty() => {
                    self.replay.extend(events);
                    continue;
                }
                Ok(_) => {}
                Err(StoreError::SnapshotRequired) => {
                    self.done = true;
                    return match self.store.inbox_head(self.agent).await {
                        Ok(c) => Some(InboxHubItem::Reset(c)),
                        Err(e) => {
                            self.fail(&e);
                            None
                        }
                    };
                }
                Err(error) => {
                    self.fail(&error);
                    return None;
                }
            }
            // The feed was subscribed before replay. A buffered commit causes
            // another durable read, deduped against the last delivered cursor.
            loop {
                match self.feed.recv().await {
                    Ok(event) if event.recipient == self.agent && event.seq > cursor.seq => break,
                    Ok(_) => {}
                    Err(FeedError::Lagged(_)) => {
                        self.feed = self.store.inbox_feed();
                        break;
                    }
                    Err(FeedError::Closed) => {
                        self.done = true;
                        return None;
                    }
                }
            }
        }
    }
    fn fail(&mut self, error: &StoreError) {
        tracing::error!(
            operation = "inbox_stream",
            error_class = crate::store_error_class(error),
            "private stream store read failed"
        );
        self.done = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use board_core::{
        ActorRef, AgentKind, AgentName, AgentRef, MessageBody, NewAgent, Timestamp, TokenDigest,
    };
    use board_store::{SendMessage, WriteCtx};
    use futures::StreamExt;
    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_handoff_preserves_writes_and_recipient_privacy() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox.db");
        let store: Arc<dyn Store> = Arc::new(
            tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path))
                .await??,
        );
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(1),
            idempotency: None,
            surface: None,
        };
        let digest = TokenDigest::new([41; 32]);
        let agent = store
            .register_agent(
                &admin,
                NewAgent {
                    name: AgentName::parse("recipient")?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                digest,
            )
            .await?
            .value;
        let other = store
            .register_agent(
                &admin,
                NewAgent {
                    name: AgentName::parse("other")?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: Vec::new(),
                },
                TokenDigest::new([42; 32]),
            )
            .await?
            .value;
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: AgentRef::from(&agent),
                token_digest: digest,
            },
            now: Timestamp(2),
            idempotency: None,
            surface: None,
        };
        let start = store.inbox_head(agent.id).await?;
        for _ in 0..510 {
            store
                .send_message(
                    &ctx,
                    SendMessage {
                        recipients: vec![agent.id],
                        subject: None,
                        body: MessageBody::parse("before replay")?,
                        reference: None,
                        urgent: false,
                    },
                )
                .await?;
        }
        let subscription =
            subscribe(Arc::clone(&store), agent.id, Some(start)).map(|(_, item)| item);
        tokio::pin!(subscription);
        let mut sequences = Vec::new();
        let first = subscription.next().await.ok_or("empty subscription")?;
        match first {
            InboxHubItem::Event(e) => sequences.push(e.seq.0),
            InboxHubItem::Reset(_) => return Err("unexpected reset".into()),
        }
        // These commits land with a full replay page already buffered. They
        // must arrive once after it, while another recipient's row stays private.
        store
            .send_message(
                &ctx,
                SendMessage {
                    recipients: vec![other.id],
                    subject: None,
                    body: MessageBody::parse("private other inbox")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        for _ in 0..3 {
            store
                .send_message(
                    &ctx,
                    SendMessage {
                        recipients: vec![agent.id],
                        subject: None,
                        body: MessageBody::parse("during replay")?,
                        reference: None,
                        urgent: false,
                    },
                )
                .await?;
        }
        for _ in 1..513 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), subscription.next())
                .await?
                .ok_or("stream ended")?
            {
                InboxHubItem::Event(event) => {
                    assert_eq!(event.recipient, agent.id);
                    sequences.push(event.seq.0);
                }
                InboxHubItem::Reset(_) => return Err("unexpected reset".into()),
            }
        }
        assert_eq!(sequences, (1..=513).collect::<Vec<_>>());
        Ok(())
    }
}
