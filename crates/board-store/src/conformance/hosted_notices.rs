//! Hosted notice cases: a queued delivery, a duplicate notice and a
//! duplicate rewrite read only the boards that the recipient or the caller
//! holds a grant on when the store reads them.
use super::{
    BoardPatch, CaseResult, CommentBody, CommentKind, MoveTo, SetOwner, StatusCategory,
    board_input, context_as, item_input, status_input,
};
use crate::{
    InboxFilter, MarkDuplicate, SendMessage, Store, StoreError, WriteCtx,
    write_scope::{Target, run},
};
use board_core::{
    ActorRef, AgentId, AgentLookup, AgentPatch, BoardId, BoardRef, BoardSlug,
    DeliveryChannelRegistration, DeliveryContent, Instructions, ItemId, ItemKind, ItemRef, Message,
    MessageBody, MessageRef, MessageSubject, PageRequest, Position, Precondition, Timestamp, Topic,
};
use std::sync::Arc;

fn admin() -> WriteCtx {
    WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(2),
        idempotency: None,
        surface: None,
    }
}

fn id_of(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

async fn board(store: &dyn Store, owner: &WriteCtx, slug: &str) -> CaseResult<BoardId> {
    let new = board_input(slug, None)?;
    Ok(store.create_board(owner, new).await?.value.board.id)
}

async fn grant(store: &dyn Store, board: BoardId, agent: AgentId) -> CaseResult {
    store
        .add_member(&admin(), board, AgentLookup::Id(agent), None)
        .await
        .map(|_| ())
}

async fn task(
    store: &dyn Store,
    owner: &WriteCtx,
    board: BoardId,
    title: &str,
    subscribers: Vec<AgentId>,
) -> CaseResult<ItemId> {
    let mut new = item_input(board, None, title, Position::default(), None, None)?;
    new.subscribers = subscribers;
    Ok(store.create_item(owner, new, None).await?.value.item.id)
}

/// Sets an exec channel with `content` on `reader` and queues one message
/// to it for each new task of `titles`; the message's subject and body name
/// the task's title. Returns the tasks in order.
async fn queue_notices(
    s: &dyn Store,
    owner: &WriteCtx,
    reader: &WriteCtx,
    titles: &[(BoardId, &str)],
    content: DeliveryContent,
) -> CaseResult<Vec<ItemId>> {
    let reader_id = id_of(reader)?;
    set_channel(s, reader_id, content).await?;
    let mut queued = Vec::new();
    for &(board, title) in titles {
        let item = task(s, owner, board, title, vec![]).await?;
        let message = SendMessage {
            recipients: vec![reader_id],
            subject: Some(MessageSubject::parse(&format!("Subject of {title}"))?),
            body: MessageBody::parse(&format!("Excerpt of {title}"))?,
            reference: Some(MessageRef {
                board: Some(board),
                item: Some(item),
                ..MessageRef::default()
            }),
            urgent: false,
        };
        s.send_message(reader, message).await?;
        queued.push(item);
    }
    Ok(queued)
}

/// Sets one exec channel with `content` on `agent`.
async fn set_channel(s: &dyn Store, agent: AgentId, content: DeliveryContent) -> CaseResult {
    let channel = DeliveryChannelRegistration::Exec {
        argv: vec!["/unused/test-relay".to_owned()],
        cwd: None,
        timeout_secs: 30,
        env: vec![],
        content,
        escalate_to: None,
    };
    let patch = AgentPatch {
        delivery_channels: Some(vec![channel]),
        ..AgentPatch::default()
    };
    s.update_agent(&admin(), agent, patch).await.map(|_| ())
}

async fn move_to(s: &dyn Store, item: ItemId, board: BoardId) -> CaseResult {
    let precondition = Precondition::default();
    s.move_item_board(
        &admin(),
        item,
        board,
        None,
        None,
        None,
        precondition,
        u64::MAX,
    )
    .await
    .map(|_| ())
}

async fn claim(s: &dyn Store, now: i64) -> CaseResult<crate::DeliveryBatch> {
    s.claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
        .await?
        .ok_or_else(|| StoreError::Internal("no queued batch".into()))
}

/// Claims the due batches at `at` until one of `agent`'s.
async fn claim_for(s: &dyn Store, agent: AgentId, at: i64) -> CaseResult<crate::DeliveryBatch> {
    for _ in 0..8 {
        let batch = claim(s, at).await?;
        if batch.agent.id == agent {
            return Ok(batch);
        }
    }
    Err(StoreError::Internal("no batch of the agent".into()))
}

type Named = Option<(Option<String>, Option<String>)>;

fn named(item_ref: &str, title: &str) -> (Option<String>, Option<String>) {
    (Some(item_ref.to_owned()), Some(title.to_owned()))
}

/// The item reference and title that `payload` gives each task of
/// `queued`; `None` for a task whose names the payload leaves out.
fn names(payload: &board_core::DeliveryPayload, queued: &[ItemId]) -> Vec<Named> {
    let messages = &payload.messages;
    let names = |item: &ItemId| {
        let message = messages
            .iter()
            .find(|message| message.reference.as_ref().and_then(|r| r.item) == Some(*item))?;
        match (&message.item_ref, &message.item_title) {
            (None, None) => None,
            (item_ref, title) => Some((item_ref.clone(), title.clone())),
        }
    };
    queued.iter().map(names).collect()
}

fn mark() -> MarkDuplicate {
    MarkDuplicate {
        repoint_deps: false,
        message: None,
        precondition: Precondition::default(),
    }
}

/// A queued delivery names an item only while its recipient holds a grant
/// on the item's current board; a duplicate notice names the other task
/// only to a recipient with a grant on its board; a hosted duplicate mark
/// that rewrites a child on an ungranted board fails and changes nothing.
#[doc(hidden)]
pub async fn hosted_notice_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "notice-owner", 1).await?;
    let reader = context_as(s, "notice-reader", 1).await?;
    let solo = id_of(&context_as(s, "notice-solo", 1).await?)?;
    let both_ctx = context_as(s, "notice-both", 1).await?;
    let both = id_of(&both_ctx)?;
    let marker = context_as(s, "notice-marker", 1).await?;
    let (reader_id, marker_id) = (id_of(&reader)?, id_of(&marker)?);
    let mut boards = Vec::new();
    for slug in [
        "hn-revoked",
        "hn-kept",
        "hn-away",
        "hn-src",
        "hn-dst",
        "hn-third",
    ] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [revoked, kept, away, src, dst, third] = boards[..] else {
        return Err(StoreError::Internal("six boards expected".into()));
    };
    for (board, agent) in [
        (revoked, reader_id),
        (kept, reader_id),
        (src, solo),
        (src, both),
        (dst, both),
        (src, marker_id),
        (dst, marker_id),
    ] {
        grant(s, board, agent).await?;
    }

    let titles = [
        (revoked, "Revoked title"),
        (kept, "Moved title"),
        (kept, "Kept title"),
    ];
    let queued = queue_notices(s, &owner, &reader, &titles, DeliveryContent::Notice).await?;

    let source = task(s, &owner, src, "Source task", vec![solo, both]).await?;
    let canonical = task(s, &owner, dst, "Canonical task", vec![]).await?;
    let parent = task(s, &owner, src, "Parent task", vec![]).await?;
    let other = task(s, &owner, dst, "Other task", vec![]).await?;
    let child = task(s, &owner, third, "Third-board child", vec![]).await?;
    s.mark_duplicate(&owner, child, parent, mark()).await?;

    store.set_admin_grants_only(true);
    s.remove_member(&admin(), revoked, AgentLookup::Id(reader_id), false)
        .await?;
    move_to(s, queued[1], away).await?;
    let batch = claim(s, 10).await?;
    let kept_name = Some(named("hn-kept#2", "Kept title"));
    assert_eq!(names(&batch.payload, &queued), [None, None, kept_name]);

    let target = Target::Relation(ItemRef::Id(source), ItemRef::Id(canonical));
    let write = s.mark_duplicate(&owner, source, canonical, mark());
    run(id_of(&owner)?, "mark_duplicate", target, write).await?;
    for (agent, counterpart) in [(solo, false), (both, true)] {
        let filter = InboxFilter {
            topic: Some(Topic::Duplicate),
            ..InboxFilter::default()
        };
        let notices = s.list_inbox(agent, filter, PageRequest::first()).await?;
        assert_eq!(notices.items.len(), 1);
        let notice = &notices.items[0];
        let subject = notice.subject.as_ref().map_or("", |text| text.as_str());
        let text = format!("{subject}\n{}", notice.body.as_str());
        assert!(text.contains("hn-src#1 Source task"), "{text}");
        for hidden in ["hn-dst", "Canonical task", "#1 Canonical"] {
            assert_eq!(text.contains(hidden), counterpart, "{text}");
        }
    }

    first_read_after_revocation(s, &owner, &both_ctx, dst).await?;
    board_notices_after_revocation(s, &owner).await?;
    long_title_duplicates(s, &owner).await?;

    let target = || Target::Relation(ItemRef::Id(parent), ItemRef::Id(other));
    let write = s.mark_duplicate(&marker, parent, other, mark());
    let refused = run(marker_id, "mark_duplicate", target(), write).await;
    assert!(
        matches!(refused, Err(StoreError::NotFound { .. })),
        "{refused:?}"
    );
    let duplicate_of = |item| async move {
        let card = s.get_item(item).await?.value.card;
        CaseResult::Ok(card.duplicate_of.map(|related| related.id))
    };
    assert_eq!(duplicate_of(child).await?, Some(parent));
    assert_eq!(duplicate_of(parent).await?, None);
    grant(s, third, marker_id).await?;
    let write = s.mark_duplicate(&marker, parent, other, mark());
    run(marker_id, "mark_duplicate", target(), write).await?;
    assert_eq!(duplicate_of(child).await?, Some(other));
    Ok(())
}

