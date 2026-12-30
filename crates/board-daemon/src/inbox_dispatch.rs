//! Inbox request validation and backend-neutral dispatch.
use crate::{Board, map_store_error};
use board_core::{
    ActorRef, AgentId, HIDDEN_BOARD_NOTICE_BODY, HIDDEN_BOARD_ONLY_NOTICE_BODY, HIDDEN_NOTICE_BODY,
    InboxEvent, InboxEventBody, MessageKind, MessageSummary, PageRequest, Topic,
    overflow_digest_counts, removal_notice_without_claims,
};
use board_protocol::{ApiError, ErrorCode, RequestBody, inbox};
use board_store::{InboxFilter, WriteCtx};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Reports a probe that may have sent a message.
pub fn delivery_probe_outcome_unknown() -> ApiError {
    unknown_probe_outcome(
        "The delivery probe may have sent a message. Check the destination before you retry.",
    )
}

/// The most stored rows that one `inbox_after` call reads. Rows of a kind
/// this build does not know are skipped and do not count toward the limit,
/// so without a cap a long run of them would
/// make one call read without bound. Two of the largest pages: a page of
/// `MAX_PAGE_LIMIT` known events always fits, and a skipped run costs one
/// call per 1,000 rows (a few milliseconds of SQLite reads). Past the cap
/// the batch carries the cursor of the last row scanned and `more`.
const INBOX_SCAN_CAP: u32 = 2 * board_core::limits::MAX_PAGE_LIMIT;

/// One `inbox_after` batch: store pages after `after` until `limit` known
/// events, the end of the stream or [`INBOX_SCAN_CAP`] rows. The cursor is
/// that of the last row scanned (returned or skipped; rows of a page after
/// the last returned event are not scanned), so no row is returned or
/// skipped twice; `more` is set when the call stopped at the limit or the
/// cap. `read` is the store read (`inbox_after` of one agent).
async fn inbox_batch<F>(
    store_id: board_core::StoreId,
    mut read: impl FnMut(board_core::Cursor, u32) -> F,
    after: board_core::Cursor,
    limit: u32,
) -> Result<inbox::InboxEventBatch, board_store::StoreError>
where
    F: Future<Output = Result<Vec<Arc<board_core::InboxEvent>>, board_store::StoreError>>,
{
    let mut cursor = after;
    let mut events = Vec::new();
    let mut scanned = 0;
    // The first read asks for exactly the events a page needs; each later
    // read doubles, so a skipped run of n rows costs about log2(n) reads. No
    // read asks for more than the store's page limit, which it refuses.
    let page_limit = board_core::limits::MAX_PAGE_LIMIT;
    let mut want = limit.clamp(1, page_limit);
    let more = 'scan: loop {
        let page = read(cursor, want).await?;
        for event in &page {
            scanned += 1;
            cursor = board_core::Cursor {
                store_id,
                seq: event.seq,
                tag: event.tag,
            };
            if event.body != board_core::InboxEventBody::Unknown {
                events.push(inbox::InboxEventEnvelope::from_event(store_id, event));
                // The rows after this one are not scanned: the next call
                // reads them from `cursor`.
                if u32::try_from(events.len()).unwrap_or(u32::MAX) >= limit {
                    break 'scan true;
                }
            }
        }
        if u32::try_from(page.len()).unwrap_or(u32::MAX) < want {
            break false;
        }
        if scanned >= INBOX_SCAN_CAP {
            break true;
        }
        want = want
            .saturating_mul(2)
            .min(INBOX_SCAN_CAP - scanned)
            .min(page_limit);
    };
    Ok(inbox::InboxEventBatch {
        events,
        cursor,
        more,
    })
}

fn encode(value: &impl Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|_| ApiError::internal("inbox response encoding failed"))
}
fn caller(ctx: &WriteCtx) -> Result<AgentId, ApiError> {
    ctx.actor
        .id()
        .ok_or_else(|| ApiError::unauthorized("an agent token is required"))
}

/// Whether `message` names an item or a board: its names follow the grants.
fn names_scoped(message: &MessageSummary) -> bool {
    message
        .reference
        .as_ref()
        .is_some_and(|reference| reference.item.is_some() || reference.board.is_some())
}

/// Replaces the generated text of a notice with `body`, and drops the
/// answers copied into it.
fn hide_generated_text(row: &mut serde_json::Map<String, Value>, body: &str) {
    row.remove("answers");
    row.remove("instructions");
    if row.contains_key("body") {
        row.insert("body".into(), body.into());
    }
}

/// Cuts the per-item entries from the body of an overflow digest; its topic
/// counts stay.
fn cut_overflow_items(row: &mut Value) {
    if row.get("topic").and_then(Value::as_str) != Some("overflow") {
        return;
    }
    let Some(body) = row.get("body").and_then(Value::as_str) else {
        return;
    };
    let counts = overflow_digest_counts(body).to_owned();
    row["body"] = Value::String(counts);
}

