//! Delivery contract cases: no subprocesses or network.
//!
//! A batch that a backend cannot read, or whose records it cannot write, is
//! specific to the backend, so the shared maintenance cases cover sound
//! batches only; each backend tests that rule with its own damage.
use super::{CaseResult, context_as};
use crate::{DeliveryOutcome, SendMessage, Store, WriteCtx};
use board_core::{
    ActorRef, AgentLookup, AgentName, AgentPatch, DeliveryChannelRegistration,
    DeliveryChannelState, MessageBody, MessageId, Seq, Timestamp, Topic,
};
use std::sync::Arc;
fn admin(now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}
fn channel() -> DeliveryChannelRegistration {
    DeliveryChannelRegistration::Exec {
        argv: vec!["/unused/test-relay".to_owned()],
        cwd: None,
        timeout_secs: 30,
        env: vec![],
        content: board_core::DeliveryContent::Notice,
        escalate_to: None,
    }
}
async fn send(store: &dyn Store, ctx: &WriteCtx) -> CaseResult {
    send_ids(store, ctx).await.map(|_| ())
}
async fn send_ids(store: &dyn Store, ctx: &WriteCtx) -> CaseResult<Vec<MessageId>> {
    Ok(store
        .send_message(
            ctx,
            SendMessage {
                recipients: vec![ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?],
                subject: None,
                body: MessageBody::parse("private delivery test")?,
                reference: None,
                urgent: false,
            },
        )
        .await?
        .value
        .ids)
}
fn at(ctx: &WriteCtx, now: i64) -> WriteCtx {
    let mut ctx = ctx.clone();
    ctx.now = Timestamp(now);
    ctx
}

fn escalated_channel(
    target: Option<AgentName>,
    secret_marker: &str,
) -> DeliveryChannelRegistration {
    DeliveryChannelRegistration::Exec {
        argv: vec!["/unused/test-relay".to_owned(), secret_marker.to_owned()],
        cwd: None,
        timeout_secs: 30,
        env: vec![],
        content: board_core::DeliveryContent::Notice,
        escalate_to: target,
    }
}

async fn channel_for(
    store: &dyn Store,
    id: board_core::AgentId,
) -> CaseResult<board_core::DeliveryChannel> {
    store
        .get_agent(&AgentLookup::Id(id))
        .await?
        .delivery_channels
        .into_iter()
        .next()
        .ok_or_else(|| crate::StoreError::Internal("delivery channel missing".into()))
}

async fn agent_name(store: &dyn Store, ctx: &WriteCtx) -> CaseResult<AgentName> {
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    Ok(store.get_agent(&AgentLookup::Id(id)).await?.name)
}

async fn degrade_channel(
    store: &dyn Store,
    owner: &WriteCtx,
    channel_id: &str,
    start: i64,
) -> CaseResult<i64> {
    for attempt in 0..3 {
        let now = start + attempt * 10;
        send(store, &at(owner, now)).await?;
        let batch = store
            .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
            .await?
            .ok_or_else(|| crate::StoreError::Internal("no batch to degrade channel".into()))?;
        if batch.channel.id != channel_id {
            return Err(crate::StoreError::Internal(
                "claimed a different channel while degrading".into(),
            ));
        }
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(now + 1))
            .await?;
    }
    Ok(start + 21)
}

async fn read_inbox(
    store: &dyn Store,
    recipient: &WriteCtx,
) -> CaseResult<Vec<board_core::Message>> {
    let id = recipient
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    let page = store
        .list_inbox(
            id,
            crate::InboxFilter::default(),
            board_core::PageRequest::first(),
        )
        .await?;
    store
        .read_messages(
            recipient,
            page.items.iter().map(|summary| summary.id).collect(),
        )
        .await
        .map(|written| written.value)
}

/// Wait intervals do not consume the one-hour failing budget; retry intervals
/// accumulate across claims and cap the next deadline at the remaining time.
pub async fn delivery_wait_accounting_contract(store: Arc<dyn Store>) -> CaseResult {
    let owner = context_as(store.as_ref(), "wait-accounting-owner", 1).await?;
    let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    for now in [3, 5] {
        send(store.as_ref(), &at(&owner, now)).await?;
        let dead = store
            .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
            .await?
            .ok_or_else(|| crate::StoreError::Internal("no pre-wait dead batch".into()))?;
        store
            .finish_delivery(&dead, DeliveryOutcome::Dead, Timestamp(now + 1))
            .await?;
    }
    send(store.as_ref(), &at(&owner, 7)).await?;
    let first = store
        .claim_delivery(Timestamp(7), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no waiting batch".into()))?;
    assert_eq!(first.failing_ms, 0);
    let waited_at = 7_200_007;
    store
        .finish_delivery(
            &first,
            DeliveryOutcome::Wait {
                next_at: Timestamp(i64::MAX),
            },
            Timestamp(waited_at),
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), id).await?.state,
        DeliveryChannelState::Retrying
    );
    let after_wait = waited_at + crate::WAIT_BACKOFF_CAP_MS;
    assert_eq!(
        store
            .next_delivery_due(&crate::ChannelExclusion::new())
            .await?,
        Some(Timestamp(after_wait))
    );
    assert_eq!(store.delivery_counts().await?.get("retrying"), Some(&1));
    let retry = store
        .claim_delivery(Timestamp(after_wait), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("wait did not release batch".into()))?;
    assert_eq!(retry.failing_ms, 0, "the two-hour wait was excluded");
    let first_retry_at = after_wait + 1;
    store
        .finish_delivery(
            &retry,
            DeliveryOutcome::Retry {
                next_at: Timestamp(i64::MAX),
            },
            Timestamp(first_retry_at),
        )
        .await?;
    assert_eq!(store.delivery_counts().await?.get("dead"), Some(&2));
    let fail_limit = crate::BATCH_FAILING_LIMIT_MS;
    let accumulated = first_retry_at - waited_at;
    let remaining = fail_limit - accumulated;
    assert_eq!(
        store
            .next_delivery_due(&crate::ChannelExclusion::new())
            .await?,
        Some(Timestamp(first_retry_at + remaining)),
        "a retry is scheduled no later than the remaining failing budget"
    );
    let second_retry = store
        .claim_delivery(
            Timestamp(first_retry_at + remaining),
            &crate::ChannelExclusion::new(),
        )
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no second retry".into()))?;
    let accumulated = u64::try_from(accumulated)
        .map_err(|error| crate::StoreError::Internal(error.to_string()))?;
    assert_eq!(second_retry.failing_ms, accumulated);
    store
        .finish_delivery(
            &second_retry,
            DeliveryOutcome::Retry {
                next_at: Timestamp(i64::MAX),
            },
            Timestamp(first_retry_at + remaining),
        )
        .await?;
    assert_eq!(store.delivery_counts().await?.get("dead"), Some(&3));
    let channel = channel_for(store.as_ref(), id).await?;
    assert_eq!(channel.state, DeliveryChannelState::Degraded);
    Ok(())
}

/// A third dead batch degrades once, escalation precedence is registration
/// then setting, inactive targets receive nothing, and registration data is
/// never copied into the notice.
pub async fn delivery_degrade_escalation_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = admin(1);
    let setting_target = context_as(store.as_ref(), "escalation-setting", 1).await?;
    let setting_id = setting_target
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    let setting_name = agent_name(store.as_ref(), &setting_target).await?;
    let registration_target = context_as(store.as_ref(), "escalation-registration", 1).await?;
    let registration_name = agent_name(store.as_ref(), &registration_target).await?;
    store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(setting_name.clone())),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;

    let registration_owner = context_as(store.as_ref(), "escalation-owner-registration", 2).await?;
    let registration_owner_id = registration_owner
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin,
            registration_owner_id,
            AgentPatch {
                delivery_channels: Some(vec![escalated_channel(
                    Some(registration_name.clone()),
                    "SECRET_REGISTRATION_VALUE",
                )]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let registration_channel = channel_for(store.as_ref(), registration_owner_id).await?;
    let registration_degraded_at = degrade_channel(
        store.as_ref(),
        &registration_owner,
        &registration_channel.id,
        10,
    )
    .await?;
    let registration_notices = read_inbox(store.as_ref(), &registration_target).await?;
    assert_eq!(
        registration_notices
            .iter()
            .filter(|message| message.topic == Some(board_core::Topic::DeliveryDegraded))
            .count(),
        1
    );
    let notice = registration_notices
        .iter()
        .find(|message| message.topic == Some(board_core::Topic::DeliveryDegraded))
        .ok_or_else(|| crate::StoreError::Internal("registration escalation missing".into()))?;
    assert_eq!(
        notice
            .subject
            .as_ref()
            .map(board_core::MessageSubject::as_str),
        Some("Delivery to escalation-owner-registration degraded")
    );
    assert_eq!(
        notice.body.as_str(),
        format!(
            "Delivery channel {} (exec) of agent escalation-owner-registration degraded after 3 failed deliveries. Its messages stay in its inbox. fleet-board probes the channel every 15 minutes and on the agent's next request, and tells you when it recovers.",
            registration_channel.id
        )
    );
    assert!(
        !notice.body.as_str().contains("SECRET_REGISTRATION_VALUE"),
        "registration arguments must not enter the notice"
    );
    assert_eq!(
        notice
            .reference
            .as_ref()
            .and_then(|reference| reference.agent),
        Some(registration_owner_id)
    );
    assert_eq!(
        notice
            .reference
            .as_ref()
            .and_then(|reference| reference.channel.as_deref()),
        Some(registration_channel.id.as_str())
    );
    assert_eq!(
        read_inbox(store.as_ref(), &setting_target)
            .await?
            .iter()
            .filter(|message| message.topic == Some(board_core::Topic::DeliveryDegraded))
            .count(),
        0,
        "registration target takes precedence over the setting"
    );

    let setting_owner = context_as(store.as_ref(), "escalation-owner-setting", 40).await?;
    let setting_owner_id = setting_owner
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin,
            setting_owner_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let setting_channel = channel_for(store.as_ref(), setting_owner_id).await?;
    let setting_degraded_at =
        degrade_channel(store.as_ref(), &setting_owner, &setting_channel.id, 50).await?;
    assert!(setting_degraded_at > registration_degraded_at);
    let setting_notices = read_inbox(store.as_ref(), &setting_target).await?;
    assert_eq!(
        setting_notices
            .iter()
            .filter(|message| message.topic == Some(board_core::Topic::DeliveryDegraded))
            .count(),
        1
    );
    let setting_notice = setting_notices
        .iter()
        .find(|message| message.topic == Some(board_core::Topic::DeliveryDegraded))
        .ok_or_else(|| crate::StoreError::Internal("setting escalation missing".into()))?;
    assert_eq!(
        setting_notice
            .subject
            .as_ref()
            .map(board_core::MessageSubject::as_str),
        Some("Delivery to escalation-owner-setting degraded")
    );

    store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(None),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    let silent_owner = context_as(store.as_ref(), "escalation-owner-silent", 80).await?;
    let silent_owner_id = silent_owner
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin,
            silent_owner_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let silent_channel = channel_for(store.as_ref(), silent_owner_id).await?;
    degrade_channel(store.as_ref(), &silent_owner, &silent_channel.id, 90).await?;
    assert_eq!(store.unread_count(setting_id).await?, 0);
    assert_eq!(
        store
            .unread_count(
                registration_target
                    .actor
                    .id()
                    .ok_or(crate::StoreError::Unauthorized)?
            )
            .await?,
        0
    );

    let inactive_target = context_as(store.as_ref(), "escalation-inactive", 120).await?;
    let inactive_id = inactive_target
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    let inactive_name = agent_name(store.as_ref(), &inactive_target).await?;
    let inactive_owner = context_as(store.as_ref(), "escalation-owner-inactive", 121).await?;
    let inactive_owner_id = inactive_owner
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(setting_name)),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    store
        .update_agent(
            &admin,
            inactive_owner_id,
            AgentPatch {
                delivery_channels: Some(vec![escalated_channel(
                    Some(inactive_name),
                    "SECRET_INACTIVE_REGISTRATION_VALUE",
                )]),
                ..AgentPatch::default()
            },
        )
        .await?;
    store.disable_agent(&admin, inactive_id).await?;
    let inactive_channel = channel_for(store.as_ref(), inactive_owner_id).await?;
    degrade_channel(store.as_ref(), &inactive_owner, &inactive_channel.id, 130).await?;
    assert_eq!(store.unread_count(inactive_id).await?, 0);
    assert_eq!(store.unread_count(setting_id).await?, 0);
    Ok(())
}