/// After the grant of `reader` on `dst` ends, the first read of its stored
/// duplicate notice gives the wording that names only its own task, in
/// the inbox list, the hook, a keyed read and the read's replay; the read
/// of an instruction notice of `dst` attaches no instruction text.
async fn first_read_after_revocation(
    s: &dyn Store,
    owner: &WriteCtx,
    reader: &WriteCtx,
    dst: BoardId,
) -> CaseResult {
    let reader_id = id_of(reader)?;
    let patch = BoardPatch {
        instructions: Some(Instructions::parse("Secret dst instructions")?),
        ..BoardPatch::default()
    };
    s.set_admin_grants_only(false);
    s.update_board(owner, dst, patch).await?;
    s.set_admin_grants_only(true);
    s.remove_member(&admin(), dst, AgentLookup::Id(reader_id), false)
        .await?;
    let topic = |topic| InboxFilter {
        topic: Some(topic),
        ..InboxFilter::default()
    };
    let listed = s
        .list_inbox(reader_id, topic(Topic::Duplicate), PageRequest::first())
        .await?
        .items;
    let hook = s.inbox_hook(reader_id, "hn-hook", 20).await?.messages;
    let ids = listed.iter().map(|message| message.id).collect::<Vec<_>>();
    let mut keyed = reader.clone();
    keyed.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse("hn-first-read")?,
        method: "read_messages".to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([7; 32]),
    });
    let read = || {
        let write = s.read_messages(&keyed, ids.clone());
        run(reader_id, "read_messages", Target::Global, write)
    };
    let first = read().await?.value;
    let again = read().await?;
    assert!(again.replayed);
    let duplicates = |messages: &[Message]| {
        messages
            .iter()
            .filter(|message| message.topic == Some(Topic::Duplicate))
            .map(|message| message.body.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let own = "hn-src#1 Source task was marked as a duplicate.".to_owned();
    for (surface, bodies) in [
        ("list", duplicates(&listed)),
        ("hook", duplicates(&hook)),
        ("read", duplicates(&first)),
        ("replay", duplicates(&again.value)),
    ] {
        assert!(bodies.len() == 1 && bodies[0] == own, "{surface}");
    }
    let changed = s
        .list_inbox(
            reader_id,
            topic(Topic::InstructionsChanged),
            PageRequest::first(),
        )
        .await?
        .items;
    let ids = changed.iter().map(|message| message.id).collect::<Vec<_>>();
    assert!(!ids.is_empty(), "an instruction notice of the board");
    let write = s.read_messages(reader, ids);
    let read = run(reader_id, "read_messages", Target::Global, write).await?;
    assert!(
        read.value
            .iter()
            .all(|message| message.instructions.is_none())
    );
    Ok(())
}

/// Duplicate notices of tasks with 250-character titles keep the wording
/// that names the recipient's own task in full, for the duplicate's
/// subscriber and for the canonical task's owner, after the grant on the
/// other task's board ends.
async fn long_title_duplicates(s: &dyn Store, owner: &WriteCtx) -> CaseResult {
    s.set_admin_grants_only(false);
    let reader = id_of(&context_as(s, "notice-long", 1).await?)?;
    let own = board(s, owner, "hl-own").await?;
    let other = board(s, owner, "hl-other").await?;
    for board in [own, other] {
        grant(s, board, reader).await?;
    }
    let first = "D".repeat(250);
    let second = "C".repeat(250);
    let duplicate = task(s, owner, own, &first, vec![reader]).await?;
    let canonical = task(s, owner, own, &second, vec![]).await?;
    let assign = SetOwner {
        owner: Some(reader),
        ..SetOwner::default()
    };
    s.set_owner(owner, canonical, assign, Precondition::default())
        .await?;
    let elsewhere = task(s, owner, other, "Other canonical", vec![]).await?;
    let child = task(s, owner, other, "Other duplicate", vec![]).await?;
    s.mark_duplicate(owner, duplicate, elsewhere, mark())
        .await?;
    s.mark_duplicate(owner, child, canonical, mark()).await?;
    s.remove_member(&admin(), other, AgentLookup::Id(reader), false)
        .await?;
    s.set_admin_grants_only(true);
    let filter = InboxFilter {
        topic: Some(Topic::Duplicate),
        ..InboxFilter::default()
    };
    let notices = s.list_inbox(reader, filter, PageRequest::first()).await?;
    let bodies: Vec<_> = notices.items.iter().map(|m| m.body.as_str()).collect();
    for (side, expected) in [
        (
            "duplicate",
            format!("hl-own#1 {first} was marked as a duplicate."),
        ),
        (
            "canonical",
            format!("A task was marked as a duplicate of your hl-own#2 {second}."),
        ),
    ] {
        assert!(
            bodies.contains(&expected.as_str()),
            "{side}: own-task wording"
        );
    }
    Ok(())
}

/// The JSON text of each board notice of `items`, and whether one of them
/// keeps structured answers; `kind` gives an item's kind and whether it
/// has answers.
fn notices<T: serde::Serialize>(
    items: &[T],
    kind: impl Fn(&T) -> (board_core::MessageKind, bool),
) -> CaseResult<(Vec<String>, bool)> {
    let mut texts = Vec::new();
    let mut answers = false;
    for item in items {
        let (kind, answered) = kind(item);
        if kind == board_core::MessageKind::Notification {
            answers |= answered;
            texts.push(
                serde_json::to_string(item)
                    .map_err(|error| StoreError::Internal(error.to_string()))?,
            );
        }
    }
    Ok((texts, answers))
}

/// After its grant on a board ends, the first read of a recipient's stored
/// status, comment and removal notices of that board (the list, the hook, a
/// keyed read and its replay) shows no board, task, comment, status or
/// claim name, no structured answer and no board, task or comment id, and
/// the recipient reads and owns them; the replay of its inbox events
/// projects the message summaries the same way and keeps their order; a
/// direct message reads as sent. After the board is granted
/// again and the released claim moved to an ungranted board, the removal
/// notice gives its headline and no claim.
async fn board_notices_after_revocation(s: &dyn Store, owner: &WriteCtx) -> CaseResult {
    s.set_admin_grants_only(false);
    let reader_ctx = context_as(s, "notice-revoked", 1).await?;
    let reader = id_of(&reader_ctx)?;
    let start = s.inbox_head(reader).await?;
    let secret = board(s, owner, "hn-secret").await?;
    let away = board(s, owner, "hn-elsewhere").await?;
    grant(s, secret, reader).await?;
    let lane = status_input("Secret lane", StatusCategory::Active)?;
    let lane = s
        .create_status(owner, secret, ItemKind::Task, lane, None)
        .await?
        .value
        .id;
    let watched = task(s, owner, secret, "Secret task title", vec![reader]).await?;
    let to = MoveTo {
        status: lane,
        position: Position::default(),
    };
    s.move_item(owner, watched, to, None, Precondition::default())
        .await?;
    let text = format!("Secret comment text, {}notice-revoked", '@');
    let body = CommentBody::parse(&text)?;
    let comment = s
        .add_comment(
            owner,
            watched,
            body,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment
        .id;
    let claimed = task(s, owner, secret, "Secret claim title", vec![]).await?;
    let assign = SetOwner {
        owner: Some(reader),
        ..SetOwner::default()
    };
    s.set_owner(owner, claimed, assign, Precondition::default())
        .await?;
    let direct = SendMessage {
        recipients: vec![reader],
        subject: Some(MessageSubject::parse("Direct subject")?),
        body: MessageBody::parse("Direct body about hn-secret")?,
        reference: None,
        urgent: false,
    };
    s.send_message(owner, direct).await?;
    let asked = task(s, owner, secret, "Secret question task", vec![]).await?;
    let wait = board_core::SetWaiting {
        agent: id_of(owner)?,
        question: board_core::WaitingQuestion::parse("Choose the API")?,
        questions: Some(super::inbox::structured_questions()),
    };
    let wait = s
        .set_waiting(&reader_ctx, asked, wait, Precondition::default())
        .await?
        .value
        .wait_id;
    let answer = board_core::AnswerWait {
        wait,
        answers: super::inbox::structured_answers(),
    };
    s.answer_wait(owner, asked, answer, Precondition::default())
        .await?;
    let before = s
        .list_inbox(reader, InboxFilter::default(), PageRequest::first())
        .await?;
    let answered = before.items.iter().any(|m| m.answers.is_some());
    assert!(answered, "an answered wait notice");
    s.set_admin_grants_only(true);
    s.remove_member(&admin(), secret, AgentLookup::Id(reader), true)
        .await?;

    let listed = s
        .list_inbox(reader, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    let topics: Vec<_> = listed.iter().filter_map(|message| message.topic).collect();
    for topic in [Topic::Status, Topic::Mentioned, Topic::MemberRemoved] {
        assert!(topics.contains(&topic), "{topic:?}: {topics:?}");
    }
    let hook = s.inbox_hook(reader, "hn-revoked-hook", 20).await?.messages;
    let ids = listed.iter().map(|message| message.id).collect::<Vec<_>>();
    let mut keyed = reader_ctx.clone();
    keyed.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse("hn-revoked-read")?,
        method: "read_messages".to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([9; 32]),
    });
    let read = || {
        let write = s.read_messages(&keyed, ids.clone());
        run(reader, "read_messages", Target::Global, write)
    };
    let first = read().await?.value;
    let again = read().await?;
    assert!(again.replayed);
    assert_eq!(first.len(), ids.len());
    assert!(first.iter().all(|message| message.read_at.is_some()));
    assert_eq!(s.unread_count(reader).await?, 0);
    let hidden = [
        "hn-secret".to_owned(),
        "Secret task title".to_owned(),
        "Secret comment text".to_owned(),
        "Secret lane".to_owned(),
        "Secret claim title".to_owned(),
        "Secret question task".to_owned(),
        "REST".to_owned(),
        secret.to_string(),
        watched.to_string(),
        claimed.to_string(),
        comment.to_string(),
    ];
    let events = s.inbox_after(reader, &start, 100).await?;
    let mut summaries = Vec::new();
    let mut last = start.seq;
    for event in &events {
        assert!(event.seq > last, "inbox events keep their order");
        last = event.seq;
        if let board_core::InboxEventBody::MessageReceived { message } = &event.body {
            summaries.push(message.clone());
        }
    }
    assert!(summaries.len() >= ids.len(), "inbox events: messages");
    let message = |m: &Message| (m.kind, m.answers.is_some());
    let summary = |m: &board_core::MessageSummary| (m.kind, m.answers.is_some());
    let surfaces = [
        ("list", notices(&listed, message)?),
        ("hook", notices(&hook, message)?),
        ("read", notices(&first, message)?),
        ("replay", notices(&again.value, message)?),
        ("events", notices(&summaries, summary)?),
    ];
    for (surface, (texts, answers)) in surfaces {
        assert!(!answers, "{surface}: answers");
        for text in texts {
            for (index, name) in hidden.iter().enumerate() {
                assert!(!text.contains(name.as_str()), "{surface}: token {index}");
            }
        }
    }
    let direct = first
        .iter()
        .find(|message| message.kind == board_core::MessageKind::Direct);
    let direct = direct.map(|message| message.body.as_str());
    assert!(
        direct == Some("Direct body about hn-secret"),
        "direct message"
    );

    move_to(s, claimed, away).await?;
    grant(s, secret, reader).await?;
    let removal = InboxFilter {
        topic: Some(Topic::MemberRemoved),
        ..InboxFilter::default()
    };
    let notices = s
        .list_inbox(reader, removal, PageRequest::first())
        .await?
        .items;
    assert_eq!(notices.len(), 1);
    let body = notices[0].body.as_str();
    assert!(
        body.ends_with("removed you from board hn-secret."),
        "removal body: no headline"
    );
    for (index, name) in ["Secret claim title", "hn-elsewhere", "hn-secret#"]
        .into_iter()
        .enumerate()
    {
        assert!(!body.contains(name), "removal body: token {index}");
    }
    Ok(())
}

/// A retried or reclaimed delivery batch names each item from its current
/// board and title while its recipient holds a grant on that board at the
/// claim, and leaves the names out otherwise; the batch keeps its key.
#[doc(hidden)]
pub async fn hosted_delivery_retry_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "retry-owner", 1).await?;
    let reader = context_as(s, "retry-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let mut boards = Vec::new();
    for slug in ["hr-revoked", "hr-kept", "hr-away", "hr-source"] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [revoked, kept, away, source] = boards[..] else {
        return Err(StoreError::Internal("four boards expected".into()));
    };
    for board in [revoked, kept, source] {
        grant(s, board, reader_id).await?;
    }
    let titles = [
        (revoked, "Revoked title"),
        (kept, "Moved title"),
        (kept, "Kept title"),
        (source, "Source title"),
    ];
    let queued = queue_notices(s, &owner, &reader, &titles, DeliveryContent::Notice).await?;
    store.set_admin_grants_only(true);
    let first = claim(s, 10).await?;
    let moved_name = Some(named("hr-kept#1", "Moved title"));
    let kept_name = Some(named("hr-kept#2", "Kept title"));
    let arrived_name = Some(named("hr-kept#3", "Source title"));
    let all = [
        Some(named("hr-revoked#1", "Revoked title")),
        moved_name.clone(),
        kept_name.clone(),
        Some(named("hr-source#1", "Source title")),
    ];
    assert_eq!(names(&first.payload, &queued), all);

    move_to(s, queued[3], kept).await?;
    for board in [revoked, source] {
        s.remove_member(&admin(), board, AgentLookup::Id(reader_id), false)
            .await?;
    }
    s.maintain_deliveries(Timestamp(90_100)).await?;
    let reclaimed = claim(s, 90_100).await?;
    assert_eq!(reclaimed.key, first.key);
    let expected = [None, moved_name, kept_name.clone(), arrived_name.clone()];
    assert_eq!(names(&reclaimed.payload, &queued), expected);
    let text = serde_json::to_string(&reclaimed.payload)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert!(!text.contains("hr-source"), "{text}");

    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(90_120),
    };
    s.finish_delivery(&reclaimed, due, Timestamp(90_110))
        .await?;
    move_to(s, queued[1], away).await?;
    let retried = claim(s, 90_120).await?;
    assert_eq!(retried.key, first.key);
    let expected = [None, None, kept_name.clone(), arrived_name.clone()];
    assert_eq!(names(&retried.payload, &queued), expected);

    // A grant on the item's board that returns gives the names back.
    grant(s, away, reader_id).await?;
    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(90_140),
    };
    s.finish_delivery(&retried, due, Timestamp(90_130)).await?;
    let returned = claim(s, 90_140).await?;
    assert_eq!(returned.key, first.key);
    let moved_back = Some(named("hr-away#1", "Moved title"));
    let expected = [None, moved_back, kept_name, arrived_name];
    assert_eq!(names(&returned.payload, &queued), expected);
    removal_claims_after_regrant(s, &owner).await
}

