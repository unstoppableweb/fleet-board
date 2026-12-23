//! Delivery lanes and digests: each outbox row is in
//! the lane its recipient's preferences give it when it is enqueued; each lane
//! of a channel has its own head, claims and batches; the always-immediate
//! classes ignore `digest_topics`; a preference never drops a notice. No
//! subprocesses or network.
use super::{
    Arc, CaseResult, CommentBody, CommentKind, ItemId, Precondition, Store, StoreError, Timestamp,
    WriteCtx, context, context_as, make_board, make_item,
};
use crate::{DeliveryBatch, DeliveryOutcome, EventFilter, InboxFilter, SendMessage};
use board_core::{
    ActorRef, AgentId, AgentLookup, AgentName, AgentPatch, DeliveryChannelRegistration,
    DeliveryChannelState, DeliveryLane, DeliveryPrefs, DeliveryPrefsPatch, DeliverySettingsPatch,
    EventBody, MessageBody, MessageId, PageRequest, SetOwner, SettingsPatch, Topic, Urgency,
};
use std::collections::{HashMap, HashSet};

/// The digest period of every case, in seconds.
const PERIOD_SECS: u32 = 600;
const PERIOD: i64 = 600_000;

fn admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

fn at(ctx: &WriteCtx, now: i64) -> WriteCtx {
    WriteCtx {
        now: Timestamp(now),
        ..ctx.clone()
    }
}

fn channel(escalate_to: Option<AgentName>) -> DeliveryChannelRegistration {
    DeliveryChannelRegistration::Exec {
        argv: vec!["/unused/test-relay".to_owned()],
        cwd: None,
        timeout_secs: 30,
        env: vec![],
        content: board_core::DeliveryContent::Notice,
        escalate_to,
    }
}

fn digest_on(digest_topics: Vec<Topic>) -> DeliveryPrefsPatch {
    DeliveryPrefsPatch {
        digest_secs: Some(PERIOD_SECS),
        immediate_topics: None,
        digest_topics: Some(digest_topics),
    }
}

/// The payload `lane` of a batch in `lane`: only a digest batch names it, so
/// an immediate payload keeps the shape it had before lanes.
fn payload_lane(lane: DeliveryLane) -> Option<DeliveryLane> {
    (lane == DeliveryLane::Digest).then_some(lane)
}

/// A recipient with one exec channel that owns an item, and an agent that
/// comments on it (a digest notice) and sends it direct messages (immediate).
struct Lanes {
    store: Arc<dyn Store>,
    recipient: WriteCtx,
    actor: WriteCtx,
    item: ItemId,
    prefs: DeliveryPrefs,
}

impl Lanes {
    async fn new(
        store: &Arc<dyn Store>,
        slug: &str,
        prefs: DeliveryPrefsPatch,
    ) -> CaseResult<Self> {
        Self::with_channel(store, slug, prefs, channel(None)).await
    }

    async fn with_channel(
        store: &Arc<dyn Store>,
        slug: &str,
        prefs: DeliveryPrefsPatch,
        registration: DeliveryChannelRegistration,
    ) -> CaseResult<Self> {
        let board = make_board(store, slug, 1).await?.board.id;
        let creator = context(store.as_ref(), 1).await?;
        let recipient = context_as(store.as_ref(), &format!("{slug}-recipient"), 2).await?;
        let actor = context_as(store.as_ref(), &format!("{slug}-actor"), 2).await?;
        store.join_board(&recipient, board).await?;
        store.join_board(&actor, board).await?;
        let item = make_item(store, board, None, "Lane item", 3).await?.item.id;
        let id = recipient.actor.id().ok_or(StoreError::Unauthorized)?;
        // The owner notice comes before the channel, so no row is queued yet.
        store
            .set_owner(
                &at(&creator, 4),
                item,
                SetOwner {
                    owner: Some(id),
                    ..SetOwner::default()
                },
                Precondition::default(),
            )
            .await?;
        store
            .update_agent(
                &admin(5),
                id,
                AgentPatch {
                    delivery_channels: Some(vec![registration]),
                    ..AgentPatch::default()
                },
            )
            .await?;
        // The agent sets its own preferences.
        let prefs = store
            .update_agent(
                &at(&recipient, 6),
                id,
                AgentPatch {
                    delivery_prefs: Some(prefs),
                    ..AgentPatch::default()
                },
            )
            .await?
            .value
            .delivery_prefs;
        Ok(Self {
            store: Arc::clone(store),
            recipient,
            actor,
            item,
            prefs,
        })
    }

    fn id(&self) -> CaseResult<AgentId> {
        self.recipient.actor.id().ok_or(StoreError::Unauthorized)
    }

    /// The recipient's next digest time after `now`.
    fn due(&self, now: i64) -> CaseResult<i64> {
        Ok(self.prefs.next_digest_at(self.id()?, Timestamp(now)).0)
    }

    /// A time just after a digest time, so a whole period lies ahead.
    fn start(&self) -> CaseResult<i64> {
        Ok(self.due(1_000_000)? + 1)
    }