/// Registration and setting escalation names must resolve to active agents;
/// changing the setting writes its precise settings event and no-op patches do
/// not duplicate it.
pub async fn delivery_escalate_to_validation_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = admin(1);
    let owner = context_as(store.as_ref(), "escalation-validation-owner", 1).await?;
    let owner_id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    let target = context_as(store.as_ref(), "escalation-validation-target", 1).await?;
    let target_id = target.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    let target_name = agent_name(store.as_ref(), &target).await?;

    let unknown = AgentName::parse("missing-escalation-target")?;
    let invalid_registration = store
        .update_agent(
            &admin,
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![escalated_channel(Some(unknown.clone()), "unused")]),
                ..AgentPatch::default()
            },
        )
        .await;
    assert!(matches!(
        invalid_registration,
        Err(crate::StoreError::Invalid(message))
            if message.contains("delivery_channels.escalate_to")
    ));
    let invalid_setting = store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(unknown)),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await;
    assert!(matches!(
        invalid_setting,
        Err(crate::StoreError::Invalid(message))
            if message.contains("delivery.escalate_to")
    ));

    let before = store.head().await?;
    let changed = store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(target_name.clone())),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    let change_events: Vec<_> = changed
        .events
        .iter()
        .filter(|event| {
            matches!(
                &event.body,
                board_core::EventBody::SettingsChanged { key, value }
                    if key == "delivery.escalate_to"
                        && value == &serde_json::Value::String(target_name.to_string())
            )
        })
        .collect();
    assert_eq!(change_events.len(), 1);
    let later = store
        .events_after(&before, &crate::EventFilter::default(), 500)
        .await?;
    assert!(later.iter().any(|event| event.seq > before.seq));
    let unchanged = store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(target_name)),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    assert_eq!(unchanged.events, Vec::new());

    let cleared = store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(None),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    assert!(cleared.events.iter().any(|event| matches!(
        &event.body,
        board_core::EventBody::SettingsChanged { key, value }
            if key == "delivery.escalate_to" && value.is_null()
    )));

    store.disable_agent(&admin, target_id).await?;
    let inactive_registration = store
        .update_agent(
            &admin,
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![escalated_channel(
                    Some(agent_name(store.as_ref(), &target).await?),
                    "unused",
                )]),
                ..AgentPatch::default()
            },
        )
        .await;
    assert!(matches!(
        inactive_registration,
        Err(crate::StoreError::Invalid(message))
            if message.contains("delivery_channels.escalate_to")
    ));
    let inactive_setting = store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(agent_name(store.as_ref(), &target).await?)),
                    ..board_core::DeliverySettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await;
    assert!(matches!(
        inactive_setting,
        Err(crate::StoreError::Invalid(message))
            if message.contains("delivery.escalate_to")
    ));
    Ok(())
}

/// Due probes follow a 15-minute schedule, agent nudges bypass it, and claims
/// update both the returned and persisted channel snapshots.
pub async fn delivery_probe_schedule_contract(store: Arc<dyn Store>) -> CaseResult {
    let owner = context_as(store.as_ref(), "probe-schedule-owner", 1).await?;
    let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                harness_ref: Some(Some("ses_probe_schedule".into())),
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let degraded_channel = channel_for(store.as_ref(), id).await?;
    let degraded_at = degrade_channel(store.as_ref(), &owner, &degraded_channel.id, 10).await?;
    let first_due = degraded_at + crate::CHANNEL_PROBE_INTERVAL_MS;
    assert_eq!(
        channel_for(store.as_ref(), id).await?.next_probe_at,
        Some(Timestamp(first_due))
    );
    assert!(
        store
            .claim_channel_probes(Timestamp(first_due - 1), None, 10)
            .await?
            .is_empty(),
        "a probe is not due before its schedule"
    );
    let due = store
        .claim_channel_probes(Timestamp(first_due), None, 10)
        .await?;
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].channel.id, degraded_channel.id);
    assert_eq!(due[0].session, "ses_probe_schedule");
    assert_eq!(
        due[0].channel.next_probe_at,
        Some(Timestamp(first_due + crate::CHANNEL_PROBE_INTERVAL_MS))
    );
    let updated = channel_for(store.as_ref(), id).await?;
    assert_eq!(updated.next_probe_at, due[0].channel.next_probe_at);
    assert!(
        store
            .claim_channel_probes(Timestamp(first_due), None, 10)
            .await?
            .is_empty(),
        "a channel cannot be claimed twice in one interval"
    );
    let nudged_at = first_due + 1;
    let nudged = store
        .claim_channel_probes(Timestamp(nudged_at), Some(id), 10)
        .await?;
    assert_eq!(nudged.len(), 1, "an agent request ignores the schedule");
    assert_eq!(
        nudged[0].channel.next_probe_at,
        Some(Timestamp(nudged_at + crate::CHANNEL_PROBE_INTERVAL_MS))
    );

    let healthy = context_as(store.as_ref(), "probe-schedule-healthy", 2).await?;
    let healthy_id = healthy.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            healthy_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    assert!(
        store
            .claim_channel_probes(Timestamp(nudged_at + 1), None, 10)
            .await?
            .is_empty(),
        "healthy channels are never probed"
    );
    Ok(())
}