/// A member-removed notice whose released claim moves to an ungranted
/// board has no hosted summary: after the recipient regains the original
/// board, the frozen retry batch and its outgoing copy name neither the
/// claim nor its board.
async fn removal_claims_after_regrant(s: &dyn Store, owner: &WriteCtx) -> CaseResult {
    s.set_admin_grants_only(false);
    let removed = id_of(&context_as(s, "retry-removed", 1).await?)?;
    let team = board(s, owner, "hr-team").await?;
    let private = board(s, owner, "hr-private").await?;
    grant(s, team, removed).await?;
    let claimed = task(s, owner, team, "Released claim title", vec![]).await?;
    let assign = SetOwner {
        owner: Some(removed),
        ..SetOwner::default()
    };
    s.set_owner(owner, claimed, assign, Precondition::default())
        .await?;
    set_channel(s, removed, DeliveryContent::Summary).await?;
    s.set_admin_grants_only(true);
    s.remove_member(&admin(), team, AgentLookup::Id(removed), true)
        .await?;
    let first = claim_for(s, removed, 90_200).await?;
    let newest = first.payload.messages.last().and_then(|m| m.topic);
    assert_eq!(newest, Some(Topic::MemberRemoved));
    move_to(s, claimed, private).await?;
    grant(s, team, removed).await?;
    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(90_220),
    };
    s.finish_delivery(&first, due, Timestamp(90_210)).await?;
    let retried = claim_for(s, removed, 90_220).await?;
    assert_eq!(retried.key, first.key);
    let content = DeliveryContent::Summary;
    let scoped = s
        .scope_delivery_items(removed, retried.payload.clone(), content)
        .await?;
    for payload in [&retried.payload, &scoped] {
        assert!(payload.summary.is_none());
        let text = rendered(payload)?;
        let hidden = ["Released claim title", "hr-private", &private.to_string()];
        for (index, name) in hidden.into_iter().enumerate() {
            assert!(!text.contains(name), "removal payload: token {index}");
        }
    }
    Ok(())
}

