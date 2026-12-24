//! Recipient-private subscribe-before-replay streaming.
use board_core::{AgentId, Cursor, InboxEvent, InboxEventBody};
use board_store::{FeedError, InboxFeed, Store, StoreError, replay_read};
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
        recovery_deadline: None,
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
    recovery_deadline: Option<tokio::time::Instant>,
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
            } else {
                self.recovery_deadline = self.store.recovery_deadline();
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
                // A kind from a newer boardd: skip it, past the cursor.
                if event.body == InboxEventBody::Unknown {
                    continue;
                }
                return Some(InboxHubItem::Event(event));
            }
            let cursor = self.cursor?;
            self.generation = self.store.redaction_generation().finished;
            match replay_read(
                self.recovery_deadline,
                self.store.inbox_after(self.agent, &cursor, 500),
            )
            .await
            {
                Ok(events) if !events.is_empty() => {
                    self.replay.extend(events);
                    continue;
                }
                Ok(_) => {}
                Err(StoreError::SnapshotRequired) => {
                    self.done = true;
                    return match replay_read(
                        self.recovery_deadline,
                        self.store.inbox_head(self.agent),
                    )
                    .await
                    {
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
            self.recovery_deadline = None;
            loop {
                match self.feed.recv().await {
                    Ok(event) if event.recipient == self.agent && event.seq > cursor.seq => break,
                    Ok(_) => {}
                    Err(FeedError::Lagged(_)) => {
                        self.feed = self.store.inbox_feed();
                        self.recovery_deadline = self.store.recovery_deadline();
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
            client_session: None,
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
            client_session: None,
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
        let cursor = store.inbox_head(agent.id).await?;
        let foreign = store.inbox_after(other.id, &start, 1).await?;
        let (sender, receiver) = tokio::sync::broadcast::channel(2);
        let mut live = Subscription {
            store: Arc::clone(&store),
            agent: agent.id,
            feed: InboxFeed::from_messages(receiver),
            cursor: Some(cursor),
            initialized: false,
            replay: VecDeque::new(),
            recovery_deadline: None,
            generation: 0,
            done: false,
        };
        sender.send(board_store::FeedMessage::Event(Arc::clone(&foreign[0])))?;
        let next = tokio::spawn(async move { live.next().await });
        let limit = std::time::Duration::from_secs(5);
        tokio::time::timeout(limit, async {
            while !sender.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        store
            .send_message(
                &ctx,
                SendMessage {
                    recipients: vec![other.id, agent.id],
                    subject: None,
                    body: MessageBody::parse("after replay")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        sender.send(board_store::FeedMessage::Resync)?;
        let Some(InboxHubItem::Event(event)) = tokio::time::timeout(limit, next).await?? else {
            return Err("expected a private event".into());
        };
        assert_eq!(event.recipient, agent.id);
        assert_eq!(event.seq.0, cursor.seq.0 + 1);
        Ok(())
    }

    /// A stored private event of a kind
    /// that this build does not know (a newer boardd wrote it) decodes as
    /// `Unknown`, and replay skips it: the stream does not stop at the row,
    /// and the next known event still arrives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn replay_skips_a_stored_event_of_an_unknown_kind() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("inbox.db");
        let open = |path: std::path::PathBuf| {
            tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path))
        };
        let store = open(path.clone()).await??;
        let digest = TokenDigest::new([43; 32]);
        let agent = store
            .register_agent(
                &WriteCtx {
                    actor: ActorRef::LocalAdmin,
                    now: Timestamp(1),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                NewAgent {
                    name: AgentName::parse("future-reader")?,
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
        let ctx = WriteCtx {
            actor: ActorRef::Agent {
                agent: AgentRef::from(&agent),
                token_digest: digest,
            },
            now: Timestamp(2),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let message = |text: &'static str| -> Result<SendMessage, board_core::CoreError> {
            Ok(SendMessage {
                recipients: vec![agent.id],
                subject: None,
                body: MessageBody::parse(text)?,
                reference: None,
                urgent: false,
            })
        };
        store
            .send_message(&ctx, message("before the future row")?)
            .await?;
        store.close().await?;
        // A newer boardd's row: seq 2, a kind and data this build lacks.
        let connection = rusqlite::Connection::open(&path)?;
        let stored: String = connection.query_row(
            "SELECT data FROM inbox_events WHERE recipient=? AND seq=1",
            [agent.id.to_string()],
            |row| row.get(0),
        )?;
        let mut row: serde_json::Value = serde_json::from_str(&stored)?;
        row["seq"] = 2.into();
        row["tag"] = 77.into();
        row["kind"] = "a_later_kind".into();
        row["data"] = serde_json::json!({"opaque": [1, 2, 3]});
        connection.execute(
            "INSERT INTO inbox_events(recipient,seq,tag,at,kind,data) VALUES(?,2,77,2,?,?)",
            rusqlite::params![agent.id.to_string(), "a_later_kind", row.to_string()],
        )?;
        connection.execute(
            "UPDATE agents SET inbox_seq=2,inbox_tag=77 WHERE id=?",
            [agent.id.to_string()],
        )?;
        drop(connection);
        let store: Arc<dyn Store> = Arc::new(open(path).await??);
        store
            .send_message(&ctx, message("after the future row")?)
            .await?;
        let start = Cursor::start(store.store_id());
        let stored = store.inbox_after(agent.id, &start, 10).await?;
        assert_eq!(
            stored
                .iter()
                .map(|event| (event.seq.0, event.body.kind()))
                .collect::<Vec<_>>(),
            [
                (1, "message_received"),
                (2, "unknown"),
                (3, "message_received")
            ],
            "the stored row decodes as Unknown"
        );
        let subscription =
            subscribe(Arc::clone(&store), agent.id, Some(start)).map(|(_, item)| item);
        tokio::pin!(subscription);
        let mut sequences = Vec::new();
        for _ in 0..2 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), subscription.next())
                .await?
                .ok_or("the stream stopped at the unknown row")?
            {
                InboxHubItem::Event(event) => sequences.push(event.seq.0),
                InboxHubItem::Reset(_) => return Err("unexpected reset".into()),
            }
        }
        assert_eq!(sequences, [1, 3], "the unknown row is skipped");
        Ok(())
    }
}