    /// The actor comments at `now` (`text` may mention the recipient); the
    /// recipient's notice created at `now` is the one it caused (a case that
    /// steps the clock back has a newer notice already).
    async fn comment_as(&self, ctx: &WriteCtx, now: i64, text: &str) -> CaseResult<MessageId> {
        self.store
            .add_comment(
                &at(ctx, now),
                self.item,
                CommentBody::parse(text)?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        let notice = self
            .store
            .list_inbox(self.id()?, InboxFilter::default(), PageRequest::first())
            .await?
            .items
            .into_iter()
            .find(|message| message.created_at == Timestamp(now));
        assert!(notice.is_some(), "the comment at {now} notified");
        Ok(notice.ok_or(StoreError::NotFound { what: "notice" })?.id)
    }

    async fn comment(&self, now: i64) -> CaseResult<MessageId> {
        self.comment_as(&self.actor, now, "lane progress").await
    }

    async fn direct(&self, now: i64, urgent: bool) -> CaseResult<MessageId> {
        Ok(self
            .store
            .send_message(
                &at(&self.actor, now),
                SendMessage {
                    recipients: vec![self.id()?],
                    subject: None,
                    body: MessageBody::parse("lane direct")?,
                    reference: None,
                    urgent,
                },
            )
            .await?
            .value
            .ids[0])
    }

    async fn set_prefs(&self, now: i64, prefs: DeliveryPrefsPatch) -> CaseResult {
        self.store
            .update_agent(
                &at(&self.recipient, now),
                self.id()?,
                AgentPatch {
                    delivery_prefs: Some(prefs),
                    ..AgentPatch::default()
                },
            )
            .await
            .map(|_| ())
    }

    async fn claim(&self, now: i64) -> CaseResult<Option<DeliveryBatch>> {
        self.store
            .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
            .await
    }

    /// Claims a batch at `now`, checks its lane and members, and finishes it
    /// as delivered.
    async fn deliver(&self, now: i64, lane: DeliveryLane, ids: &[MessageId]) -> CaseResult {
        let batch = self
            .claim(now)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        assert_eq!(
            batch.payload.lane,
            payload_lane(lane),
            "batch lane at {now}"
        );
        assert_eq!(batch.payload.message_ids, ids, "batch members at {now}");
        self.store
            .finish_delivery(&batch, DeliveryOutcome::Delivered, Timestamp(now))
            .await
    }

    async fn nothing_due(&self, now: i64) -> CaseResult {
        let batch = self.claim(now).await?;
        assert!(
            batch.is_none(),
            "nothing is due at {now}, but {:?} was claimed",
            batch.map(|batch| (batch.payload.lane, batch.payload.message_ids))
        );
        Ok(())
    }

    async fn channel_state(&self) -> CaseResult<DeliveryChannelState> {
        Ok(self
            .store
            .get_agent(&AgentLookup::Id(self.id()?))
            .await?
            .delivery_channels
            .first()
            .ok_or(StoreError::NotFound { what: "channel" })?
            .state)
    }
}

/// An immediate row is due at once and claimed alone while a
/// digest row waits; the digest rows of one period arrive in one batch at
/// the digest time, in `seq` order; a batch holds one lane only; the lane is
/// fixed at enqueue; the inbox keeps every message. The agent sets its own
/// preferences, which are validated and write `agent_updated`.
pub async fn delivery_lanes_contract(store: Arc<dyn Store>) -> CaseResult {
    let since = store.head().await?;
    let lanes = Lanes::new(&store, "lanes", digest_on(Vec::new())).await?;
    let id = lanes.id()?;
    assert_eq!(lanes.prefs.digest_secs, PERIOD_SECS);
    let updates = store
        .events_after(&since, &EventFilter::default(), 500)
        .await?
        .iter()
        .filter(|event| {
            matches!(&event.body, EventBody::AgentUpdated { agent } if agent.id == id && agent.delivery_prefs.digest_secs == PERIOD_SECS)
        })
        .count();
    assert_eq!(updates, 1, "the preference change is an event");
    // Validation: ranges and overlapping lists are refused; nothing changes.
    for bad in [
        DeliveryPrefsPatch {
            digest_secs: Some(59),
            ..DeliveryPrefsPatch::default()
        },
        DeliveryPrefsPatch {
            digest_secs: Some(86_401),
            ..DeliveryPrefsPatch::default()
        },
        DeliveryPrefsPatch {
            immediate_topics: Some(vec![Topic::Comment]),
            digest_topics: Some(vec![Topic::Comment]),
            ..DeliveryPrefsPatch::default()
        },
    ] {
        assert!(matches!(
            lanes.set_prefs(7, bad).await,
            Err(StoreError::Invalid(_))
        ));
    }
    assert_eq!(
        store.get_agent(&AgentLookup::Id(id)).await?.delivery_prefs,
        lanes.prefs
    );

    let start = lanes.start()?;
    let digest = start - 1 + PERIOD;
    assert_eq!(lanes.due(start)?, digest);
    // A digest row, then an immediate row: the immediate row is due now
    // and claimed alone; the digest row stays pending.
    let c1 = lanes.comment(start).await?;
    let d1 = lanes.direct(start + 1, false).await?;
    lanes
        .deliver(start + 2, DeliveryLane::Immediate, &[d1])
        .await?;
    lanes.nothing_due(start + 3).await?;
    // Two more digest rows in the same period.
    let c2 = lanes.comment(start + 10).await?;
    let c3 = lanes.comment(start + 20).await?;
    // An immediate row due at the digest time, behind the digest head in
    // `seq`: the digest batch does not sweep it in, and it comes alone next.
    let d2 = lanes.direct(digest, false).await?;
    lanes.nothing_due(digest - 1).await?;
    lanes
        .deliver(digest, DeliveryLane::Digest, &[c1, c2, c3])
        .await?;
    lanes
        .deliver(digest, DeliveryLane::Immediate, &[d2])
        .await?;
    lanes.nothing_due(digest + 1).await?;

    // The lane is fixed at enqueue: turning digests off keeps the pending
    // digest row in the digest lane but makes it due at once; the next
    // notice is immediate.
    let c4 = lanes.comment(digest + 5).await?;
    lanes
        .set_prefs(
            digest + 6,
            DeliveryPrefsPatch {
                digest_secs: Some(0),
                ..DeliveryPrefsPatch::default()
            },
        )
        .await?;
    let c5 = lanes.comment(digest + 7).await?;
    lanes
        .deliver(digest + 8, DeliveryLane::Digest, &[c4])
        .await?;
    lanes
        .deliver(digest + 8, DeliveryLane::Immediate, &[c5])
        .await?;
    lanes.nothing_due(digest + PERIOD).await?;

    // The inbox has every message, and the comments are digest notices.
    let inbox = store
        .list_inbox(id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    for message in [c1, c2, c3, c4, c5, d1, d2] {
        assert!(inbox.iter().any(|stored| stored.id == message));
    }
    assert!(
        inbox
            .iter()
            .filter(|message| message.topic == Some(Topic::Comment))
            .all(|message| message.urgency == Some(Urgency::Digest))
    );

    // A due digest head takes only the rows of its lane that are due: a row
    // queued after a longer period was set waits for its own digest time.
    let mut long = lanes.prefs.clone();
    long.digest_secs = 86_400;
    // The anchor comes from the random agent id: step past a 24 h digest
    // time that falls inside the next short period.
    let mut t0 = digest + PERIOD + 10;
    while long.next_digest_at(id, Timestamp(t0 + 3)).0 <= lanes.due(t0 + 1)? {
        t0 += PERIOD;
    }
    lanes.set_prefs(t0, digest_on(Vec::new())).await?;
    let first_due = lanes.due(t0 + 1)?;
    let c6 = lanes.comment(t0 + 1).await?;
    lanes
        .set_prefs(
            t0 + 2,
            DeliveryPrefsPatch {
                digest_secs: Some(long.digest_secs),
                ..DeliveryPrefsPatch::default()
            },
        )
        .await?;
    let second_due = long.next_digest_at(id, Timestamp(t0 + 3)).0;
    assert!(second_due > first_due, "the test needs a later second row");
    let c7 = lanes.comment(t0 + 3).await?;
    // The longer period did not move c6 later.
    lanes.nothing_due(first_due - 1).await?;
    lanes
        .deliver(first_due, DeliveryLane::Digest, &[c6])
        .await?;
    lanes.nothing_due(second_due - 1).await?;
    lanes
        .deliver(second_due, DeliveryLane::Digest, &[c7])
        .await?;

    // A shorter `digest_secs` moves a pending digest row
    // earlier, to the next digest time under the new period; the row keeps
    // its lane.
    let mut t1 = second_due + 10;
    while long.next_digest_at(id, Timestamp(t1)).0 <= lanes.due(t1 + 1)? {
        t1 += PERIOD;
    }
    let c8 = lanes.comment(t1).await?;
    lanes.set_prefs(t1 + 1, digest_on(Vec::new())).await?;
    let short_due = lanes.due(t1 + 1)?;
    lanes.nothing_due(short_due - 1).await?;
    lanes
        .deliver(short_due, DeliveryLane::Digest, &[c8])
        .await?;

    // A digest batch takes only the due prefix of its lane,
    // in `seq` order, so a row never goes out before an older one. A clock
    // that steps back queues a row due earlier behind one due later: the
    // batch stops at the first row that is not due.
    let s0 = short_due + 1;
    let a_due = lanes.due(s0)?;
    let ca = lanes.comment(s0).await?;
    let cb = lanes.comment(a_due + 1).await?;
    let cc = lanes.comment(s0 + 1).await?;
    lanes.deliver(a_due, DeliveryLane::Digest, &[ca]).await?;
    lanes.nothing_due(a_due + PERIOD - 1).await?;
    lanes
        .deliver(a_due + PERIOD, DeliveryLane::Digest, &[cb, cc])
        .await?;
    Ok(())
}

pub(super) async fn one_comment_uses_each_recipients_lane(store: &Arc<dyn Store>) -> CaseResult {
    let lanes = Lanes::new(store, "recipient-lanes", digest_on(Vec::new())).await?;
    let now = lanes.start()?;
    let creator = context(store.as_ref(), now).await?;
    let subscriber = creator.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .add_subscribers(
            &creator,
            lanes.item,
            vec![subscriber],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store
        .update_agent(
            &admin(now),
            subscriber,
            AgentPatch {
                delivery_channels: Some(vec![channel(None)]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let digest = lanes.comment(now + 1).await?;
    let immediate = store
        .list_inbox(subscriber, InboxFilter::default(), PageRequest::first())
        .await?
        .items
        .into_iter()
        .find(|message| {
            message.created_at == Timestamp(now + 1) && message.topic == Some(Topic::Comment)
        })
        .ok_or(StoreError::NotFound {
            what: "subscriber notice",
        })?;
    lanes
        .deliver(now + 1, DeliveryLane::Immediate, &[immediate.id])
        .await?;
    lanes.nothing_due(now + 1).await?;
    lanes
        .deliver(lanes.due(now + 1)?, DeliveryLane::Digest, &[digest])
        .await?;
    Ok(())
}

/// Retries, leases, the failing budget and degrade per lane. A retrying
/// digest batch does not hold back the immediate lane; a reclaimed lease
/// retries its own batch; three dead batches in the digest lane degrade the
/// channel, which pauses both lanes as before.
pub async fn delivery_lanes_failure_contract(store: Arc<dyn Store>) -> CaseResult {
    let lanes = Lanes::new(&store, "lane-failures", digest_on(Vec::new())).await?;
    let start = lanes.start()?;
    let digest = start - 1 + PERIOD;
    let c1 = lanes.comment(start).await?;
    let retried = lanes
        .claim(digest)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(retried.payload.lane, Some(DeliveryLane::Digest));
    assert_eq!(retried.payload.message_ids, [c1]);
    let retry_at = digest + 1_000_000;
    store
        .finish_delivery(
            &retried,
            DeliveryOutcome::Retry {
                next_at: Timestamp(retry_at),
            },
            Timestamp(digest + 1),
        )
        .await?;
    // The immediate lane is not behind the retrying digest head.
    let d1 = lanes.direct(digest + 10, false).await?;
    lanes
        .deliver(digest + 11, DeliveryLane::Immediate, &[d1])
        .await?;
    // A lease that expires is retried in its own lane, with its own key.
    let d2 = lanes.direct(digest + 20, false).await?;
    let leased = lanes
        .claim(digest + 21)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(leased.payload.message_ids, [d2]);
    let expired = digest + 21 + 90_001;
    store.maintain_deliveries(Timestamp(expired)).await?;
    assert!(!store.delivery_is_current(&leased).await?);
    let again = lanes
        .claim(expired + 1)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(again.key, leased.key);
    assert_eq!(again.payload.lane, payload_lane(DeliveryLane::Immediate));
    store
        .finish_delivery(&again, DeliveryOutcome::Delivered, Timestamp(expired + 2))
        .await?;
    lanes.nothing_due(retry_at - 1).await?;
    // The digest batch retries with its frozen key and members, then dies.
    let retry = lanes
        .claim(retry_at)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(retry.key, retried.key);
    assert_eq!(retry.payload.message_ids, [c1]);
    store
        .finish_delivery(&retry, DeliveryOutcome::Dead, Timestamp(retry_at + 1))
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Retrying);
    // Two more dead digest batches degrade the channel. An immediate batch
    // claimed before the degrade is in flight at the third death.
    let mut now = retry_at + 10;
    let mut queued = None;
    for round in 0..2 {
        lanes.comment(now).await?;
        let due = lanes.due(now)?;
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        assert_eq!(batch.payload.lane, Some(DeliveryLane::Digest));
        if round == 1 {
            let d3 = lanes.direct(due, false).await?;
            let in_flight = lanes
                .claim(due)
                .await?
                .ok_or(StoreError::NotFound { what: "batch" })?;
            assert_eq!(in_flight.payload.message_ids, [d3]);
            queued = Some(in_flight);
        }
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(due + 1))
            .await?;
        now = due + 10;
    }
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    // Its success does not recover the channel: only a probe or the local
    // administrator does.
    let queued = queued.ok_or(StoreError::NotFound { what: "batch" })?;
    store
        .finish_delivery(&queued, DeliveryOutcome::Delivered, Timestamp(now - 8))
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    // A degraded channel pauses both lanes, as before lanes.
    lanes.direct(now, false).await?;
    lanes.nothing_due(now + 1).await?;

    // A batch of the other lane that was claimed
    // before the degrade, but whose attempt has not started, does not start
    // on the degraded channel. Its renew defers it (no attempt, no failure),
    // and after the recovery it runs with its frozen key and members.
    let channel_id = store
        .get_agent(&AgentLookup::Id(lanes.id()?))
        .await?
        .delivery_channels
        .first()
        .ok_or(StoreError::NotFound { what: "channel" })?
        .id
        .clone();
    let recovered = now + 2;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    // Deliver what the recovery re-armed.
    let drained = recovered + 120_000;
    while let Some(batch) = lanes.claim(drained).await? {
        store
            .finish_delivery(&batch, DeliveryOutcome::Delivered, Timestamp(drained))
            .await?;
    }
    let t0 = lanes.due(drained)? + 1;
    let c = lanes.comment(t0).await?;
    let d = lanes.direct(t0, false).await?;
    let due = lanes.due(t0)?;
    let mut claimed = HashMap::new();
    for _ in 0..2 {
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        claimed.insert(batch.payload.lane, batch);
    }
    let refused = claimed
        .remove(&Some(DeliveryLane::Digest))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    let sibling = claimed
        .remove(&payload_lane(DeliveryLane::Immediate))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(refused.payload.message_ids, [c]);
    assert_eq!(sibling.payload.message_ids, [d]);
    store
        .finish_delivery_with_failure(
            &refused,
            DeliveryOutcome::Dead,
            Some(board_core::DeliveryFailure {
                reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
                at: Timestamp(due + 1),
                exit_code: None,
                http_status: None,
                detail: None,
            }),
            Timestamp(due + 1),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    assert!(
        !store.renew_delivery(&sibling, Timestamp(due + 2)).await?,
        "a batch does not start on a degraded channel"
    );
    assert!(!store.delivery_is_current(&sibling).await?);
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    lanes.nothing_due(due + 3).await?;
    // The outage lasts longer than the retry budget.
    // The degraded wait does not count toward it, so after the recovery one
    // transient failure retries the deferred batch; it does not die.
    let recovered = due + 4 + crate::BATCH_FAILING_LIMIT_MS;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    let mut resumed = false;
    let after = recovered + 120_000;
    let retry_at = after + 1_000;
    while let Some(batch) = lanes.claim(after).await? {
        let outcome = if batch.key == sibling.key {
            assert_eq!(batch.payload.message_ids, [d]);
            resumed = true;
            DeliveryOutcome::Retry {
                next_at: Timestamp(retry_at),
            }
        } else {
            DeliveryOutcome::Delivered
        };
        store
            .finish_delivery(&batch, outcome, Timestamp(after))
            .await?;
    }
    assert!(resumed, "the deferred batch runs after the recovery");
    let retry = lanes.claim(retry_at).await?.ok_or(StoreError::NotFound {
        what: "the deferred batch retries after one transient failure",
    })?;
    assert_eq!(retry.key, sibling.key);
    // The deferral is no failure of its own, so the degrade and the deferral
    // charge nothing: only the failure after the recovery counts.
    assert_eq!(retry.failing_ms, sibling.failing_ms);
    store
        .finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(retry_at))
        .await?;

    // An immediate batch is already retrying when the
    // digest lane's third dead batch degrades the channel. The outage lasts
    // longer than the retry budget; after the probe recovery one transient
    // failure retries the batch. The degraded wait does not count, so it does
    // not die: only the 1 ms of its first attempt counts.
    let t = lanes.due(retry_at)? + 1;
    let late = lanes.direct(t, false).await?;
    let backoff = lanes
        .claim(t)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(backoff.payload.message_ids, [late]);
    store
        .finish_delivery(
            &backoff,
            DeliveryOutcome::Retry {
                next_at: Timestamp(t + 3 * PERIOD + 60_000),
            },
            Timestamp(t + 1),
        )
        .await?;
    let mut now = t + 10;
    for _ in 0..3 {
        lanes.comment(now).await?;
        let due = lanes.due(now)?;
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        assert_eq!(batch.payload.lane, Some(DeliveryLane::Digest));
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(due + 1))
            .await?;
        now = due + 10;
    }
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    let recovered = now + crate::BATCH_FAILING_LIMIT_MS;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    let after = recovered + 120_000;
    let retry_at = after + 1_000;
    let mut resumed = false;
    while let Some(batch) = lanes.claim(after).await? {
        let outcome = if batch.key == backoff.key {
            resumed = true;
            DeliveryOutcome::Retry {
                next_at: Timestamp(retry_at),
            }
        } else {
            DeliveryOutcome::Delivered
        };
        store
            .finish_delivery(&batch, outcome, Timestamp(after))
            .await?;
    }
    assert!(resumed, "the retrying batch runs after the recovery");
    let retry = lanes.claim(retry_at).await?.ok_or(StoreError::NotFound {
        what: "the batch that was retrying at the degrade retries after one transient failure",
    })?;
    assert_eq!(retry.key, backoff.key);
    assert_eq!(retry.failing_ms, backoff.failing_ms + 1);
    store
        .finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(retry_at))
        .await?;

    // An immediate batch 10 ms short of its retry
    // budget is claimed again; the digest lane degrades the channel 6 ms
    // into that interval, and the batch's renew runs 1 s late. The deferral
    // is no failure, so that interval charges nothing; after the probe
    // recovery one transient failure retries the batch; it does not die.
    let limit = crate::BATCH_FAILING_LIMIT_MS;
    let due = lanes.due(retry_at + limit)?;
    let first = due - limit + 5;
    store
        .mark_read(&at(&lanes.recipient, first - 1), None)
        .await?;
    let spent = lanes.direct(first, false).await?;
    let tight = lanes
        .claim(first)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(tight.payload.message_ids, [spent]);
    store
        .finish_delivery(
            &tight,
            DeliveryOutcome::Retry {
                next_at: Timestamp(due),
            },
            Timestamp(due - 5),
        )
        .await?;
    let c = lanes.comment(due - 4).await?;
    let mut claimed = HashMap::new();
    for _ in 0..2 {
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        claimed.insert(batch.payload.lane, batch);
    }
    let refused = claimed
        .remove(&Some(DeliveryLane::Digest))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    let late = claimed
        .remove(&payload_lane(DeliveryLane::Immediate))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(refused.payload.message_ids, [c]);
    assert_eq!(late.key, tight.key);
    store
        .finish_delivery_with_failure(
            &refused,
            DeliveryOutcome::Dead,
            Some(board_core::DeliveryFailure {
                reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
                at: Timestamp(due + 1),
                exit_code: None,
                http_status: None,
                detail: None,
            }),
            Timestamp(due + 1),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    assert!(!store.renew_delivery(&late, Timestamp(due + 1_000)).await?);
    let recovered = due + 2_000;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    let resumed = lanes
        .claim(recovered + 1)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(resumed.key, tight.key);
    store
        .finish_delivery(
            &resumed,
            DeliveryOutcome::Retry {
                next_at: Timestamp(recovered + 2),
            },
            Timestamp(recovered + 1),
        )
        .await?;
    let retry = lanes
        .claim(recovered + 2)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(
        retry.key, tight.key,
        "the batch whose renew ran late retries after one transient failure"
    );
    // 10 ms short at the first retry; the deferred interval charges nothing.
    assert_eq!(
        i64::try_from(retry.failing_ms).map_err(|error| StoreError::Internal(error.to_string()))?,
        limit - 10
    );
    store
        .finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(recovered + 2))
        .await?;
    lanes
        .deliver(recovered + 2, DeliveryLane::Immediate, &[c])
        .await?;

    // An immediate batch claimed before the degrade
    // still waits for the channel lock at the probe recovery, and its renew
    // runs only after it. The outage lasts as long as the retry budget. The
    // recovery moves the batch's interval start later by the degraded wait,
    // so one transient failure charges only the 1 ms before the degrade:
    // the batch retries; it does not die.
    let due = lanes.due(recovered + 2)?;
    store
        .mark_read(&at(&lanes.recipient, due - 6), None)
        .await?;
    let d = lanes.direct(due - 5, false).await?;
    let c = lanes.comment(due - 4).await?;
    let mut claimed = HashMap::new();
    for _ in 0..2 {
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        claimed.insert(batch.payload.lane, batch);
    }
    let refused = claimed
        .remove(&Some(DeliveryLane::Digest))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    let waiting = claimed
        .remove(&payload_lane(DeliveryLane::Immediate))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(refused.payload.message_ids, [c]);
    assert_eq!(waiting.payload.message_ids, [d]);
    store
        .finish_delivery_with_failure(
            &refused,
            DeliveryOutcome::Dead,
            Some(board_core::DeliveryFailure {
                reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
                at: Timestamp(due + 1),
                exit_code: None,
                http_status: None,
                detail: None,
            }),
            Timestamp(due + 1),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    let recovered = due + 1 + limit;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    assert!(
        store.renew_delivery(&waiting, Timestamp(recovered)).await?,
        "a renew after the recovery starts the batch"
    );
    store
        .finish_delivery(
            &waiting,
            DeliveryOutcome::Retry {
                next_at: Timestamp(recovered + 1),
            },
            Timestamp(recovered),
        )
        .await?;
    let retry = lanes
        .claim(recovered + 1)
        .await?
        .ok_or(StoreError::NotFound {
            what: "the batch claimed before the degrade retries after one transient failure",
        })?;
    assert_eq!(retry.key, waiting.key);
    assert_eq!(retry.failing_ms, waiting.failing_ms + 1);
    store
        .finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(recovered + 1))
        .await?;
    lanes
        .deliver(recovered + 1, DeliveryLane::Immediate, &[c])
        .await?;

    // The store, not the daemon's channel lock, keeps
    // the degraded wait out of the budget when a Retry is recorded during the
    // degrade. An immediate batch 10 ms short of its retry budget is claimed
    // again; the digest lane degrades the channel 6 ms into that interval,
    // and the batch's Retry is recorded a whole budget later, still during
    // the degrade. The batch stays retrying, charged only up to the degrade.
    let due = lanes.due(recovered + 1 + limit)?;
    let first = due - limit + 5;
    store
        .mark_read(&at(&lanes.recipient, first - 1), None)
        .await?;
    let spent = lanes.direct(first, false).await?;
    let tight = lanes
        .claim(first)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(tight.payload.message_ids, [spent]);
    store
        .finish_delivery(
            &tight,
            DeliveryOutcome::Retry {
                next_at: Timestamp(due),
            },
            Timestamp(due - 5),
        )
        .await?;
    let c = lanes.comment(due - 4).await?;
    let mut claimed = HashMap::new();
    for _ in 0..2 {
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        claimed.insert(batch.payload.lane, batch);
    }
    let refused = claimed
        .remove(&Some(DeliveryLane::Digest))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    let late = claimed
        .remove(&payload_lane(DeliveryLane::Immediate))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(refused.payload.message_ids, [c]);
    assert_eq!(late.key, tight.key);
    store
        .finish_delivery_with_failure(
            &refused,
            DeliveryOutcome::Dead,
            Some(board_core::DeliveryFailure {
                reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
                at: Timestamp(due + 1),
                exit_code: None,
                http_status: None,
                detail: None,
            }),
            Timestamp(due + 1),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    store
        .finish_delivery(
            &late,
            DeliveryOutcome::Retry {
                next_at: Timestamp(due + 2),
            },
            Timestamp(due + 1 + limit),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    let recovered = due + 2 + limit;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    let retry = lanes
        .claim(recovered)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(
        retry.key, tight.key,
        "a Retry recorded during the degrade keeps the batch retrying"
    );
    // 10 ms short at the first retry, then 6 ms up to the degrade.
    assert_eq!(
        i64::try_from(retry.failing_ms).map_err(|error| StoreError::Internal(error.to_string()))?,
        limit - 4
    );
    store
        .finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(recovered))
        .await?;
    lanes
        .deliver(recovered, DeliveryLane::Immediate, &[c])
        .await?;

    // A degrade charges no batch of the other lane before that batch's own
    // outcome is known. An immediate batch is in flight when the digest lane
    // degrades the channel; after the recovery it returns a wait, so its
    // failing time stays what it was before the degrade.
    let due = lanes.due(recovered)?;
    store
        .mark_read(&at(&lanes.recipient, due - 6), None)
        .await?;
    let d = lanes.direct(due - 5, false).await?;
    let c = lanes.comment(due - 4).await?;
    let mut claimed = HashMap::new();
    for _ in 0..2 {
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        claimed.insert(batch.payload.lane, batch);
    }
    let refused = claimed
        .remove(&Some(DeliveryLane::Digest))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    let busy = claimed
        .remove(&payload_lane(DeliveryLane::Immediate))
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(refused.payload.message_ids, [c]);
    assert_eq!(busy.payload.message_ids, [d]);
    store
        .finish_delivery_with_failure(
            &refused,
            DeliveryOutcome::Dead,
            Some(board_core::DeliveryFailure {
                reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
                at: Timestamp(due + 1),
                exit_code: None,
                http_status: None,
                detail: None,
            }),
            Timestamp(due + 1),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    let recovered = due + 2;
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(recovered))
        .await?;
    assert!(
        store
            .renew_delivery(&busy, Timestamp(recovered + 1))
            .await?
    );
    store
        .finish_delivery(
            &busy,
            DeliveryOutcome::Wait {
                next_at: Timestamp(recovered + 2),
            },
            Timestamp(recovered + 1),
        )
        .await?;
    let again = lanes
        .claim(recovered + 2)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(again.key, busy.key);
    assert_eq!(
        again.failing_ms, busy.failing_ms,
        "a wait after the recovery keeps the failing time from before the degrade"
    );
    store
        .finish_delivery(&again, DeliveryOutcome::Delivered, Timestamp(recovered + 2))
        .await?;
    lanes
        .deliver(recovered + 2, DeliveryLane::Immediate, &[c])
        .await?;
    Ok(())
}

/// Each lane delivers in `seq` order, also
/// after a recovery and past the 100-row cap. A recovery re-arms an older
/// dead row (A) in front of a frozen retry (B) of its lane, with a newer row
/// (C) behind B: the batch of A stops at B, and C goes out only after B. A
/// digest lane with more than 100 due rows before a row that is not due
/// delivers them 100 at a time, in `seq` order, and stops at that row.
pub async fn delivery_lanes_order_contract(store: Arc<dyn Store>) -> CaseResult {
    // A dies, B retries, and two dead digest batches degrade the
    // channel; C is queued during the degrade.
    let lanes = Lanes::new(&store, "lane-order", digest_on(Vec::new())).await?;
    let now = lanes.start()?;
    // A recovery re-arms every unread message: read the owner notice that
    // came before the channel, so only this case's rows come back.
    store.mark_read(&at(&lanes.recipient, now), None).await?;
    let a = lanes.direct(now, false).await?;
    let dead = lanes
        .claim(now)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(dead.payload.message_ids, [a]);
    store
        .finish_delivery(&dead, DeliveryOutcome::Dead, Timestamp(now + 1))
        .await?;
    let b = lanes.direct(now + 10, false).await?;
    let frozen = lanes
        .claim(now + 10)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(frozen.payload.message_ids, [b]);
    let b_retry = now + 3 * PERIOD;
    store
        .finish_delivery(
            &frozen,
            DeliveryOutcome::Retry {
                next_at: Timestamp(b_retry),
            },
            Timestamp(now + 11),
        )
        .await?;
    let mut now = now + 20;
    let mut comments = Vec::new();
    for _ in 0..2 {
        comments.push(lanes.comment(now).await?);
        let due = lanes.due(now)?;
        let batch = lanes
            .claim(due)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(due + 1))
            .await?;
        now = due + 10;
    }
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    let c = lanes.direct(now, false).await?;
    let channel_id = store
        .get_agent(&AgentLookup::Id(lanes.id()?))
        .await?
        .delivery_channels
        .first()
        .ok_or(StoreError::NotFound { what: "channel" })?
        .id
        .clone();
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(now + 1))
        .await?;
    // The recovery re-armed A and the dead comments at their own `seq`.
    assert!(
        now + 2 < b_retry,
        "the test needs B frozen after the recovery"
    );
    lanes
        .deliver(now + 2, DeliveryLane::Immediate, &[a])
        .await?;
    lanes.nothing_due(b_retry - 1).await?;
    lanes
        .deliver(b_retry, DeliveryLane::Immediate, &[b])
        .await?;
    lanes
        .deliver(
            b_retry,
            DeliveryLane::Immediate,
            &[comments[0], comments[1], c],
        )
        .await?;
    lanes.nothing_due(b_retry + PERIOD).await?;

    // A batch reads at most the first 100 live rows of its lane.
    // 101 due digest rows, a row that is not due, then a due row behind it
    // (a clock that steps back): 100 rows, then the 101st alone, then the
    // last two at the next digest time.
    let start = lanes.due(b_retry + PERIOD)? + 1;
    let digest = start - 1 + PERIOD;
    let mut due_rows = Vec::new();
    for n in 0..101 {
        due_rows.push(lanes.comment(start + n).await?);
    }
    let later = lanes.comment(digest + 1).await?;
    let behind = lanes.comment(start + 200).await?;
    lanes
        .deliver(digest, DeliveryLane::Digest, &due_rows[..100])
        .await?;
    lanes
        .deliver(digest, DeliveryLane::Digest, &due_rows[100..])
        .await?;
    lanes.nothing_due(digest + PERIOD - 1).await?;
    lanes
        .deliver(digest + PERIOD, DeliveryLane::Digest, &[later, behind])
        .await?;

    // The order guard (by design): an immediate
    // batch freezes A and C; the digest row B between them dies, and a
    // recovery re-arms it into the immediate lane. The frozen batch keeps
    // its payload: A and C go out first, then B before D, a row queued
    // after the recovery. A new seq for B would send it after D.
    let start = lanes.due(digest + PERIOD)? + 1;
    let digest = start - 1 + PERIOD;
    // The recovery re-arms every unread message: read the earlier ones.
    store
        .mark_read(&at(&lanes.recipient, start - 1), None)
        .await?;
    let row_a = lanes.direct(start, false).await?;
    let row_b = lanes.comment(start + 1).await?;
    let row_c = lanes.direct(start + 2, false).await?;
    let frozen = lanes
        .claim(start + 2)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(frozen.payload.message_ids, [row_a, row_c]);
    let retry_at = start + 3 * PERIOD;
    store
        .finish_delivery(
            &frozen,
            DeliveryOutcome::Retry {
                next_at: Timestamp(retry_at),
            },
            Timestamp(start + 3),
        )
        .await?;
    let refused = lanes
        .claim(digest)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(refused.payload.message_ids, [row_b]);
    store
        .finish_delivery_with_failure(
            &refused,
            DeliveryOutcome::Dead,
            Some(board_core::DeliveryFailure {
                reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
                at: Timestamp(digest + 1),
                exit_code: None,
                http_status: None,
                detail: None,
            }),
            Timestamp(digest + 1),
        )
        .await?;
    assert_eq!(lanes.channel_state().await?, DeliveryChannelState::Degraded);
    store
        .test_delivery_succeeded(lanes.id()?, &channel_id, Timestamp(digest + 2))
        .await?;
    let row_d = lanes.direct(digest + 3, false).await?;
    lanes.nothing_due(retry_at - 1).await?;
    lanes
        .deliver(retry_at, DeliveryLane::Immediate, &[row_a, row_c])
        .await?;
    lanes
        .deliver(retry_at, DeliveryLane::Immediate, &[row_b, row_d])
        .await?;
    lanes.nothing_due(retry_at + PERIOD).await?;
    Ok(())
}

/// A channel's
/// `quiet_secs` is a lower bound for every push, so a digest row is never
/// due before `quiet_secs` after it was queued. It goes out at the first
/// digest time at or after that bound, at enqueue and when a `delivery_prefs`
/// change moves it earlier; with digests turned off, at the bound itself.
pub async fn delivery_lanes_quiet_contract(store: Arc<dyn Store>) -> CaseResult {
    const QUIET: i64 = 300_000;
    let quiet: DeliveryChannelRegistration = serde_json::from_value(serde_json::json!({
        "kind": "fleet",
        "session": "ses_lane_quiet",
        "quiet_secs": QUIET / 1_000,
    }))
    .map_err(|error| StoreError::Internal(error.to_string()))?;
    let lanes = Lanes::with_channel(&store, "lane-quiet", digest_on(Vec::new()), quiet).await?;
    let id = lanes.id()?;
    let start = lanes.start()?;
    let digest = start - 1 + PERIOD;
    // At enqueue: the next digest time is 100 s away, the quiet bound 300 s.
    let queued = digest - 100_000;
    let c1 = lanes.comment(queued).await?;
    lanes.nothing_due(digest).await?;
    lanes.nothing_due(queued + QUIET - 1).await?;
    lanes.nothing_due(digest + PERIOD - 1).await?;
    lanes
        .deliver(digest + PERIOD, DeliveryLane::Digest, &[c1])
        .await?;

    // After a prefs change: a 24 h row, then a 60 s period. The next 60 s
    // digest time is before the quiet bound; the row waits for the first
    // 60 s digest time at or after it. The anchor comes from the random
    // agent id: step past a 24 h digest time near the bound.
    let mut long = lanes.prefs.clone();
    long.digest_secs = 86_400;
    let mut minute = lanes.prefs.clone();
    minute.digest_secs = 60;
    let mut t1 = digest + 2 * PERIOD + 10;
    while long.next_digest_at(id, Timestamp(t1 + 1)).0 <= t1 + 1 + QUIET + 60_000 {
        t1 += PERIOD;
    }
    lanes
        .set_prefs(
            t1,
            DeliveryPrefsPatch {
                digest_secs: Some(86_400),
                ..DeliveryPrefsPatch::default()
            },
        )
        .await?;
    let c2 = lanes.comment(t1 + 1).await?;
    lanes
        .set_prefs(
            t1 + 2,
            DeliveryPrefsPatch {
                digest_secs: Some(60),
                ..DeliveryPrefsPatch::default()
            },
        )
        .await?;
    let bound = t1 + 1 + QUIET;
    let due = minute.next_digest_at(id, Timestamp(bound - 1)).0;
    assert!(
        minute.next_digest_at(id, Timestamp(t1 + 2)).0 < bound,
        "the test needs a digest time before the bound"
    );
    lanes.nothing_due(due - 1).await?;
    lanes.deliver(due, DeliveryLane::Digest, &[c2]).await?;

    // Digests off: a waiting digest row is due at its quiet bound, not at once.
    let t2 = due + 10;
    let c3 = lanes.comment(t2).await?;
    lanes
        .set_prefs(
            t2 + 1,
            DeliveryPrefsPatch {
                digest_secs: Some(0),
                ..DeliveryPrefsPatch::default()
            },
        )
        .await?;
    lanes.nothing_due(t2 + QUIET - 1).await?;
    lanes
        .deliver(t2 + QUIET, DeliveryLane::Digest, &[c3])
        .await?;
    Ok(())
}

/// An urgent direct message, a notice a human's change caused and a
/// delivery health notice are immediate even when `digest_topics` names
/// their topic; `digest_topics` moves an agent's mention to the digest.
pub async fn delivery_lanes_always_immediate_contract(store: Arc<dyn Store>) -> CaseResult {
    let lanes = Lanes::new(
        &store,
        "lane-classes",
        digest_on(vec![
            Topic::Comment,
            Topic::Mentioned,
            Topic::DeliveryDegraded,
        ]),
    )
    .await?;
    let actor_name = store
        .get_agent(&AgentLookup::Id(
            lanes.actor.actor.id().ok_or(StoreError::Unauthorized)?,
        ))
        .await?
        .name;
    let recipient_name = store.get_agent(&AgentLookup::Id(lanes.id()?)).await?.name;
    store
        .set_settings(
            &admin(7),
            SettingsPatch {
                delivery: DeliverySettingsPatch {
                    urgent_senders: Some(vec![actor_name]),
                    ..DeliverySettingsPatch::default()
                },
                ..SettingsPatch::default()
            },
        )
        .await?;
    let start = lanes.start()?;
    let digest = start - 1 + PERIOD;
    let urgent = lanes.direct(start, true).await?;
    lanes
        .deliver(start + 1, DeliveryLane::Immediate, &[urgent])
        .await?;
    let human = super::inbox::human_context(store.as_ref(), "lane-classes-human", 8).await?;
    let board = store.get_item(lanes.item).await?.value.card.board_id;
    store.join_board(&human, board).await?;
    let from_human = lanes
        .comment_as(&human, start + 2, "human progress")
        .await?;
    lanes
        .deliver(start + 3, DeliveryLane::Immediate, &[from_human])
        .await?;
    // An agent's comment and an agent's mention wait for the digest.
    let progress = lanes.comment(start + 4).await?;
    let mention = lanes
        .comment_as(
            &lanes.actor,
            start + 5,
            &format!("@{} please look", recipient_name.as_str()),
        )
        .await?;
    lanes.nothing_due(start + 6).await?;
    // A delivery health notice to the recipient as escalation agent.
    let watched = context_as(store.as_ref(), "lane-classes-watched", 9).await?;
    let watched_id = watched.actor.id().ok_or(StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(10),
            watched_id,
            AgentPatch {
                delivery_channels: Some(vec![channel(Some(recipient_name))]),
                ..AgentPatch::default()
            },
        )
        .await?;
    for attempt in 0..3 {
        let now = start + 10 + attempt * 10;
        store
            .send_message(
                &at(&watched, now),
                SendMessage {
                    recipients: vec![watched_id],
                    subject: None,
                    body: MessageBody::parse("to degrade")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        let batch = lanes
            .claim(now)
            .await?
            .ok_or(StoreError::NotFound { what: "batch" })?;
        assert_eq!(batch.agent.id, watched_id);
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(now + 1))
            .await?;
    }
    let health = lanes
        .claim(start + 50)
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(health.agent.id, lanes.id()?);
    assert_eq!(health.payload.lane, payload_lane(DeliveryLane::Immediate));
    assert_eq!(
        health
            .payload
            .messages
            .iter()
            .map(|message| message.topic)
            .collect::<Vec<_>>(),
        [Some(Topic::DeliveryDegraded)]
    );
    store
        .finish_delivery(&health, DeliveryOutcome::Delivered, Timestamp(start + 51))
        .await?;
    lanes.nothing_due(digest - 1).await?;
    lanes
        .deliver(digest, DeliveryLane::Digest, &[progress, mention])
        .await?;
    Ok(())
}

/// Writers enqueue rows of both lanes while the worker claims. No row is
/// delivered twice or lost, a batch holds one lane only, and each lane
/// delivers in `seq` order, also inside each batch.
pub async fn delivery_lanes_race_contract(store: Arc<dyn Store>) -> CaseResult {
    const WRITERS: i64 = 4;
    const EACH: i64 = 10;
    let lanes = Arc::new(Lanes::new(&store, "lane-race", digest_on(Vec::new())).await?);
    let start = lanes.start()?;
    let digest = start - 1 + PERIOD;
    let mut writers = tokio::task::JoinSet::new();
    for writer in 0..WRITERS {
        let lanes = Arc::clone(&lanes);
        writers.spawn(async move {
            let mut sent = Vec::new();
            for n in 0..EACH {
                let now = start + writer * EACH + n;
                lanes
                    .store
                    .add_comment(
                        &at(&lanes.actor, now),
                        lanes.item,
                        CommentBody::parse("raced progress")?,
                        CommentKind::Comment,
                        None,
                        Precondition::default(),
                    )
                    .await?;
                sent.push(lanes.direct(now, false).await?);
            }
            Ok::<_, StoreError>(sent)
        });
    }
    let mut batches: Vec<DeliveryBatch> = Vec::new();
    let claim_until_empty = |now: i64| {
        let store = Arc::clone(&store);
        async move {
            let mut claimed = Vec::new();
            while let Some(batch) = store
                .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
                .await?
            {
                store
                    .finish_delivery(&batch, DeliveryOutcome::Delivered, Timestamp(now))
                    .await?;
                claimed.push(batch);
            }
            Ok::<_, StoreError>(claimed)
        }
    };
    let mut directs = HashSet::new();
    while !writers.is_empty() {
        batches.extend(claim_until_empty(start + 100).await?);
        while let Some(done) = writers.try_join_next() {
            directs.extend(done.map_err(|error| StoreError::Internal(error.to_string()))??);
        }
        tokio::task::yield_now().await;
    }
    batches.extend(claim_until_empty(start + 100).await?);
    batches.extend(claim_until_empty(digest).await?);

    // The recipient's inbox order (`inbox_seq`), through the hook cursor.
    let id = lanes.id()?;
    let mut order = HashMap::new();
    loop {
        let page = store.inbox_hook(id, "lane-race-order", 20).await?;
        if page.messages.is_empty() {
            break;
        }
        for message in page.messages {
            let next = order.len();
            order.insert(message.id, next);
        }
        store
            .ack_inbox_hook(&lanes.recipient, "lane-race-order".to_owned(), page.through)
            .await?;
    }
    let mut delivered = HashSet::new();
    let mut last = HashMap::new();
    for batch in &batches {
        // Only a digest batch names its lane.
        let lane = batch.payload.lane.unwrap_or(DeliveryLane::Immediate);
        for message in &batch.payload.message_ids {
            assert!(delivered.insert(*message), "{message} delivered twice");
            assert_eq!(
                directs.contains(message),
                lane == DeliveryLane::Immediate,
                "{message} is in the wrong lane"
            );
            let position = order[message];
            let previous = last.insert(lane, position);
            assert!(
                previous.is_none_or(|previous| previous < position),
                "{lane:?} out of order"
            );
        }
    }
    let total = usize::try_from(2 * WRITERS * EACH)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert_eq!(directs.len() * 2, total);
    assert_eq!(delivered.len(), total, "no row lost");
    Ok(())
}