/// The Fleet text and the JSON form of `payload`.
fn rendered(payload: &board_core::DeliveryPayload) -> CaseResult<String> {
    let json =
        serde_json::to_string(payload).map_err(|error| StoreError::Internal(error.to_string()))?;
    Ok(format!(
        "{}\n{json}",
        payload.fleet_prompt(DeliveryContent::Summary)
    ))
}

/// `scope_delivery_items` sets the names and the summary of a payload from
/// the current state on each call: names from the item's current board for
/// a granted board, none for an ungranted board or a deleted item, names
/// and summary again after a grant returns, and no summary for a message
/// whose board has no grant. The Fleet text and the JSON form name no
/// ungranted board, task or text.
#[doc(hidden)]
pub async fn hosted_delivery_scope_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "scope-owner", 1).await?;
    let reader = context_as(s, "scope-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let mut boards = Vec::new();
    for slug in ["hs-first", "hs-second", "hs-closed"] {
        boards.push(board(s, &owner, slug).await?);
    }
    let [first, second, closed] = boards[..] else {
        return Err(StoreError::Internal("three boards expected".into()));
    };
    for board in [first, second] {
        grant(s, board, reader_id).await?;
    }
    let titles = [(first, "Older scoped task"), (first, "Newest scoped task")];
    let summary = DeliveryContent::Summary;
    let queued = queue_notices(s, &owner, &reader, &titles, summary).await?;
    let payload = claim(s, 10).await?.payload;
    let scope = || s.scope_delivery_items(reader_id, payload.clone(), summary);
    let older = Some(named("hs-first#1", "Older scoped task"));
    let newest = Some(named("hs-first#2", "Newest scoped task"));
    let scoped = scope().await?;
    assert_eq!(names(&scoped, &queued), [older.clone(), newest.clone()]);
    let subject = scoped
        .summary
        .as_ref()
        .and_then(|summary| summary.subject.clone());
    assert_eq!(subject.as_deref(), Some("Subject of Newest scoped task"));

    s.remove_member(&admin(), first, AgentLookup::Id(reader_id), false)
        .await?;
    let hidden = scope().await?;
    assert_eq!(names(&hidden, &queued), [None, None]);
    assert!(hidden.summary.is_none());
    let text = rendered(&hidden)?;
    for name in ["hs-first", "scoped task", "Subject of", "Excerpt of"] {
        assert!(!text.contains(name), "{name}: {text}");
    }

    grant(s, first, reader_id).await?;
    let returned = scope().await?;
    assert_eq!(names(&returned, &queued), [older, newest]);
    assert_eq!(returned.summary, scoped.summary);

    move_to(s, queued[1], closed).await?;
    let moved_away = scope().await?;
    assert_eq!(names(&moved_away, &queued)[1], None);
    assert!(moved_away.summary.is_none());
    assert!(!rendered(&moved_away)?.contains("Newest scoped task"));

    move_to(s, queued[0], second).await?;
    s.remove_member(&admin(), first, AgentLookup::Id(reader_id), false)
        .await?;
    let moved = scope().await?;
    let arrived = Some(named("hs-second#1", "Older scoped task"));
    assert_eq!(names(&moved, &queued), [arrived, None]);
    let text = rendered(&moved)?;
    assert!(text.contains("hs-second#1"), "{text}");
    assert!(!text.contains("hs-first"), "{text}");

    let precondition = Precondition::default();
    s.delete_item(&owner, queued[0], false, false, precondition)
        .await?;
    let deleted = scope().await?;
    assert_eq!(names(&deleted, &queued), [None, None]);
    outgoing_references(s, &owner, closed).await
}