/// Recovery re-arms only unread terminal messages, keeps a newer pending row
/// in the same next batch, honors the fixed quiet window, and notifies once.
pub async fn delivery_recovery_rearm_contract(store: Arc<dyn Store>) -> CaseResult {
    let target = context_as(store.as_ref(), "recovery-escalation", 1).await?;
    let target_name = agent_name(store.as_ref(), &target).await?;
    let owner = context_as(store.as_ref(), "recovery-owner", 1).await?;
    let owner_id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    let registration: DeliveryChannelRegistration = serde_json::from_value(serde_json::json!({
        "kind": "fleet",
        "session": "ses_recovery",
        "quiet_secs": 60,
        "escalate_to": target_name.as_str(),
    }))
    .map_err(|error| crate::StoreError::Internal(error.to_string()))?;
    store
        .update_agent(
            &admin(2),
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![registration]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let channel = channel_for(store.as_ref(), owner_id).await?;
    let first_ids = send_ids(store.as_ref(), &at(&owner, 100)).await?;
    let read_ids = send_ids(store.as_ref(), &at(&owner, 100)).await?;
    let initial = store
        .claim_delivery(Timestamp(60_100), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("quiet batch did not become due".into()))?;
    assert_eq!(initial.payload.message_ids.len(), 2);
    store
        .finish_delivery(&initial, DeliveryOutcome::Dead, Timestamp(60_101))
        .await?;
    store
        .mark_read(&at(&owner, 60_102), Some(read_ids.clone()))
        .await?;
    let second = send_ids(store.as_ref(), &at(&owner, 60_200)).await?;
    let second_batch = store
        .claim_delivery(Timestamp(120_200), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("second dead batch missing".into()))?;
    assert_eq!(second_batch.payload.message_ids, second);
    store
        .finish_delivery(&second_batch, DeliveryOutcome::Dead, Timestamp(120_201))
        .await?;
    let third = send_ids(store.as_ref(), &at(&owner, 120_300)).await?;
    let third_batch = store
        .claim_delivery(Timestamp(180_300), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("third dead batch missing".into()))?;
    assert_eq!(third_batch.payload.message_ids, third);
    store
        .finish_delivery(&third_batch, DeliveryOutcome::Dead, Timestamp(180_301))
        .await?;
    let newer_ids = send_ids(store.as_ref(), &at(&owner, 180_303)).await?;
    store
        .test_delivery_succeeded(owner_id, &channel.id, Timestamp(190_000))
        .await?;
    store
        .test_delivery_succeeded(owner_id, &channel.id, Timestamp(190_001))
        .await?;

    assert!(
        store
            .claim_delivery(Timestamp(249_999), &crate::ChannelExclusion::new())
            .await?
            .is_none(),
        "re-armed rows wait until quiet_secs after recovery"
    );
    let recovered = store
        .claim_delivery(Timestamp(250_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("re-armed batch was not due".into()))?;
    assert_eq!(recovered.payload.message_ids.len(), 4);
    for ids in [&first_ids, &second, &third, &newer_ids] {
        let id = ids
            .first()
            .ok_or_else(|| crate::StoreError::Internal("missing test message id".into()))?;
        assert!(recovered.payload.message_ids.contains(id));
    }
    let read_id = read_ids
        .first()
        .ok_or_else(|| crate::StoreError::Internal("missing read message id".into()))?;
    assert!(!recovered.payload.message_ids.contains(read_id));
    assert_eq!(recovered.failing_ms, 0);

    let notices = read_inbox(store.as_ref(), &target).await?;
    let degraded = notices
        .iter()
        .filter(|message| message.topic == Some(board_core::Topic::DeliveryDegraded))
        .count();
    let recovered_notices: Vec<_> = notices
        .iter()
        .filter(|message| message.topic == Some(board_core::Topic::DeliveryRecovered))
        .collect();
    assert_eq!(degraded, 1);
    assert_eq!(recovered_notices.len(), 1, "recovery notice is sent once");
    assert_eq!(
        recovered_notices[0].body.as_str(),
        format!(
            "Delivery channel {} (fleet) of agent recovery-owner recovered; 3 unread messages were re-armed for delivery.",
            channel.id
        )
    );
    assert_eq!(
        recovered_notices[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.agent),
        Some(owner_id)
    );
    assert_eq!(
        recovered_notices[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.channel.as_deref()),
        Some(channel.id.as_str())
    );

    store.mark_read(&at(&owner, 250_001), None).await?;
    assert!(!store.delivery_is_current(&recovered).await?);
    assert_eq!(store.delivery_counts().await?.get("cancelled"), Some(&4));
    store
        .finish_delivery(&recovered, DeliveryOutcome::Delivered, Timestamp(250_002))
        .await?;
    Ok(())
}

/// Repoint requests cancel frozen batches and re-arm unread work exactly once.
pub async fn delivery_repoint_contract(store: Arc<dyn Store>) -> CaseResult {
    let target = context_as(store.as_ref(), "repoint-escalation", 1).await?;
    let target_name = agent_name(store.as_ref(), &target).await?;
    let owner = context_as(store.as_ref(), "repoint-owner", 1).await?;
    let owner_id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    let registration: DeliveryChannelRegistration = serde_json::from_value(serde_json::json!({
        "kind": "fleet",
        "session": "ses_current",
        "escalate_to": target_name.as_str(),
    }))
    .map_err(|error| crate::StoreError::Internal(error.to_string()))?;
    store
        .update_agent(
            &admin(2),
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![registration]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let channel = channel_for(store.as_ref(), owner_id).await?;
    let current_noop = store
        .repoint_fleet_channel(
            &at(&owner, 3),
            owner_id,
            channel.id.clone(),
            "ses_current".to_owned(),
        )
        .await?;
    assert_eq!(current_noop.events.as_slice(), &[]);
    assert!(
        current_noop.value.delivery_channels[0]
            .pending_session
            .is_none()
    );
    let message_ids = send_ids(store.as_ref(), &at(&owner, 10)).await?;
    let frozen = store
        .claim_delivery(Timestamp(10), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("frozen batch missing".into()))?;
    assert_eq!(frozen.payload.message_ids, message_ids);
    let pending = store
        .repoint_fleet_channel(
            &at(&owner, 11),
            owner_id,
            channel.id.clone(),
            "ses_next".to_owned(),
        )
        .await?;
    assert_eq!(
        pending.value.delivery_channels[0]
            .pending_session
            .as_deref(),
        Some("ses_next")
    );
    assert!(matches!(
        pending.value.delivery_channels[0].registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_current"
    ));

    let counts = store.delivery_counts().await?;
    assert_eq!(counts.get("pending"), Some(&1));
    assert!(!counts.contains_key("in_flight"));
    assert!(!store.delivery_is_current(&frozen).await?);
    let repeated = store
        .repoint_fleet_channel(
            &at(&owner, 12),
            owner_id,
            channel.id.clone(),
            "ses_next".to_owned(),
        )
        .await?;
    assert_eq!(repeated.events.as_slice(), &[]);
    assert_eq!(store.delivery_counts().await?, counts);
    assert!(
        !store
            .accept_fleet_repoint(
                owner_id,
                channel.id.clone(),
                "ses_stale_result".to_owned(),
                Timestamp(12),
            )
            .await?
    );

    let reverted = store
        .repoint_fleet_channel(
            &at(&owner, 13),
            owner_id,
            channel.id.clone(),
            "ses_current".to_owned(),
        )
        .await?;
    assert!(
        reverted
            .events
            .iter()
            .any(|event| matches!(event.body, board_core::EventBody::AgentUpdated { .. })),
        "reverting a pending repoint emits AgentUpdated"
    );
    assert!(
        reverted.value.delivery_channels[0]
            .pending_session
            .is_none()
    );
    assert!(matches!(
        reverted.value.delivery_channels[0].registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_current"
    ));
    assert_eq!(store.delivery_counts().await?.get("pending"), Some(&1));
    assert!(
        !store
            .accept_fleet_repoint(
                owner_id,
                channel.id.clone(),
                "ses_next".to_owned(),
                Timestamp(13),
            )
            .await?
    );

    let pending_again = store
        .repoint_fleet_channel(
            &at(&owner, 14),
            owner_id,
            channel.id.clone(),
            "ses_next".to_owned(),
        )
        .await?;
    assert_eq!(
        pending_again.value.delivery_channels[0]
            .pending_session
            .as_deref(),
        Some("ses_next")
    );

    let accepted = store
        .accept_fleet_repoint(
            owner_id,
            channel.id.clone(),
            "ses_next".to_owned(),
            Timestamp(15),
        )
        .await?;
    assert!(accepted);
    let active = channel_for(store.as_ref(), owner_id).await?;
    assert!(active.pending_session.is_none());
    assert!(active.repoint_refused.is_none());
    assert!(matches!(
        active.registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_next"
    ));
    let batch = store
        .claim_delivery(Timestamp(16), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("re-armed batch missing".into()))?;
    assert_eq!(batch.payload.message_ids, message_ids);
    assert!(store.delivery_is_current(&batch).await?);
    store
        .finish_delivery(&batch, DeliveryOutcome::Delivered, Timestamp(17))
        .await?;

    let second_message_ids = send_ids(store.as_ref(), &at(&owner, 22)).await?;
    let second_batch = store
        .claim_delivery(Timestamp(23), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("second batch missing".into()))?;
    let changed = store
        .repoint_fleet_channel(
            &at(&owner, 24),
            owner_id,
            channel.id.clone(),
            "ses_other_worktree".to_owned(),
        )
        .await?;
    assert!(!store.delivery_is_current(&second_batch).await?);
    assert_eq!(store.delivery_counts().await?.get("pending"), Some(&2));
    let refused = store
        .refuse_fleet_repoint(
            owner_id,
            channel.id.clone(),
            "ses_other_worktree".to_owned(),
            board_core::RepointRefusedReason::OtherWorktree,
            Timestamp(25),
        )
        .await?;
    assert!(refused);
    let settled = channel_for(store.as_ref(), owner_id).await?;
    assert!(settled.pending_session.is_none());
    assert_eq!(
        settled
            .repoint_refused
            .as_ref()
            .map(|refusal| refusal.reason),
        Some(board_core::RepointRefusedReason::OtherWorktree)
    );
    assert!(matches!(
        settled.registration,
        DeliveryChannelRegistration::Fleet { ref session, .. } if session == "ses_next"
    ));
    assert!(
        changed
            .events
            .iter()
            .any(|event| matches!(event.body, board_core::EventBody::AgentUpdated { .. }))
    );
    let rearmed = store
        .claim_delivery(Timestamp(26), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("refused repoint did not re-arm work".into()))?;
    assert_eq!(
        rearmed.payload.message_ids,
        [message_ids, second_message_ids].concat()
    );

    for (topic, expected_channel) in [
        (Topic::DeliveryRepointed, channel.id.as_str()),
        (Topic::DeliveryRepointRefused, channel.id.as_str()),
    ] {
        let page = store
            .list_inbox(
                target.actor.id().ok_or(crate::StoreError::Unauthorized)?,
                crate::InboxFilter {
                    topic: Some(topic),
                    ..crate::InboxFilter::default()
                },
                board_core::PageRequest::first(),
            )
            .await?;
        assert!(page.items.iter().any(|notice| {
            notice.reference.as_ref().is_some_and(|reference| {
                reference.agent == Some(owner_id)
                    && reference.channel.as_deref() == Some(expected_channel)
            })
        }));
    }
    Ok(())
}

/// Eight concurrent backend-neutral probe claimers lease each due degraded
/// channel exactly once.
pub async fn delivery_probe_claim_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let owner = context_as(store.as_ref(), "probe-claim-race", 1).await?;
    let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![
                    channel(),
                    channel(),
                    channel(),
                    channel(),
                    channel(),
                ]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let channels = store
        .get_agent(&AgentLookup::Id(id))
        .await?
        .delivery_channels;
    assert_eq!(channels.len(), 5);
    for round in 0..3 {
        let now = 10 + round * 10;
        send(store.as_ref(), &at(&owner, now)).await?;
        let mut claimed = std::collections::BTreeSet::new();
        for _ in 0..5 {
            let batch = store
                .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
                .await?
                .ok_or_else(|| crate::StoreError::Internal("missing channel batch".into()))?;
            assert!(claimed.insert(batch.channel.id.clone()));
            store
                .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(now + 1))
                .await?;
        }
        assert_eq!(claimed.len(), 5);
    }
    let due = store
        .get_agent(&AgentLookup::Id(id))
        .await?
        .delivery_channels
        .iter()
        .map(|channel| channel.next_probe_at)
        .collect::<Vec<_>>();
    assert_eq!(due.len(), 5);
    assert!(due.iter().all(Option::is_some));
    let now = due[0]
        .ok_or_else(|| crate::StoreError::Internal("degraded channel has no probe time".into()))?
        .0;
    let mut claimers = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let store = Arc::clone(&store);
        claimers.spawn(async move { store.claim_channel_probes(Timestamp(now), None, 2).await });
    }
    let mut claimed = std::collections::BTreeMap::<String, u32>::new();
    while let Some(result) = claimers.join_next().await {
        let probes = result.map_err(|error| crate::StoreError::Internal(error.to_string()))??;
        // More channels are due than one caller asked for: no caller gets more.
        assert!(probes.len() <= 2);
        for probe in probes {
            *claimed.entry(probe.channel.id).or_default() += 1;
        }
    }
    assert_eq!(claimed.len(), 5);
    assert!(claimed.values().all(|count| *count == 1));
    Ok(())
}
/// Atomic enqueue, concurrent claims, frozen retries, ordering, degradation,
/// cancellation and cleanup are required of every backend.
pub async fn delivery_outbox_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "outbox-owner", 10).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(11),
            id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    assert!(
        store
            .update_agent(
                &ctx,
                id,
                AgentPatch {
                    delivery_channels: Some(vec![]),
                    ..AgentPatch::default()
                }
            )
            .await
            .is_err()
    );
    send(store.as_ref(), &ctx).await?;
    send(store.as_ref(), &ctx).await?;
    assert_eq!(store.delivery_counts().await?.get("pending"), Some(&2));
    let invalid = SendMessage {
        recipients: vec![id, board_core::AgentId::new()],
        subject: None,
        body: MessageBody::parse("must roll back atomically")?,
        reference: None,
        urgent: false,
    };
    assert!(store.send_message(&ctx, invalid).await.is_err());
    assert_eq!(store.delivery_counts().await?.get("pending"), Some(&2));
    assert_eq!(store.unread_count(id).await?, 2);
    let public = store
        .events_after(
            &board_core::Cursor::start(store.store_id()),
            &crate::EventFilter::default(),
            500,
        )
        .await?;
    for event in public {
        if let board_core::EventBody::AgentRegistered { agent }
        | board_core::EventBody::AgentUpdated { agent } = &event.body
        {
            assert_eq!(agent.delivery_channels, vec![]);
        }
    }

    let none = crate::ChannelExclusion::new();
    let (a, b) = tokio::join!(
        store.claim_delivery(Timestamp(20), &none),
        store.claim_delivery(Timestamp(20), &none)
    );
    let (a, b) = (a?, b?);
    assert_ne!(a.is_some(), b.is_some());
    let first = a
        .or(b)
        .ok_or_else(|| crate::StoreError::Internal("no batch".into()))?;
    assert_eq!(first.payload.message_ids.len(), 2);
    // With digests off, the default, the payload
    // keeps the shape it had before lanes: it has no `lane` key.
    let shape = serde_json::to_value(&first.payload)
        .map_err(|error| crate::StoreError::Internal(error.to_string()))?;
    assert_eq!(shape.get("lane"), None, "a default-off payload has no lane");
    send(store.as_ref(), &ctx).await?;
    store
        .finish_delivery(
            &first,
            DeliveryOutcome::Retry {
                next_at: Timestamp(100),
            },
            Timestamp(30),
        )
        .await?;
    assert!(
        store
            .claim_delivery(Timestamp(99), &crate::ChannelExclusion::new())
            .await?
            .is_none()
    );
    assert_eq!(
        store
            .next_delivery_due(&crate::ChannelExclusion::new())
            .await?,
        Some(Timestamp(100))
    );
    let retry = store
        .claim_delivery(Timestamp(100), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no retry".into()))?;
    assert_eq!(first.key, retry.key);
    assert_eq!(first.payload, retry.payload);
    assert_eq!(retry.attempt, 2);
    // An obsolete worker completion must never steal the next lease.
    store
        .finish_delivery(&first, DeliveryOutcome::Dead, Timestamp(101))
        .await?;
    assert!(store.delivery_is_current(&retry).await?);
    store
        .finish_delivery(&retry, DeliveryOutcome::Delivered, Timestamp(102))
        .await?;
    for now in [103, 104, 105] {
        if now != 103 {
            send(store.as_ref(), &ctx).await?;
        }
        let batch = store
            .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
            .await?
            .ok_or_else(|| crate::StoreError::Internal("no dead-letter batch".into()))?;
        assert_eq!(batch.payload.message_ids.len(), 1);
        store
            .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(now))
            .await?;
    }
    let events = store
        .inbox_after(id, &board_core::Cursor::start(store.store_id()), 500)
        .await?;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event.body,
                board_core::InboxEventBody::DeliveryFailed { .. }
            ))
            .count(),
        3
    );
    let agent = store.get_agent(&AgentLookup::Id(id)).await?;
    let channel = &agent.delivery_channels[0];
    assert_eq!(channel.state, DeliveryChannelState::Degraded);
    send(store.as_ref(), &ctx).await?;
    assert!(
        store
            .claim_delivery(Timestamp(106), &crate::ChannelExclusion::new())
            .await?
            .is_none()
    );
    assert!(
        store
            .next_delivery_due(&crate::ChannelExclusion::new())
            .await?
            .is_none()
    );
    store
        .test_delivery_succeeded(id, &channel.id, Timestamp(107))
        .await?;
    let resumed = store
        .claim_delivery(Timestamp(108), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("probe did not resume".into()))?;
    assert_eq!(resumed.payload.message_ids.len(), 6);
    store.mark_read(&ctx, None).await?;
    assert!(!store.delivery_is_current(&resumed).await?);
    store
        .finish_delivery(&resumed, DeliveryOutcome::Delivered, Timestamp(109))
        .await?;
    assert_eq!(store.delivery_counts().await?.get("cancelled"), Some(&6));
    send(store.as_ref(), &ctx).await?;
    store
        .update_agent(
            &admin(110),
            id,
            AgentPatch {
                delivery_channels: Some(vec![]),
                ..AgentPatch::default()
            },
        )
        .await?;
    assert!(
        store
            .claim_delivery(Timestamp(111), &crate::ChannelExclusion::new())
            .await?
            .is_none()
    );
    assert_eq!(store.delivery_counts().await?.get("cancelled"), Some(&7));
    store.maintain_deliveries(Timestamp(86_400_200)).await?;
    let counts = store.delivery_counts().await?;
    assert!(!counts.contains_key("delivered"));
    assert!(!counts.contains_key("cancelled"));
    assert!(!counts.contains_key("dead"));
    store
        .maintain_deliveries(Timestamp(7 * 86_400_000 + 200))
        .await?;
    assert!(store.delivery_counts().await?.is_empty());
    super::lanes::one_comment_uses_each_recipients_lane(&store).await
}
/// Hooks are independent by session, fetch is read-only, ack is monotonic,
/// injected never means read, and a future ack cannot hide later messages.
pub async fn delivery_hook_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "hook-owner", 1).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    send(store.as_ref(), &ctx).await?;
    send(store.as_ref(), &ctx).await?;
    let a = store.inbox_hook(id, "session-a", 1).await?;
    assert_eq!(a.messages.len(), 1);
    assert_eq!(a, store.inbox_hook(id, "session-a", 1).await?);
    let b = store.inbox_hook(id, "session-b", 20).await?;
    assert_eq!(b.messages.len(), 2);
    let ack = store
        .ack_inbox_hook(&ctx, "session-a".into(), a.through)
        .await?;
    assert!(ack.inbox_cursor.is_some());
    let next = store.inbox_hook(id, "session-a", 20).await?;
    assert_eq!(next.messages.len(), 1);
    assert_eq!(next.messages[0], b.messages[1]);
    assert_eq!(store.inbox_hook(id, "session-b", 20).await?, b);
    store
        .ack_inbox_hook(&ctx, "session-a".into(), next.through)
        .await?;
    assert_eq!(
        store.inbox_hook(id, "session-a", 20).await?.messages,
        vec![]
    );
    assert_eq!(store.unread_count(id).await?, 2);
    assert!(
        store
            .ack_inbox_hook(&ctx, "session-a".into(), Seq(u64::MAX))
            .await
            .is_err()
    );
    let ack = store
        .ack_inbox_hook(&ctx, "session-a".into(), a.through)
        .await?;
    assert_eq!(ack.value, next.through);
    assert!(store.inbox_hook(id, "session", 21).await.is_err());
    Ok(())
}
/// Expired attempts are reclaimed without changing frozen keys; disabling an
/// agent cancels all remaining work even when a worker holds an old lease.
pub async fn delivery_reclaim_disable_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "lease-owner", 1).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    send(store.as_ref(), &ctx).await?;
    let first = store
        .claim_delivery(Timestamp(3), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no lease".into()))?;
    store.maintain_deliveries(Timestamp(90_004)).await?;
    let retry = store
        .claim_delivery(Timestamp(90_005), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("lease not reclaimed".into()))?;
    assert_eq!(retry.key, first.key);
    assert_eq!(retry.payload, first.payload);
    assert_eq!(retry.attempt, 2);
    store
        .finish_delivery(&first, DeliveryOutcome::Delivered, Timestamp(90_006))
        .await?;
    assert!(store.delivery_is_current(&retry).await?);
    store.disable_agent(&admin(90_007), id).await?;
    assert!(!store.delivery_is_current(&retry).await?);
    assert_eq!(store.delivery_counts().await?.get("cancelled"), Some(&1));
    Ok(())
}