/// Cuts the claim lines from the body of a removal notice: a hosted read
/// gives the number of the claims, whatever grants the reader holds.
fn cut_removal_claims(row: &mut Value) {
    if row.get("topic").and_then(Value::as_str) != Some(Topic::MemberRemoved.as_str()) {
        return;
    }
    if let Some(body) = row.get("body").and_then(Value::as_str) {
        row["body"] = removal_notice_without_claims(body).into();
    }
}

/// The message objects of a `list_inbox`, `read_messages`, `inbox_hook` or
/// `inbox_after` result.
fn message_rows<'a>(method: &str, result: &'a mut Value) -> Vec<&'a mut Value> {
    let key = match method {
        "list_inbox" => "items",
        "read_messages" | "inbox_hook" => "messages",
        _ => "events",
    };
    let Some(rows) = result.get_mut(key).and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    if method != "inbox_after" {
        return rows.iter_mut().collect();
    }
    rows.iter_mut()
        .filter(|row| row["kind"] == "message_received")
        .filter_map(|row| row.get_mut("data")?.get_mut("message"))
        .collect()
}

/// Writes the scoped names into the rows they came from. The store returns
/// one message for each row it was given, in the same order; any other
/// count, or a row that is not an object, is an error and no row changes.
fn write_scoped(rows: Vec<&mut Value>, scoped: Vec<MessageSummary>) -> Result<(), ApiError> {
    if scoped.len() != rows.len() {
        return Err(ApiError::internal(if scoped.len() < rows.len() {
            "inbox scoping returned fewer messages than it was given"
        } else {
            "inbox scoping returned more messages than it was given"
        }));
    }
    if rows.iter().any(|row| !row.is_object()) {
        return Err(ApiError::internal(
            "inbox scoping met a message row that is not an object",
        ));
    }
    for (row, message) in rows.into_iter().zip(scoped) {
        let Some(row) = row.as_object_mut() else {
            continue;
        };
        let named = names_scoped(&message);
        let had_item = row.get("ref").and_then(|r| r.get("item")).is_some();
        row.remove("subject");
        if let Some(subject) = message.subject {
            row.insert("subject".into(), encode(&subject)?);
        }
        row.remove("ref");
        let hidden = message.text_hidden || !named;
        if let Some(reference) = message.reference {
            row.insert("ref".into(), encode(&reference)?);
        }
        if !hidden || message.kind == MessageKind::Direct {
            continue;
        }
        // A notice about a readable task names a board that the caller
        // cannot read; any other hidden notice is about an unreadable task
        // or, with no task, an unreadable board.
        let body = if named {
            HIDDEN_BOARD_NOTICE_BODY
        } else if had_item {
            HIDDEN_NOTICE_BODY
        } else {
            HIDDEN_BOARD_ONLY_NOTICE_BODY
        };
        hide_generated_text(row, body);
    }
    Ok(())
}

tokio::task_local! {
    /// Set while a read returns inbox messages as stored, for a caller that
    /// matches filters on them and scopes each message that it sends on.
    static STORED_INBOX: ();
}

impl Board {
    /// Runs `read` so that hosted `list_inbox` and `inbox_after` results
    /// keep the stored item names. The caller scopes every message that
    /// leaves with [`Self::scope_inbox_summary`].
    pub async fn with_stored_inbox<T>(read: impl Future<Output = T>) -> T {
        STORED_INBOX.scope((), read).await
    }

    /// Scopes the item and board names of hosted inbox messages by the
    /// caller's current grants (`Store::scope_inbox_items`). A local
    /// caller's messages and a message that names no item and no board stay
    /// as they are.
    pub async fn scope_inbox_summaries(
        &self,
        actor: &ActorRef,
        messages: Vec<MessageSummary>,
    ) -> Result<Vec<MessageSummary>, ApiError> {
        let Some(agent) = self.hosted_read_member(actor) else {
            return Ok(messages);
        };
        if !messages.iter().any(names_scoped) {
            return Ok(messages);
        }
        #[cfg(feature = "test-support")]
        {
            use std::sync::atomic::Ordering::SeqCst;
            let hooks = self.hooks();
            hooks.scope_inbox_reads.fetch_add(1, SeqCst);
            if hooks.fail_inbox_scoping.swap(false, SeqCst) {
                return Err(ApiError::unavailable("inbox scoping failed", true));
            }
        }
        let store = self.store();
        store
            .scope_inbox_items(agent, messages)
            .await
            .map_err(map_store_error)
    }

    /// [`Self::scope_inbox_summaries`] for one message.
    pub async fn scope_inbox_summary(
        &self,
        actor: &ActorRef,
        message: MessageSummary,
    ) -> Result<MessageSummary, ApiError> {
        let scoped = self.scope_inbox_summaries(actor, vec![message]).await?;
        let Ok([message]) = <[MessageSummary; 1]>::try_from(scoped) else {
            return Err(ApiError::internal(
                "inbox scoping did not return exactly one message",
            ));
        };
        Ok(message)
    }