/// The outgoing copy of a status notice and a comment notice keeps the
/// task, comment and custom status names only with a grant on the task's
/// current board, and the board only with a grant on it: after a move of
/// the task to an ungranted board, and after the grant on its board ends.
async fn outgoing_references(s: &dyn Store, owner: &WriteCtx, closed: BoardId) -> CaseResult {
    let watcher = id_of(&context_as(s, "scope-watcher", 1).await?)?;
    let private = board(s, owner, "hs-private").await?;
    grant(s, private, watcher).await?;
    let lane = status_input("Secret lane", StatusCategory::Active)?;
    let lane = s
        .create_status(owner, private, ItemKind::Task, lane, None)
        .await?
        .value
        .id;
    let watched = task(s, owner, private, "Watched task", vec![watcher]).await?;
    set_channel(s, watcher, DeliveryContent::Notice).await?;
    let to = MoveTo {
        status: lane,
        position: Position::default(),
    };
    s.move_item(owner, watched, to, None, Precondition::default())
        .await?;
    let body = CommentBody::parse(&format!("Please look, {}scope-watcher", '@'))?;
    let comment = s
        .add_comment(
            owner,
            watched,
            body,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment
        .id;
    let mut payload = claim_for(s, watcher, 20).await?.payload;
    let topics = |payload: &board_core::DeliveryPayload| {
        payload
            .messages
            .iter()
            .filter_map(|m| m.topic)
            .collect::<Vec<_>>()
    };
    if !topics(&payload).contains(&Topic::Mentioned) {
        let next = claim_for(s, watcher, 20).await?.payload;
        payload.messages.extend(next.messages);
    }
    let seen = topics(&payload);
    assert!(
        seen.contains(&Topic::Status) && seen.contains(&Topic::Mentioned),
        "{seen:?}"
    );
    let content = DeliveryContent::Notice;
    let scope = || s.scope_delivery_items(watcher, payload.clone(), content);
    let granted = rendered(&scope().await?)?;
    for shown in [
        watched.to_string(),
        comment.to_string(),
        "Secret lane".to_owned(),
    ] {
        assert!(granted.contains(&shown), "granted copy: a name is missing");
    }
    move_to(s, watched, closed).await?;
    s.remove_member(&admin(), closed, AgentLookup::Id(watcher), false)
        .await?;
    let moved = rendered(&scope().await?)?;
    for hidden in [
        watched.to_string(),
        comment.to_string(),
        "Secret lane".to_owned(),
    ] {
        assert!(!moved.contains(&hidden), "moved copy: a hidden name");
    }
    assert!(moved.contains(&private.to_string()), "moved copy: no board");
    s.remove_member(&admin(), private, AgentLookup::Id(watcher), false)
        .await?;
    let revoked = rendered(&scope().await?)?;
    for hidden in [
        private.to_string(),
        watched.to_string(),
        comment.to_string(),
    ] {
        assert!(!revoked.contains(&hidden), "revoked copy: a hidden name");
    }
    assert!(!revoked.contains("Secret lane"), "revoked copy: a status");
    Ok(())
}

/// `watch_delivery_reads` ends with a grant end of its agent, a disable of
/// its agent, and a move or delete of a watched item, and is open through
/// a move of another item and a grant end of another agent.
#[doc(hidden)]
pub async fn hosted_delivery_watch_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "watch-owner", 1).await?;
    let reader = id_of(&context_as(s, "watch-reader", 1).await?)?;
    let other = id_of(&context_as(s, "watch-other", 1).await?)?;
    let first = board(s, &owner, "hw-first").await?;
    let second = board(s, &owner, "hw-second").await?;
    for (board, agent) in [(first, reader), (second, reader), (first, other)] {
        grant(s, board, agent).await?;
    }
    let mut items = Vec::new();
    for title in ["Watched", "Unwatched", "Deleted"] {
        items.push(task(s, &owner, first, title, vec![]).await?);
    }
    let [watched, unwatched, deleted] = items[..] else {
        return Err(StoreError::Internal("three tasks expected".into()));
    };
    let watch = s.watch_delivery_reads(reader, &[watched]).await?;
    assert!(watch.is_open());
    move_to(s, unwatched, second).await?;
    s.remove_member(&admin(), first, AgentLookup::Id(other), false)
        .await?;
    assert!(watch.is_open());
    move_to(s, watched, second).await?;
    assert!(watch.revoked().await);

    let watch = s.watch_delivery_reads(reader, &[deleted]).await?;
    let precondition = Precondition::default();
    s.delete_item(&owner, deleted, false, false, precondition)
        .await?;
    assert!(watch.revoked().await);

    let watch = s.watch_delivery_reads(reader, &[]).await?;
    s.remove_member(&admin(), second, AgentLookup::Id(reader), false)
        .await?;
    assert!(watch.revoked().await);

    let watch = s.watch_delivery_reads(reader, &[]).await?;
    s.disable_agent(&admin(), reader).await?;
    assert!(watch.revoked().await);
    Ok(())
}