/// A batch freezes at most 100 unread messages, oldest first; the rest go in
/// the next batch. Reading everything cancels a frozen batch as a unit.
pub async fn delivery_batch_cap_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "batch-owner", 1).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    for _ in 0..150 {
        send(store.as_ref(), &ctx).await?;
    }
    let first = store
        .claim_delivery(Timestamp(3), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no first batch".into()))?;
    assert_eq!(first.payload.message_ids.len(), 100);
    assert_eq!(
        first.payload.unread, 150,
        "the payload still counts everything"
    );
    let stored = store
        .delivery_batch(&first.channel.id, &first.key)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("claimed batch missing".into()))?;
    assert_eq!(stored.channel.id, first.channel.id);
    assert_eq!(stored.key, first.key);
    assert!(
        store
            .delivery_batch("chn_other", &first.key)
            .await?
            .is_none()
    );
    assert!(
        store
            .delivery_batch(&first.channel.id, "batch_other")
            .await?
            .is_none()
    );
    store
        .finish_delivery(&first, DeliveryOutcome::Delivered, Timestamp(4))
        .await?;
    let second = store
        .claim_delivery(Timestamp(5), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no second batch".into()))?;
    assert_eq!(second.payload.message_ids.len(), 50);
    assert!(
        first
            .payload
            .message_ids
            .iter()
            .all(|m| !second.payload.message_ids.contains(m)),
        "no message is in two batches"
    );
    // Everything read while the second batch is in flight: all fifty of its
    // rows are cancelled as a unit, and nothing is left to claim.
    let cancelled_before = store
        .delivery_counts()
        .await?
        .get("cancelled")
        .copied()
        .unwrap_or(0);
    let mut reader = ctx.clone();
    reader.now = Timestamp(6);
    store.mark_read(&reader, None).await?;
    assert!(!store.delivery_is_current(&second).await?);
    assert_eq!(
        store
            .delivery_counts()
            .await?
            .get("cancelled")
            .copied()
            .unwrap_or(0),
        cancelled_before + 50
    );
    assert!(
        store
            .claim_delivery(Timestamp(7), &crate::ChannelExclusion::new())
            .await?
            .is_none()
    );
    Ok(())
}

