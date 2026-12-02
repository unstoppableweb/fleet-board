//! Inbox request validation and backend-neutral dispatch.
use crate::{Board, map_store_error};
use board_core::{AgentId, PageRequest};
use board_protocol::{ApiError, RequestBody, inbox};
use board_store::{InboxFilter, WriteCtx};
use serde::Serialize;
use serde_json::Value;

fn encode(value: &impl Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|_| ApiError::internal("inbox response encoding failed"))
}
fn caller(ctx: &WriteCtx) -> Result<AgentId, ApiError> {
    ctx.actor
        .id()
        .ok_or_else(|| ApiError::unauthorized("an agent token is required"))
}

impl Board {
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
                    .map_err(|_| {
                        ApiError::unavailable("delivery probe did not finish in time", true)
                    })?
                    .map_err(|_| ApiError::unavailable("delivery worker stopped", true))?;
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
                let board = match &params.board {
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
                let list = self
                    .store()
                    .list_inbox(caller(ctx)?, filter, page)
                    .await
                    .map_err(map_store_error)?;
                encode(&inbox::InboxPage {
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
                let events = self
                    .store()
                    .inbox_after(caller(ctx)?, &params.after, limit)
                    .await
                    .map_err(map_store_error)?;
                let cursor = events
                    .last()
                    .map_or(params.after, |event| board_core::Cursor {
                        store_id: self.store().store_id(),
                        seq: event.seq,
                        tag: event.tag,
                    });
                let events = events
                    .iter()
                    .map(|event| {
                        inbox::InboxEventEnvelope::from_event(self.store().store_id(), event)
                    })
                    .collect();
                encode(&inbox::InboxEventBatch { events, cursor })?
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