/// The grant-scoped inbox list returns only the messages of a granted
/// board, and the same `NotFound` for a missing board and an ungranted one.
#[doc(hidden)]
pub async fn hosted_inbox_board_filter_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "filter-owner", 1).await?;
    let reader = context_as(s, "filter-reader", 1).await?;
    let reader_id = id_of(&reader)?;
    let granted = board(s, &owner, "hf-granted").await?;
    let ungranted = board(s, &owner, "hf-ungranted").await?;
    for board in [granted, ungranted] {
        grant(s, board, reader_id).await?;
        let message = SendMessage {
            recipients: vec![reader_id],
            subject: None,
            body: MessageBody::parse("filtered notice")?,
            reference: Some(MessageRef {
                board: Some(board),
                ..MessageRef::default()
            }),
            urgent: false,
        };
        s.send_message(&reader, message).await?;
    }
    s.remove_member(&admin(), ungranted, AgentLookup::Id(reader_id), false)
        .await?;
    let list = |board| {
        s.list_inbox_for_member(
            reader_id,
            board,
            InboxFilter::default(),
            PageRequest::first(),
        )
    };
    let page = list(BoardRef::Id(granted)).await?;
    let boards = page
        .items
        .iter()
        .map(|message| message.reference.as_ref().and_then(|r| r.board))
        .collect::<Vec<_>>();
    assert!(
        boards.iter().all(|board| *board == Some(granted)),
        "{boards:?}"
    );
    assert!(
        page.items
            .iter()
            .any(|message| message.body.as_str() == "filtered notice")
    );
    let hidden = list(BoardRef::Id(ungranted)).await.err();
    let missing = list(BoardRef::Slug(BoardSlug::parse("hf-missing")?))
        .await
        .err();
    assert!(
        matches!(hidden, Some(StoreError::NotFound { what: "board" })),
        "{hidden:?}"
    );
    assert_eq!(format!("{hidden:?}"), format!("{missing:?}"));
    Ok(())
}