async fn reclaim_notices(
    store: &dyn Store,
    agent: board_core::AgentId,
) -> CaseResult<Vec<board_core::InboxEventBody>> {
    Ok(store
        .inbox_after(agent, &board_core::Cursor::start(store.store_id()), 500)
        .await?
        .into_iter()
        .map(|event| event.body.clone())
        .filter(|body| {
            matches!(
                body,
                board_core::InboxEventBody::DeliveryMaybeStarted { .. }
            )
        })
        .collect())
}

/// One maintenance pass reclaims the expired batches of two agents: each gets
/// its own notice and its own channel error, and each batch is claimable again.
pub async fn delivery_one_pass_reclaims_two_expired_batches(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{DeliveryFailureReason, InboxEventBody};

    let store = store.as_ref();
    let excluded = crate::ChannelExclusion::new();
    let mut owners = Vec::new();
    for (name, now) in [("reclaim-pass-first", 1), ("reclaim-pass-second", 2)] {
        let owner = context_as(store, name, now).await?;
        let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
        store
            .update_agent(
                &admin(now),
                id,
                AgentPatch {
                    delivery_channels: Some(vec![channel()]),
                    ..AgentPatch::default()
                },
            )
            .await?;
        let ids = send_ids(store, &at(&owner, 3)).await?;
        let batch = store
            .claim_delivery(Timestamp(3), &excluded)
            .await?
            .ok_or_else(|| crate::StoreError::Internal("a queued batch is claimable".into()))?;
        assert_eq!(batch.payload.message_ids, ids);
        owners.push((id, batch));
    }
    store.maintain_deliveries(Timestamp(90_007)).await?;
    for (id, batch) in &owners {
        assert_eq!(
            reclaim_notices(store, *id).await?,
            [InboxEventBody::DeliveryMaybeStarted {
                channel: batch.channel.id.clone(),
                batch: batch.key.clone(),
                attempt: batch.attempt,
                message_ids: batch.payload.message_ids.clone(),
            }]
        );
        let error = channel_for(store, batch.agent.id).await?.last_error;
        assert_eq!(
            error.map(|failure| failure.reason),
            Some(DeliveryFailureReason::MaybeStarted)
        );
    }
    for _ in &owners {
        let retry = store
            .claim_delivery(Timestamp(90_007), &excluded)
            .await?
            .ok_or_else(|| crate::StoreError::Internal("a reclaimed batch is claimable".into()))?;
        assert_eq!(retry.attempt, 2);
    }
    Ok(())
}

/// Each reclaimed attempt writes one private notice and updates only a changed
/// channel error, while preserving health and the consecutive-dead count.
pub async fn delivery_lease_reclaim_notice_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{DeliveryFailure, DeliveryFailureReason, InboxEventBody};

    let store = store.as_ref();
    let owner = context_as(store, "reclaim-notice-owner", 1).await?;
    let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let excluded = crate::ChannelExclusion::new();
    send(store, &at(&owner, 3)).await?;
    let dead = store
        .claim_delivery(Timestamp(3), &excluded)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("a queued seed batch is claimable".into()))?;
    store
        .finish_delivery(&dead, DeliveryOutcome::Dead, Timestamp(4))
        .await?;
    read_inbox(store, &at(&owner, 5)).await?;

    let message_ids = send_ids(store, &at(&owner, 6)).await?;
    let mut batch = store
        .claim_delivery(Timestamp(6), &excluded)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("a queued batch is claimable".into()))?;
    assert_eq!(batch.attempt, 1);
    assert_eq!(batch.payload.message_ids, message_ids);
    let mut health = channel_for(store, id).await?;
    assert_eq!(health.state, DeliveryChannelState::Retrying);
    assert!(health.last_error.is_none());
    let reclaimed_at = Timestamp(90_007);
    health.last_error = Some(DeliveryFailure::new(
        DeliveryFailureReason::MaybeStarted,
        reclaimed_at,
    ));
    let mut notices = Vec::new();
    for (now, updates) in [(reclaimed_at, 1), (Timestamp(180_008), 0)] {
        let before = store.head().await?;
        store.maintain_deliveries(now).await?;
        notices.push(InboxEventBody::DeliveryMaybeStarted {
            channel: health.id.clone(),
            batch: batch.key.clone(),
            attempt: batch.attempt,
            message_ids: message_ids.clone(),
        });
        assert_eq!(reclaim_notices(store, id).await?, notices);
        assert_eq!(agent_updates(store, &before, id).await?, updates);
        assert_eq!(channel_for(store, id).await?, health);

        store.maintain_deliveries(now).await?;
        assert_eq!(reclaim_notices(store, id).await?, notices);
        assert_eq!(agent_updates(store, &before, id).await?, updates);

        let retry = store.claim_delivery(now, &excluded).await?.ok_or_else(|| {
            crate::StoreError::Internal("a reclaimed batch is immediately claimable".into())
        })?;
        assert_eq!(retry.key, batch.key);
        assert_eq!(retry.attempt, batch.attempt + 1);
        store
            .finish_delivery(&batch, DeliveryOutcome::Delivered, now)
            .await?;
        assert!(store.delivery_is_current(&retry).await?);
        assert_eq!(channel_for(store, id).await?, health);
        assert_eq!(reclaim_notices(store, id).await?, notices);
        assert_eq!(agent_updates(store, &before, id).await?, updates);
        batch = retry;
    }

    store
        .finish_delivery(&batch, DeliveryOutcome::Dead, Timestamp(180_009))
        .await?;
    assert_eq!(
        channel_for(store, id).await?.state,
        DeliveryChannelState::Retrying
    );
    send(store, &at(&owner, 180_010)).await?;
    let third = store
        .claim_delivery(Timestamp(180_010), &excluded)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("a queued batch is claimable".into()))?;
    store
        .finish_delivery(&third, DeliveryOutcome::Dead, Timestamp(180_011))
        .await?;
    assert_eq!(
        channel_for(store, id).await?.state,
        DeliveryChannelState::Degraded
    );

    let inactive = context_as(store, "reclaim-notice-inactive", 180_012).await?;
    let inactive_id = inactive.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(180_013),
            inactive_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    send(store, &at(&inactive, 180_014)).await?;
    let cancelled = store
        .claim_delivery(Timestamp(180_014), &excluded)
        .await?
        .ok_or_else(|| {
            crate::StoreError::Internal("an active channel can claim its batch".into())
        })?;
    assert_eq!(cancelled.agent.id, inactive_id);
    store
        .update_agent(
            &admin(180_015),
            inactive_id,
            AgentPatch {
                delivery_channels: Some(Vec::new()),
                ..AgentPatch::default()
            },
        )
        .await?;
    store.maintain_deliveries(Timestamp(270_015)).await?;
    assert_eq!(reclaim_notices(store, inactive_id).await?, Vec::new());
    Ok(())
}

/// Renewing a lease restarts its clock, so a batch that waited for its
/// channel is not reclaimed mid-attempt; a reclaimed lease cannot be renewed.
pub async fn delivery_lease_renewal_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "renew-owner", 1).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    send(store.as_ref(), &ctx).await?;
    // The channel's timeout is 30 s, so a lease expires 90 s after it starts.
    let batch = store
        .claim_delivery(Timestamp(3), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch".into()))?;
    assert!(store.renew_delivery(&batch, Timestamp(60_000)).await?);
    store.maintain_deliveries(Timestamp(90_004)).await?;
    assert!(
        store.delivery_is_current(&batch).await?,
        "a renewed lease was reclaimed"
    );
    store.maintain_deliveries(Timestamp(150_001)).await?;
    assert!(!store.delivery_is_current(&batch).await?);
    assert!(
        !store.renew_delivery(&batch, Timestamp(150_002)).await?,
        "a reclaimed lease was renewed"
    );
    let retry = store
        .claim_delivery(Timestamp(150_003), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("not reclaimed".into()))?;
    assert_eq!(retry.key, batch.key);
    assert!(store.renew_delivery(&retry, Timestamp(150_004)).await?);
    Ok(())
}

/// Concurrent acknowledgements of one session only ever move it forward, and
/// a keyed acknowledgement retried concurrently is applied once.
pub async fn delivery_hook_ack_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "ack-racer", 1).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    send(store.as_ref(), &ctx).await?;
    send(store.as_ref(), &ctx).await?;
    let first = store.inbox_hook(id, "race", 1).await?.through;
    let both = store.inbox_hook(id, "race", 20).await?.through;
    for _ in 0..16 {
        let (older, newer) = tokio::join!(
            store.ack_inbox_hook(&ctx, "race".into(), first),
            store.ack_inbox_hook(&ctx, "race".into(), both)
        );
        older?;
        newer?;
        assert_eq!(store.inbox_hook(id, "race", 20).await?.messages, vec![]);
    }
    let mut keyed = ctx.clone();
    keyed.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse("ack-once")?,
        method: "ack_inbox_hook".to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([42; 32]),
    });
    let (a, b) = tokio::join!(
        store.ack_inbox_hook(&keyed, "keyed".into(), first),
        store.ack_inbox_hook(&keyed, "keyed".into(), first)
    );
    let (a, b) = (a?, b?);
    assert_eq!(a.value, b.value);
    assert!(a.replayed != b.replayed, "exactly one of the two applied");
    Ok(())
}