    /// [`Self::scope_inbox_summaries`] for the messages of a page of private
    /// stream events: one read for the whole page. The events keep their
    /// order; an event that needs no scoping is returned as it is.
    pub async fn scope_inbox_events(
        &self,
        actor: &ActorRef,
        mut events: Vec<Arc<InboxEvent>>,
    ) -> Result<Vec<Arc<InboxEvent>>, ApiError> {
        if self.hosted_read_member(actor).is_none() {
            return Ok(events);
        }
        let mut places = Vec::new();
        let mut messages = Vec::new();
        for (place, event) in events.iter().enumerate() {
            if let InboxEventBody::MessageReceived { message } = &event.body
                && names_scoped(message)
            {
                places.push(place);
                messages.push(message.clone());
            }
        }
        if messages.is_empty() {
            return Ok(events);
        }
        let scoped = self.scope_inbox_summaries(actor, messages).await?;
        if scoped.len() != places.len() {
            return Err(ApiError::internal(
                "inbox scoping did not return one message per event",
            ));
        }
        for (place, message) in places.into_iter().zip(scoped) {
            let mut event = (*events[place]).clone();
            event.body = InboxEventBody::MessageReceived { message };
            events[place] = Arc::new(event);
        }
        Ok(events)
    }

    /// Scopes the messages of a hosted `list_inbox`, `read_messages`,
    /// `inbox_hook` or `inbox_after` result, a replayed one too.
    pub(crate) async fn scope_inbox_result(
        &self,
        actor: &ActorRef,
        method: &str,
        result: &mut Value,
    ) -> Result<(), ApiError> {
        if self.hosted_read_member(actor).is_none() || STORED_INBOX.try_with(|()| ()).is_ok() {
            return Ok(());
        }
        let mut rows = message_rows(method, result);
        for row in &mut rows {
            cut_overflow_items(row);
            cut_removal_claims(row);
        }
        rows.retain(|row| {
            row.pointer("/ref/item").is_some() || row.pointer("/ref/board").is_some()
        });
        let messages = rows
            .iter()
            .map(|row| MessageSummary::deserialize(&**row))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ApiError::internal("stored inbox message invalid"))?;
        if messages.is_empty() {
            return Ok(());
        }
        let scoped = self.scope_inbox_summaries(actor, messages).await?;
        write_scoped(rows, scoped)
    }

    pub(crate) async fn dispatch_inbox(
        &self,
        body: &RequestBody,
        ctx: &WriteCtx,
    ) -> Result<Option<Value>, ApiError> {
        let result = match body {
            RequestBody::InboxHook(params) => {
                params
                    .validate()
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let result = self
                    .store()
                    .inbox_hook(caller(ctx)?, &params.session, params.limit.unwrap_or(20))
                    .await
                    .map_err(map_store_error)?;
                encode(&board_protocol::delivery::InboxHookResult {
                    messages: result.messages,
                    through: result.through,
                })?
            }
            RequestBody::AckInboxHook(params) => {
                params
                    .validate()
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let written = self
                    .store()
                    .ack_inbox_hook(ctx, params.session.clone(), params.through)
                    .await
                    .map_err(map_store_error)?;
                encode(&board_protocol::delivery::AckInboxHookResult {
                    through: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })?
            }
            RequestBody::TestDelivery(params) => {
                let reference = params
                    .agent
                    .clone()
                    .or_else(|| ctx.actor.id().map(board_core::AgentLookup::Id))
                    .ok_or_else(|| {
                        ApiError::invalid_request("agent is required for local administration")
                    })?;
                let agent = self
                    .store()
                    .get_agent(&reference)
                    .await
                    .map_err(map_store_error)?;
                let channel = agent
                    .delivery_channels
                    .iter()
                    .find(|channel| channel.id == params.channel)
                    .cloned()
                    .ok_or_else(|| ApiError::not_found("delivery channel not found"))?;
                let sender = self
                    .delivery
                    .get()
                    .ok_or_else(|| ApiError::unavailable("delivery worker is not running", true))?;
                let fleet_bin = matches!(
                    &channel.registration,
                    board_core::DeliveryChannelRegistration::Fleet { .. }
                )
                .then(|| self.meta().fleet_bin.clone())
                .flatten();
                let (reply, receive) = tokio::sync::oneshot::channel();
                sender
                    .try_send(crate::delivery::Probe {
                        requester: ctx.actor.clone(),
                        deadline: tokio::time::Instant::now() + crate::delivery::PROBE_DEADLINE,
                        agent: board_core::AgentRef::from(&agent),
                        channel,
                        session: agent.harness_ref.unwrap_or_default(),
                        fleet_bin,
                        reply,
                    })
                    .map_err(|_| ApiError::unavailable("delivery worker is busy", true))?;
                let result = tokio::time::timeout(crate::delivery::PROBE_DEADLINE, receive)
                    .await
                    .map_err(|_| unknown_probe_outcome("delivery probe did not finish in time"))?
                    .map_err(|_| unknown_probe_outcome("delivery worker stopped"))??;
                encode(&result)?
            }
            RequestBody::DeliveryReport(params) => {
                let board = match &params.board {
                    Some(board) => Some(
                        self.store()
                            .resolve_board(board)
                            .await
                            .map_err(map_store_error)?,
                    ),
                    None => None,
                };
                let report = self
                    .store()
                    .delivery_report(board, params.since)
                    .await
                    .map_err(map_store_error)?;
                encode(&report)?
            }
            RequestBody::SendMessage(params) => {
                params
                    .validate()
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                // The urgency guard first: an unlisted
                // sender gets its refusal, not a recipient or rate-limit
                // error. The store checks again in the sending transaction.
                if params.urgent {
                    let delivery = self
                        .store()
                        .get_settings()
                        .await
                        .map_err(map_store_error)?
                        .value
                        .delivery;
                    let sender = ctx.actor.as_agent().map(|agent| agent.name.as_str());
                    if !sender.is_some_and(|name| delivery.is_urgent_sender(name)) {
                        return Err(map_store_error(board_store::StoreError::Forbidden(
                            board_store::ForbiddenReason::UrgentSenderRequired,
                        )));
                    }
                }
                let mut recipients = Vec::with_capacity(params.recipients.len());
                for reference in &params.recipients {
                    recipients.push(
                        self.store()
                            .get_agent(reference)
                            .await
                            .map_err(map_store_error)?
                            .id,
                    );
                }
                recipients.sort_unstable();
                recipients.dedup();
                let admitted = self
                    .message_rate
                    .lock()
                    .map_err(|_| ApiError::internal("message rate lock poisoned"))?
                    .admit(caller(ctx)?, &recipients, std::time::Instant::now());
                if !admitted {
                    return Err(ApiError::with_details(
                        board_protocol::ErrorCode::RateLimited,
                        "send_message rate limit exceeded",
                        None,
                        true,
                    ));
                }
                let reference = match &params.about {
                    Some(about) => {
                        let item = self
                            .store()
                            .resolve_item(about)
                            .await
                            .map_err(map_store_error)?;
                        let card = self
                            .store()
                            .get_item(item)
                            .await
                            .map_err(map_store_error)?
                            .value
                            .card;
                        Some(board_core::MessageRef {
                            board: Some(card.board_id),
                            item: Some(item),
                            ..board_core::MessageRef::default()
                        })
                    }
                    None => None,
                };
                let written = self
                    .store()
                    .send_message(
                        ctx,
                        board_store::SendMessage {
                            recipients,
                            subject: params.subject.clone(),
                            body: params.body.clone(),
                            reference,
                            urgent: params.urgent,
                        },
                    )
                    .await
                    .map_err(map_store_error)?;
                encode(&inbox::MessageSent {
                    thread: written.value.thread,
                    ids: written.value.ids,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })?
            }
            RequestBody::ListInbox(params) => {
                if params.topic == Some(board_core::Topic::WaitRequested) {
                    return Err(ApiError::invalid_request(
                        "unsupported inbox topic: wait_requested",
                    ));
                }
                // A hosted caller's board filter resolves inside the list read.
                let member = self.hosted_read_member(&ctx.actor);
                let board = match &params.board {
                    Some(_) if member.is_some() => None,
                    Some(board) => Some(
                        self.store()
                            .resolve_board(board)
                            .await
                            .map_err(map_store_error)?,
                    ),
                    None => None,
                };
                let sender = match &params.sender {
                    Some(sender) => Some(
                        self.store()
                            .get_agent(sender)
                            .await
                            .map_err(map_store_error)?
                            .id,
                    ),
                    None => None,
                };
                let filter = InboxFilter {
                    unread_only: params.unread_only,
                    topic: params.topic,
                    board,
                    sender,
                };
                let page = PageRequest::new(params.limit, params.after.clone())
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let list = match (member, &params.board) {
                    (Some(member), Some(board)) => {
                        self.store()
                            .list_inbox_for_member(member, board.clone(), filter, page)
                            .await
                    }
                    _ => self.store().list_inbox(caller(ctx)?, filter, page).await,
                }
                .map_err(map_store_error)?;
                crate::board::value_capped(&inbox::InboxPage {
                    items: list
                        .items
                        .iter()
                        .map(board_core::MessageSummary::from)
                        .collect(),
                    next: list.next,
                    cursor: list.cursor,
                })?
            }
            RequestBody::ReadMessages(params) => {
                let written = self
                    .store()
                    .read_messages(ctx, params.ids.clone())
                    .await
                    .map_err(map_store_error)?;
                encode(&inbox::ReadMessagesResult {
                    messages: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })?
            }
            RequestBody::MarkRead(params) => {
                params
                    .validate()
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let written = self
                    .store()
                    .mark_read(ctx, params.ids.clone())
                    .await
                    .map_err(map_store_error)?;
                encode(&inbox::MarkReadResult {
                    ids: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })?
            }
            RequestBody::InboxCounts(_) => {
                let counts = self
                    .store()
                    .inbox_counts(caller(ctx)?)
                    .await
                    .map_err(map_store_error)?;
                encode(&inbox::InboxCounts {
                    unread: counts.unread,
                    by_topic: counts.by_topic,
                })?
            }
            RequestBody::InboxAfter(params) => {
                let limit = PageRequest::new(params.limit, None)
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?
                    .limit;
                // A kind from a newer boardd is skipped and the cursor moves
                // past it.
                let (store, agent) = (self.store(), caller(ctx)?);
                let read = |cursor: board_core::Cursor, want| async move {
                    store.inbox_after(agent, &cursor, want).await
                };
                crate::board::value_capped(
                    &inbox_batch(store.store_id(), read, params.after, limit)
                        .await
                        .map_err(map_store_error)?,
                )?
            }
            RequestBody::GetSettings(_) => {
                let settings = self.store().get_settings().await.map_err(map_store_error)?;
                encode(&inbox::SettingsResult {
                    settings: settings.value,
                    cursor: settings.cursor,
                })?
            }
            RequestBody::SetSettings(params) => {
                params
                    .settings
                    .validate()
                    .map_err(|e| ApiError::invalid_request(e.to_string()))?;
                let written = self
                    .store()
                    // The request is borrowed and the patch is a few bytes.
                    .set_settings(ctx, params.settings.clone())
                    .await
                    .map_err(map_store_error)?;
                encode(&inbox::SettingsWritten {
                    settings: written.value,
                    cursor: written.cursor,
                    inbox_cursor: written.inbox_cursor,
                    replayed: written.replayed,
                })?
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }
}

/// The worker took the probe and no reply came: it can have been sent.
fn unknown_probe_outcome(message: &str) -> ApiError {
    ApiError::with_details(
        ErrorCode::Unavailable,
        message,
        Some(serde_json::json!({ "outcome": "unknown" })),
        false,
    )
}

#[cfg(test)]
mod tests {
    use crate::{Board, DaemonMeta};
    use board_core::{
        ActorRef, AgentKind, AgentName, AgentRef, Cursor, MessageBody, MessageSummary, NewAgent,
        Timestamp, TokenDigest,
    };
    use board_protocol::{RequestBody, inbox::InboxAfterParams};
    use board_store::{SendMessage, Store, WriteCtx};
    use serde_json::{Value, json};
    use std::{path::Path, sync::Arc};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    #[tokio::test]
    async fn accepted_probe_without_a_reply_is_not_retryable() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (board, agent_ctx, _) = inbox_with_unknown_rows(dir.path(), 1).await?;
        let ctx = WriteCtx {
            actor: ActorRef::LocalAdmin,
            ..agent_ctx.clone()
        };
        let agent = board
            .store()
            .update_agent(
                &ctx,
                agent_ctx.actor.id().ok_or("expected agent identity")?,
                board_core::AgentPatch {
                    delivery_channels: Some(vec![serde_json::from_value(json!({
                        "kind": "exec", "argv": ["delivery-test"]
                    }))?]),
                    ..Default::default()
                },
            )
            .await?
            .value;
        let channel = agent
            .delivery_channels
            .first()
            .ok_or("no channel")?
            .id
            .clone();
        let request = RequestBody::TestDelivery(board_protocol::delivery::TestDeliveryParams {
            agent: Some(board_core::AgentLookup::Id(agent.id)),
            channel,
        });
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        board.delivery.set(send).map_err(|_| "worker already set")?;
        let hold_reply = async {
            let mut probe =
                tokio::time::timeout(std::time::Duration::from_secs(10), receive.recv())
                    .await?
                    .ok_or("no probe")?;
            tokio::time::pause();
            probe.reply.closed().await;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (result, held) = tokio::join!(board.dispatch_inbox(&request, &ctx), hold_reply);
        held?;
        let error = result.expect_err("expected a probe timeout");
        let json = serde_json::to_value(error)?;
        assert_eq!(json["code"], "unavailable");
        assert_eq!(json["message"], "delivery probe did not finish in time");
        assert_eq!(json["retryable"], false);
        assert_eq!(json["details"]["outcome"], "unknown");
        Ok(())
    }

    #[tokio::test]
    async fn accepted_probe_of_a_stopped_worker_is_not_retryable() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (board, agent_ctx, _) = inbox_with_unknown_rows(dir.path(), 1).await?;
        let ctx = WriteCtx {
            actor: ActorRef::LocalAdmin,
            ..agent_ctx.clone()
        };
        let agent = board
            .store()
            .update_agent(
                &ctx,
                agent_ctx.actor.id().ok_or("expected agent identity")?,
                board_core::AgentPatch {
                    delivery_channels: Some(vec![serde_json::from_value(json!({
                        "kind": "exec", "argv": ["delivery-test"]
                    }))?]),
                    ..Default::default()
                },
            )
            .await?
            .value;
        let channel = agent
            .delivery_channels
            .first()
            .ok_or("no channel")?
            .id
            .clone();
        let request = RequestBody::TestDelivery(board_protocol::delivery::TestDeliveryParams {
            agent: Some(board_core::AgentLookup::Id(agent.id)),
            channel,
        });
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        board.delivery.set(send).map_err(|_| "worker already set")?;
        let hold_reply = async {
            let probe = tokio::time::timeout(std::time::Duration::from_secs(10), receive.recv())
                .await?
                .ok_or("no probe")?;
            drop(probe);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (result, held) = tokio::join!(board.dispatch_inbox(&request, &ctx), hold_reply);
        held?;
        let error = result.expect_err("expected an error");
        let json = serde_json::to_value(error)?;
        assert_eq!(json["code"], "unavailable");
        assert_eq!(json["message"], "delivery worker stopped");
        assert_eq!(json["retryable"], false);
        assert_eq!(json["details"]["outcome"], "unknown");
        Ok(())
    }

    /// An agent's inbox: a known row (seq 1), then `unknown` rows of a kind
    /// that this build does not know (seq 2 on, as a newer boardd writes
    /// them), then a known row. Returns the board, the agent's context and
    /// the cursor of row 1.
    async fn inbox_with_unknown_rows(
        dir: &Path,
        unknown: u32,
    ) -> TestResult<(Board, WriteCtx, Value)> {
        let path = dir.join("inbox.db");
        let open = |path: std::path::PathBuf| {
            tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path))
        };
        let store = open(path.clone()).await??;
        let digest = TokenDigest::new([44; 32]);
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
                    name: AgentName::parse("page-reader")?,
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
        store.send_message(&ctx, message("before")?).await?;
        let row = store
            .inbox_after(agent.id, &Cursor::start(store.store_id()), 1)
            .await?;
        let row = row.first().ok_or("no first row")?;
        let first = Cursor {
            store_id: store.store_id(),
            seq: row.seq,
            tag: row.tag,
        };
        store.close().await?;
        let connection = rusqlite::Connection::open(&path)?;
        let last = unknown + 1;
        connection.execute(
            "WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i+1 FROM n WHERE i<?1) \
             INSERT INTO inbox_events(recipient,seq,tag,at,kind,data) \
             SELECT recipient,i,77,at,'a_later_kind',json_set(data,'$.seq',i,'$.tag',77,\
             '$.kind','a_later_kind','$.data',json_object('opaque',i)) \
             FROM inbox_events, n WHERE recipient=?2 AND seq=1",
            rusqlite::params![last, agent.id.to_string()],
        )?;
        connection.execute(
            "UPDATE agents SET inbox_seq=?1,inbox_tag=77 WHERE id=?2",
            rusqlite::params![last, agent.id.to_string()],
        )?;
        drop(connection);
        let store: Arc<dyn Store> = Arc::new(open(path).await??);
        store.send_message(&ctx, message("after")?).await?;
        let board = Board::new(
            store,
            DaemonMeta {
                version: "test".to_owned(),
                build: "test-build".to_owned(),
                pid: 1,
                started_at: Timestamp(1),
                http_url: None,
                fleet_bin: None,
            },
        );
        Ok((board, ctx, serde_json::to_value(first)?))
    }

    /// One `inbox_after` request, as the agent.
    async fn poll(board: &Board, ctx: &WriteCtx, after: &Value, limit: u32) -> TestResult<Value> {
        let after: Cursor = serde_json::from_value(after.clone())?;
        board
            .dispatch_inbox(
                &RequestBody::InboxAfter(InboxAfterParams {
                    after,
                    limit: Some(limit),
                }),
                ctx,
            )
            .await
            .map_err(|error| format!("{error:?}"))?
            .ok_or_else(|| "no inbox result".into())
    }

    fn sequences(page: &Value) -> Vec<Value> {
        page["events"]
            .as_array()
            .map(|events| events.iter().map(|event| event["seq"].clone()).collect())
            .unwrap_or_default()
    }

    /// The scoped names go into the rows only when the store returns one
    /// message for each row; any other count is an error and no row changes.
    #[test]
    fn scoped_names_are_written_only_when_the_counts_match() -> TestResult {
        let row = json!({
            "id": "msg_06h7l4g6slpo3dtl37d7btt640",
            "recipient": "agt_06h7l4g6ndrgbcjdtc2k9v09l8",
            "kind": "direct",
            "subject": "Hand written",
            "ref": {"board": "brd_06h7l4g6o1pit9n5hk8o632lbo",
                "item": "tsk_06h7l4g6s1q2p25fgvqiagnpis"},
            "created_at": 1,
        });
        let message: MessageSummary = serde_json::from_value(row.clone())?;
        let (mut first, mut second) = (row.clone(), row.clone());
        let fewer = super::write_scoped(vec![&mut first, &mut second], vec![message.clone()]);
        assert!(format!("{fewer:?}").contains("fewer"), "{fewer:?}");
        let more = super::write_scoped(vec![&mut first], vec![message.clone(), message.clone()]);
        assert!(format!("{more:?}").contains("more"), "{more:?}");
        assert_eq!((&first, &second), (&row, &row), "an error leaves the rows");
        let hidden = MessageSummary {
            reference: None,
            ..message.clone()
        };
        let mut text = json!("not an object");
        let scoped = vec![hidden.clone(), message];
        let odd = super::write_scoped(vec![&mut first, &mut text], scoped);
        assert!(format!("{odd:?}").contains("not an object"), "{odd:?}");
        assert_eq!(first, row, "an error leaves the first row unchanged");
        super::write_scoped(vec![&mut first], vec![hidden]).map_err(|e| format!("{e:?}"))?;
        assert_eq!(first.get("ref"), None);
        assert_eq!(first["subject"], "Hand written");
        Ok(())
    }

    /// The page limit counts returned
    /// events, not stored rows. Rows known, unknown, known: a poll after the
    /// first with limit 1 returns the second known event, with its cursor.
    #[tokio::test]
    async fn the_page_limit_counts_known_events() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (board, ctx, first) = inbox_with_unknown_rows(dir.path(), 1).await?;
        let page = poll(&board, &ctx, &first, 1).await?;
        assert_eq!(sequences(&page), [json!(3)], "{page}");
        assert_eq!(page["cursor"], page["events"][0]["cursor"]);
        assert_eq!(page["more"], true, "a full page: more may follow");
        Ok(())
    }

    /// A normal page reads only the rows it returns: limit 1 over a known
    /// row is one store read that asks for one row.
    #[tokio::test]
    async fn a_normal_page_reads_only_the_rows_it_needs() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (board, ctx, _) = inbox_with_unknown_rows(dir.path(), 1).await?;
        let store = board.store();
        let agent = ctx.actor.id().ok_or("an agent")?;
        let mut wants = Vec::new();
        let read = |cursor: Cursor, want| {
            wants.push(want);
            async move { store.inbox_after(agent, &cursor, want).await }
        };
        let start = Cursor::start(store.store_id());
        let batch = super::inbox_batch(store.store_id(), read, start, 1).await?;
        assert_eq!(wants, [1], "one store read of one row");
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0].seq, board_core::Seq(1));
        assert!(batch.more);
        Ok(())
    }

    /// A large limit with unknown rows in its first page: no store read asks
    /// for more than the store's page limit (a later read would double past
    /// it), so the call does not fail and returns the known events.
    #[tokio::test]
    async fn a_large_limit_never_reads_past_the_store_page_limit() -> TestResult {
        let dir = tempfile::tempdir()?;
        let (board, ctx, _) = inbox_with_unknown_rows(dir.path(), 600).await?;
        let store = board.store();
        let agent = ctx.actor.id().ok_or("an agent")?;
        let start = Cursor::start(store.store_id());
        let mut wants = Vec::new();
        let read = |cursor: Cursor, want| {
            wants.push(want);
            async move { store.inbox_after(agent, &cursor, want).await }
        };
        let batch = super::inbox_batch(store.store_id(), read, start, 400).await;
        assert_eq!(wants, [400, 500], "the rows each store read asked for");
        let seqs: Vec<_> = batch?.events.iter().map(|event| event.seq.0).collect();
        assert_eq!(seqs, [1, 602]);
        let page = poll(&board, &ctx, &serde_json::to_value(start)?, 400).await?;
        assert_eq!(sequences(&page), [json!(1), json!(602)], "{page}");
        Ok(())
    }

    /// A long run of unknown rows costs a few store reads, not one per row,
    /// even with limit 1: each read in a call asks for twice the rows of the
    /// read before it. A store page that holds more known rows than the
    /// limit returns only the limit, and its cursor is that of the last row
    /// returned, so the next call returns the rest.
    #[tokio::test]
    async fn a_long_unknown_run_costs_a_few_store_reads() -> TestResult {
        let dir = tempfile::tempdir()?;
        let unknown = super::INBOX_SCAN_CAP + 50;
        let (board, ctx, first) = inbox_with_unknown_rows(dir.path(), unknown).await?;
        board
            .store()
            .send_message(
                &ctx,
                SendMessage {
                    recipients: vec![ctx.actor.id().ok_or("an agent")?],
                    subject: None,
                    body: MessageBody::parse("last")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        let store = board.store();
        let agent = ctx.actor.id().ok_or("an agent")?;
        let mut wants = Vec::new();
        let mut after: Cursor = serde_json::from_value(first)?;
        let mut pages = Vec::new();
        loop {
            let mut call = Vec::new();
            let read = |cursor: Cursor, want| {
                call.push(want);
                async move { store.inbox_after(agent, &cursor, want).await }
            };
            let batch = super::inbox_batch(store.store_id(), read, after, 1).await?;
            wants.push(call);
            after = batch.cursor;
            pages.push(serde_json::to_value(&batch)?);
            if !batch.more {
                break;
            }
        }
        // Each read doubles: 1,000 skipped rows cost 10 reads (the last one
        // stops at the cap), the 50 rows before the next known event 6.
        assert_eq!(
            wants,
            [
                vec![1, 2, 4, 8, 16, 32, 64, 128, 256, 489],
                vec![1, 2, 4, 8, 16, 32],
                vec![1],
                vec![1],
            ],
            "the rows each store read asked for, per call"
        );
        assert_eq!(pages.len(), 4, "{pages:?}");
        assert_eq!(pages[0]["events"], json!([]));
        assert!(
            pages[0]["cursor"]
                .as_str()
                .is_some_and(|c| c.contains(&format!(".{}.", super::INBOX_SCAN_CAP + 1))),
            "the cap stops the first call: {}",
            pages[0]
        );
        for (page, seq) in pages[1..3].iter().zip([unknown + 2, unknown + 3]) {
            assert_eq!(sequences(page), [json!(seq)], "{page}");
            assert_eq!(page["cursor"], page["events"][0]["cursor"]);
            assert_eq!(page["more"], true);
        }
        assert_eq!(pages[3]["events"], json!([]));
        Ok(())
    }

    /// A run of unknown rows longer than
    /// the scan cap gives an empty page whose cursor moves past the rows
    /// read, with `more`, so a client polls again at once and never reads a
    /// row twice; the next page has the known event. At the end of the
    /// stream a page is empty, keeps the requested cursor and has no `more`.
    #[tokio::test]
    async fn a_long_unknown_run_pages_with_more_until_the_known_event() -> TestResult {
        let dir = tempfile::tempdir()?;
        let unknown = super::INBOX_SCAN_CAP + 50;
        let (board, ctx, first) = inbox_with_unknown_rows(dir.path(), unknown).await?;
        let mut after = first;
        let mut empty = 0;
        let page = loop {
            let page = poll(&board, &ctx, &after, 10).await?;
            assert_ne!(page["cursor"], after, "the cursor moves: {page}");
            after = page["cursor"].clone();
            if !sequences(&page).is_empty() {
                break page;
            }
            assert_eq!(page["more"], true, "an empty page says more: {page}");
            empty += 1;
            assert!(empty <= 1, "the scan reads up to its cap per call");
        };
        assert_eq!(empty, 1);
        assert_eq!(sequences(&page), [json!(unknown + 2)], "{page}");
        assert_eq!(page.get("more"), None, "the stream ended: {page}");
        let end = poll(&board, &ctx, &after, 10).await?;
        assert_eq!(end["events"], json!([]));
        assert_eq!(end["cursor"], after, "an empty end keeps the cursor");
        assert_eq!(end.get("more"), None);
        Ok(())
    }

    /// A hosted caller's overflow digest keeps its topic counts and lists
    /// no items; a local caller's digest is unchanged.
    #[tokio::test]
    async fn a_hosted_overflow_digest_has_no_item_entries() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("board.db");
        let store =
            tokio::task::spawn_blocking(move || board_store_sqlite::SqliteStore::open(&path))
                .await??;
        let board = Board::new(
            Arc::new(store),
            DaemonMeta {
                version: "test".to_owned(),
                build: "test-build".to_owned(),
                pid: 1,
                started_at: Timestamp(1),
                http_url: None,
                fleet_bin: None,
            },
        );
        let register = json!({"method":"register_agent","params":{"name":"digest-reader"}});
        let registered = board
            .dispatch(serde_json::from_value(register)?, &ActorRef::LocalAdmin)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let token = registered["token"].as_str().ok_or("no token")?;
        let actor = board
            .authenticate(token)
            .await
            .map_err(|error| format!("{error:?}"))?
            .actor();
        let digest = format!(
            "Counts by topic:\n- comment: 3\n{}- web#1 (tsk_x): 3\nand 2 more items\n",
            board_core::OVERFLOW_ITEMS_HEADING
        );
        let result =
            || json!({"messages":[{"topic":"overflow","kind":"notification","body":digest}]});
        let scope = |mut result: Value| {
            let board = &board;
            let actor = &actor;
            async move {
                board
                    .scope_inbox_result(actor, "read_messages", &mut result)
                    .await
                    .map_err(|error| format!("{error:?}"))?;
                TestResult::Ok(result)
            }
        };
        board.store().set_admin_grants_only(true);
        let hosted = scope(result()).await?;
        let text = hosted["messages"][0]["body"].as_str().ok_or("no body")?;
        assert!(text.contains("comment: 3"), "{text}");
        assert!(
            !text.contains("web#1") && !text.contains("more items"),
            "{text}"
        );
        board.store().set_admin_grants_only(false);
        let local = scope(result()).await?;
        assert_eq!(local["messages"][0]["body"], digest);
        Ok(())
    }
}