/// A cross-board duplicate notice in hosted summary mode keeps the names of
/// the recipient's own task and has no summary: after the grant on the
/// counterpart's board ends, the Fleet text and the JSON form of a retried
/// batch and of a naming pass name neither that board nor that task.
#[doc(hidden)]
pub async fn hosted_duplicate_summary_contract(store: Arc<dyn Store>) -> CaseResult {
    let s = store.as_ref();
    let owner = context_as(s, "dup-summary-owner", 1).await?;
    let reader = id_of(&context_as(s, "dup-summary-reader", 1).await?)?;
    let own = board(s, &owner, "hd-own").await?;
    let other = board(s, &owner, "hd-other").await?;
    for board in [own, other] {
        grant(s, board, reader).await?;
    }
    set_channel(s, reader, DeliveryContent::Summary).await?;
    let duplicate = task(s, &owner, own, "Own duplicate task", vec![reader]).await?;
    let canonical = task(s, &owner, other, "Counterpart canonical task", vec![]).await?;
    s.mark_duplicate(&owner, duplicate, canonical, mark())
        .await?;
    store.set_admin_grants_only(true);
    let first = claim(s, 10).await?;
    let newest = first
        .payload
        .messages
        .last()
        .and_then(|message| message.topic);
    assert_eq!(newest, Some(Topic::Duplicate));

    s.remove_member(&admin(), other, AgentLookup::Id(reader), false)
        .await?;
    let due = crate::DeliveryOutcome::Retry {
        next_at: Timestamp(30),
    };
    s.finish_delivery(&first, due, Timestamp(20)).await?;
    let retried = claim(s, 30).await?;
    assert_eq!(retried.key, first.key);
    let content = DeliveryContent::Summary;
    let scoped = s
        .scope_delivery_items(reader, first.payload.clone(), content)
        .await?;
    for payload in [&retried.payload, &scoped] {
        let text = rendered(payload)?;
        assert!(text.contains("hd-own#1 Own duplicate task"), "{text}");
        for hidden in ["hd-other", "Counterpart canonical task"] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
    }
    Ok(())
}