/// A channel's `quiet_secs` holds its next batch until that long after the
/// batch's first message, so later arrivals join it; the window is fixed, so
/// a steady stream is still delivered once per window.
pub async fn delivery_quiet_window_contract(store: Arc<dyn Store>) -> CaseResult {
    let ctx = context_as(store.as_ref(), "quiet-owner", 1).await?;
    let id = ctx.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    let quiet: DeliveryChannelRegistration = serde_json::from_value(serde_json::json!({
        "kind": "fleet",
        "session": "ses_quiet",
        "quiet_secs": 30,
    }))
    .map_err(|error| crate::StoreError::Internal(error.to_string()))?;
    store
        .update_agent(
            &admin(2),
            id,
            AgentPatch {
                delivery_channels: Some(vec![quiet]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let at = |now: i64| {
        let mut ctx = ctx.clone();
        ctx.now = Timestamp(now);
        ctx
    };
    send(store.as_ref(), &at(1_000)).await?;
    send(store.as_ref(), &at(20_000)).await?;
    assert!(
        store
            .claim_delivery(Timestamp(30_999), &crate::ChannelExclusion::new())
            .await?
            .is_none(),
        "the batch waits out its quiet window"
    );
    // A third message inside the window does not push the window back.
    send(store.as_ref(), &at(30_000)).await?;
    let batch = store
        .claim_delivery(Timestamp(31_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch after the window".into()))?;
    assert_eq!(batch.payload.message_ids.len(), 3);
    store
        .finish_delivery(&batch, DeliveryOutcome::Delivered, Timestamp(31_001))
        .await?;
    // The next message opens a new window.
    send(store.as_ref(), &at(40_000)).await?;
    assert!(
        store
            .claim_delivery(Timestamp(69_999), &crate::ChannelExclusion::new())
            .await?
            .is_none()
    );
    let next = store
        .claim_delivery(Timestamp(70_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no second batch".into()))?;
    assert_eq!(next.payload.message_ids.len(), 1);
    store
        .finish_delivery(&next, DeliveryOutcome::Delivered, Timestamp(70_001))
        .await?;
    // Reading the first message of a waiting batch does not release the
    // rest early: the next message keeps its own window.
    let first = store
        .send_message(
            &at(80_000),
            SendMessage {
                recipients: vec![id],
                subject: None,
                body: MessageBody::parse("read before its window ends")?,
                reference: None,
                urgent: false,
            },
        )
        .await?
        .value;
    send(store.as_ref(), &at(90_000)).await?;
    store.mark_read(&at(95_000), Some(first.ids)).await?;
    assert!(
        store
            .claim_delivery(Timestamp(119_999), &crate::ChannelExclusion::new())
            .await?
            .is_none(),
        "the second message waits out its own window"
    );
    let rest = store
        .claim_delivery(Timestamp(120_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch after the read".into()))?;
    assert_eq!(rest.payload.message_ids.len(), 1);
    Ok(())
}

/// `AgentUpdated` events for `agent` after `since`.
async fn agent_updates(
    store: &dyn Store,
    since: &board_core::Cursor,
    agent: board_core::AgentId,
) -> CaseResult<usize> {
    Ok(store
        .events_after(since, &crate::EventFilter::default(), 500)
        .await?
        .iter()
        .filter(|event| {
            matches!(&event.body, board_core::EventBody::AgentUpdated { agent: updated } if updated.id == agent)
        })
        .count())
}

fn failure(
    reason: board_core::DeliveryFailureReason,
    detail: &str,
    at: i64,
) -> board_core::DeliveryFailure {
    board_core::DeliveryFailure {
        reason,
        at: Timestamp(at),
        exit_code: Some(1),
        http_status: None,
        // Code cannot build a detail except through the template; a stored
        // one reads back through serde, as here.
        detail: serde_json::from_value(serde_json::Value::String(detail.to_owned())).ok(),
    }
}

/// A failed attempt or probe records why as the channel's
/// `last_error`. The same failure again keeps its first time and writes no
/// event; a different one replaces it with an `agent_updated` event, even
/// when health does not change; a delivery or a successful probe clears it.
/// A probe failure never changes health or the probe schedule.
pub async fn delivery_last_error_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::DeliveryFailureReason::{ExitStatus, UnauthorizedCaller};
    let owner = context_as(store.as_ref(), "last-error-owner", 1).await?;
    let owner_id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let channel = channel_for(store.as_ref(), owner_id).await?;
    assert!(channel.last_error.is_none());

    // A retry with a failure sets it.
    send(store.as_ref(), &at(&owner, 10)).await?;
    let batch = store
        .claim_delivery(Timestamp(10), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch to fail".into()))?;
    let first = failure(ExitStatus, "boom", 11);
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Retry {
                next_at: Timestamp(20),
            },
            Some(first.clone()),
            Timestamp(11),
        )
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Retrying);
    assert_eq!(stored.last_error, Some(first.clone()));

    // The same failure again: `at` stays, and no event (health is unchanged too).
    let before = store.head().await?;
    let batch = store
        .claim_delivery(Timestamp(20), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("retry batch missing".into()))?;
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Retry {
                next_at: Timestamp(30),
            },
            Some(failure(ExitStatus, "boom", 21)),
            Timestamp(21),
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.last_error,
        Some(first)
    );
    assert_eq!(agent_updates(store.as_ref(), &before, owner_id).await?, 0);

    // A different failure replaces it, with one event although health stays.
    let before = store.head().await?;
    let batch = store
        .claim_delivery(Timestamp(30), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("second retry batch missing".into()))?;
    let other = failure(ExitStatus, "other", 31);
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Retry {
                next_at: Timestamp(40),
            },
            Some(other.clone()),
            Timestamp(31),
        )
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Retrying);
    assert_eq!(stored.last_error, Some(other));
    assert_eq!(agent_updates(store.as_ref(), &before, owner_id).await?, 1);

    // A retry after a process that may have started writes
    // `last_error` = `maybe_started` and `delivery_maybe_started` with the
    // attempt in one write, and the batch is retrying.
    let batch = store
        .claim_delivery(Timestamp(40), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("maybe-started batch missing".into()))?;
    let maybe = board_core::DeliveryFailure::new(
        board_core::DeliveryFailureReason::MaybeStarted,
        Timestamp(41),
    );
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Retry {
                next_at: Timestamp(50),
            },
            Some(maybe.clone()),
            Timestamp(41),
        )
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Retrying);
    assert_eq!(stored.last_error, Some(maybe));
    assert_eq!(store.delivery_counts().await?.get("retrying"), Some(&1));
    let events = store
        .inbox_after(owner_id, &board_core::Cursor::start(store.store_id()), 500)
        .await?;
    let started: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            board_core::InboxEventBody::DeliveryMaybeStarted {
                channel: id,
                batch: key,
                attempt,
                message_ids,
            } => Some((id, key, *attempt, message_ids)),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        [(
            &channel.id,
            &batch.key,
            batch.attempt,
            &batch.payload.message_ids
        )]
    );

    // A retry without a failure keeps it; a delivery clears it.
    let batch = store
        .claim_delivery(Timestamp(50), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("third retry batch missing".into()))?;
    store
        .finish_delivery(&batch, DeliveryOutcome::Delivered, Timestamp(51))
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Ok);
    assert!(stored.last_error.is_none());

    // A failed probe records the reason without changing health.
    let before = store.head().await?;
    let refused = failure(UnauthorizedCaller, "Unauthorized: Refused", 100);
    store
        .delivery_probe_failed(owner_id, &channel.id, refused.clone(), Timestamp(100))
        .await?;
    store
        .delivery_probe_failed(
            owner_id,
            &channel.id,
            failure(UnauthorizedCaller, "Unauthorized: Refused", 110),
            Timestamp(110),
        )
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Ok);
    assert_eq!(stored.last_error, Some(refused));
    assert_eq!(agent_updates(store.as_ref(), &before, owner_id).await?, 1);

    // A successful probe of a healthy channel clears it, with an event.
    let before = store.head().await?;
    store
        .test_delivery_succeeded(owner_id, &channel.id, Timestamp(120))
        .await?;
    assert!(
        channel_for(store.as_ref(), owner_id)
            .await?
            .last_error
            .is_none()
    );
    assert_eq!(agent_updates(store.as_ref(), &before, owner_id).await?, 1);

    // On a degraded channel, a probe failure keeps the probe schedule.
    let degraded_at = degrade_channel(store.as_ref(), &owner, &channel.id, 200).await?;
    let degraded = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(degraded.state, DeliveryChannelState::Degraded);
    store
        .delivery_probe_failed(
            owner_id,
            &channel.id,
            failure(UnauthorizedCaller, "Unauthorized: Refused", degraded_at),
            Timestamp(degraded_at + 5_000),
        )
        .await?;
    let probed = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(probed.state, DeliveryChannelState::Degraded);
    assert_eq!(probed.next_probe_at, degraded.next_probe_at);
    assert!(probed.last_error.is_some());

    // fleet refusing the caller degrades at once, and recovery re-arms the
    // refused notice instead of losing it.
    let refused_owner = context_as(store.as_ref(), "refused-owner", 1).await?;
    let refused_id = refused_owner
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    let escalation = context_as(store.as_ref(), "refused-escalation", 1).await?;
    let escalation_name = agent_name(store.as_ref(), &escalation).await?;
    store
        .update_agent(
            &admin(2),
            refused_id,
            AgentPatch {
                delivery_channels: Some(vec![escalated_channel(Some(escalation_name), "refused")]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let refused_channel = channel_for(store.as_ref(), refused_id).await?;
    let notice = send_ids(store.as_ref(), &at(&refused_owner, 1_000)).await?;
    let batch = store
        .claim_delivery(Timestamp(1_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("refused batch missing".into()))?;
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Dead,
            Some(failure(UnauthorizedCaller, "Unauthorized: Refused", 1_001)),
            Timestamp(1_001),
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), refused_id).await?.state,
        DeliveryChannelState::Degraded,
        "one unauthorized_caller refusal degrades the channel"
    );
    // The escalation agent is told why, not "after 3 failed deliveries".
    let degraded: Vec<_> = read_inbox(store.as_ref(), &escalation)
        .await?
        .into_iter()
        .filter(|message| message.topic == Some(Topic::DeliveryDegraded))
        .collect();
    assert_eq!(degraded.len(), 1);
    let body = degraded[0].body.as_str();
    assert!(
        body.contains("fleet refused boardd as a caller (unauthorized_caller)"),
        "{body}"
    );
    assert!(
        body.contains("board agent test-delivery refused-owner --admin"),
        "{body}"
    );
    assert!(!body.contains("3 failed deliveries"), "{body}");
    store
        .test_delivery_succeeded(refused_id, &refused_channel.id, Timestamp(2_000))
        .await?;
    let quiet = i64::from(refused_channel.registration.quiet_secs()) * 1_000;
    let rearmed = store
        .claim_delivery(Timestamp(2_000 + quiet), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("refused notice was not re-armed".into()))?;
    assert_eq!(rearmed.payload.message_ids, notice);

    // A batch that goes dead after a process that may have started writes
    // `delivery_maybe_started` (with the attempt) and `delivery_failed`
    // together, and `last_error` = `maybe_started`.
    let dead_owner = context_as(store.as_ref(), "maybe-dead-owner", 1).await?;
    let dead_id = dead_owner
        .actor
        .id()
        .ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            dead_id,
            AgentPatch {
                delivery_channels: Some(vec![self::channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    send(store.as_ref(), &at(&dead_owner, 3_000)).await?;
    let batch = store
        .claim_delivery(Timestamp(3_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| crate::StoreError::Internal("dead maybe-started batch missing".into()))?;
    let maybe = board_core::DeliveryFailure::new(
        board_core::DeliveryFailureReason::MaybeStarted,
        Timestamp(3_001),
    );
    store
        .finish_delivery_with_failure(
            &batch,
            DeliveryOutcome::Dead,
            Some(maybe.clone()),
            Timestamp(3_001),
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), dead_id).await?.last_error,
        Some(maybe)
    );
    let events = store
        .inbox_after(dead_id, &board_core::Cursor::start(store.store_id()), 500)
        .await?;
    let of_batch: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.body {
            board_core::InboxEventBody::DeliveryMaybeStarted {
                batch: key,
                attempt,
                message_ids,
                ..
            } if *key == batch.key => Some(("maybe_started", Some(*attempt), message_ids)),
            board_core::InboxEventBody::DeliveryFailed {
                batch: key,
                message_ids,
                ..
            } if *key == batch.key => Some(("failed", None, message_ids)),
            _ => None,
        })
        .collect();
    assert_eq!(
        of_batch,
        [
            (
                "maybe_started",
                Some(batch.attempt),
                &batch.payload.message_ids
            ),
            ("failed", None, &batch.payload.message_ids)
        ]
    );

    // An unknown channel is not found.
    assert!(matches!(
        store
            .delivery_probe_failed(
                owner_id,
                "chn_missing",
                failure(ExitStatus, "x", 1),
                Timestamp(1)
            )
            .await,
        Err(crate::StoreError::NotFound { .. })
    ));
    Ok(())
}

/// Notices that wait on a degraded channel through a long
/// outage (past every retention window) stay pending, and drain in one batch
/// once a probe recovers the channel. Only notices already read are
/// cancelled, as before.
pub async fn delivery_recovery_drain_contract(store: Arc<dyn Store>) -> CaseResult {
    const DAY_MS: i64 = 86_400_000;
    let owner = context_as(store.as_ref(), "drain-owner", 1).await?;
    let owner_id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let channel = channel_for(store.as_ref(), owner_id).await?;
    let degraded_at = degrade_channel(store.as_ref(), &owner, &channel.id, 10).await?;
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.state,
        DeliveryChannelState::Degraded
    );

    // Notices sent while degraded: two stay unread, one is read.
    let mut waiting = send_ids(store.as_ref(), &at(&owner, degraded_at + 1)).await?;
    waiting.extend(send_ids(store.as_ref(), &at(&owner, degraded_at + 2)).await?);
    let read = send_ids(store.as_ref(), &at(&owner, degraded_at + 3)).await?;
    store
        .mark_read(&at(&owner, degraded_at + 4), Some(read.clone()))
        .await?;
    let counts = store.delivery_counts().await?;
    assert_eq!(counts.get("pending"), Some(&2));
    assert_eq!(
        counts.get("cancelled"),
        Some(&1),
        "the read notice is cancelled"
    );

    // Eight days of maintenance: past the dead (7 d) and delivered (1 d) retention.
    let later = degraded_at + 8 * DAY_MS;
    store.maintain_deliveries(Timestamp(later)).await?;
    assert!(
        store
            .claim_delivery(Timestamp(later), &crate::ChannelExclusion::new())
            .await?
            .is_none(),
        "a degraded channel gets probes, not batches"
    );
    let counts = store.delivery_counts().await?;
    assert_eq!(
        counts.get("pending"),
        Some(&2),
        "unread notices stay pending"
    );

    // Recovery drains them.
    store
        .test_delivery_succeeded(owner_id, &channel.id, Timestamp(later + 1))
        .await?;
    let quiet = i64::from(channel.registration.quiet_secs()) * 1_000;
    let batch = store
        .claim_delivery(
            Timestamp(later + 1 + quiet),
            &crate::ChannelExclusion::new(),
        )
        .await?
        .ok_or_else(|| crate::StoreError::Internal("recovered notices did not drain".into()))?;
    for id in &waiting {
        assert!(
            batch.payload.message_ids.contains(id),
            "a waiting notice was dropped"
        );
    }
    for id in &read {
        assert!(!batch.payload.message_ids.contains(id));
    }
    // Each notice once: no duplicate in the batch, and no second batch.
    let unique: std::collections::BTreeSet<_> = batch.payload.message_ids.iter().collect();
    assert_eq!(
        unique.len(),
        batch.payload.message_ids.len(),
        "a notice is in the batch twice"
    );
    assert!(
        store
            .claim_delivery(
                Timestamp(later + 1 + quiet),
                &crate::ChannelExclusion::new()
            )
            .await?
            .is_none(),
        "a second batch was claimed while the first is in flight"
    );
    store
        .finish_delivery(
            &batch,
            DeliveryOutcome::Delivered,
            Timestamp(later + 2 + quiet),
        )
        .await?;
    assert!(
        store
            .claim_delivery(
                Timestamp(later + 3 + quiet),
                &crate::ChannelExclusion::new()
            )
            .await?
            .is_none(),
        "a notice was delivered twice"
    );
    let counts = store.delivery_counts().await?;
    assert_eq!(counts.get("pending"), None, "nothing is left behind");
    assert_eq!(counts.get("retrying"), None, "nothing waits for a retry");
    assert_eq!(counts.get("in_flight"), None, "nothing is in flight");
    assert!(counts.get("delivered").copied().unwrap_or(0) >= 2);
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.state,
        DeliveryChannelState::Ok
    );
    Ok(())
}

/// Finishing a batch records the channel's `last_delivery`:
/// `delivered` for a delivered batch and `failed` for a dead one, including a
/// retry that the failing budget turns into a dead batch. A retry or a wait
/// keeps it. It is bookkeeping: it alone writes no `agent_updated` event.
/// Each finish gets the next completion order over the agent's channels, and
/// the summary's `last` is chosen by that order, not by the clock.
pub async fn delivery_last_delivery_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{DeliveryResult, LastDelivery};
    let owner = context_as(store.as_ref(), "last-delivery-owner", 1).await?;
    let owner_id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            owner_id,
            AgentPatch {
                delivery_channels: Some(vec![channel()]),
                ..AgentPatch::default()
            },
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.last_delivery,
        None
    );
    let claim = |now: i64| {
        let store = Arc::clone(&store);
        async move {
            store
                .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
                .await?
                .ok_or_else(|| crate::StoreError::Internal(format!("no batch at {now}")))
        }
    };

    // A delivered batch on a healthy channel: recorded, with no event.
    send(store.as_ref(), &at(&owner, 10)).await?;
    let before = store.head().await?;
    store
        .finish_delivery(&claim(10).await?, DeliveryOutcome::Delivered, Timestamp(11))
        .await?;
    let delivered = Some(LastDelivery {
        result: DeliveryResult::Delivered,
        at: Timestamp(11),
        order: 1,
    });
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Ok);
    assert_eq!(stored.last_delivery, delivered);
    assert_eq!(agent_updates(store.as_ref(), &before, owner_id).await?, 0);

    // A retry and a wait keep it.
    send(store.as_ref(), &at(&owner, 20)).await?;
    store
        .finish_delivery(
            &claim(20).await?,
            DeliveryOutcome::Retry {
                next_at: Timestamp(30),
            },
            Timestamp(21),
        )
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(stored.state, DeliveryChannelState::Retrying);
    assert_eq!(stored.last_delivery, delivered);
    store
        .finish_delivery(
            &claim(30).await?,
            DeliveryOutcome::Wait {
                next_at: Timestamp(40),
            },
            Timestamp(31),
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.last_delivery,
        delivered
    );

    // A dead batch records a failure.
    store
        .finish_delivery(&claim(40).await?, DeliveryOutcome::Dead, Timestamp(41))
        .await?;
    let stored = channel_for(store.as_ref(), owner_id).await?;
    assert_eq!(
        stored.last_delivery,
        Some(LastDelivery {
            result: DeliveryResult::Failed,
            at: Timestamp(41),
            order: 2,
        })
    );

    // A delivery records it again; then a retry past the failing budget is a
    // dead batch and records a failure.
    send(store.as_ref(), &at(&owner, 50)).await?;
    store
        .finish_delivery(&claim(50).await?, DeliveryOutcome::Delivered, Timestamp(51))
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.last_delivery,
        Some(LastDelivery {
            result: DeliveryResult::Delivered,
            at: Timestamp(51),
            order: 3,
        })
    );
    send(store.as_ref(), &at(&owner, 60)).await?;
    let late = 61 + crate::BATCH_FAILING_LIMIT_MS;
    store
        .finish_delivery(
            &claim(60).await?,
            DeliveryOutcome::Retry {
                next_at: Timestamp(late + 10),
            },
            Timestamp(late),
        )
        .await?;
    assert_eq!(
        channel_for(store.as_ref(), owner_id).await?.last_delivery,
        Some(LastDelivery {
            result: DeliveryResult::Failed,
            at: Timestamp(late),
            order: 4,
        })
    );

    // The summary's `last` is the newest batch by completion order, not by
    // `at`: an agent with two channels, A and B.
    let pair = context_as(store.as_ref(), "last-delivery-pair", 1).await?;
    let pair_id = pair.actor.id().ok_or(crate::StoreError::Unauthorized)?;
    store
        .update_agent(
            &admin(2),
            pair_id,
            AgentPatch {
                delivery_channels: Some(vec![channel(), escalated_channel(None, "second-relay")]),
                ..AgentPatch::default()
            },
        )
        .await?;
    let channels = store
        .get_agent(&AgentLookup::Id(pair_id))
        .await?
        .delivery_channels;
    let (first_channel, second_channel) = match channels.as_slice() {
        [first, second] => (first.id.clone(), second.id.clone()),
        _ => {
            return Err(crate::StoreError::Internal(
                "two delivery channels expected".into(),
            ));
        }
    };
    // One message gives one batch per channel; finish each with `outcome`
    // at `finished`, A first, then B.
    let round = |now: i64, a: (DeliveryOutcome, i64), b: (DeliveryOutcome, i64)| {
        let store = Arc::clone(&store);
        let pair = at(&pair, now);
        let (first_channel, second_channel) = (first_channel.clone(), second_channel.clone());
        async move {
            send(store.as_ref(), &pair).await?;
            let mut batches = Vec::new();
            for _ in 0..2 {
                batches.push(
                    store
                        .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
                        .await?
                        .ok_or_else(|| {
                            crate::StoreError::Internal(format!("no pair batch at {now}"))
                        })?,
                );
            }
            for (channel, (outcome, finished)) in [(first_channel, a), (second_channel, b)] {
                let batch = batches
                    .iter()
                    .find(|batch| batch.channel.id == channel)
                    .ok_or_else(|| crate::StoreError::Internal("pair batch missing".into()))?;
                store
                    .finish_delivery(batch, outcome, Timestamp(finished))
                    .await?;
            }
            Ok::<_, crate::StoreError>(())
        }
    };
    let summary = || {
        let store = Arc::clone(&store);
        async move {
            let agent = store.get_agent(&AgentLookup::Id(pair_id)).await?;
            Ok::<_, crate::StoreError>(board_core::DeliveryReach::from_channels(
                &agent.delivery_channels,
            ))
        }
    };
    // A clock rollback: A is delivered at 1000, then B is dead at 900. B
    // finished later, so its failure is the newest.
    round(
        100,
        (DeliveryOutcome::Delivered, 1_000),
        (DeliveryOutcome::Dead, 900),
    )
    .await?;
    let reach = summary().await?;
    assert_eq!(
        reach.last,
        Some(LastDelivery {
            result: DeliveryResult::Failed,
            at: Timestamp(900),
            order: 0,
        }),
        "a later finish with an earlier time is the newest"
    );
    // The summary never shows the completion order.
    let json =
        serde_json::to_value(reach).map_err(|e| crate::StoreError::Internal(e.to_string()))?;
    assert_eq!(
        json.pointer("/last"),
        Some(&serde_json::json!({"result": "failed", "at": 900}))
    );
    // Equal times: A is dead at 2000, then B is delivered at 2000. The
    // completion order decides, not the channel order.
    round(
        1_100,
        (DeliveryOutcome::Dead, 2_000),
        (DeliveryOutcome::Delivered, 2_000),
    )
    .await?;
    assert_eq!(
        summary().await?.last,
        Some(LastDelivery {
            result: DeliveryResult::Delivered,
            at: Timestamp(2_000),
            order: 0,
        }),
        "of two finishes at one time, the later one is the newest"
    );
    // The channels keep the order, which goes up over the agent's channels.
    let orders: Vec<Option<u64>> = store
        .get_agent(&AgentLookup::Id(pair_id))
        .await?
        .delivery_channels
        .iter()
        .map(|channel| channel.last_delivery.map(|last| last.order))
        .collect();
    assert_eq!(orders, vec![Some(3), Some(4)]);
    Ok(())
}

/// An excluded channel is skipped by both the claim and the due time, for
/// fresh, retrying and reclaimed rows; leaving it out again brings its batch
/// back unchanged.
pub async fn delivery_exclusion_contract(store: Arc<dyn Store>) -> CaseResult {
    let none = crate::ChannelExclusion::new();
    let mut channels = Vec::new();
    let mut owners = Vec::new();
    for name in ["excluded-owner", "admitted-owner"] {
        let owner = context_as(store.as_ref(), name, 1).await?;
        let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
        store
            .update_agent(
                &admin(2),
                id,
                AgentPatch {
                    delivery_channels: Some(vec![channel()]),
                    ..AgentPatch::default()
                },
            )
            .await?;
        channels.push(channel_for(store.as_ref(), id).await?.id);
        owners.push(owner);
    }
    let a_only: crate::ChannelExclusion = [channels[0].clone()].into();
    let a_ids = send_ids(store.as_ref(), &at(&owners[0], 3)).await?;
    send(store.as_ref(), &at(&owners[1], 4)).await?;

    // With A excluded, the due time is B's, not A's older one.
    assert_eq!(store.next_delivery_due(&a_only).await?, Some(Timestamp(4)));
    // Fresh: A's head is older, but the claim returns B's and leases nothing of A.
    let b = store
        .claim_delivery(Timestamp(10), &a_only)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch of B".into()))?;
    assert_eq!(b.channel.id, channels[1]);
    assert!(
        store
            .claim_delivery(Timestamp(10), &a_only)
            .await?
            .is_none()
    );
    assert!(store.next_delivery_due(&a_only).await?.is_none());
    assert!(store.next_delivery_due(&none).await?.is_some());
    store
        .finish_delivery(&b, DeliveryOutcome::Delivered, Timestamp(11))
        .await?;
    let fresh = store
        .claim_delivery(Timestamp(12), &none)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("A did not come back".into()))?;
    assert_eq!(fresh.channel.id, channels[0]);
    assert_eq!(fresh.attempt, 1, "the excluded claim leased nothing");
    assert_eq!(fresh.payload.message_ids, a_ids);

    // Retrying: the due retry of A is neither claimed nor reported due.
    store
        .finish_delivery(
            &fresh,
            DeliveryOutcome::Retry {
                next_at: Timestamp(20),
            },
            Timestamp(13),
        )
        .await?;
    assert!(
        store
            .claim_delivery(Timestamp(20), &a_only)
            .await?
            .is_none()
    );
    assert!(store.next_delivery_due(&a_only).await?.is_none());
    assert_eq!(store.next_delivery_due(&none).await?, Some(Timestamp(20)));
    let retry = store
        .claim_delivery(Timestamp(20), &none)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no retry of A".into()))?;
    assert_eq!((retry.key.as_str(), retry.attempt), (fresh.key.as_str(), 2));

    // Reclaimed: an expired lease of A stays put while B is admitted.
    store.maintain_deliveries(Timestamp(100_000)).await?;
    send(store.as_ref(), &at(&owners[1], 100_001)).await?;
    let b = store
        .claim_delivery(Timestamp(100_002), &a_only)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no second batch of B".into()))?;
    assert_eq!(b.channel.id, channels[1]);
    assert!(
        store
            .claim_delivery(Timestamp(100_002), &a_only)
            .await?
            .is_none()
    );
    assert!(store.next_delivery_due(&a_only).await?.is_none());
    let reclaimed = store
        .claim_delivery(Timestamp(100_003), &none)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("reclaimed A did not come back".into()))?;
    assert_eq!(reclaimed.key, fresh.key);
    assert_eq!(reclaimed.attempt, 3);
    assert_eq!(reclaimed.payload, fresh.payload);
    Ok(())
}

/// Two excluded channels and an admitted one: each lift brings back only the
/// lifted channel's work, and the admitted channel's pending retry stays due
/// and visible across each lift.
pub async fn delivery_exclusion_lift_contract(store: Arc<dyn Store>) -> CaseResult {
    let mut channels = Vec::new();
    let mut ids = Vec::new();
    for (name, sent) in [("lift-a", 3), ("lift-b", 4), ("lift-c", 5)] {
        let owner = context_as(store.as_ref(), name, 1).await?;
        let id = owner.actor.id().ok_or(crate::StoreError::Unauthorized)?;
        store
            .update_agent(
                &admin(2),
                id,
                AgentPatch {
                    delivery_channels: Some(vec![channel()]),
                    ..AgentPatch::default()
                },
            )
            .await?;
        channels.push(channel_for(store.as_ref(), id).await?.id);
        ids.push(send_ids(store.as_ref(), &at(&owner, sent)).await?);
    }
    let a_and_b: crate::ChannelExclusion = [channels[0].clone(), channels[1].clone()].into();
    let a_only: crate::ChannelExclusion = [channels[0].clone()].into();
    let none = crate::ChannelExclusion::new();

    // A and B excluded: only C is due and claimable.
    assert_eq!(store.next_delivery_due(&a_and_b).await?, Some(Timestamp(5)));
    let c = store
        .claim_delivery(Timestamp(10), &a_and_b)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch of C".into()))?;
    assert_eq!(
        (c.channel.id.as_str(), &c.payload.message_ids),
        (channels[2].as_str(), &ids[2])
    );
    assert!(
        store
            .claim_delivery(Timestamp(10), &a_and_b)
            .await?
            .is_none()
    );
    assert!(store.next_delivery_due(&a_and_b).await?.is_none());
    // C keeps work due across both lifts: a retry after B's head, before B's retry.
    store
        .finish_delivery(
            &c,
            DeliveryOutcome::Retry {
                next_at: Timestamp(40),
            },
            Timestamp(11),
        )
        .await?;
    assert_eq!(
        store.next_delivery_due(&a_and_b).await?,
        Some(Timestamp(40))
    );

    // B lifted: the earliest of B's head and C's retry is due; A stays out.
    assert_eq!(store.next_delivery_due(&a_only).await?, Some(Timestamp(4)));
    let b = store
        .claim_delivery(Timestamp(12), &a_only)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch of B".into()))?;
    assert_eq!(
        (b.channel.id.as_str(), b.attempt),
        (channels[1].as_str(), 1)
    );
    assert_eq!(b.payload.message_ids, ids[1]);
    assert!(
        store
            .claim_delivery(Timestamp(12), &a_only)
            .await?
            .is_none()
    );
    assert_eq!(store.next_delivery_due(&a_only).await?, Some(Timestamp(40)));
    store
        .finish_delivery(
            &b,
            DeliveryOutcome::Retry {
                next_at: Timestamp(50),
            },
            Timestamp(13),
        )
        .await?;
    assert_eq!(store.next_delivery_due(&a_only).await?, Some(Timestamp(40)));
    assert!(
        store
            .claim_delivery(Timestamp(14), &a_only)
            .await?
            .is_none()
    );

    // A lifted: A's untouched batch is due and claimable at once, the retries
    // are not yet claimable, and C's due time is visible again after A's.
    assert_eq!(store.next_delivery_due(&none).await?, Some(Timestamp(3)));
    let a = store
        .claim_delivery(Timestamp(14), &none)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no batch of A".into()))?;
    assert_eq!(
        (a.channel.id.as_str(), a.attempt),
        (channels[0].as_str(), 1)
    );
    assert_eq!(a.payload.message_ids, ids[0]);
    assert!(store.claim_delivery(Timestamp(14), &none).await?.is_none());
    assert_eq!(store.next_delivery_due(&none).await?, Some(Timestamp(40)));
    store
        .finish_delivery(&a, DeliveryOutcome::Delivered, Timestamp(15))
        .await?;
    let c_retry = store
        .claim_delivery(Timestamp(40), &none)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no retry of C".into()))?;
    assert_eq!(
        (
            c_retry.channel.id.as_str(),
            c_retry.key.as_str(),
            c_retry.attempt
        ),
        (channels[2].as_str(), c.key.as_str(), 2)
    );
    assert!(store.claim_delivery(Timestamp(40), &none).await?.is_none());
    assert_eq!(store.next_delivery_due(&none).await?, Some(Timestamp(50)));
    let retry = store
        .claim_delivery(Timestamp(50), &none)
        .await?
        .ok_or_else(|| crate::StoreError::Internal("no retry of B".into()))?;
    assert_eq!((retry.key.as_str(), retry.attempt), (b.key.as_str(), 2));
    Ok(())
}
