//! Inbox semantics shared by every backend, including races and private replay.
use super::{
    AgentId, Arc, BoardPatch, CaseResult, ClaimItem, CommentBody, CommentKind, ConflictReason,
    EventBody, MoveTo, PageRequest, Position, Precondition, ReleaseItem, StatusCategory, Store,
    StoreError, Timestamp, WriteCtx, context, context_as, make_board, make_item,
};
use crate::{ActivityQuery, InboxFilter, SendMessage};
use board_core::{
    ActivityKind, ActivityScope, ActorRef, AgentKind, AgentLookup, AgentName, AgentRef, BoardId,
    BoardRef, BoardWatchLevel, Event, InboxEventBody, Instructions, ItemChange, ItemId, ItemPatch,
    ItemRef, Message, MessageBody, MessageRef, MessageSubject, NewAgent, StatusRef,
    SubscriptionLevel, TokenDigest, Topic, WaitAnswer, WaitOption, WaitQuestion, WaitingQuestion,
    input::MarkDuplicate,
};

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}
fn direct(recipient: AgentId) -> CaseResult<SendMessage> {
    Ok(SendMessage {
        recipients: vec![recipient],
        subject: Some(MessageSubject::parse("hello")?),
        body: MessageBody::parse("message **body**")?,
        reference: None,
        urgent: false,
    })
}
async fn topics(store: &dyn Store, ctx: &WriteCtx) -> CaseResult<Vec<Topic>> {
    Ok(store
        .list_inbox(actor_id(ctx)?, InboxFilter::default(), PageRequest::first())
        .await?
        .items
        .into_iter()
        .filter_map(|m| m.topic)
        .collect())
}
async fn unread_topic_count(store: &dyn Store, agent: AgentId, topic: Topic) -> CaseResult<usize> {
    Ok(store
        .list_inbox(
            agent,
            InboxFilter {
                topic: Some(topic),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .len())
}

/// Board notifications follow the store's configured access policy.
pub async fn inbox_board_access_contract(
    store: &dyn Store,
    admin: &WriteCtx,
    board: BoardId,
    other: BoardId,
    recipient: AgentId,
) -> CaseResult {
    use crate::write_scope::{Target, run};
    let actor = actor_id(admin)?;
    let agent = board_core::AgentLookup::Id(recipient);
    let agent_name = store.get_agent(&agent).await?.name;
    let board_ref = board_core::BoardRef::Id(board);
    let admin_target = Target::AdminBoard(board_ref.clone());
    run(
        actor,
        "add_member",
        admin_target.clone(),
        store.add_member(admin, board, agent.clone(), None),
    )
    .await?;
    let item = run(
        actor,
        "create_item",
        Target::Board(board_ref),
        store.create_item(
            admin,
            super::item_input(board, None, "Inbox access", Position::Bottom, None, None)?,
            None,
        ),
    )
    .await?
    .value
    .item;
    let item_target = Target::Item(board_core::ItemRef::Id(item.id), None);
    run(
        actor,
        "add_subscribers",
        item_target.clone(),
        store.add_subscribers(
            admin,
            item.id,
            vec![recipient],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        ),
    )
    .await?;
    let add_comment = |body| {
        run(
            actor,
            "add_comment",
            item_target.clone(),
            store.add_comment(
                admin,
                item.id,
                body,
                CommentKind::Comment,
                None,
                Precondition::default(),
            ),
        )
    };
    let first = add_comment(CommentBody::parse("First comment")?)
        .await?
        .value
        .comment
        .id;
    let removal = run(
        actor,
        "remove_member",
        admin_target,
        store.remove_member(admin, board, agent, false),
    )
    .await?;
    let next = add_comment(CommentBody::parse("Next comment")?)
        .await?
        .value
        .comment
        .id;
    let mention = add_comment(CommentBody::parse(&format!("For @{agent_name}"))?)
        .await?
        .value;
    let inbox = store
        .list_inbox(recipient, InboxFilter::default(), PageRequest::first())
        .await?;
    let got_notice = |topic, id| {
        inbox.items.iter().any(|message| {
            message.topic == Some(topic)
                && message.reference.as_ref().and_then(|r| r.comment) == Some(id)
        })
    };
    assert!(got_notice(Topic::Comment, first));
    assert!(inbox.items.iter().any(|message| {
        message.topic == Some(Topic::MemberRemoved)
            && removal
                .events
                .iter()
                .any(|event| message.reference.as_ref().and_then(|r| r.seq) == Some(event.seq))
    }));
    assert_eq!(
        got_notice(Topic::Comment, next),
        !store.admin_grants_only(),
        "fresh comment notice must follow current board access"
    );
    assert_eq!(
        got_notice(Topic::Mentioned, mention.comment.id),
        !store.admin_grants_only()
    );
    assert_eq!(
        mention.mentions.mention_notices.is_empty(),
        store.admin_grants_only()
    );
    quoted_board_notices(store, admin, board, other, recipient).await?;
    deps_cleared_notices(store, admin, board, other).await
}

async fn bounded<T>(step: impl Future<Output = CaseResult<T>>) -> CaseResult<T> {
    tokio::time::timeout(std::time::Duration::from_secs(12), step)
        .await
        .map_err(|_| StoreError::Internal("conformance step timed out".into()))?
}

async fn deps_cleared_notices(
    store: &dyn Store,
    admin: &WriteCtx,
    board: BoardId,
    other: BoardId,
) -> CaseResult {
    use crate::write_scope::{Target, run};
    let admin_id = actor_id(admin)?;
    let both = actor_id(&context_as(store, "deps-cleared-both", 2).await?)?;
    let one = actor_id(&context_as(store, "deps-cleared-one", 2).await?)?;
    for (agent, boards) in [(both, vec![board, other]), (one, vec![board])] {
        for member in [board, other] {
            let lookup = AgentLookup::Id(agent);
            let target = Target::AdminBoard(BoardRef::Id(member));
            if boards.contains(&member) {
                let add = store.add_member(admin, member, lookup, None);
                bounded(async { run(admin_id, "add_member", target, add).await.map(drop) }).await?;
            } else {
                let remove = store.remove_member(admin, member, lookup, false);
                bounded(async {
                    run(admin_id, "remove_member", target, remove)
                        .await
                        .map(drop)
                })
                .await?;
            }
        }
    }
    let seen = async |agent| {
        bounded(async {
            let page = store
                .list_inbox(agent, InboxFilter::default(), PageRequest::first())
                .await?;
            let listed = page
                .items
                .iter()
                .filter(|message| message.topic == Some(Topic::DepsCleared))
                .count() as u64;
            let counts = store.inbox_counts(agent).await?;
            let counted = counts.by_topic.get("deps_cleared").copied().unwrap_or(0);
            Ok((listed, counted, counts.unread))
        })
        .await
    };
    // Each row adds this many deps_cleared notices for the recipient with
    // both boards and for the recipient with one board.
    let partial = u64::from(!store.admin_grants_only());
    let marks = std::cell::Cell::new((seen(both).await?, seen(one).await?));
    let mark = async || -> CaseResult {
        marks.set((seen(both).await?, seen(one).await?));
        Ok(())
    };
    let expect = async |row: &str, for_both: u64, for_one: u64| -> CaseResult {
        let latest = (seen(both).await?, seen(one).await?);
        let then = marks.get();
        for (name, old, new, added) in [
            ("both boards", then.0, latest.0, for_both),
            ("one board", then.1, latest.1, for_one),
        ] {
            assert_eq!(new.0 - old.0, added, "{row}: {name}: listed notices");
            assert_eq!(new.1 - old.1, added, "{row}: {name}: counted notices");
            assert_eq!(new.2 - old.2, added, "{row}: {name}: unread total");
        }
        marks.set(latest);
        Ok(())
    };
    let create = async |board, title: &str, blockers: &[ItemId]| {
        let mut input = super::item_input(board, None, title, Position::Bottom, None, None)?;
        if !blockers.is_empty() {
            input.subscribers = vec![both, one];
        }
        for blocker in blockers {
            input.dependencies.push(super::task_id(*blocker)?);
        }
        let target = Target::Board(BoardRef::Id(board));
        let created = run(
            admin_id,
            "create_item",
            target,
            store.create_item(admin, input, None),
        );
        bounded(async { Ok(created.await?.value.item.id) }).await
    };
    let done_status = async |board| {
        let statuses = store.get_board(board).await?.value.task_statuses;
        statuses
            .into_iter()
            .find(|status| status.category == StatusCategory::Done && status.role.is_none())
            .map(|status| status.id)
            .ok_or_else(|| StoreError::Internal("fixture needs an ordinary done status".into()))
    };
    let close = async |board, item| {
        let to = MoveTo {
            status: done_status(board).await?,
            position: Position::Bottom,
        };
        let target = Target::Item(ItemRef::Id(item), None);
        let moved = store.move_item(admin, item, to, None, Precondition::default());
        bounded(async { run(admin_id, "move_item", target, moved).await.map(drop) }).await
    };
    let far = create(other, "Remote blocker", &[]).await?;
    let near = create(board, "Local blocker", &[]).await?;
    create(board, "Blocked task", &[far, near]).await?;
    mark().await?;
    close(other, far).await?;
    expect("a second blocker open", 0, 0).await?;
    close(board, near).await?;
    expect("closed blockers", 1, partial).await?;

    // The removed blocker was on the board without a grant.
    let far = create(other, "Removed blocker", &[]).await?;
    let near = create(board, "Closed blocker", &[]).await?;
    close(board, near).await?;
    let task = create(board, "Unlinked task", &[far, near]).await?;
    let patch = ItemPatch {
        remove_dependencies: vec![super::task_id(far)?],
        ..ItemPatch::default()
    };
    mark().await?;
    let target = Target::Item(ItemRef::Id(task), None);
    let unlink = store.update_item(admin, task, patch, Precondition::default());
    bounded(async { run(admin_id, "update_item", target, unlink).await.map(drop) }).await?;
    expect("unlinked blocker", 1, partial).await?;

    // The last open blocker moves from the board without a grant.
    let far = create(other, "Moving blocker", &[]).await?;
    create(board, "Moved task", &[far]).await?;
    mark().await?;
    let status = Some(StatusRef::Id(done_status(board).await?));
    let target = Target::Move(ItemRef::Id(far), BoardRef::Id(board));
    let moved = store.move_item_board(
        admin,
        far,
        board,
        status,
        None,
        None,
        Precondition::default(),
        u64::MAX,
    );
    bounded(async {
        run(admin_id, "move_item_board", target, moved)
            .await
            .map(drop)
    })
    .await?;
    expect("moved blocker", 1, partial).await?;

    // The last open blocker on the board without a grant is deleted.
    let far = create(other, "Deleted blocker", &[]).await?;
    let near = create(board, "Kept blocker", &[]).await?;
    close(board, near).await?;
    create(board, "Orphaned task", &[far, near]).await?;
    mark().await?;
    let target = Target::Item(ItemRef::Id(far), None);
    let delete = store.delete_item(admin, far, false, false, Precondition::default());
    bounded(async { run(admin_id, "delete_item", target, delete).await.map(drop) }).await?;
    expect("deleted blocker", 1, partial).await?;

    // The blocker is the duplicate of a task, and its dependents repoint.
    let far = create(other, "Duplicate blocker", &[]).await?;
    let canonical = create(board, "Canonical task", &[]).await?;
    close(board, canonical).await?;
    create(board, "Repointed task", &[far]).await?;
    mark().await?;
    let target = Target::Relation(ItemRef::Id(far), ItemRef::Id(canonical));
    let command = MarkDuplicate {
        repoint_deps: true,
        message: None,
        precondition: Precondition::default(),
    };
    let marked = store.mark_duplicate(admin, far, canonical, command);
    bounded(async {
        run(admin_id, "mark_duplicate", target, marked)
            .await
            .map(drop)
    })
    .await?;
    expect("repointed blocker", 1, partial).await?;

    // The board that holds the last open blocker is deleted.
    let local = WriteCtx {
        actor: ActorRef::LocalAdminOnBehalfOf {
            agent: admin
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?,
        },
        ..admin.clone()
    };
    let created = store.create_board(&local, super::board_input("deps-dropped", None)?);
    let dropped = bounded(async { Ok(created.await?.value.board.id) }).await?;
    for member in [admin_id, both] {
        let join = store.add_member(&local, dropped, AgentLookup::Id(member), None);
        bounded(async { join.await.map(drop) }).await?;
    }
    let far = create(dropped, "Dropped blocker", &[]).await?;
    create(board, "Orphan of a board", &[far]).await?;
    mark().await?;
    let delete = store.delete_board(&local, dropped);
    bounded(async { delete.await.map(drop) }).await?;
    expect("deleted board", 1, partial).await?;
    Ok(())
}

/// Checks board notice admission with the store's default policy.
pub async fn inbox_board_access_local_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context(store.as_ref(), 1).await?;
    let recipient = context_as(store.as_ref(), "inbox-recipient", 2).await?;
    let local_admin = WriteCtx {
        actor: ActorRef::LocalAdminOnBehalfOf {
            agent: admin
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?,
        },
        ..admin.clone()
    };
    let create_board = async |slug| {
        Ok::<_, StoreError>(
            store
                .create_board(&local_admin, super::board_input(slug, None)?)
                .await?
                .value
                .board
                .id,
        )
    };
    let board = create_board("inbox-board").await?;
    let other = create_board("inbox-other").await?;
    inbox_board_access_contract(store.as_ref(), &admin, board, other, actor_id(&recipient)?).await
}

async fn quoted_board_notices(
    store: &dyn Store,
    admin: &WriteCtx,
    source: BoardId,
    destination: BoardId,
    recipient: AgentId,
) -> CaseResult {
    use crate::write_scope::{Target, run};

    let actor = actor_id(admin)?;
    let precondition = Precondition::default();
    let watcher = WriteCtx {
        actor: ActorRef::LocalAdminOnBehalfOf {
            agent: AgentRef::from(&store.get_agent(&AgentLookup::Id(recipient)).await?),
        },
        ..admin.clone()
    };
    let source_board = store.get_board(source).await?.value;
    let source_slug = source_board.board.slug;
    let done = source_board
        .task_statuses
        .into_iter()
        .find(|status| status.category == StatusCategory::Done && status.role.is_none())
        .ok_or_else(|| StoreError::Internal("fixture needs an ordinary done status".into()))?
        .id;
    let create = async |board, title, owner, subscribers| {
        let mut input = super::item_input(board, None, title, Position::Bottom, None, None)?;
        input.owner = owner;
        input.subscribers = subscribers;
        Ok::<_, StoreError>(
            run(
                actor,
                "create_item",
                Target::Board(BoardRef::Id(board)),
                store.create_item(admin, input, None),
            )
            .await?
            .value
            .item
            .id,
        )
    };
    for (source_grant, destination_grant) in [(true, true), (true, false), (false, true)] {
        for board in [source, destination] {
            run(
                actor,
                "add_member",
                Target::AdminBoard(BoardRef::Id(board)),
                store.add_member(admin, board, AgentLookup::Id(recipient), None),
            )
            .await?;
        }
        let duplicate = create(source, "Duplicate", Some(actor), vec![recipient]).await?;
        let canonical = create(destination, "Canonical", Some(recipient), vec![]).await?;
        let to_move = create(source, "Moving task", None, vec![recipient]).await?;
        for (board, granted) in [(source, source_grant), (destination, destination_grant)] {
            if !granted {
                run(
                    actor,
                    "remove_member",
                    Target::AdminBoard(BoardRef::Id(board)),
                    store.remove_member(admin, board, AgentLookup::Id(recipient), false),
                )
                .await?;
            }
        }
        let mark = || {
            run(
                actor,
                "mark_duplicate",
                Target::Relation(ItemRef::Id(duplicate), ItemRef::Id(canonical)),
                store.mark_duplicate(
                    admin,
                    duplicate,
                    canonical,
                    MarkDuplicate {
                        repoint_deps: false,
                        message: None,
                        precondition,
                    },
                ),
            )
        };
        let first = mark().await?;
        // Moving to another done status keeps the relation. The next mark
        // changes status without adding a relation.
        run(
            actor,
            "move_item",
            Target::Item(ItemRef::Id(duplicate), None),
            store.move_item(
                admin,
                duplicate,
                MoveTo {
                    status: done,
                    position: Position::Bottom,
                },
                None,
                precondition,
            ),
        )
        .await?;
        let repeat = mark().await?;
        assert_ne!(repeat.events.len(), 0);
        let moved = if destination_grant {
            store
                .watch_board(&watcher, destination, BoardWatchLevel::New)
                .await?;
            Some(
                run(
                    actor,
                    "move_item_board",
                    Target::Move(ItemRef::Id(to_move), BoardRef::Id(destination)),
                    store.move_item_board(
                        admin,
                        to_move,
                        destination,
                        None,
                        None,
                        None,
                        precondition,
                        u64::MAX,
                    ),
                )
                .await?,
            )
        } else {
            None
        };
        let inbox = store
            .list_inbox(recipient, InboxFilter::default(), PageRequest::first())
            .await?;
        let refers_to_event = |message: &Message, id, events: &[Arc<Event>]| {
            message.reference.as_ref().is_some_and(|reference| {
                reference.item == Some(id)
                    && events.iter().any(|event| reference.seq == Some(event.seq))
            })
        };
        let has_notice = |topic, id, events: &[Arc<Event>]| {
            inbox
                .items
                .iter()
                .any(|message| message.topic == Some(topic) && refers_to_event(message, id, events))
        };
        let hosted = store.admin_grants_only();
        let expected = !hosted || (source_grant && destination_grant);
        // Each duplicate notice needs a grant on its own task's board only:
        // it leaves out the other task when that board has no grant.
        for (events, mark) in [(&first.events, "first"), (&repeat.events, "repeat")] {
            assert_eq!(
                has_notice(Topic::Duplicate, duplicate, events),
                !hosted || source_grant,
                "{mark} mark on the duplicate board"
            );
            assert_eq!(
                has_notice(Topic::Duplicate, canonical, events),
                !hosted || destination_grant,
                "{mark} mark on the canonical board"
            );
        }
        if let Some(moved) = moved {
            let notices: Vec<_> = inbox
                .items
                .iter()
                .filter(|message| refers_to_event(message, to_move, &moved.events))
                .collect();
            assert_eq!(
                notices.len(),
                1,
                "recipient must get one notice for the move"
            );
            let notice = notices[0];
            let expected_topic = if expected {
                Topic::Board
            } else {
                Topic::ItemCreated
            };
            assert_eq!(notice.topic, Some(expected_topic));
            if !expected {
                assert!(!notice.body.as_str().contains(source_slug.as_str()));
                assert!(
                    notice.subject.as_ref().is_some_and(|subject| {
                        !subject.as_str().contains(source_slug.as_str())
                    })
                );
            }
        }
    }
    Ok(())
}

async fn subscription_levels(
    store: &dyn Store,
    item: ItemId,
) -> CaseResult<Vec<(AgentId, SubscriptionLevel)>> {
    let mut levels = store
        .get_item(item)
        .await?
        .value
        .subscribers
        .into_iter()
        .map(|subscription| (subscription.agent.id, subscription.level))
        .collect::<Vec<_>>();
    levels.sort_unstable();
    Ok(levels)
}

/// Direct fanout is private, keyset paged, idempotent to read, and cursor scoped.
pub async fn inbox_direct_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = context_as(store.as_ref(), "sender", 100).await?;
    let mut b = context_as(store.as_ref(), "recipient", 101).await?;
    let c = context_as(store.as_ref(), "stranger", 102).await?;
    let start = store.inbox_head(actor_id(&b)?).await?;
    let mut command = direct(actor_id(&b)?)?;
    command.reference = Some(MessageRef {
        channel: Some("chn_\0bad".into()),
        ..MessageRef::default()
    });
    assert!(
        matches!(
            store.send_message(&a, command).await,
            Err(StoreError::Invalid(_))
        ),
        "a channel with NUL must be refused"
    );
    let mut command = direct(actor_id(&b)?)?;
    command.reference = Some(MessageRef {
        channel: Some("chn_123".into()),
        ..MessageRef::default()
    });
    let mut recipients = [actor_id(&b)?, actor_id(&c)?];
    recipients.sort_unstable();
    command.recipients = vec![recipients[1], recipients[0], recipients[1]];
    let sent = store.send_message(&a, command).await?;
    assert_eq!(sent.value.ids.len(), 2);
    for (recipient, id) in recipients.into_iter().zip(&sent.value.ids) {
        let inbox = store
            .list_inbox(recipient, InboxFilter::default(), PageRequest::first())
            .await?;
        assert_eq!(inbox.items.len(), 1);
        assert_eq!(
            inbox.items[0].id, *id,
            "message IDs follow distinct recipient order"
        );
        assert_eq!(inbox.items[0].thread, Some(sent.value.thread));
    }
    assert_eq!(store.unread_count(actor_id(&b)?).await?, 1);
    let list = store
        .list_inbox(actor_id(&b)?, InboxFilter::default(), PageRequest::first())
        .await?;
    let id = list.items[0].id;
    assert!(
        list.items[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.channel.as_deref())
            == Some("chn_123"),
        "the valid message channel did not persist"
    );
    assert_eq!(list.items[0].thread, Some(sent.value.thread));
    assert!(store.read_messages(&c, vec![id]).await.is_err());
    let first = store.read_messages(&b, vec![id]).await?;
    assert_eq!(first.value[0].read_at, Some(b.now));
    b.now = Timestamp(200);
    let again = store.read_messages(&b, vec![id]).await?;
    assert_eq!(first.value[0].read_at, again.value[0].read_at);
    assert_eq!(store.unread_count(actor_id(&b)?).await?, 0);
    let events = store.inbox_after(actor_id(&b)?, &start, 500).await?;
    assert_eq!(events.len(), 2);
    assert!(
        events.iter().any(|event| {
            matches!(&event.body, InboxEventBody::MessageReceived { message }
                if message.reference.as_ref().and_then(|reference| reference.channel.as_deref())
                    == Some("chn_123"))
        }),
        "the inbox event did not preserve the valid message channel"
    );
    assert!(
        events
            .iter()
            .all(|e| e.recipient == actor_id(&b).unwrap_or_default())
    );
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    assert!(matches!(
        store.inbox_after(actor_id(&c)?, &list.cursor, 10).await,
        Err(StoreError::SnapshotRequired)
    ));
    let mut filter = InboxFilter {
        unread_only: true,
        ..InboxFilter::default()
    };
    assert_eq!(
        store
            .list_inbox(actor_id(&b)?, filter.clone(), PageRequest::first())
            .await?
            .items,
        []
    );
    filter.unread_only = false;
    filter.sender = Some(actor_id(&a)?);
    assert_eq!(
        store
            .list_inbox(actor_id(&b)?, filter, PageRequest::first())
            .await?
            .items
            .len(),
        1
    );
    for _ in 0..3 {
        store.send_message(&a, direct(actor_id(&b)?)?).await?;
    }
    let mut page = store
        .list_inbox(
            actor_id(&b)?,
            InboxFilter::default(),
            PageRequest::new(Some(2), None)?,
        )
        .await?;
    let mut ids = page.items.iter().map(|m| m.id).collect::<Vec<_>>();
    while let Some(next) = page.next {
        page = store
            .list_inbox(
                actor_id(&b)?,
                InboxFilter::default(),
                PageRequest::new(Some(2), Some(next))?,
            )
            .await?;
        ids.extend(page.items.iter().map(|m| m.id));
    }
    assert_eq!(ids.len(), 4);
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4);
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(300),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.disable_agent(&admin, actor_id(&c)?).await?;
    let before = store.unread_count(actor_id(&b)?).await?;
    let mut fanout = direct(actor_id(&b)?)?;
    fanout.recipients.push(actor_id(&c)?);
    assert!(store.send_message(&a, fanout).await.is_err());
    assert_eq!(store.unread_count(actor_id(&b)?).await?, before);
    store
        .rotate_agent_token(
            &admin,
            actor_id(&b)?,
            board_core::TokenDigest::new([99; 32]),
        )
        .await?;
    assert!(matches!(
        store.send_message(&b, direct(actor_id(&a)?)?).await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store.read_messages(&b, vec![id]).await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store.mark_read(&b, None).await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store
            .set_settings(&b, (&store.get_settings().await?.value).into())
            .await,
        Err(StoreError::Unauthorized)
    ));
    Ok(())
}

/// Thread replies, pages, resolution, and participant notices follow the contract.
pub async fn comment_threads_contract(store: Arc<dyn Store>) -> CaseResult {
    let root_author = context_as(store.as_ref(), "thread-root-author", 100).await?;
    let first_replier = context_as(store.as_ref(), "thread-first-replier", 101).await?;
    let second_replier = context_as(store.as_ref(), "thread-second-replier", 102).await?;
    let prior_mention = context_as(store.as_ref(), "thread-prior-mention", 103).await?;
    let current_mention = context_as(store.as_ref(), "thread-current-mention", 104).await?;
    let root_mention_two = context_as(store.as_ref(), "thread-root-mention-two", 104).await?;
    let reply_mention_two = context_as(store.as_ref(), "thread-reply-mention-two", 104).await?;
    let board = make_board(&store, "comment-threads", 100).await?;
    for member in [
        &root_author,
        &first_replier,
        &second_replier,
        &prior_mention,
        &current_mention,
        &root_mention_two,
        &reply_mention_two,
    ] {
        store.join_board(member, board.board.id).await?;
    }
    let item = make_item(&store, board.board.id, None, "Threaded comments", 105)
        .await?
        .item;
    let root_id = actor_id(&root_author)?;
    let first_id = actor_id(&first_replier)?;
    let second_id = actor_id(&second_replier)?;
    let prior_mention_id = actor_id(&prior_mention)?;
    let current_mention_id = actor_id(&current_mention)?;

    store
        .set_owner(
            &root_author,
            item.id,
            board_core::SetOwner {
                owner: Some(root_id),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .add_subscribers(
            &root_author,
            item.id,
            vec![root_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store.mark_read(&root_author, None).await?;
    store.mark_read(&prior_mention, None).await?;

    let root = store
        .add_comment(
            &root_author,
            item.id,
            CommentBody::parse("Root @thread-prior-mention @thread-root-mention-two")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    assert_eq!(root.reply_to, None);
    assert_eq!(root.resolved_at, None);
    store.mark_read(&prior_mention, None).await?;
    store.mark_read(&root_author, None).await?;

    let outsider = context_as(store.as_ref(), "thread-outsider", 105).await?;
    let before_denials = store.head().await?;
    assert!(matches!(
        store
            .add_comment(
                &outsider,
                item.id,
                CommentBody::parse("denied")?,
                CommentKind::Comment,
                Some(root.id),
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert!(matches!(
        store.resolve_thread(&outsider, root.id, None).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert!(matches!(
        store.reopen_thread(&outsider, root.id).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(106),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    assert!(matches!(
        store.resolve_thread(&admin, root.id, None).await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        store.reopen_thread(&admin, root.id).await,
        Err(StoreError::Unauthorized)
    ));
    assert_eq!(store.head().await?, before_denials);
    store
        .set_subscription_level(
            &prior_mention,
            item.id,
            prior_mention_id,
            SubscriptionLevel::None,
            Precondition::default(),
        )
        .await?;

    let reply_ctx = keyed(first_replier.clone(), "thread-reply", "add_comment", 31)?;
    let first_reply = store
        .add_comment(
            &reply_ctx,
            item.id,
            CommentBody::parse("First reply @thread-current-mention @thread-reply-mention-two")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?;
    assert_eq!(first_reply.value.comment.reply_to, Some(root.id));
    assert!(matches!(
        &first_reply.events[0].body,
        EventBody::CommentAdded { reply_to: Some(id), .. } if *id == root.id
    ));
    let replay = store
        .add_comment(
            &reply_ctx,
            item.id,
            CommentBody::parse("First reply @thread-current-mention @thread-reply-mention-two")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.value.comment.id, first_reply.value.comment.id);
    assert_eq!(replay.events, Vec::new());

    let root_author_messages = store
        .list_inbox(root_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    assert_eq!(
        root_author_messages
            .iter()
            .filter(|message| {
                message.reference.as_ref().is_some_and(|reference| {
                    reference.comment == Some(first_reply.value.comment.id)
                })
            })
            .count(),
        1,
        "an owner and subscriber who is also a thread participant gets one notice"
    );
    let prior_messages = store
        .list_inbox(
            prior_mention_id,
            InboxFilter::default(),
            PageRequest::first(),
        )
        .await?
        .items;
    assert!(prior_messages.iter().any(|message| {
        message.topic == Some(Topic::Comment)
            && message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.comment == Some(first_reply.value.comment.id))
    }));
    let current_messages = store
        .list_inbox(
            current_mention_id,
            InboxFilter::default(),
            PageRequest::first(),
        )
        .await?
        .items;
    assert_eq!(
        current_messages
            .iter()
            .filter(|message| {
                message.reference.as_ref().is_some_and(|reference| {
                    reference.comment == Some(first_reply.value.comment.id)
                })
            })
            .count(),
        1,
        "a mentioned participant gets one notice for the reply"
    );
    assert!(current_messages.iter().any(|message| {
        message.topic == Some(Topic::Mentioned)
            && message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.comment == Some(first_reply.value.comment.id))
    }));

    // Remove owner/all routing so only participant synchronization can notify.
    store
        .set_owner(
            &root_author,
            item.id,
            board_core::SetOwner::default(),
            Precondition::default(),
        )
        .await?;
    for participant in [
        root_id,
        first_id,
        prior_mention_id,
        current_mention_id,
        actor_id(&root_mention_two)?,
        actor_id(&reply_mention_two)?,
    ] {
        store
            .add_subscribers(
                &root_author,
                item.id,
                vec![participant],
                Some(SubscriptionLevel::None),
                Precondition::default(),
            )
            .await?;
    }

    let second_reply = store
        .add_comment(
            &second_replier,
            item.id,
            CommentBody::parse("Second reply")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    assert_eq!(second_reply.reply_to, Some(root.id));
    for (participant, rule) in [
        (root_id, "root author"),
        (first_id, "first reply author"),
        (prior_mention_id, "first root mention"),
        (actor_id(&root_mention_two)?, "second root mention"),
        (current_mention_id, "first reply mention"),
        (actor_id(&reply_mention_two)?, "second reply mention"),
    ] {
        let messages = store
            .list_inbox(participant, InboxFilter::default(), PageRequest::first())
            .await?;
        assert!(
            messages.items.iter().any(|message| {
                message.topic == Some(Topic::Comment)
                    && message
                        .reference
                        .as_ref()
                        .is_some_and(|reference| reference.comment == Some(second_reply.id))
            }),
            "participant rule must notify: {rule}"
        );
    }

    for (actor, comment) in [
        (first_id, first_reply.value.comment.id),
        (second_id, second_reply.id),
    ] {
        let messages = store
            .list_inbox(actor, InboxFilter::default(), PageRequest::first())
            .await?;
        assert!(
            !messages.items.iter().any(|m| m
                .reference
                .as_ref()
                .is_some_and(|r| r.comment == Some(comment))),
            "reply actors receive no self notice"
        );
    }
    assert_eq!(second_reply.author.id, second_id);
    let outsider = context_as(store.as_ref(), "thread-outsider", 120).await?;
    assert!(matches!(
        store
            .list_thread_for_member(root.id, PageRequest::first(), actor_id(&outsider)?)
            .await,
        Err(StoreError::NotFound { what: "comment" })
    ));
    let thread_first = store
        .list_thread_for_member(root.id, PageRequest::new(Some(1), None)?, root_id)
        .await?;
    assert_eq!(thread_first.items.len(), 1);
    assert_eq!(thread_first.items[0].id, first_reply.value.comment.id);
    let next = thread_first
        .next
        .ok_or_else(|| StoreError::Internal("thread page has no next token".into()))?;
    let thread_second = store
        .list_thread(root.id, PageRequest::new(Some(1), Some(next))?)
        .await?;
    assert_eq!(thread_second.items.len(), 1);
    assert_eq!(thread_second.items[0].id, second_reply.id);
    assert!(thread_second.next.is_none());
    let flat = store.list_comments(item.id, PageRequest::first()).await?;
    assert_eq!(
        flat.items
            .iter()
            .map(|comment| comment.id)
            .collect::<Vec<_>>(),
        vec![root.id, first_reply.value.comment.id, second_reply.id],
        "list_comments remains a flat page in creation order"
    );
    assert_eq!(flat.items[0].reply_to, None);
    assert_eq!(flat.items[1].reply_to, Some(root.id));

    let nested = store
        .add_comment(
            &second_replier,
            item.id,
            CommentBody::parse("Nested reply")?,
            CommentKind::Comment,
            Some(first_reply.value.comment.id),
            Precondition::default(),
        )
        .await;
    assert!(
        matches!(nested, Err(StoreError::Invalid(message)) if message.contains(&root.id.to_string()))
    );
    let other_item = make_item(&store, board.board.id, None, "Other item", 106)
        .await?
        .item;
    let cross_item = store
        .add_comment(
            &second_replier,
            other_item.id,
            CommentBody::parse("Cross-item reply")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await;
    assert!(
        matches!(cross_item, Err(StoreError::Invalid(message)) if message.contains(&root.id.to_string()))
    );
    let other_root = store
        .add_comment(
            &root_author,
            item.id,
            CommentBody::parse("Another root")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let other_answer = store
        .add_comment(
            &second_replier,
            item.id,
            CommentBody::parse("Answer in another thread")?,
            CommentKind::Comment,
            Some(other_root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    assert!(matches!(
        store
            .resolve_thread(&root_author, root.id, Some(other_answer.id))
            .await,
        Err(StoreError::Invalid(_))
    ));

    // The thread events carry the root's attachments, live and on replay.
    store
        .add_attachment(
            &root_author,
            super::attachments::attachment_input(
                root.item_id,
                Some(root.id),
                "thread-root-file",
                "root.bin",
                5,
                1_000,
                None,
            )?,
        )
        .await?;
    let notices_before = store.inbox_counts(prior_mention_id).await?;
    let resolve_ctx = keyed(
        first_replier.clone(),
        "thread-resolve",
        "resolve_thread",
        32,
    )?;
    let resolved = store
        .resolve_thread(&resolve_ctx, root.id, Some(first_reply.value.comment.id))
        .await?;
    assert!(matches!(
        &resolved.events[0].body,
        EventBody::ThreadResolved { root: event_root } if event_root.attachments.len() == 1
    ));
    // A replay shows the root's current attachments, as for comment_added.
    store
        .add_attachment(
            &root_author,
            super::attachments::attachment_input(
                root.item_id,
                Some(root.id),
                "thread-root-file-2",
                "root-2.bin",
                5,
                1_000,
                None,
            )?,
        )
        .await?;
    let history = store
        .item_history(root.item_id, PageRequest::first())
        .await?;
    assert!(history.items.iter().any(|event| matches!(
        &event.body,
        EventBody::ThreadResolved { root: event_root } if event_root.attachments.len() == 2
    )));
    assert_eq!(
        resolved.value.root.resolved_by_comment,
        Some(first_reply.value.comment.id)
    );
    assert!(resolved.value.root.resolved_at.is_some());
    assert!(matches!(
        &resolved.events[0].body,
        EventBody::ThreadResolved { root: event_root } if event_root.id == root.id
    ));
    let resolve_replay = store
        .resolve_thread(&resolve_ctx, root.id, Some(first_reply.value.comment.id))
        .await?;
    assert!(resolve_replay.replayed);
    assert_eq!(resolve_replay.events, Vec::new());
    let no_op_resolve = store
        .resolve_thread(
            &keyed(
                root_author.clone(),
                "thread-resolve-again",
                "resolve_thread",
                33,
            )?,
            root.id,
            None,
        )
        .await?;
    assert_eq!(resolved.value.changed, Some(true));
    assert_eq!(resolve_replay.value, resolved.value);
    assert_eq!(no_op_resolve.value.changed, Some(false));
    assert_eq!(
        no_op_resolve.value.root.resolved_by.as_ref().map(|a| a.id),
        Some(first_id)
    );
    assert_eq!(no_op_resolve.events, Vec::new());

    let reopen_ctx = keyed(root_author.clone(), "thread-reopen", "reopen_thread", 34)?;
    let reopened = store.reopen_thread(&reopen_ctx, root.id).await?;
    assert_eq!(reopened.value.root.resolved_at, None);
    assert_eq!(reopened.value.root.resolved_by, None);
    assert_eq!(reopened.value.root.resolved_by_comment, None);
    assert!(matches!(
        &reopened.events[0].body,
        EventBody::ThreadReopened { root: event_root } if event_root.id == root.id
    ));
    let reopen_replay = store.reopen_thread(&reopen_ctx, root.id).await?;
    assert!(reopen_replay.replayed);
    assert_eq!(reopen_replay.events, Vec::new());
    let no_op_reopen = store
        .reopen_thread(
            &keyed(
                root_author.clone(),
                "thread-reopen-again",
                "reopen_thread",
                35,
            )?,
            root.id,
        )
        .await?;
    assert_eq!(reopened.value.changed, Some(true));
    assert_eq!(reopen_replay.value, reopened.value);
    assert_eq!(no_op_reopen.value.changed, Some(false));
    assert_eq!(no_op_reopen.events, Vec::new());

    assert_eq!(
        store.inbox_counts(prior_mention_id).await?,
        notices_before,
        "resolve and reopen send no notices from echoed root mentions"
    );
    let first_reply_messages = store
        .list_inbox(first_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    assert!(first_reply_messages.iter().any(|message| {
        message.topic == Some(Topic::Comment)
            && message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.comment == Some(second_reply.id))
    }));
    let quoted_reply = store
        .add_comment(
            &first_replier,
            item.id,
            CommentBody::parse("> Root @thread-prior-mention @thread-root-mention-two\n\nA reply to the quoted root")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let second_author_notices = store
        .list_inbox(second_id, InboxFilter::default(), PageRequest::first())
        .await?;
    assert!(
        second_author_notices.items.iter().any(|message| {
            message.topic == Some(Topic::Comment)
                && message
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.comment == Some(quoted_reply.id))
        }),
        "second reply author must join the participant set"
    );
    let quoted_notices = store
        .list_inbox(
            prior_mention_id,
            InboxFilter::default(),
            PageRequest::first(),
        )
        .await?;
    assert!(!quoted_notices.items.iter().any(|m| {
        m.topic == Some(Topic::Mentioned)
            && m.reference
                .as_ref()
                .is_some_and(|r| r.comment == Some(quoted_reply.id))
    }));
    // The same quote with CRLF line endings is still a quote, not a fresh mention.
    let crlf_reply = store
        .add_comment(
            &first_replier,
            item.id,
            CommentBody::parse("> Root @thread-prior-mention @thread-root-mention-two\r\n\r\nA reply with CRLF lines")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let crlf_notices = store
        .list_inbox(
            prior_mention_id,
            InboxFilter::default(),
            PageRequest::first(),
        )
        .await?;
    assert!(!crlf_notices.items.iter().any(|m| {
        m.topic == Some(Topic::Mentioned)
            && m.reference
                .as_ref()
                .is_some_and(|r| r.comment == Some(crlf_reply.id))
    }));
    let explicit_reply = store
        .add_comment(
            &first_replier,
            item.id,
            CommentBody::parse(
                "> Root @thread-prior-mention @thread-root-mention-two\n\nPlease check this, @thread-prior-mention",
            )?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let explicit_notices = store
        .list_inbox(
            prior_mention_id,
            InboxFilter::default(),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        explicit_notices
            .items
            .iter()
            .filter(|m| m.topic == Some(Topic::Mentioned)
                && m.reference
                    .as_ref()
                    .is_some_and(|r| r.comment == Some(explicit_reply.id)))
            .count(),
        1
    );
    let mut settings = store.get_settings().await?.value;
    settings.inbox.notify_self = true;
    store.set_settings(&admin, (&settings).into()).await?;
    let self_reply = store
        .add_comment(
            &first_replier,
            item.id,
            CommentBody::parse("self notice")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let messages = store
        .list_inbox(first_id, InboxFilter::default(), PageRequest::first())
        .await?;
    assert_eq!(
        messages
            .items
            .iter()
            .filter(|m| m
                .reference
                .as_ref()
                .is_some_and(|r| r.comment == Some(self_reply.id)))
            .count(),
        1
    );
    settings.inbox.notify_self = false;
    store.set_settings(&admin, (&settings).into()).await?;

    store.leave_board(&second_replier, board.board.id).await?;
    store
        .remove_member(
            &admin,
            board.board.id,
            board_core::AgentLookup::Id(prior_mention_id),
            false,
        )
        .await?;
    let after_departure = store
        .add_comment(
            &first_replier,
            item.id,
            CommentBody::parse("after departure")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    for departed in [second_id, prior_mention_id] {
        let messages = store
            .list_inbox(departed, InboxFilter::default(), PageRequest::first())
            .await?;
        assert!(
            !messages.items.iter().any(|m| m
                .reference
                .as_ref()
                .is_some_and(|r| r.comment == Some(after_departure.id))),
            "departed participants receive no reply notice"
        );
    }
    let target = make_board(&store, "thread-target", 110).await?;
    store
        .resolve_thread(&first_replier, root.id, Some(self_reply.id))
        .await?;
    store
        .move_item_board(
            &admin,
            item.id,
            target.board.id,
            None,
            None,
            None,
            Precondition::default(),
            1_000,
        )
        .await?;
    // Moving subscribers can auto-join them. Exercise the non-member filter
    // after those joins, while retaining a participant on the destination.
    store.leave_board(&first_replier, target.board.id).await?;
    store
        .leave_board(&reply_mention_two, target.board.id)
        .await?;
    store.join_board(&root_author, target.board.id).await?;
    store.join_board(&current_mention, target.board.id).await?;
    let moved_reply = store
        .add_comment(
            &root_author,
            item.id,
            CommentBody::parse("Reply after board move")?,
            CommentKind::Comment,
            Some(root.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    for (participant, expected) in [
        (current_mention_id, true),
        (first_id, false),
        (actor_id(&reply_mention_two)?, false),
    ] {
        let messages = store
            .list_inbox(participant, InboxFilter::default(), PageRequest::first())
            .await?;
        assert_eq!(
            messages.items.iter().any(|message| {
                message.topic == Some(Topic::Comment)
                    && message
                        .reference
                        .as_ref()
                        .is_some_and(|reference| reference.comment == Some(moved_reply.id))
            }),
            expected,
            "moved thread uses membership of the current board"
        );
    }
    let moved = store.list_comments(item.id, PageRequest::first()).await?;
    let moved_root = moved
        .items
        .iter()
        .find(|c| c.id == root.id)
        .ok_or_else(|| StoreError::Internal("missing moved root".into()))?;
    assert_eq!(moved_root.resolved_by_comment, Some(self_reply.id));
    assert!(matches!(
        store.reopen_thread(&first_replier, root.id).await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert_eq!(
        store
            .list_thread(root.id, PageRequest::first())
            .await?
            .items
            .len(),
        8
    );
    // answer_wait creates a root through a separate comment write path.
    let waiting = store
        .set_waiting(
            &root_author,
            other_item.id,
            board_core::SetWaiting {
                agent: first_id,
                question: WaitingQuestion::parse("Choose the API")?,
                questions: Some(structured_questions()),
            },
            Precondition::default(),
        )
        .await?;
    let answer = store
        .answer_wait(
            &first_replier,
            other_item.id,
            board_core::AnswerWait {
                wait: waiting.value.wait_id,
                answers: structured_answers(),
            },
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    assert!(answer.structured.is_some());
    assert_eq!(answer.reply_to, None);
    store
        .add_subscribers(
            &root_author,
            other_item.id,
            vec![first_id],
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    let answer_reply = store
        .add_comment(
            &root_author,
            other_item.id,
            CommentBody::parse("Reply to structured answer")?,
            CommentKind::Comment,
            Some(answer.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let answer_notices = store
        .list_inbox(first_id, InboxFilter::default(), PageRequest::first())
        .await?;
    assert!(
        answer_notices.items.iter().any(|message| {
            message.topic == Some(Topic::Comment)
                && message
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.comment == Some(answer_reply.id))
        }),
        "structured-answer root author must join the participant set"
    );
    let att_root = store
        .add_comment(
            &root_author,
            other_item.id,
            CommentBody::parse("Hydration root")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    super::comment_edits::assert_comment_write_hydration_and_events(
        store.as_ref(),
        &root_author,
        other_item.id,
        att_root.id,
        10_000,
    )
    .await?;
    store
        .delete_item(&root_author, item.id, false, false, Precondition::default())
        .await?;
    assert!(matches!(
        store.list_thread(root.id, PageRequest::first()).await,
        Err(StoreError::NotFound { .. })
    ));
    Ok(())
}

/// Comments, status, ownership, subscribers, joins and revision snapshots are atomic.
pub async fn inbox_notifications_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = context(store.as_ref(), 100).await?;
    let b = context_as(store.as_ref(), "owner", 101).await?;
    let c = context_as(store.as_ref(), "subscriber", 102).await?;
    let board = make_board(&store, "notify", 100).await?;
    let task = make_item(&store, board.board.id, None, "Build API", 103)
        .await?
        .item;
    store
        .update_board(
            &a,
            board.board.id,
            BoardPatch {
                instructions: Some(Instructions::parse("revision one")?),
                ..BoardPatch::default()
            },
        )
        .await?;
    store
        .set_owner(
            &a,
            task.id,
            board_core::SetOwner {
                owner: Some(actor_id(&b)?),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let list = store
        .list_inbox(actor_id(&b)?, InboxFilter::default(), PageRequest::first())
        .await?;
    assert!(
        list.items
            .iter()
            .any(|m| m.topic == Some(Topic::BoardJoined))
    );
    let joined = list
        .items
        .iter()
        .find(|m| m.topic == Some(Topic::BoardJoined))
        .ok_or_else(|| StoreError::Internal("missing join notification".into()))?;
    let joined_id = joined.id;
    store
        .update_board(
            &a,
            board.board.id,
            BoardPatch {
                instructions: Some(Instructions::parse("revision two")?),
                ..BoardPatch::default()
            },
        )
        .await?;
    let read = store.read_messages(&b, vec![joined_id]).await?;
    assert_eq!(read.value[0].instructions.as_deref(), Some("revision one"));
    assert!(
        topics(store.as_ref(), &b)
            .await?
            .contains(&Topic::InstructionsChanged)
    );
    let instruction_messages = store
        .list_inbox(
            actor_id(&b)?,
            InboxFilter {
                topic: Some(Topic::InstructionsChanged),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    let instruction_id = instruction_messages
        .items
        .first()
        .ok_or_else(|| StoreError::Internal("instructions notification missing".into()))?
        .id;
    let instruction_read = store.read_messages(&b, vec![instruction_id]).await?;
    assert_eq!(
        instruction_read.value[0].instructions.as_deref(),
        Some("revision two")
    );
    store
        .add_subscribers(
            &a,
            task.id,
            vec![actor_id(&c)?],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    assert!(
        topics(store.as_ref(), &c)
            .await?
            .contains(&Topic::Subscribe)
    );
    store.mark_read(&b, None).await?;
    store.mark_read(&c, None).await?;
    store
        .add_comment(
            &a,
            task.id,
            CommentBody::parse("Look here")?,
            CommentKind::Comment,
            None,
            board_core::Precondition::default(),
        )
        .await?;
    assert_eq!(store.unread_count(actor_id(&b)?).await?, 1);
    assert_eq!(store.unread_count(actor_id(&c)?).await?, 1);
    assert_eq!(store.unread_count(actor_id(&a)?).await?, 0);
    let status = board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Active)
        .ok_or_else(|| StoreError::Invalid("active status fixture".into()))?;
    store
        .move_item(
            &a,
            task.id,
            MoveTo {
                status: status.id,
                position: Position::Bottom,
            },
            Some(board_core::StatusMessage::parse("ready for review")?),
            Precondition::default(),
        )
        .await?;
    let list = store
        .list_inbox(actor_id(&b)?, InboxFilter::default(), PageRequest::first())
        .await?;
    assert!(list.items.iter().any(|m|m.topic==Some(Topic::Status)&&m.body.as_str().contains("ready for review")));
    let count = store.unread_count(actor_id(&b)?).await?;
    store
        .move_item(
            &a,
            task.id,
            MoveTo {
                status: status.id,
                position: Position::Top,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(store.unread_count(actor_id(&b)?).await?, count);
    store
        .set_owner(
            &a,
            task.id,
            board_core::SetOwner {
                owner: Some(actor_id(&c)?),
                steal: true,
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert!(topics(store.as_ref(), &b).await?.contains(&Topic::Owner));
    assert!(topics(store.as_ref(), &c).await?.contains(&Topic::Owner));
    store.mark_read(&b, None).await?;
    store.mark_read(&c, None).await?;
    let queued = board
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Queued)
        .ok_or_else(|| StoreError::Invalid("queued fixture".into()))?;
    store
        .move_item(
            &a,
            task.id,
            MoveTo {
                status: queued.id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    store.mark_read(&b, None).await?;
    store.mark_read(&c, None).await?;
    store
        .claim_item(
            &a,
            task.id,
            ClaimItem {
                owner: actor_id(&b)?,
                to_status: None,
                steal: true,
                message: Some(board_core::StatusMessage::parse("stealing for review")?),
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(store.unread_count(actor_id(&b)?).await?, 2);
    assert_eq!(store.unread_count(actor_id(&c)?).await?, 2);
    store.mark_read(&b, None).await?;
    store
        .release_item(
            &a,
            task.id,
            ReleaseItem {
                to_status: Some(queued.id),
                message: Some(board_core::StatusMessage::parse("released to queue")?),
                steal: true,
            },
            Precondition::default(),
        )
        .await?;
    let released = store
        .list_inbox(
            actor_id(&b)?,
            InboxFilter {
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(released.items.len(), 2);
    assert!(released.items.iter().any(|m| m.topic == Some(Topic::Owner)));
    assert!(
        released.items.iter().any(
            |m| m.topic == Some(Topic::Status) && m.body.as_str().contains("released to queue")
        )
    );
    let mut settings = store.get_settings().await?.value;
    settings.inbox.notify_self = true;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(200),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let changed_settings = store.set_settings(&admin, (&settings).into()).await?;
    assert!(changed_settings.events.iter().any(|event|matches!(&event.body,EventBody::SettingsChanged{key,value} if key=="inbox.notify_self" && value==&serde_json::Value::Bool(true))));
    assert_eq!(
        store.set_settings(&admin, (&settings).into()).await?.events,
        []
    );
    store
        .add_subscribers(
            &a,
            task.id,
            vec![actor_id(&a)?],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let before = store.unread_count(actor_id(&a)?).await?;
    let self_comment = store
        .add_comment(
            &a,
            task.id,
            CommentBody::parse("self")?,
            CommentKind::Comment,
            None,
            board_core::Precondition::default(),
        )
        .await?;
    assert_eq!(store.unread_count(actor_id(&a)?).await?, before + 1);
    assert!(self_comment.inbox_cursor.is_some());

    // Notification levels select the subscriber recipients for every item
    // topic; the owner keeps receiving the existing owner notifications.
    store.mark_read(&c, None).await?;
    let status_subscriber = context_as(store.as_ref(), "status-subscriber", 103).await?;
    let muted_subscriber = context_as(store.as_ref(), "muted-subscriber", 104).await?;
    let claimant = context_as(store.as_ref(), "level-claimant", 105).await?;
    let level_task = make_item(&store, board.board.id, None, "Subscription levels", 106)
        .await?
        .item;
    let all_id = actor_id(&c)?;
    let status_id = actor_id(&status_subscriber)?;
    let muted_id = actor_id(&muted_subscriber)?;
    store
        .add_subscribers(
            &a,
            level_task.id,
            vec![all_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store
        .add_subscribers(
            &a,
            level_task.id,
            vec![status_id],
            None,
            Precondition::default(),
        )
        .await?;
    store
        .add_subscribers(
            &a,
            level_task.id,
            vec![muted_id],
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        unread_topic_count(store.as_ref(), all_id, Topic::Subscribe).await?,
        1
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), status_id, Topic::Subscribe).await?,
        1
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), muted_id, Topic::Subscribe).await?,
        0
    );
    let mut expected_levels = vec![
        (all_id, SubscriptionLevel::All),
        (status_id, SubscriptionLevel::Status),
        (muted_id, SubscriptionLevel::None),
    ];
    expected_levels.sort_unstable();
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store.mark_read(&c, None).await?;
    store.mark_read(&status_subscriber, None).await?;
    store.mark_read(&muted_subscriber, None).await?;

    store
        .add_comment(
            &a,
            level_task.id,
            CommentBody::parse("progress note")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        unread_topic_count(store.as_ref(), all_id, Topic::Comment).await?,
        1
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), status_id, Topic::Comment).await?,
        0
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), muted_id, Topic::Comment).await?,
        0
    );
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store.mark_read(&c, None).await?;
    let active = board
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Active)
        .ok_or_else(|| StoreError::Invalid("active status fixture".into()))?;
    store
        .move_item(
            &a,
            level_task.id,
            MoveTo {
                status: active.id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    for (agent, expected) in [(all_id, 1), (status_id, 1), (muted_id, 0)] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::Status).await?,
            expected
        );
    }
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store.mark_read(&c, None).await?;
    store.mark_read(&status_subscriber, None).await?;
    store.mark_read(&muted_subscriber, None).await?;

    store
        .set_owner(
            &a,
            level_task.id,
            board_core::SetOwner {
                owner: Some(actor_id(&b)?),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    for (agent, expected) in [(all_id, 1), (status_id, 1), (muted_id, 0)] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::Owner).await?,
            expected
        );
    }
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store.mark_read(&c, None).await?;
    store.mark_read(&status_subscriber, None).await?;
    store.mark_read(&muted_subscriber, None).await?;

    store
        .update_item(
            &a,
            level_task.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse("Edited subscription task")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store.join_board(&claimant, board.board.id).await?;
    store
        .claim_item(
            &claimant,
            level_task.id,
            ClaimItem {
                owner: actor_id(&claimant)?,
                to_status: None,
                steal: true,
                message: None,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    let queued = board
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Queued)
        .ok_or_else(|| StoreError::Invalid("queued status fixture".into()))?;
    store
        .release_item(
            &claimant,
            level_task.id,
            ReleaseItem {
                to_status: Some(queued.id),
                message: None,
                steal: false,
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store
        .set_owner(
            &a,
            level_task.id,
            board_core::SetOwner {
                owner: Some(actor_id(&b)?),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );

    let blocker = make_item(&store, board.board.id, None, "Level blocker", 107)
        .await?
        .item;
    let blocker_id = match blocker.id {
        ItemId::Task(task) => task,
        ItemId::Project(_) => return Err(StoreError::Internal("expected task".into())),
    };
    store
        .update_item(
            &a,
            level_task.id,
            ItemPatch {
                add_dependencies: vec![blocker_id],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let done = board
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or_else(|| StoreError::Invalid("done status fixture".into()))?;
    store
        .move_item(
            &a,
            blocker.id,
            MoveTo {
                status: done.id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    for (agent, expected) in [(all_id, 1), (status_id, 1), (muted_id, 0)] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::DepsCleared).await?,
            expected
        );
    }
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );

    let current = store.get_item(level_task.id).await?.value.card;
    let no_op = store
        .set_subscription_level(
            &a,
            level_task.id,
            all_id,
            SubscriptionLevel::All,
            Precondition::default(),
        )
        .await?;
    assert_eq!(no_op.events, Vec::new());
    assert_eq!(no_op.value.version, current.version);
    assert!(matches!(
        store
            .set_subscription_level(
                &a,
                level_task.id,
                actor_id(&claimant)?,
                SubscriptionLevel::All,
                Precondition::default(),
            )
            .await,
        Err(StoreError::NotFound {
            what: "subscription"
        })
    ));
    store
        .set_subscription_level(
            &a,
            level_task.id,
            all_id,
            SubscriptionLevel::Status,
            Precondition::default(),
        )
        .await?;
    expected_levels = vec![
        (all_id, SubscriptionLevel::Status),
        (status_id, SubscriptionLevel::Status),
        (muted_id, SubscriptionLevel::None),
    ];
    expected_levels.sort_unstable();
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    store
        .add_subscribers(
            &a,
            level_task.id,
            vec![all_id],
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    expected_levels = vec![
        (all_id, SubscriptionLevel::None),
        (status_id, SubscriptionLevel::Status),
        (muted_id, SubscriptionLevel::None),
    ];
    expected_levels.sort_unstable();
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );

    let removed = store
        .remove_subscribers(&a, level_task.id, vec![muted_id], Precondition::default())
        .await?;
    let updated_version = removed.events.iter().find_map(|event| match &event.body {
        EventBody::ItemUpdated { item, .. } => Some(item.version),
        _ => None,
    });
    let subscribers_version = removed.events.iter().find_map(|event| match &event.body {
        EventBody::SubscribersChanged { item, .. } => Some(item.version),
        _ => None,
    });
    assert_eq!(updated_version, subscribers_version);
    assert!(updated_version.is_some());
    expected_levels = vec![
        (all_id, SubscriptionLevel::None),
        (status_id, SubscriptionLevel::Status),
    ];
    expected_levels.sort_unstable();
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    let added = store
        .add_subscribers(
            &a,
            level_task.id,
            vec![muted_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let updated_version = added.events.iter().find_map(|event| match &event.body {
        EventBody::ItemUpdated { item, .. } => Some(item.version),
        _ => None,
    });
    let subscribers_version = added.events.iter().find_map(|event| match &event.body {
        EventBody::SubscribersChanged { item, .. } => Some(item.version),
        _ => None,
    });
    assert_eq!(updated_version, subscribers_version);
    assert!(updated_version.is_some());
    expected_levels.push((muted_id, SubscriptionLevel::All));
    expected_levels.sort_unstable();
    assert_eq!(
        subscription_levels(store.as_ref(), level_task.id).await?,
        expected_levels
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), muted_id, Topic::Subscribe).await?,
        1
    );

    let history = store
        .item_history(level_task.id, PageRequest::first())
        .await?;
    assert!(history.items.iter().any(|event| matches!(&event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::SubscriptionLevel {
                    agent,
                    from: None,
                    to: Some(SubscriptionLevel::Status),
                } if agent.id == status_id
            ))
    )));
    assert!(history.items.iter().any(|event| matches!(&event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::SubscriptionLevel {
                    agent,
                    from: Some(SubscriptionLevel::All),
                    to: Some(SubscriptionLevel::Status),
                } if agent.id == all_id
            ))
    )));
    assert!(history.items.iter().any(|event| matches!(&event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::SubscriptionLevel {
                    agent,
                    from: Some(SubscriptionLevel::None),
                    to: None,
                } if agent.id == muted_id
            ))
    )));
    let activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(level_task.id),
                kinds: vec![ActivityKind::Subscribers],
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?;
    assert!(activity.items.iter().any(|event| matches!(&event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change, ItemChange::SubscriptionLevel { .. }))
    )));
    Ok(())
}

pub(super) async fn human_context(store: &dyn Store, name: &str, now: i64) -> CaseResult<WriteCtx> {
    let name = AgentName::parse(name)?;
    let token_digest = TokenDigest::new({
        let mut bytes = [0; 32];
        for (index, byte) in name.as_str().bytes().enumerate() {
            bytes[index % bytes.len()] ^= byte;
        }
        bytes
    });
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: name.clone(),
                kind: AgentKind::Human,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: None,
            },
            token_digest,
        )
        .await?
        .value;
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: agent.id,
                name: agent.name,
                presence: None,
            },
            token_digest,
        },
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    })
}

/// Waiting changes persist their asker, auto-join humans, clear on the target's
/// comment, and notify the target plus status-level item recipients.
pub async fn waiting_on_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "wait-asker", 100).await?;
    let reasker = context_as(store.as_ref(), "wait-reasker", 101).await?;
    let owner = context_as(store.as_ref(), "wait-owner", 102).await?;
    let all_subscriber = context_as(store.as_ref(), "wait-all", 103).await?;
    let status_subscriber = context_as(store.as_ref(), "wait-status", 104).await?;
    let muted_subscriber = context_as(store.as_ref(), "wait-muted", 105).await?;
    let commenter = context_as(store.as_ref(), "wait-commenter", 106).await?;
    let target = human_context(store.as_ref(), "wait-human", 107).await?;
    let replacement_target = human_context(store.as_ref(), "wait-human-next", 109).await?;
    let target_id = actor_id(&target)?;
    let replacement_target_id = actor_id(&replacement_target)?;
    let asker_id = actor_id(&asker)?;
    let board = make_board(&store, "waiting-on", 100).await?;
    let item = make_item(&store, board.board.id, None, "Waiting task", 108)
        .await?
        .item;
    for member in [&asker, &reasker, &commenter] {
        store.join_board(member, board.board.id).await?;
    }
    store
        .set_owner(
            &asker,
            item.id,
            board_core::SetOwner {
                owner: Some(actor_id(&owner)?),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    for (ctx, level) in [
        (&all_subscriber, SubscriptionLevel::All),
        (&status_subscriber, SubscriptionLevel::Status),
        (&muted_subscriber, SubscriptionLevel::None),
    ] {
        store
            .add_subscribers(
                &asker,
                item.id,
                vec![actor_id(ctx)?],
                Some(level),
                Precondition::default(),
            )
            .await?;
    }
    store
        .add_subscribers(
            &asker,
            item.id,
            vec![actor_id(&commenter)?],
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        subscription_levels(store.as_ref(), item.id)
            .await?
            .iter()
            .find(|(agent, _)| *agent == actor_id(&commenter).unwrap_or_default())
            .map(|(_, level)| *level),
        Some(SubscriptionLevel::Status),
        "new subscriptions default to status"
    );
    for recipient in [
        &asker,
        &reasker,
        &owner,
        &all_subscriber,
        &status_subscriber,
        &muted_subscriber,
        &commenter,
        &target,
    ] {
        store.mark_read(recipient, None).await?;
    }

    let question = WaitingQuestion::parse("Which API shape should I use?")?;
    let first = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: question.clone(),
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    assert!(first.events.iter().any(|event| matches!(
        &event.body,
        EventBody::MemberJoined { agent, auto: true, .. } if agent.id == target_id
    )));
    let waiting_event = first
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
        .ok_or_else(|| StoreError::Internal("missing waiting update".into()))?;
    assert!(matches!(
        &waiting_event.body,
        EventBody::ItemUpdated {
            fields,
            changes: Some(changes),
            item, ..
        } if fields == &["waiting_on"]
            && item.waiting_on.as_ref().is_some_and(|agent| agent.id == target_id)
            && item.waiting_by.as_ref().is_some_and(|agent| agent.id == asker_id)
            && item.waiting_question.as_deref() == Some(question.as_str())
            && changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn { from: None, to: Some(snapshot), comment: None, .. }
                    if snapshot.agent.id == target_id
                        && snapshot.question == question.as_str()
            ))
    ));
    let detail = store.get_item(item.id).await?.value;
    assert_eq!(
        detail.card.waiting_by.as_ref().map(|agent| agent.id),
        Some(actor_id(&asker)?)
    );
    assert_eq!(detail.card.waiting_since, Some(asker.now));
    assert_eq!(
        unread_topic_count(store.as_ref(), actor_id(&target)?, Topic::BoardJoined).await?,
        1
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), actor_id(&target)?, Topic::WaitingOn).await?,
        1
    );
    for agent in [
        actor_id(&owner)?,
        actor_id(&all_subscriber)?,
        actor_id(&status_subscriber)?,
        actor_id(&commenter)?,
    ] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::WaitingOn).await?,
            1
        );
    }
    assert_eq!(
        unread_topic_count(store.as_ref(), actor_id(&asker)?, Topic::WaitingOn).await?,
        0,
        "the acting asker is omitted by default"
    );
    assert_eq!(
        unread_topic_count(
            store.as_ref(),
            actor_id(&muted_subscriber)?,
            Topic::WaitingOn
        )
        .await?,
        0
    );
    let target_notice = store
        .list_inbox(
            actor_id(&target)?,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        target_notice.items[0]
            .subject
            .as_ref()
            .map(MessageSubject::as_str),
        Some("waiting-on#1 Waiting task: Waiting on you (@wait-human)")
    );
    assert_eq!(target_notice.items[0].body.as_str(), question.as_str());
    assert!(first.value.wait_id.is_some());
    assert_eq!(
        target_notice.items[0]
            .reference
            .as_ref()
            .and_then(|notice| notice.wait),
        first.value.wait_id
    );

    store
        .add_subscribers(
            &asker,
            item.id,
            vec![actor_id(&target)?],
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    let next_question = WaitingQuestion::parse("Can you confirm the response shape?")?;
    let reasked = store
        .set_waiting_single(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: replacement_target_id,
                question: next_question.clone(),
                questions: None,
            },
            true,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        reasked.value.waiting_by.as_ref().map(|agent| agent.id),
        Some(actor_id(&asker)?)
    );
    assert_eq!(
        reasked.value.waiting_on.as_ref().map(|agent| agent.id),
        Some(replacement_target_id)
    );
    assert_eq!(
        reasked.value.waiting_question.as_deref(),
        Some(next_question.as_str())
    );
    assert!(reasked.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    from: Some(from), to: Some(to), comment: None, ..
                } if from.question == question.as_str()
                    && to.question == next_question.as_str()
            ))
    )));
    for agent in [
        actor_id(&owner)?,
        actor_id(&all_subscriber)?,
        actor_id(&status_subscriber)?,
        actor_id(&commenter)?,
    ] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::WaitingOn).await?,
            2,
        );
    }
    assert_eq!(
        unread_topic_count(store.as_ref(), target_id, Topic::WaitingOn).await?,
        2,
        "the previous target gets the set and a no-longer-waiting notice"
    );
    let previous_target_notice = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .find(|message| {
            message
                .subject
                .as_ref()
                .is_some_and(|subject| subject.as_str().contains("No longer waiting on you"))
        })
        .ok_or_else(|| StoreError::Internal("previous target notice missing".into()))?;
    assert!(previous_target_notice.body.as_str().contains("@wait-asker"));
    assert!(
        previous_target_notice
            .body
            .as_str()
            .contains("@wait-human-next")
    );
    assert!(
        !previous_target_notice
            .body
            .as_str()
            .contains(question.as_str())
    );
    assert!(
        !previous_target_notice
            .body
            .as_str()
            .contains(next_question.as_str())
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), replacement_target_id, Topic::WaitingOn).await?,
        1,
        "the new waited-on agent gets the re-ask"
    );
    assert_eq!(
        unread_topic_count(
            store.as_ref(),
            actor_id(&muted_subscriber)?,
            Topic::WaitingOn
        )
        .await?,
        0
    );
    let pre = Precondition::default();
    let ask = board_core::SetWaiting {
        agent: target_id,
        question: question.clone(),
        questions: None,
    };
    let first = store
        .set_waiting_single(&asker, item.id, ask.clone(), true, pre)
        .await?;
    store.mark_read(&replacement_target, None).await?;
    let added_second = store
        .set_waiting_with_replace(
            &reasker,
            item.id,
            board_core::SetWaiting {
                agent: replacement_target_id,
                question: next_question.clone(),
                questions: None,
            },
            None,
            Precondition::default(),
        )
        .await?;
    // The single-wait fields show the oldest wait.
    assert_eq!(added_second.value.waits.len(), 2);
    assert_eq!(
        added_second.value.waiting_on.as_ref().map(|agent| agent.id),
        Some(target_id)
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), replacement_target_id, Topic::WaitingOn).await?,
        1,
        "the second waited-on agent gets a waiting_on notice"
    );
    // Untargeted clear while 2 waits are active is refused with AmbiguousWait.
    assert!(matches!(
        store
            .clear_waiting(&asker, item.id, None, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
            count: 2,
            ..
        }))
    ));
    let first_wait_id = first
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("wait_id".into()))?;
    let second_wait_id = added_second
        .value
        .waits
        .iter()
        .find(|w| w.agent.id == replacement_target_id)
        .map(|w| w.wait_id)
        .ok_or_else(|| StoreError::Internal("second wait_id".into()))?;
    // Asker withdraws only its own wait; third-party clear without force is refused.
    let withdrawn = store
        .clear_waiting_with_options(
            &asker,
            item.id,
            crate::ClearWaiting {
                wait: Some(first_wait_id),
                ..Default::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(withdrawn.value.waits.len(), 1);
    assert_eq!(
        withdrawn.value.waiting_on.as_ref().map(|agent| agent.id),
        Some(replacement_target_id)
    );
    let head = store.head().await?;
    let activate = || store.reactivate_wait_single(&asker, item.id, Some(first_wait_id), pre);
    let blocked = [activate().await, store.set_waiting(&asker, item.id, ask.clone(), pre).await]
        .map(|result| matches!(result, Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })) if wait_id == second_wait_id));
    assert_eq!(blocked, [true, true]);
    assert_eq!(store.head().await?, head);
    assert_eq!(store.get_item(item.id).await?.value.card, withdrawn.value);
    assert!(matches!(
        store
            .clear_waiting_with_options(
                &asker,
                item.id,
                crate::ClearWaiting {
                    wait: Some(second_wait_id),
                    ..crate::ClearWaiting::default()
                },
                Precondition::default()
            )
            .await,
        Err(StoreError::Forbidden(
            crate::ForbiddenReason::WaitClearRequiresForce { .. }
        ))
    ));
    store.mark_read(&target, None).await?;
    store.mark_read(&replacement_target, None).await?;
    for recipient in [
        &owner,
        &all_subscriber,
        &status_subscriber,
        &muted_subscriber,
        &commenter,
    ] {
        store.mark_read(recipient, None).await?;
    }

    // Deliberate third-party clear with force: true records forced + reason.
    let cleared = store
        .clear_waiting_with_options(
            &asker,
            item.id,
            crate::ClearWaiting {
                wait: Some(second_wait_id),
                force: true,
                reason: Some("Handled out of band.".into()),
                ..crate::ClearWaiting::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(cleared.value.waiting_on, None);
    assert_eq!(cleared.value.waiting_by, None);
    assert_eq!(cleared.value.waiting_question, None);
    assert_eq!(cleared.value.waiting_since, None);
    assert_eq!(cleared.value.waits.len(), 0);
    assert!(cleared.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    from: Some(from),
                    to: None,
                    comment: None,
                    forced: true,
                    clear_kind: Some(board_core::WaitClearKind::Forced),
                    reason: Some(reason),
                    ..
                } if from.question == next_question.as_str() && reason == "Handled out of band."
            ))
    )));
    for agent in [
        replacement_target_id,
        actor_id(&owner)?,
        actor_id(&all_subscriber)?,
        actor_id(&status_subscriber)?,
        actor_id(&commenter)?,
    ] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::WaitingOn).await?,
            1
        );
    }
    assert_eq!(
        unread_topic_count(
            store.as_ref(),
            actor_id(&muted_subscriber)?,
            Topic::WaitingOn
        )
        .await?,
        0
    );
    let target_clear_notice = store
        .list_inbox(
            replacement_target_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .find(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.item == Some(item.id))
        })
        .ok_or_else(|| StoreError::Internal("explicit clear notice missing".into()))?;
    assert!(
        target_clear_notice
            .body
            .as_str()
            .contains("@wait-asker deliberately cleared the wait for @wait-human-next.")
    );
    assert_eq!(activate().await?.value.wait_id, Some(first_wait_id));
    store
        .clear_waiting(&asker, item.id, Some(first_wait_id), pre)
        .await?;
    store.mark_read(&replacement_target, None).await?;
    for recipient in [
        &owner,
        &all_subscriber,
        &status_subscriber,
        &muted_subscriber,
    ] {
        store.mark_read(recipient, None).await?;
    }
    let before_noop = store.get_item(item.id).await?.value.card;
    let no_op = store
        .clear_waiting(&asker, item.id, None, Precondition::default())
        .await?;
    assert_eq!(no_op.events.len(), 0);
    assert_eq!(no_op.value.version, before_noop.version);

    store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Please review the latest response.")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    for recipient in [
        &target,
        &owner,
        &all_subscriber,
        &status_subscriber,
        &muted_subscriber,
        &commenter,
    ] {
        store.mark_read(recipient, None).await?;
    }
    store
        .add_comment(
            &commenter,
            item.id,
            CommentBody::parse("I added context, but I am not the target.")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store
            .get_item(item.id)
            .await?
            .value
            .card
            .waiting_on
            .as_ref()
            .map(|agent| agent.id),
        Some(actor_id(&target)?)
    );
    let answer = store
        .add_comment(
            &target,
            item.id,
            CommentBody::parse("Here is the answer.")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(store.get_item(item.id).await?.value.card.waiting_on, None);
    let comment_position = answer
        .events
        .iter()
        .position(|event| matches!(&event.body, EventBody::CommentAdded { comment, .. } if comment.id == answer.value.comment.id))
        .ok_or_else(|| StoreError::Internal("missing answer comment event".into()))?;
    assert!(matches!(
        answer.events.get(comment_position + 1).map(|event| &event.body),
        Some(EventBody::ItemUpdated { changes: Some(changes), .. })
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    from: Some(_), to: None, comment: Some(id), ..
                } if *id == answer.value.comment.id
            ))
    ));
    for agent in [
        actor_id(&owner)?,
        actor_id(&all_subscriber)?,
        actor_id(&status_subscriber)?,
        actor_id(&commenter)?,
    ] {
        assert_eq!(
            unread_topic_count(store.as_ref(), agent, Topic::WaitingOn).await?,
            1
        );
    }
    assert_eq!(
        unread_topic_count(
            store.as_ref(),
            actor_id(&muted_subscriber)?,
            Topic::WaitingOn
        )
        .await?,
        0
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), actor_id(&target)?, Topic::WaitingOn).await?,
        0,
        "an answering target is not notified about its own answer"
    );
    let owner_answer_notice = store
        .list_inbox(
            actor_id(&owner)?,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .find(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.item == Some(item.id))
        })
        .ok_or_else(|| StoreError::Internal("answer notice missing".into()))?;
    assert!(
        owner_answer_notice
            .body
            .as_str()
            .contains("@wait-human answered the question for @wait-human by comment.")
    );

    let history = store.item_history(item.id, PageRequest::first()).await?;
    let waiting_changes = history
        .items
        .iter()
        .flat_map(|event| match &event.body {
            EventBody::ItemUpdated {
                changes: Some(changes),
                ..
            } => changes.as_slice(),
            _ => &[],
        })
        .filter_map(|change| match change {
            ItemChange::WaitingOn {
                from, to, comment, ..
            } => Some((from, to, comment)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(waiting_changes.iter().any(|(from, to, comment)| {
        from.is_none()
            && to.as_ref().is_some_and(|snapshot| {
                snapshot.agent.id == target_id && snapshot.question == question.as_str()
            })
            && comment.is_none()
    }));
    assert!(waiting_changes.iter().any(|(from, to, comment)| {
        from.is_none()
            && to.as_ref().is_some_and(|snapshot| {
                snapshot.agent.id == replacement_target_id
                    && snapshot.question == next_question.as_str()
            })
            && comment.is_none()
    }));
    assert!(waiting_changes.iter().any(|(from, to, comment)| {
        from.as_ref()
            .is_some_and(|snapshot| snapshot.question == next_question.as_str())
            && to.is_none()
            && comment.is_none()
    }));
    assert!(waiting_changes.iter().any(|(from, to, comment)| {
        from.is_some() && to.is_none() && comment.is_some_and(|id| id == answer.value.comment.id)
    }));

    let mut input = super::item_input(
        board.board.id,
        None,
        "Waiting project",
        Position::Bottom,
        None,
        None,
    )?;
    input.kind = board_core::ItemKind::Project;
    input.create_missing = false;
    input.creator_level = None;
    let project = store.create_item(&asker, input, None).await?.value.item;
    let at = |ctx: &WriteCtx, time| WriteCtx {
        now: Timestamp(time),
        ..ctx.clone()
    };
    let extra = board_core::SetWaiting {
        agent: replacement_target_id,
        ..ask.clone()
    };
    let w1 = store
        .set_waiting(&at(&asker, 1000), item.id, ask.clone(), pre)
        .await?
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("w1 id".into()))?;
    let head = store.head().await?;
    for expected in [None, Some(w1)] {
        let result = store
            .set_waiting_with_replace(&reasker, item.id, ask.clone(), expected, pre)
            .await;
        assert!(
            matches!(result, Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })) if wait_id == w1)
        );
    }
    assert_eq!(store.head().await?, head);
    let w2_card = store
        .set_waiting_with_replace(&at(&reasker, 1010), item.id, extra.clone(), None, pre)
        .await?
        .value;
    assert_eq!(w2_card.waits.len(), 2);
    assert_eq!(
        w2_card.wait_id,
        Some(w1),
        "oldest wait stays in the single-wait projection"
    );
    let w2 = w2_card.waits[1].wait_id;

    assert!(matches!(
        store
            .set_waiting_with_replace(&asker, item.id, ask.clone(), Some(w2), pre)
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    let replaced = store
        .set_waiting_with_replace(
            &at(&asker, 1020),
            item.id,
            board_core::SetWaiting {
                question: WaitingQuestion::parse("Revised question")?,
                ..ask.clone()
            },
            Some(w1),
            pre,
        )
        .await?
        .value;
    assert_eq!(replaced.waits.len(), 2);
    assert_eq!(replaced.wait_id, Some(w2), "w2 is the oldest");
    let w1_new = replaced.waits[1].wait_id;
    assert_ne!(w1_new, w1);

    let head = store.head().await?;
    let targeted = |wait| crate::CommentOptions {
        clear_wait: Some(wait),
        ..crate::CommentOptions::default()
    };
    for (wait, expected) in [
        (w1, StoreError::Conflict(ConflictReason::WaitCleared)),
        (
            w2,
            StoreError::Forbidden(crate::ForbiddenReason::WaitTargetOnly),
        ),
    ] {
        let result = store
            .add_comment_with_options(
                &target,
                item.id,
                CommentBody::parse("Question reference")?,
                targeted(wait),
            )
            .await;
        assert_eq!(result.err(), Some(expected));
        assert_eq!(store.head().await?, head);
    }
    store
        .add_comment_with_options(
            &replacement_target,
            item.id,
            CommentBody::parse("Clarifying the question")?,
            targeted(w2),
        )
        .await?;
    let after_targeted = store.get_item(item.id).await?.value;
    assert_eq!(after_targeted.active_waits.len(), 1);
    assert_eq!(after_targeted.active_waits[0].wait_id, w1_new);

    store
        .set_waiting(&at(&asker, 900), project.id, ask.clone(), pre)
        .await?;
    let mut query = crate::FindItemsQuery::from_search(crate::ItemSearch {
        waiting_on: Some(target_id),
        ..crate::ItemSearch::default()
    });
    query.sort = board_core::ItemSort::Waiting;
    let ordered = store
        .find_items(query.clone(), PageRequest::new(Some(1), None)?)
        .await?;
    assert_eq!(ordered.items.len(), 1);
    assert_eq!(ordered.items[0].id, project.id);
    let page2 = store
        .find_items(query.clone(), PageRequest::new(Some(1), ordered.next)?)
        .await?;
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].id, item.id);
    let activity = page2.items[0]
        .owner_active_at
        .ok_or_else(|| StoreError::Internal("missing activity".into()))?;
    let page = PageRequest::new(None, None)?;
    query.active_before = Some(activity);
    assert_eq!(
        store.find_items(query.clone(), page.clone()).await?.items,
        []
    );
    query.active_before = Some(Timestamp(activity.0 + 1));
    assert_eq!(store.find_items(query, page).await?.items, page2.items);

    assert!(
        matches!(store.clear_waiting(&owner, item.id, Some(w1_new), pre).await,
        Err(StoreError::Forbidden(crate::ForbiddenReason::WaitClearRequiresForce { wait_id, .. })) if wait_id == w1_new)
    );
    store
        .clear_waiting(&target, item.id, Some(w1_new), pre)
        .await?;
    for actor in [
        ActorRef::LocalAdmin,
        ActorRef::LocalAdminOnBehalfOf {
            agent: owner
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?,
        },
    ] {
        let wait = store
            .set_waiting(&asker, item.id, ask.clone(), pre)
            .await?
            .value
            .wait_id;
        let admin = WriteCtx {
            actor,
            ..owner.clone()
        };
        let head = store.head().await?;
        assert!(
            matches!(store.clear_waiting_with_options(&admin, item.id, crate::ClearWaiting::default(), pre).await,
            Err(StoreError::Forbidden(crate::ForbiddenReason::WaitClearRequiresForce { wait_id, .. })) if Some(wait_id) == wait)
        );
        assert_eq!(store.head().await?, head);
        let cleared = store
            .clear_waiting_with_options(
                &admin,
                item.id,
                crate::ClearWaiting {
                    wait,
                    force: true,
                    reason: Some("  Resolved elsewhere  ".into()),
                    ..Default::default()
                },
                pre,
            )
            .await?;
        assert_eq!(cleared.value.waits, []);
        assert!(cleared.events.iter().any(|event| event.actor == admin.actor.id() && matches!(
            &event.body, EventBody::ItemUpdated { changes: Some(changes), .. }
                if changes.iter().any(|change| matches!(change, ItemChange::WaitingOn {
                    from: Some(from), to: None, forced: true, clear_kind: Some(board_core::WaitClearKind::Forced), reason: Some(reason), ..
                } if from.wait_id == wait && reason == "Resolved elsewhere"))
        )));
        let ended = store
            .get_wait(item.id)
            .await?
            .wait
            .ok_or_else(|| StoreError::Internal("missing wait".into()))?;
        assert_eq!(ended.clear_kind, Some(board_core::WaitClearKind::Forced));
        assert_eq!(ended.reason.as_deref(), Some("Resolved elsewhere"));
        assert!(matches!(
            store.reactivate_wait(&admin, item.id, None, pre).await,
            Err(StoreError::Conflict(ConflictReason::WaitCleared))
        ));
        store.reactivate_wait(&admin, item.id, wait, pre).await?;
        store.clear_waiting(&target, item.id, wait, pre).await?;
    }
    store
        .set_waiting_with_replace(&asker, project.id, extra, None, pre)
        .await?;
    assert!(matches!(
        store.set_waiting(&asker, project.id, ask, pre).await,
        Err(StoreError::Conflict(ConflictReason::AmbiguousWait {
            count: 2,
            ..
        }))
    ));
    Ok(())
}

pub(super) fn structured_questions() -> Vec<WaitQuestion> {
    vec![
        WaitQuestion {
            id: "api-shape".to_owned(),
            header: "API shape".to_owned(),
            question: "Which API should @structured-wait-target use?".to_owned(),
            options: vec![
                WaitOption {
                    label: "REST".to_owned(),
                    description: Some("Keep the current endpoints".to_owned()),
                },
                WaitOption {
                    label: "GraphQL".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            recommended: Some(0),
            context: None,
        },
        WaitQuestion {
            id: "rollout".to_owned(),
            header: "Rollout".to_owned(),
            question: "Which rollout steps are needed?".to_owned(),
            options: vec![
                WaitOption {
                    label: "Canary".to_owned(),
                    description: None,
                },
                WaitOption {
                    label: "Feature flag".to_owned(),
                    description: Some("Enable it gradually".to_owned()),
                },
            ],
            multi_select: true,
            recommended: None,
            context: Some("https://example.test/rollout".to_owned()),
        },
    ]
}

pub(super) fn structured_answers() -> Vec<WaitAnswer> {
    vec![
        WaitAnswer {
            question_id: "api-shape".to_owned(),
            selected: vec![0],
            freeform: Some("The existing clients depend on the current shape.".to_owned()),
        },
        WaitAnswer {
            question_id: "rollout".to_owned(),
            selected: vec![0, 1],
            freeform: None,
        },
    ]
}

fn check_wait_end_kinds(events: &[Arc<Event>], member: AgentId) -> CaseResult {
    use board_core::WaitClearKind::{
        Answered, Cleared, Commented, Duplicate, Forced, Unknown, Withdrawn,
    };
    let (event, end) = events
        .iter()
        .find_map(|event| crate::EndedWait::from_event(event).map(|end| (event.as_ref(), end)))
        .ok_or_else(|| StoreError::Internal("wait event".into()))?;
    let recipient = Some(end.snapshot.agent.id);
    let asker = Some(
        end.snapshot
            .asker
            .as_ref()
            .ok_or(StoreError::Unauthorized)?
            .id,
    );
    let check = |event: &Event, expected| {
        assert_eq!(
            crate::EndedWait::from_event(event).map(|end| end.kind),
            Some(expected),
            "wait end kind"
        );
    };
    for (actor, source, keep_comment, recorded, expected) in [
        (asker, asker, false, None, Withdrawn),
        (recipient, asker, true, None, Commented),
        (recipient, None, true, None, Commented),
        (recipient, asker, false, None, Cleared),
        (None, None, false, None, Unknown),
        (None, asker, true, None, Unknown),
        (Some(member), asker, false, None, Unknown),
        (Some(member), asker, true, None, Unknown),
        (None, asker, true, None, Answered),
        (None, asker, false, None, Forced),
        (None, asker, false, None, Duplicate),
        (recipient, recipient, false, Some(Cleared), Cleared),
        (recipient, asker, false, Some(Cleared), Cleared),
        (None, None, false, Some(Cleared), Unknown),
        (Some(member), asker, false, Some(Cleared), Unknown),
        (asker, asker, false, Some(Cleared), Withdrawn),
    ] {
        let mut sample = event.clone();
        sample.actor = actor;
        let EventBody::ItemUpdated {
            item,
            changes: Some(changes),
            ..
        } = &mut sample.body
        else {
            return Err(StoreError::Internal("wait update".into()));
        };
        let Some(ItemChange::WaitingOn {
            from: Some(snapshot),
            clear_kind,
            answers,
            comment,
            forced,
            ..
        }) = changes.first_mut()
        else {
            return Err(StoreError::Internal("wait change".into()));
        };
        *clear_kind = recorded;
        *forced = expected == Forced;
        if expected != Answered {
            *answers = None;
        }
        if !keep_comment {
            *comment = None;
        }
        if source.is_none() {
            snapshot.asker = None;
        } else if source == recipient {
            snapshot.asker = Some(Box::new(snapshot.agent.clone()));
        }
        if expected == Duplicate {
            let from_status = item.status_id;
            let item = item.clone();
            let changes = Some(std::mem::take(changes));
            sample.body = EventBody::ItemMoved {
                item: item.clone(),
                from_status,
                reason: board_core::MoveReason::MarkedDuplicate,
                changes: changes.clone(),
                message: None,
                cleared_relation: None,
            };
            check(&sample, Duplicate);
            sample.body = EventBody::ItemReleased {
                item,
                from_status,
                changes,
                previous_owner: end.snapshot.agent.clone(),
                reason: Some(board_core::HandOffReason::MarkedDuplicate),
                message: None,
                detail: None,
                cleared_relation: None,
            };
        }
        check(&sample, expected);
    }
    Ok(())
}

pub async fn multi_wait_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::WaitClearKind;
    let board = make_board(&store, "wait-policy", 1).await?.board.id;
    let owner = context(store.as_ref(), 2).await?;
    let asker = context_as(store.as_ref(), "policy-asker", 3).await?;
    let recipient = context_as(store.as_ref(), "policy-recipient", 4).await?;
    for member in [&asker, &recipient] {
        store.join_board(member, board).await?;
    }
    let local = WriteCtx {
        actor: ActorRef::LocalAdmin,
        ..owner.clone()
    };
    let attributed = WriteCtx {
        actor: ActorRef::LocalAdminOnBehalfOf {
            agent: owner
                .actor
                .as_agent()
                .cloned()
                .ok_or(StoreError::Unauthorized)?,
        },
        ..owner.clone()
    };
    let item = make_item(&store, board, None, "Wait policy", 5)
        .await?
        .item
        .id;
    let pre = Precondition::default();
    let request = board_core::SetWaiting {
        agent: actor_id(&recipient)?,
        question: WaitingQuestion::parse("Decide rollout")?,
        questions: Some(board_core::render_wait_questions(structured_questions())?.0),
    };
    let active = store
        .set_waiting(&asker, item, request.clone(), pre)
        .await?
        .value;
    let wait = active
        .wait_id
        .ok_or_else(|| StoreError::Internal("missing wait identity".into()))?;
    let answer = || board_core::AnswerWait {
        wait: Some(wait),
        answers: structured_answers(),
    };
    let check = |events: &[Arc<Event>], ctx: &WriteCtx, kind: WaitClearKind| {
        assert!(events.iter().any(|event| event.actor == ctx.actor.id() && matches!(
            &event.body, EventBody::ItemUpdated { changes: Some(changes), .. }
                if changes.iter().any(|change| matches!(change, ItemChange::WaitingOn {
                    from: Some(from), to: None, clear_kind: Some(actual), forced: false, reason: None, ..
                } if from.wait_id == Some(wait) && *actual == kind))
        )), "wait end {kind:?}");
    };
    let outsider = context_as(store.as_ref(), "policy-outsider", 6).await?;
    let head = store.head().await?;
    let change = board_core::SetWaiting {
        agent: actor_id(&outsider)?,
        ..request.clone()
    };
    assert!(
        matches!(store.set_waiting(&asker, item, change.clone(), pre).await,
        Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })) if wait_id == wait)
    );
    assert!(
        matches!(store.set_waiting_single(&owner, item, change.clone(), true, pre).await,
        Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })) if wait_id == wait)
    );
    let stale = Precondition {
        if_version: Some(active.version - 1),
        ..pre
    };
    assert!(matches!(
        store
            .set_waiting_single(&asker, item, change, true, stale)
            .await,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))
    ));
    let force = crate::ClearWaiting {
        wait: Some(wait),
        force: true,
        ..Default::default()
    };
    let mut unnamed = force.clone();
    unnamed.wait = None;
    let refused = store
        .clear_waiting_with_options(&owner, item, unnamed, pre)
        .await;
    assert!(matches!(refused, Err(StoreError::Invalid(_))));
    assert_eq!(store.head().await?, head);
    assert!(matches!(
        store
            .clear_waiting_with_options(&owner, item, force.clone(), stale)
            .await,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))
    ));
    for actor in [&owner, &local, &attributed] {
        for expected in [None, Some(wait)] {
            assert!(
                matches!(store.clear_waiting(actor, item, expected, pre).await,
                Err(StoreError::Forbidden(crate::ForbiddenReason::WaitClearRequiresForce { wait_id, .. })) if wait_id == wait),
                "wait clear requires force"
            );
        }
    }
    assert!(matches!(
        store
            .clear_waiting_with_options(&outsider, item, force, pre)
            .await,
        Err(StoreError::Conflict(ConflictReason::NotAMember { .. }))
    ));
    assert_eq!(store.head().await?, head);
    assert_eq!(store.get_item(item).await?.value.card, active);
    for actor in [&asker, &local, &attributed] {
        let end = store.clear_waiting(&asker, item, Some(wait), pre).await?;
        check(&end.events, &asker, WaitClearKind::Withdrawn);
        assert_eq!(
            store
                .get_wait(item)
                .await?
                .wait
                .and_then(|view| view.clear_kind),
            Some(WaitClearKind::Withdrawn)
        );
        let head = store.head().await?;
        for member in [&recipient, &owner] {
            for expected in [None, Some(wait)] {
                assert!(matches!(
                    store.reactivate_wait(member, item, expected, pre).await,
                    Err(StoreError::Conflict(ConflictReason::WaitCleared))
                ));
            }
        }
        assert!(matches!(
            store.answer_wait(&recipient, item, answer(), pre).await,
            Err(StoreError::Conflict(ConflictReason::WaitCleared))
        ));
        assert_eq!(store.head().await?, head);
        assert_eq!(store.get_item(item).await?.value.card, end.value);
        assert_eq!(
            store
                .reactivate_wait(actor, item, Some(wait), pre)
                .await?
                .value
                .wait_id,
            Some(wait)
        );
    }
    let end = store.clear_waiting(&recipient, item, None, pre).await?;
    check(&end.events, &recipient, WaitClearKind::Cleared);
    store.reactivate_wait(&owner, item, None, pre).await?;
    let reply = store
        .add_comment(
            &recipient,
            item,
            CommentBody::parse("Decided")?,
            CommentKind::Comment,
            None,
            pre,
        )
        .await?;
    check(&reply.events, &recipient, WaitClearKind::Commented);
    store.reactivate_wait(&owner, item, Some(wait), pre).await?;
    store
        .clear_waiting(&recipient, item, Some(wait), pre)
        .await?;
    let answered = store.answer_wait(&recipient, item, answer(), pre).await?;
    check(&answered.events, &recipient, WaitClearKind::Answered);
    check_wait_end_kinds(&answered.events, actor_id(&owner)?)?;
    assert!(matches!(
        store.reactivate_wait(&local, item, Some(wait), pre).await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    let active = store
        .set_waiting(&asker, item, request.clone(), pre)
        .await?
        .value;
    let clear = crate::ClearWaiting {
        wait: active.wait_id,
        force: true,
        reason: Some("Resolved".into()),
        ..crate::ClearWaiting::default()
    };
    let end = store
        .clear_waiting_with_options(&owner, item, clear, pre)
        .await?;
    assert!(end.events.iter().any(|event| event.actor == owner.actor.id() && matches!(
        &event.body, EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change, ItemChange::WaitingOn {
                from: Some(from), to: None, clear_kind: Some(WaitClearKind::Forced), forced: true, ..
            } if from.wait_id == active.wait_id))
    )));
    let ended = store
        .get_wait(item)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("missing forced end".into()))?;
    assert_eq!(ended.clear_kind, Some(WaitClearKind::Forced));
    assert_eq!(ended.reason.as_deref(), Some("Resolved"));
    assert!(matches!(
        store
            .reactivate_wait(&recipient, item, active.wait_id, pre)
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    let restored = store
        .reactivate_wait(&asker, item, active.wait_id, pre)
        .await?;
    let ask = |agent, redirect| {
        let mut next = request.clone();
        next.agent = agent;
        store.ask(&owner, item, next, redirect, pre)
    };
    let target = actor_id(&asker)?;
    let before = ask(target, false).await?.value.item;
    let mine = before.waits.iter().find(|entry| entry.agent.id == target);
    let old = mine
        .ok_or(StoreError::Conflict(ConflictReason::WaitCleared))?
        .wait_id;
    let head = store.head().await?;
    assert!(matches!(ask(target, true).await,
        Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })) if wait_id == old));
    assert_eq!(store.head().await?, head);
    let moved = ask(actor_id(&outsider)?, true).await?.value;
    assert_eq!(moved.item.version, before.version + 1);
    assert_eq!(moved.replaced_wait.map(|entry| entry.wait_id), Some(old));
    assert_eq!(moved.item.waits.len(), 2);
    assert!(moved.item.waits.contains(&restored.value.waits[0]));
    Ok(())
}

/// Structured waits validate before mutation, answer atomically, replay once,
/// and remain clearable by a legacy plain comment.
pub async fn structured_wait_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "structured-wait-asker", 300).await?;
    let target = context_as(store.as_ref(), "structured-wait-target", 301).await?;
    let other = context_as(store.as_ref(), "structured-wait-other", 302).await?;
    let asker_id = actor_id(&asker)?;
    let board = make_board(&store, "structured-waits", 300).await?.board;
    let item = make_item(&store, board.id, None, "Structured wait", 300)
        .await?
        .item;
    for member in [&asker, &target, &other] {
        store.join_board(member, board.id).await?;
    }

    let before_invalid = store.get_item(item.id).await?.value.card;
    let before_invalid_head = store.head().await?;
    let invalid_questions = vec![
        WaitQuestion {
            id: "duplicate".to_owned(),
            header: "First".to_owned(),
            question: "First question?".to_owned(),
            options: Vec::new(),
            multi_select: false,
            recommended: None,
            context: None,
        },
        WaitQuestion {
            id: "duplicate".to_owned(),
            header: "Second".to_owned(),
            question: "Second question?".to_owned(),
            options: Vec::new(),
            multi_select: false,
            recommended: None,
            context: None,
        },
    ];
    assert!(matches!(
        store
            .set_waiting(
                &asker,
                item.id,
                board_core::SetWaiting {
                    agent: actor_id(&target)?,
                    question: WaitingQuestion::parse("legacy text")?,
                    questions: Some(invalid_questions),
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.get_item(item.id).await?.value.card, before_invalid);
    assert_eq!(store.head().await?, before_invalid_head);

    let (questions, rendered_question) = board_core::render_wait_questions(structured_questions())?;
    let waiting = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: rendered_question.clone(),
                questions: Some(questions.clone()),
            },
            Precondition::default(),
        )
        .await?;
    let wait_id = waiting
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("structured wait has no id".into()))?;
    assert_eq!(
        waiting.value.waiting_questions.as_deref(),
        Some(questions.as_slice())
    );
    assert_eq!(
        waiting.value.waiting_question.as_deref(),
        Some(rendered_question.as_str())
    );
    assert!(rendered_question.as_str().contains("1. REST (recommended)"));
    assert!(
        rendered_question
            .as_str()
            .contains("Context: https://example.test/rollout")
    );
    assert!(waiting.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    to: Some(snapshot), ..
                } if snapshot.wait_id == Some(wait_id)
                    && snapshot.questions.as_deref() == Some(questions.as_slice())
                    && snapshot.asker.as_ref().is_some_and(|agent| agent.id == asker_id)
            ))
    )));

    let wrong_target = store
        .answer_wait(
            &other,
            item.id,
            board_core::AnswerWait {
                wait: Some(wait_id),
                answers: structured_answers(),
            },
            Precondition::default(),
        )
        .await;
    assert!(matches!(
        wrong_target,
        Err(StoreError::Forbidden(
            crate::ForbiddenReason::WaitTargetOnly
        ))
    ));

    let invalid_answers = [
        vec![WaitAnswer {
            question_id: "api-shape".to_owned(),
            selected: vec![0],
            freeform: None,
        }],
        vec![
            WaitAnswer {
                question_id: "api-shape".to_owned(),
                selected: vec![0, 0],
                freeform: None,
            },
            WaitAnswer {
                question_id: "rollout".to_owned(),
                selected: vec![0],
                freeform: None,
            },
        ],
        vec![
            WaitAnswer {
                question_id: "api-shape".to_owned(),
                selected: vec![8],
                freeform: None,
            },
            WaitAnswer {
                question_id: "rollout".to_owned(),
                selected: vec![0],
                freeform: None,
            },
        ],
        vec![
            WaitAnswer {
                question_id: "api-shape".to_owned(),
                selected: vec![0, 1],
                freeform: None,
            },
            WaitAnswer {
                question_id: "rollout".to_owned(),
                selected: vec![0],
                freeform: None,
            },
        ],
        vec![
            WaitAnswer {
                question_id: "api-shape".to_owned(),
                selected: Vec::new(),
                freeform: Some("  \n".to_owned()),
            },
            WaitAnswer {
                question_id: "rollout".to_owned(),
                selected: vec![0],
                freeform: None,
            },
        ],
    ];
    for answers in invalid_answers {
        assert!(matches!(
            store
                .answer_wait(
                    &target,
                    item.id,
                    board_core::AnswerWait {
                        wait: Some(wait_id),
                        answers,
                    },
                    Precondition {
                        if_version: Some(waiting.value.version),
                        ..Precondition::default()
                    },
                )
                .await,
            Err(StoreError::Invalid(_))
        ));
        assert_eq!(
            store.get_item(item.id).await?.value.card.version,
            waiting.value.version
        );
    }

    assert!(matches!(
        store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait: Some(board_core::WaitId::new()),
                    answers: structured_answers(),
                },
                Precondition {
                    if_version: Some(waiting.value.version + 50),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert!(matches!(
        store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait: Some(wait_id),
                    answers: structured_answers(),
                },
                Precondition {
                    if_version: Some(waiting.value.version + 50),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))
    ));

    store.mark_read(&asker, None).await?;
    store.mark_read(&target, None).await?;
    let answer_version = waiting.value.version;
    // From a named client: the answer's comment and events record it.
    let answer_ctx = WriteCtx {
        surface: Some(board_core::Surface::Web),
        ..keyed(target.clone(), "structured-answer", "answer_wait", 21)?
    };
    let answer = board_core::AnswerWait {
        wait: Some(wait_id),
        answers: structured_answers(),
    };
    let first = store
        .answer_wait(
            &answer_ctx,
            item.id,
            answer.clone(),
            Precondition {
                if_version: Some(answer_version),
                ..Precondition::default()
            },
        )
        .await?;
    let replay = store
        .answer_wait(
            &answer_ctx,
            item.id,
            answer.clone(),
            Precondition {
                if_version: Some(answer_version),
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(first.value.comment.surface, Some(board_core::Surface::Web));
    assert!(
        first
            .events
            .iter()
            .all(|event| event.surface == Some(board_core::Surface::Web))
    );
    assert!(replay.replayed);
    assert_eq!(replay.value.comment.id, first.value.comment.id);
    assert_eq!(replay.value.comment.surface, Some(board_core::Surface::Web));
    assert_eq!(replay.cursor, first.cursor);
    assert_eq!(replay.events.as_slice(), &[]);
    let changed_key = keyed(target.clone(), "structured-answer", "answer_wait", 22)?;
    assert!(matches!(
        store
            .answer_wait(&changed_key, item.id, answer, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused))
    ));

    let written = &first.value;
    assert_eq!(
        written.comment.structured.as_ref().map(|v| v.wait_id),
        Some(wait_id)
    );
    let structured = written
        .comment
        .structured
        .as_ref()
        .ok_or_else(|| StoreError::Internal("answer comment has no structured data".into()))?;
    assert_eq!(structured.answers.len(), 2);
    assert_eq!(structured.answers[0].selected[0].label, "REST");
    assert_eq!(
        structured.answers[0].freeform.as_deref(),
        Some("The existing clients depend on the current shape.")
    );
    assert_eq!(structured.answers[1].selected[1].label, "Feature flag");
    assert!(
        written.comment.mentions.is_empty(),
        "rendered prompt text must not create mentions"
    );
    assert!(written.comment.body.as_str().contains("Selected: REST"));
    assert!(
        written
            .comment
            .body
            .as_str()
            .contains("Response: The existing clients depend on the current shape.")
    );
    assert_eq!(written.item.waiting_on, None);
    assert_eq!(written.item.waiting_by, None);
    assert_eq!(written.item.waiting_question, None);
    assert_eq!(written.item.waiting_questions, None);
    assert_eq!(written.item.wait_id, None);
    assert_eq!(written.item.waiting_since, None);
    assert_eq!(written.item.comment_count, 1);
    assert_eq!(
        first.events.len(),
        2,
        "the comment and wait clear share one write"
    );
    assert!(matches!(
        &first.events[0].body,
        EventBody::CommentAdded { comment, .. }
            if comment.id == written.comment.id
                && comment.structured.as_ref().is_some_and(|answers| answers.wait_id == wait_id)
    ));
    assert!(matches!(
        &first.events[1].body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    from: Some(snapshot),
                    to: None,
                    comment: Some(comment),
                    answers: Some(answers),
                    reactivated: false,
                    target_expired: false,
                    ..
                } if snapshot.wait_id == Some(wait_id)
                    && *comment == written.comment.id
                    && answers.as_ref() == structured.answers.as_slice()
            ))
    ));
    let comments = store.list_comments(item.id, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].id, written.comment.id);
    let asker_messages = store
        .list_inbox(
            actor_id(&asker)?,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items;
    let asker_notice = asker_messages
        .iter()
        .find(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.item == Some(item.id))
                && message.answers.is_some()
        })
        .ok_or_else(|| StoreError::Internal("structured answer notice missing".into()))?;
    assert_eq!(
        asker_notice.answers.as_deref(),
        Some(structured.answers.as_slice())
    );
    assert_eq!(
        asker_messages
            .iter()
            .filter(|message| {
                message
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.item == Some(item.id))
                    && message.answers.is_some()
            })
            .count(),
        1,
        "a keyed retry creates no duplicate answer notice"
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), actor_id(&target)?, Topic::WaitingOn).await?,
        0,
        "the answering agent does not receive a self-notice"
    );

    // A maximal accepted group uses all ten questions and eight options per
    // question, maximum headers, and the longest prompts that fit the legacy
    // wait-text cap. The answer comment omits those escaped prompts.
    let max_header = "@\\".repeat(board_core::limits::MAX_WAIT_QUESTION_HEADER_CHARS / 2);
    let max_prompt = "@\\".repeat(board_core::limits::MAX_WAIT_QUESTION_PROMPT_CHARS / 2);
    let shorter_prompt = format!("{}@", "@\\".repeat(277));
    let mut max_questions = (0..board_core::limits::MAX_WAIT_QUESTIONS)
        .map(|index| WaitQuestion {
            id: format!("max-{index}"),
            header: max_header.clone(),
            question: if index < 7 {
                max_prompt.clone()
            } else {
                shorter_prompt.clone()
            },
            options: (0..board_core::limits::MAX_WAIT_OPTIONS)
                .map(|_| WaitOption {
                    label: "@".to_owned(),
                    description: None,
                })
                .collect(),
            multi_select: false,
            recommended: None,
            context: None,
        })
        .collect::<Vec<_>>();
    // Literal headers/labels add 320 bytes: the old 16,383-byte fixture
    // now renders to 16,703 bytes, 319 over the unchanged 16 KiB cap.
    assert!(board_core::render_wait_questions(max_questions.clone()).is_err());
    max_questions
        .last_mut()
        .ok_or_else(|| StoreError::Internal("maximal group is empty".into()))?
        .question = format!("{}@", "@\\".repeat(117));
    let (max_questions, max_rendered) = board_core::render_wait_questions(max_questions)?;
    assert_eq!(
        max_rendered.as_str().len(),
        board_core::limits::MAX_WAITING_QUESTION_BYTES - 1
    );
    let max_wait = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: max_rendered,
                questions: Some(max_questions.clone()),
            },
            Precondition::default(),
        )
        .await?;
    let max_wait_id = max_wait
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("maximal wait has no id".into()))?;
    let minimal_answers = max_questions
        .iter()
        .map(|question| WaitAnswer {
            question_id: question.id.clone(),
            selected: vec![0],
            freeform: None,
        })
        .collect();
    let minimal_answer = store
        .answer_wait(
            &target,
            item.id,
            board_core::AnswerWait {
                wait: Some(max_wait_id),
                answers: minimal_answers,
            },
            Precondition::default(),
        )
        .await?;
    let compact_body = minimal_answer.value.comment.body.as_str();
    assert!(compact_body.len() <= board_core::limits::MAX_COMMENT_BYTES);
    assert!(
        max_questions
            .iter()
            .all(|question| !compact_body.contains(&question.question))
    );
    assert!(compact_body.contains("Selected:"));
    assert_eq!(minimal_answer.value.comment.mentions, Vec::new());

    // Per-answer freeform limits remain usable, while an aggregate body that
    // exceeds the comment cap fails with a specific byte-limit error.
    let oversized_wait = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Long explanations")?,
                questions: Some(max_questions.clone()),
            },
            Precondition::default(),
        )
        .await?;
    let oversized_wait_id = oversized_wait
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("oversized wait has no id".into()))?;
    let too_much_freeform = max_questions
        .iter()
        .map(|question| WaitAnswer {
            question_id: question.id.clone(),
            selected: vec![0],
            freeform: Some("x".repeat(board_core::limits::MAX_WAIT_ANSWER_FREEFORM_BYTES)),
        })
        .collect();
    let before_oversized_answer = store.get_item(item.id).await?.value.card;
    let before_oversized_head = store.head().await?;
    assert!(matches!(
        store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait: Some(oversized_wait_id),
                    answers: too_much_freeform,
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Invalid(message))
            if message.contains("16 KiB") && message.contains("over")
    ));
    assert_eq!(
        store.get_item(item.id).await?.value.card,
        before_oversized_answer
    );
    assert_eq!(store.head().await?, before_oversized_head);

    // Text supplied by the asker is rendered into the answer comment, but it
    // must never create mentions or mention side effects under the answerer's
    // identity, including when the text already contains backslashes.
    store.mark_read(&other, None).await?;
    let other_id = actor_id(&other)?;
    let other_name = "structured-wait-other";
    let mention_text = format!(r"\@{other_name} \\@{other_name} @{other_name} ` [ !");
    let mention_questions = vec![WaitQuestion {
        id: "mention-proof".to_owned(),
        header: "Mention proof".to_owned(),
        question: mention_text.clone(),
        options: vec![WaitOption {
            label: mention_text,
            description: None,
        }],
        multi_select: false,
        recommended: None,
        context: None,
    }];
    let (mention_questions, rendered_mention_question) =
        board_core::render_wait_questions(mention_questions)?;
    let mention_wait = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: rendered_mention_question,
                questions: Some(mention_questions),
            },
            Precondition::default(),
        )
        .await?;
    let mention_wait_id = mention_wait
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("mention wait has no id".into()))?;
    let mention_answer = store
        .answer_wait(
            &target,
            item.id,
            board_core::AnswerWait {
                wait: Some(mention_wait_id),
                answers: vec![WaitAnswer {
                    question_id: "mention-proof".to_owned(),
                    selected: vec![0],
                    freeform: None,
                }],
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(mention_answer.value.comment.mentions, Vec::new());
    assert!(
        !subscription_levels(store.as_ref(), item.id)
            .await?
            .iter()
            .any(|(agent, _)| *agent == other_id)
    );
    let other_mention_notices = store
        .list_inbox(
            other_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items;
    assert!(!other_mention_notices.iter().any(|message| {
        message
            .reference
            .as_ref()
            .is_some_and(|reference| reference.item == Some(item.id))
    }));

    assert!(matches!(
        store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait: Some(wait_id),
                    answers: structured_answers(),
                },
                Precondition {
                    if_version: Some(answer_version),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));

    // Reusing question ids with reordered options must not let an old or
    // unguarded submission answer a replacement wait.
    let mut deploy = structured_questions().remove(0);
    "deploy".clone_into(&mut deploy.id);
    deploy.options = ["Ship", "Hold"]
        .map(|label| WaitOption {
            label: label.to_owned(),
            description: None,
        })
        .to_vec();
    let w1 = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Deploy?")?,
                questions: Some(vec![deploy.clone()]),
            },
            Precondition::default(),
        )
        .await?
        .value;
    deploy.options.reverse();
    let w2 = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Deploy again?")?,
                questions: Some(vec![deploy]),
            },
            Precondition::default(),
        )
        .await?
        .value;
    assert_ne!(w1.wait_id, w2.wait_id);
    let before_comments = store
        .list_comments(item.id, PageRequest::first())
        .await?
        .items;
    let before_head = store.head().await?;
    for wait in [w1.wait_id, None] {
        let result = store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait,
                    answers: vec![WaitAnswer {
                        question_id: "deploy".to_owned(),
                        selected: vec![0],
                        freeform: None,
                    }],
                },
                Precondition::default(),
            )
            .await;
        if wait.is_some() {
            assert!(matches!(
                result,
                Err(StoreError::Conflict(ConflictReason::WaitCleared))
            ));
        } else {
            assert!(
                matches!(result, Err(StoreError::Invalid(_))),
                "an answer without a wait id must be rejected (unguarded answer landed: {})",
                result.is_ok()
            );
        }
        assert_eq!(store.get_item(item.id).await?.value.card, w2);
        assert_eq!(
            store
                .list_comments(item.id, PageRequest::first())
                .await?
                .items,
            before_comments
        );
        assert_eq!(store.head().await?, before_head);
    }
    let current = store
        .answer_wait(
            &target,
            item.id,
            board_core::AnswerWait {
                wait: w2.wait_id,
                answers: vec![WaitAnswer {
                    question_id: "deploy".to_owned(),
                    selected: vec![0],
                    freeform: None,
                }],
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        current
            .value
            .comment
            .structured
            .as_ref()
            .map(|group| group.answers[0].selected[0].label.as_str()),
        Some("Hold")
    );

    assert!(
        matches!(
            store
                .answer_wait(
                    &target,
                    board_core::TaskId::new().into(),
                    board_core::AnswerWait {
                        wait: None,
                        answers: Vec::new(),
                    },
                    Precondition::default()
                )
                .await,
            Err(StoreError::Invalid(_))
        ),
        "missing wait id must be rejected before looking up the item"
    );

    // Attachment context is scoped to the item's board, including when the
    // asker belongs to both boards. Missing ids have the same invalid result.
    let foreign_board = make_board(&store, "structured-foreign-context", 303)
        .await?
        .board;
    let foreign_item = make_item(&store, foreign_board.id, None, "Foreign context", 303)
        .await?
        .item;
    store.join_board(&asker, foreign_board.id).await?;
    let mut attachments = Vec::new();
    for attachment_item in [foreign_item.id, item.id] {
        let attachment = store
            .add_attachment(
                &asker,
                crate::NewAttachment {
                    item: attachment_item,
                    comment: None,
                    blob: super::attachments::fixture_blob_digest(
                        &format!("context-{attachment_item}"),
                        1,
                    )?,
                    name: board_core::AttachmentName::sanitize("context.txt"),
                    content_type: board_core::ContentType::parse("text/plain")?,
                    quota_bytes: u64::MAX,
                    total_quota_bytes: u64::MAX,
                    if_owner: None,
                },
            )
            .await?
            .value;
        attachments.push(attachment.id);
    }
    let before_context = store.get_item(item.id).await?.value.card;
    let before_context_head = store.head().await?;
    for attachment in [attachments[0], board_core::AttachmentId::new()] {
        let mut question = structured_questions().remove(0);
        question.context = Some(attachment.to_string());
        let result = store
            .set_waiting(
                &asker,
                item.id,
                board_core::SetWaiting {
                    agent: actor_id(&target)?,
                    question: WaitingQuestion::parse("Context?")?,
                    questions: Some(vec![question]),
                },
                Precondition::default(),
            )
            .await;
        assert!(
            matches!(result, Err(StoreError::Invalid(_))),
            "foreign/missing attachment context must be invalid"
        );
        assert_eq!(store.get_item(item.id).await?.value.card, before_context);
        assert_eq!(store.head().await?, before_context_head);
    }
    let mut question = structured_questions().remove(0);
    question.context = Some(attachments[1].to_string());
    let local_context = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Local context?")?,
                questions: Some(vec![question]),
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        local_context
            .value
            .waiting_questions
            .as_ref()
            .and_then(|q| q[0].context.as_deref()),
        Some(attachments[1].to_string().as_str())
    );

    // Structured questions and answers are task-only even for direct callers;
    // project items retain their plain-wait workflow.
    let mut project_input = super::item_input(
        board.id,
        None,
        "Plain project wait",
        Position::default(),
        None,
        None,
    )?;
    project_input.kind = board_core::ItemKind::Project;
    let project = store
        .create_item(&asker, project_input, None)
        .await?
        .value
        .item;
    // Structured waits and answers are supported on projects in MVP.
    let project_wait = store
        .set_waiting(
            &asker,
            project.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Project decision?")?,
                questions: Some(structured_questions()),
            },
            Precondition::default(),
        )
        .await?
        .value;
    let project_wait_id = project_wait
        .wait_id
        .ok_or_else(|| StoreError::Internal("project structured wait_id missing".into()))?;
    assert!(project_wait.waiting_questions.is_some());
    let project_answered = store
        .answer_wait(
            &target,
            project.id,
            board_core::AnswerWait {
                wait: Some(project_wait_id),
                answers: structured_answers(),
            },
            Precondition::default(),
        )
        .await?
        .value;
    assert_eq!(project_answered.item.waiting_on, None);
    assert!(project_answered.comment.structured.is_some());

    let pre = Precondition::default();
    let ask = board_core::SetWaiting {
        agent: actor_id(&target)?,
        question: rendered_question,
        questions: Some(questions),
    };
    let wait = store
        .set_waiting(&asker, project.id, ask, pre)
        .await?
        .value
        .wait_id;
    let answer = board_core::AnswerWait {
        wait,
        answers: structured_answers(),
    };
    let deliberate = crate::ClearWaiting {
        wait,
        force: true,
        reason: Some("Done".into()),
        ..Default::default()
    };
    store
        .clear_waiting_with_options(&asker, project.id, deliberate.clone(), pre)
        .await?;
    assert!(matches!(
        store
            .answer_wait(&target, project.id, answer.clone(), pre)
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    store.reactivate_wait(&asker, project.id, wait, pre).await?;
    store
        .clear_waiting_with_options(&target, project.id, deliberate, pre)
        .await?;
    let end = store
        .get_wait(project.id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("missing wait".into()))?;
    assert_eq!(
        (end.clear_kind, end.reason),
        (Some(board_core::WaitClearKind::Cleared), None)
    );
    store.answer_wait(&target, project.id, answer, pre).await?;

    // An old client that sends only a regular comment still clears a structured wait.
    store.mark_read(&asker, None).await?;
    let next = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: WaitingQuestion::parse("Legacy answer path")?,
                questions: Some(board_core::render_wait_questions(structured_questions())?.0),
            },
            Precondition::default(),
        )
        .await?;
    let legacy_answer = store
        .add_comment(
            &target,
            item.id,
            CommentBody::parse("Answered by a plain comment.")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store.get_item(item.id).await?.value.card.waiting_questions,
        None
    );
    assert_eq!(store.get_item(item.id).await?.value.card.wait_id, None);
    assert!(legacy_answer.value.comment.structured.is_none());
    assert!(legacy_answer.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    from: Some(snapshot),
                    to: None,
                    comment: Some(id),
                    answers: None,
                    reactivated: false,
                    target_expired: false,
                    ..
                } if snapshot.wait_id == next.value.wait_id && *id == legacy_answer.value.comment.id
            ))
    )));
    let notices = store
        .list_inbox(
            actor_id(&asker)?,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items;
    assert!(notices.iter().any(|message| {
        message
            .reference
            .as_ref()
            .is_some_and(|reference| reference.item == Some(item.id))
            && message.answers.is_none()
    }));
    Ok(())
}

/// Two simultaneous answers to one wait commit exactly one answer and notice.
pub async fn structured_wait_answer_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "structured-race-asker", 400).await?;
    let target = context_as(store.as_ref(), "structured-race-target", 401).await?;
    let board = make_board(&store, "structured-wait-race", 400).await?.board;
    let item = make_item(&store, board.id, None, "Wait answer race", 400)
        .await?
        .item;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;
    let questions = structured_questions();
    let (questions, rendered) = board_core::render_wait_questions(questions)?;
    let waiting = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?;
    store.mark_read(&target, None).await?;

    let first_ctx = keyed(target.clone(), "wait-race-a", "answer_wait", 31)?;
    let second_ctx = keyed(target.clone(), "wait-race-b", "answer_wait", 32)?;
    let waiting_version = waiting.value.version;
    let wait = waiting
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("structured wait has no id".into()))?;
    let first_store = Arc::clone(&store);
    let second_store = Arc::clone(&store);
    let (first, second) = tokio::join!(
        async move {
            first_store
                .answer_wait(
                    &first_ctx,
                    item.id,
                    board_core::AnswerWait {
                        wait: Some(wait),
                        answers: structured_answers(),
                    },
                    Precondition {
                        if_version: Some(waiting_version),
                        ..Precondition::default()
                    },
                )
                .await
        },
        async move {
            second_store
                .answer_wait(
                    &second_ctx,
                    item.id,
                    board_core::AnswerWait {
                        wait: Some(wait),
                        answers: structured_answers(),
                    },
                    Precondition {
                        if_version: Some(waiting_version),
                        ..Precondition::default()
                    },
                )
                .await
        }
    );
    let successes = [first.as_ref(), second.as_ref()]
        .into_iter()
        .flatten()
        .count();
    let wait_cleared = [first.as_ref(), second.as_ref()]
        .into_iter()
        .filter_map(Result::err)
        .filter_map(|error| match error {
            StoreError::Conflict(ConflictReason::WaitCleared) => Some(()),
            _ => None,
        })
        .count();
    assert_eq!(successes, 1);
    assert_eq!(wait_cleared, 1);
    let comments = store.list_comments(item.id, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert!(comments.items[0].structured.is_some());
    assert_eq!(store.get_item(item.id).await?.value.card.waiting_on, None);
    let asker_notices = store
        .list_inbox(
            actor_id(&asker)?,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .filter(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.item == Some(item.id))
                && message.answers.is_some()
        })
        .count();
    assert_eq!(asker_notices, 1);
    Ok(())
}

/// A wait that a comment cleared stays readable and answerable, comes back
/// with `reactivate_wait`, and an answered wait stays done.
pub async fn wait_reactivate_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{WaitState, limits::WAIT_LOOKUP_EVENTS};
    let asker = context_as(store.as_ref(), "reactivate-asker", 500).await?;
    let mut target = context_as(store.as_ref(), "reactivate-target", 501).await?;
    let other = context_as(store.as_ref(), "reactivate-other", 502).await?;
    let asker_id = actor_id(&asker)?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-reactivate", 500).await?.board;
    let item = make_item(&store, board.id, None, "Reactivate wait", 500)
        .await?
        .item;
    assert!(matches!(
        store
            .get_wait_for_member(&board_core::ItemRef::Id(item.id), None, actor_id(&other)?)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    for member in [&asker, &target, &other] {
        store.join_board(member, board.id).await?;
    }

    // No wait yet: nothing to read, nothing to re-activate.
    assert_eq!(store.get_wait(item.id).await?.wait, None);
    assert!(matches!(
        store
            .reactivate_wait(&asker, item.id, None, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));

    // Wait, then the waited-on agent comments: the wait clears, the questions stay.
    let (questions, rendered) = board_core::render_wait_questions(structured_questions())?;
    let waiting = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: target_id,
                question: rendered.clone(),
                questions: Some(questions.clone()),
            },
            Precondition::default(),
        )
        .await?;
    let wait = waiting
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("structured wait has no id".into()))?;
    let active = store
        .get_wait_for_member(&board_core::ItemRef::Id(item.id), None, asker_id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("no active wait".into()))?;
    assert_eq!(active.state, WaitState::Active);
    assert_eq!(active.wait_id, wait);
    assert_eq!(active.agent.id, target_id);
    assert_eq!(active.asker.as_ref().map(|agent| agent.id), Some(asker_id));
    assert_eq!(active.since, waiting.value.waiting_since);

    target.now = Timestamp(510);
    let clearing = store
        .add_comment(
            &target,
            item.id,
            CommentBody::parse("I replied in a comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    assert_eq!(store.get_item(item.id).await?.value.card.waiting_on, None);
    let cleared = store
        .get_wait(item.id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("no cleared wait".into()))?;
    assert_eq!(cleared.state, WaitState::Cleared);
    assert_eq!(cleared.wait_id, wait);
    assert_eq!(cleared.comment, Some(clearing.id));
    assert_eq!(cleared.ended_at, Some(Timestamp(510)));
    assert_eq!(cleared.questions.as_ref(), Some(&questions));
    assert_eq!(cleared.asker.as_ref().map(|agent| agent.id), Some(asker_id));

    // Re-activate: the same wait, the same asker, no repost, one event.
    store.mark_read(&target, None).await?;
    let mut again = asker.clone();
    again.now = Timestamp(520);
    let before_head = store.head().await?;
    assert!(matches!(
        store
            .reactivate_wait(
                &again,
                item.id,
                Some(board_core::WaitId::new()),
                Precondition::default()
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert_eq!(
        store.head().await?,
        before_head,
        "a refused call writes nothing"
    );
    let back = store
        .reactivate_wait(&again, item.id, Some(wait), Precondition::default())
        .await?;
    assert_eq!(back.value.wait_id, Some(wait));
    assert_eq!(
        back.value.waiting_on.as_ref().map(|agent| agent.id),
        Some(target_id)
    );
    assert_eq!(
        back.value.waiting_by.as_ref().map(|agent| agent.id),
        Some(asker_id)
    );
    assert_eq!(back.value.waiting_since, Some(Timestamp(520)));
    assert_eq!(
        back.value.waiting_question.as_deref(),
        Some(rendered.as_str())
    );
    assert_eq!(back.events.len(), 1);
    assert!(matches!(
        &back.events[0].body,
        EventBody::ItemUpdated { fields, changes: Some(changes), .. }
            if fields == &["waiting_on"]
                && changes.iter().any(|change| matches!(change,
                    ItemChange::WaitingOn {
                        from: None,
                        to: Some(to),
                        comment: None,
                        answers: None,
                        reactivated: true,
                        target_expired: false,
                        ..
                    } if to.wait_id == Some(wait) && to.agent.id == target_id
                ))
    ));
    assert_eq!(
        store.get_wait(item.id).await?.wait.map(|view| view.state),
        Some(WaitState::Active)
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), target_id, Topic::WaitingOn).await?,
        1,
        "the waited-on agent gets a waiting-on notice again"
    );

    // Re-activating an active wait changes nothing.
    let head = store.head().await?;
    let noop = store
        .reactivate_wait(&again, item.id, Some(wait), Precondition::default())
        .await?;
    assert!(matches!(noop.events.as_slice(), []));
    assert_eq!(noop.value.version, back.value.version);
    assert_eq!(store.head().await?, head);

    // Preconditions still apply.
    store
        .add_comment(
            &target,
            item.id,
            CommentBody::parse("Second reply")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let stale = back.value.version;
    assert!(matches!(
        store
            .reactivate_wait(
                &again,
                item.id,
                None,
                Precondition {
                    if_version: Some(stale),
                    ..Precondition::default()
                },
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::VersionMismatch { .. }))
    ));

    // A cleared wait can be answered; the answer is recorded as before.
    let answered = store
        .answer_wait(
            &target,
            item.id,
            board_core::AnswerWait {
                wait: Some(wait),
                answers: structured_answers(),
            },
            Precondition::default(),
        )
        .await?;
    assert!(answered.value.comment.structured.is_some());
    assert_eq!(answered.value.item.waiting_on, None);
    assert!(answered.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated { changes: Some(changes), .. }
            if changes.iter().any(|change| matches!(change,
                ItemChange::WaitingOn {
                    from: Some(from), to: None, answers: Some(_), reactivated: false, ..
                } if from.wait_id == Some(wait)
            ))
    )));
    let done = store
        .get_wait(item.id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("no answered wait".into()))?;
    assert_eq!(done.state, WaitState::Answered);
    assert_eq!(done.comment, Some(answered.value.comment.id));
    // An answered wait does not come back and is not answered twice.
    assert!(matches!(
        store
            .reactivate_wait(&asker, item.id, None, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert!(matches!(
        store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait: Some(wait),
                    answers: structured_answers()
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));

    // A newer wait replaces the older one: the older wait is gone for both calls.
    let newer = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&other)?,
                question: WaitingQuestion::parse("Plain question?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let newer_wait = newer.value.wait_id;
    store
        .clear_waiting(&asker, item.id, None, Precondition::default())
        .await?;
    let latest = store
        .get_wait(item.id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("no latest wait".into()))?;
    assert_eq!(latest.state, WaitState::Cleared);
    assert_eq!(Some(latest.wait_id), newer_wait);
    assert!(matches!(
        store
            .reactivate_wait(&asker, item.id, Some(wait), Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    let plain = store
        .reactivate_wait(&asker, item.id, None, Precondition::default())
        .await?;
    assert_eq!(plain.value.wait_id, newer_wait);
    assert_eq!(
        plain.value.waiting_on.as_ref().map(|agent| agent.id),
        Some(actor_id(&other)?)
    );

    // Ended waits persist in `item_waits` even past `WAIT_LOOKUP_EVENTS` updates.
    store
        .clear_waiting(&asker, item.id, None, Precondition::default())
        .await?;
    for n in 0..(WAIT_LOOKUP_EVENTS + 20) {
        store
            .update_item(
                &asker,
                item.id,
                ItemPatch {
                    title: Some(board_core::ItemTitle::parse(&format!("Retitled {n}"))?),
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await?;
        if n == 10 {
            assert_eq!(
                store.get_wait(item.id).await?.wait.map(|view| view.state),
                Some(WaitState::Cleared),
                "a recent withdrawn wait is found"
            );
        }
    }
    assert_eq!(
        store.get_wait(item.id).await?.wait.map(|view| view.state),
        Some(WaitState::Cleared)
    );
    store
        .reactivate_wait(&asker, item.id, None, Precondition::default())
        .await?;

    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(550),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut settings = store.get_settings().await?.value;
    settings.inbox.notify_self = true;
    store.set_settings(&admin, (&settings).into()).await?;

    let self_item = make_item(&store, board.id, None, "Self reactivate wait", 551)
        .await?
        .item;
    let self_wait = store
        .set_waiting(
            &asker,
            self_item.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Need your reply?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &target,
            self_item.id,
            CommentBody::parse("Clearing wait before self reactivation")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store.mark_read(&target, None).await?;
    store
        .reactivate_wait(&target, self_item.id, self_wait, Precondition::default())
        .await?;
    assert_eq!(
        unread_topic_count(store.as_ref(), target_id, Topic::WaitingOn).await?,
        0,
        "target self-reactivation with notify_self true must not send Waiting on you"
    );

    store
        .clear_waiting(&asker, self_item.id, self_wait, Precondition::default())
        .await?;
    store.mark_read(&target, None).await?;
    store
        .reactivate_wait(&asker, self_item.id, self_wait, Precondition::default())
        .await?;
    let notices = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items;
    assert_eq!(
        notices.len(),
        1,
        "non-target reactivation with notify_self true must notify target"
    );
    assert!(
        notices[0]
            .subject
            .as_ref()
            .is_some_and(|subject| subject.as_str().contains("Waiting on you")),
        "non-target reactivation with notify_self true must send Waiting on you"
    );

    settings.inbox.notify_self = false;
    store.set_settings(&admin, (&settings).into()).await?;
    Ok(())
}

/// A re-activation and an answer of one cleared wait in either order are
/// valid: the answer ends the wait and no order leaves a half state.
pub async fn wait_reactivate_concurrency_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "reactivate-twice-asker", 600).await?;
    let target = context_as(store.as_ref(), "reactivate-twice-target", 601).await?;
    let board = make_board(&store, "wait-reactivate-twice", 600)
        .await?
        .board;
    let item = make_item(&store, board.id, None, "Reactivate twice", 600)
        .await?
        .item;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;
    let (questions, rendered) = board_core::render_wait_questions(structured_questions())?;
    let waiting = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: actor_id(&target)?,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?;
    let wait = waiting
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("structured wait has no id".into()))?;
    store
        .clear_waiting(&target, item.id, Some(wait), Precondition::default())
        .await?;

    // Two re-activations and one answer at once.
    let first_ctx = keyed(asker.clone(), "react-a", "reactivate_wait", 41)?;
    let second_ctx = keyed(asker.clone(), "react-b", "reactivate_wait", 42)?;
    let answer_ctx = keyed(target.clone(), "react-answer", "answer_wait", 43)?;
    let (a, b, c) = (Arc::clone(&store), Arc::clone(&store), Arc::clone(&store));
    let (first, second, answered) = tokio::join!(
        async move {
            a.reactivate_wait(&first_ctx, item.id, Some(wait), Precondition::default())
                .await
        },
        async move {
            b.reactivate_wait(&second_ctx, item.id, Some(wait), Precondition::default())
                .await
        },
        async move {
            c.answer_wait(
                &answer_ctx,
                item.id,
                board_core::AnswerWait {
                    wait: Some(wait),
                    answers: structured_answers(),
                },
                Precondition::default(),
            )
            .await
        }
    );
    // At most one of the re-activations changed the card; the other was a no-op
    // or lost to the answer with `wait_cleared`. Nothing else is an error.
    for result in [&first, &second] {
        if let Err(error) = result {
            assert!(
                matches!(error, StoreError::Conflict(ConflictReason::WaitCleared)),
                "{error:?}"
            );
        }
    }
    let changed = [&first, &second]
        .into_iter()
        .flatten()
        .filter(|written| !written.events.is_empty())
        .count();
    assert!(changed <= 1, "one re-activation event at most");
    assert!(
        answered.is_ok(),
        "the answer of a cleared or active wait is accepted"
    );
    let comments = store.list_comments(item.id, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1, "one answer comment");
    // The answer ends the wait, whatever the order was.
    assert_eq!(store.get_item(item.id).await?.value.card.waiting_on, None);
    assert_eq!(
        store.get_wait(item.id).await?.wait.map(|view| view.state),
        Some(board_core::WaitState::Answered)
    );
    Ok(())
}

pub async fn multi_wait_concurrency_contract(store: Arc<dyn Store>) -> CaseResult {
    type Attempt = CaseResult<crate::Written<board_core::ItemCard>>;
    let asker = context(store.as_ref(), 600).await?;
    let target = context_as(store.as_ref(), "concurrent-target", 601).await?;
    let board = make_board(&store, "mw-concurrent", 600).await?.board.id;
    let item = make_item(&store, board, None, "Concurrent", 600)
        .await?
        .item;
    let one_winner = |pair: (Attempt, Attempt)| match pair {
        (Ok(win), Err(StoreError::Conflict(reason)))
        | (Err(StoreError::Conflict(reason)), Ok(win)) => {
            assert_eq!(win.events.len(), 1);
            Ok((win.value, reason))
        }
        _ => Err(StoreError::Internal("expected one conflict".into())),
    };
    let pre = Precondition::default();
    let recipient = actor_id(&target)?;
    let question = WaitingQuestion::parse("Ready?")?;
    let set = |agent, expected| {
        let next = board_core::SetWaiting {
            agent,
            question: question.clone(),
            questions: None,
        };
        store.set_waiting_with_replace(&asker, item.id, next, expected, pre)
    };
    let clear = |id| store.clear_waiting(&target, item.id, Some(id), pre);
    let resume = |id| store.reactivate_wait(&asker, item.id, Some(id), pre);
    let initial = set(recipient, None).await?.value.waits[0].wait_id;
    let replace = || set(recipient, Some(initial));
    let (winner, reason) = one_winner(tokio::join!(replace(), replace()))?;
    assert!(matches!(reason, ConflictReason::WaitCleared));
    let first = winner.waits[0].wait_id;
    assert_ne!(first, initial);
    clear(first).await?;
    let other = context_as(store.as_ref(), "second-asker", 602).await?;
    store.join_board(&other, board).await?;
    let ask = board_core::SetWaiting {
        agent: recipient,
        question: question.clone(),
        questions: None,
    };
    let other_ask = || store.set_waiting_with_replace(&other, item.id, ask.clone(), None, pre);
    let sibling = actor_id(&other)?;
    let (questions, rendered) = board_core::render_wait_questions(structured_questions())?;
    let structured = board_core::SetWaiting {
        question: rendered,
        questions: Some(questions.clone()),
        ..ask.clone()
    };
    let head = store.head().await?;
    let (added, parallel) = tokio::try_join!(
        store.set_waiting_with_replace(&asker, item.id, structured, None, pre),
        set(sibling, None)
    )?;
    assert_ne!(added.value.version, parallel.value.version);
    assert_eq!(store.head().await?.seq.0, head.seq.0 + 2);
    let slot = |card: &board_core::ItemCard, agent| {
        card.waits
            .iter()
            .find(|entry| entry.agent.id == agent)
            .map(|entry| entry.wait_id)
            .ok_or(StoreError::Conflict(ConflictReason::WaitCleared))
    };
    let id = slot(&added.value, recipient)?;
    let untouched = slot(&parallel.value, sibling)?;
    let options = crate::ClearWaiting {
        wait: Some(id),
        force: true,
        ..Default::default()
    };
    let submission = board_core::AnswerWait {
        wait: Some(id),
        answers: structured_answers(),
    };
    let force = || store.clear_waiting_with_options(&other, item.id, options.clone(), pre);
    let answer = || store.answer_wait(&target, item.id, submission.clone(), pre);
    force().await?;
    assert!(matches!(
        answer().await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    let (restored, retry) = tokio::try_join!(
        resume(id),
        store.reactivate_wait(&other, item.id, Some(id), pre)
    )?;
    assert_eq!(restored.events.len() + retry.events.len(), 1);
    assert_eq!(restored.value.waits.len(), 2);
    let filter = crate::WaitFilter {
        wait: Some(id),
        ..Default::default()
    };
    let read = store.get_wait_filtered(item.id, filter).await?.wait;
    assert_eq!(read.and_then(|view| view.questions), Some(questions));
    force().await?;
    let (winner, reason) = one_winner(tokio::join!(resume(id), other_ask()))?;
    assert!(matches!(reason, ConflictReason::WaitExists { .. }));
    if slot(&winner, recipient)? != id {
        clear(slot(&winner, recipient)?).await?;
        resume(id).await?;
    }
    let (end, reply) = tokio::join!(force(), answer());
    let lost = Some(StoreError::Conflict(ConflictReason::WaitCleared));
    assert_ne!(end.is_ok(), reply.is_ok());
    assert_eq!(end.err().or_else(|| reply.err()), lost);
    assert_eq!(
        store.get_item(item.id).await?.value.card.wait_id,
        Some(untouched)
    );
    store
        .clear_waiting(&other, item.id, Some(untouched), pre)
        .await?;
    let original = set(recipient, None).await?.value;
    let rewrite = |ctx, question| {
        let mut next = ask.clone();
        next.question = question;
        store.ask(ctx, item.id, next, false, pre)
    };
    let left = keyed(asker.clone(), "left", "set_waiting", 51)?;
    let right = keyed(asker.clone(), "right", "set_waiting", 52)?;
    let (left_result, right_result) = tokio::try_join!(
        rewrite(&left, WaitingQuestion::parse("When?")?),
        rewrite(&right, WaitingQuestion::parse("Where?")?)
    )?;
    let mut results = [left_result.value, right_result.value];
    results.sort_by_key(|result| result.item.version);
    let mut previous = original;
    for result in results {
        let old = result
            .replaced_wait
            .ok_or(StoreError::Conflict(ConflictReason::WaitCleared))?;
        assert_eq!(Some(old.wait_id), previous.wait_id);
        assert_eq!(Some(old.question_preview), previous.waiting_question);
        assert_eq!(result.item.version, previous.version + 1);
        previous = result.item;
    }
    store
        .clear_waiting(&target, item.id, previous.wait_id, pre)
        .await?;
    let alternate = board_core::SetWaiting {
        agent: actor_id(&other)?,
        ..ask.clone()
    };
    let head = store.head().await?;
    let (winner, reason) = one_winner(tokio::join!(
        store.set_waiting(&asker, item.id, ask.clone(), pre),
        store.set_waiting(&asker, item.id, alternate, pre)
    ))?;
    assert!(
        matches!(reason, ConflictReason::WaitExists { wait_id, .. } if Some(wait_id) == winner.wait_id)
    );
    assert_eq!(store.head().await?.seq.0, head.seq.0 + 1);
    store
        .clear_waiting(&asker, item.id, winner.wait_id, pre)
        .await?;
    let second = other_ask().await?.value.waits[0].wait_id;
    let head = store.head().await?;
    for expected in [None, Some(second)] {
        assert!(matches!(set(recipient, expected).await,
            Err(StoreError::Conflict(ConflictReason::WaitExists { wait_id, .. })) if wait_id == second));
    }
    assert_eq!(resume(second).await?.events.len(), 0);
    assert_eq!(store.head().await?, head);
    clear(second).await?;
    for single in [true, false] {
        let head = store.head().await?;
        let attempts = if single {
            tokio::join!(
                store.set_waiting(&other, item.id, ask.clone(), pre),
                store.reactivate_wait_single(&asker, item.id, Some(first), pre)
            )
        } else {
            tokio::join!(other_ask(), set(recipient, None))
        };
        let (chosen, reason) = one_winner(attempts)?;
        assert_eq!(store.head().await?.seq.0, head.seq.0 + 1);
        assert_eq!(chosen.waits.len(), 1);
        assert_eq!(
            store.get_item(item.id).await?.value.card.waits,
            chosen.waits
        );
        let selected_id = chosen.waits[0].wait_id;
        assert!(
            matches!(reason, ConflictReason::WaitExists { wait_id, .. } if wait_id == selected_id)
        );
        clear(selected_id).await?;
    }
    let (winner, reason) = one_winner(tokio::join!(resume(first), resume(second)))?;
    assert_eq!(winner.waits.len(), 1);
    let active = winner.waits[0].wait_id;
    assert!([first, second].contains(&active));
    assert!(matches!(reason, ConflictReason::WaitExists { wait_id, .. } if wait_id == active));
    let mut cleared = Vec::new();
    for index in 0..32 {
        let ctx = context_as(store.as_ref(), &format!("wait-slot-{index}"), 602).await?;
        let agent = actor_id(&ctx)?;
        let card = set(agent, None).await?.value;
        if index < 2 {
            let found = card.waits.iter().find(|entry| entry.agent.id == agent);
            let id = found
                .ok_or_else(|| StoreError::Internal("missing wait".into()))?
                .wait_id;
            store.clear_waiting(&ctx, item.id, Some(id), pre).await?;
            cleared.push(id);
        }
    }
    let (winner, reason) = one_winner(tokio::join!(resume(cleared[0]), resume(cleared[1])))?;
    assert!(matches!(reason, ConflictReason::TooManyWaits { limit: 32 }));
    assert_eq!(winner.waits.len(), 32);
    let ids = winner.waits.iter().map(|entry| entry.wait_id);
    let mut selected = ids.filter(|id| cleared.contains(id));
    let wait = selected
        .next()
        .ok_or_else(|| StoreError::Internal("missing active wait".into()))?;
    assert_eq!(selected.next(), None);
    let stored = store.get_item(item.id).await?.value.card;
    assert_eq!(stored.waits, winner.waits);
    let head = store.head().await?;
    assert!(matches!(clear(wait).await,
        Err(StoreError::Forbidden(crate::ForbiddenReason::WaitClearRequiresForce { wait_id, .. })) if wait_id == wait));
    assert!(matches!(
        set(actor_id(&other)?, None).await,
        Err(StoreError::Conflict(ConflictReason::TooManyWaits {
            limit: 32
        }))
    ));
    assert_eq!(store.head().await?, head);
    assert_eq!(store.get_item(item.id).await?.value.card, stored);
    let slot = stored
        .waits
        .iter()
        .find(|entry| entry.wait_id == wait)
        .ok_or_else(|| StoreError::Internal("missing active recipient".into()))?;
    let replaced = set(slot.agent.id, Some(wait)).await?;
    assert_eq!(replaced.events.len(), 1);
    assert_eq!(replaced.value.waits.len(), 32);
    assert!(
        replaced
            .value
            .waits
            .iter()
            .any(|entry| entry.agent.id == slot.agent.id && entry.wait_id != wait)
    );
    Ok(())
}

/// Restoring a wait whose stored text a new wait would refuse is refused with a
/// fixed text. It holds for tasks, structured options and projects, and nothing
/// is written.
pub async fn wait_reactivate_stored_text_contract(store: Arc<dyn Store>) -> CaseResult {
    const EXPECTED_REFUSAL: &str = "the stored wait text cannot be used again";
    let refused_text = format!("bat_{}", "a".repeat(52));
    assert!(
        board_core::holds_token(&refused_text),
        "the fixture has the refused shape"
    );
    let check_refusal = |what: &str, result: Result<(), StoreError>| -> CaseResult {
        match result {
            Err(StoreError::Invalid(message)) => {
                assert!(
                    !message.contains(&refused_text),
                    "{what}: refusal must not echo the stored text"
                );
                assert!(
                    !message.contains("prompt") && !message.contains("option"),
                    "{what}: refusal must not echo caller text"
                );
                assert_eq!(message, EXPECTED_REFUSAL, "{what}");
                Ok(())
            }
            Ok(()) => Err(StoreError::Internal(format!(
                "{what}: accepted refused stored text"
            ))),
            Err(error) => {
                assert!(
                    !error.to_string().contains(&refused_text),
                    "{what}: error must not echo the stored text"
                );
                Err(error)
            }
        }
    };

    let asker = context_as(store.as_ref(), "stored-text-asker", 700).await?;
    let asker_id = actor_id(&asker)?;
    let target = context_as(store.as_ref(), "stored-text-target", 701).await?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-stored-text", 700).await?.board;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;

    // Plain task wait whose question text is text that a new wait would refuse.
    let plain_task = make_item(&store, board.id, None, "Plain stored text wait", 702)
        .await?
        .item;
    let plain_wait = store
        .set_waiting(
            &asker,
            plain_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse(&format!("prompt {refused_text}"))?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &target,
            plain_task.id,
            CommentBody::parse("Cleared plain wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let before_head = store.head().await?;
    let before_card = store.get_item(plain_task.id).await?.value.card;
    check_refusal(
        "a plain task wait",
        store
            .reactivate_wait(&asker, plain_task.id, plain_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);
    assert_eq!(store.get_item(plain_task.id).await?.value.card, before_card);

    // Structured task wait whose option label is text that a new wait would refuse.
    let option_task = make_item(&store, board.id, None, "Option stored text wait", 703)
        .await?
        .item;
    let (opt_questions, opt_rendered) = board_core::render_wait_questions(vec![WaitQuestion {
        id: "choice".to_owned(),
        header: "Choice".to_owned(),
        question: "Pick one option".to_owned(),
        options: vec![
            WaitOption {
                label: format!("option {refused_text}"),
                description: None,
            },
            WaitOption {
                label: "Safe option".to_owned(),
                description: None,
            },
        ],
        multi_select: false,
        recommended: None,
        context: None,
    }])?;
    let option_wait = store
        .set_waiting(
            &asker,
            option_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: opt_rendered,
                questions: Some(opt_questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &target,
            option_task.id,
            CommentBody::parse("Cleared structured wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let before_head = store.head().await?;
    let before_card = store.get_item(option_task.id).await?.value.card;
    check_refusal(
        "an option label",
        store
            .reactivate_wait(&asker, option_task.id, option_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);
    assert_eq!(
        store.get_item(option_task.id).await?.value.card,
        before_card
    );

    // The late answer of the same cleared wait copies its labels into a new
    // comment: it passes the same check and writes nothing.
    check_refusal(
        "the late answer of the option wait",
        store
            .answer_wait(
                &target,
                option_task.id,
                board_core::AnswerWait {
                    wait: option_wait,
                    answers: vec![WaitAnswer {
                        question_id: "choice".to_owned(),
                        selected: vec![1],
                        freeform: None,
                    }],
                },
                Precondition::default(),
            )
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);

    // The answer of an active wait copies its labels into a new comment as well:
    // it passes the same check, writes nothing, and the wait stays active.
    let active_task = make_item(
        &store,
        board.id,
        None,
        "Active option stored text wait",
        705,
    )
    .await?
    .item;
    let (active_questions, active_rendered) =
        board_core::render_wait_questions(vec![WaitQuestion {
            id: "choice".to_owned(),
            header: "Choice".to_owned(),
            question: "Pick one option".to_owned(),
            options: vec![
                WaitOption {
                    label: format!("option {refused_text}"),
                    description: None,
                },
                WaitOption {
                    label: "Safe option".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            recommended: None,
            context: None,
        }])?;
    let active_wait = store
        .set_waiting(
            &asker,
            active_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: active_rendered,
                questions: Some(active_questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let active_head = store.head().await?;
    let active_card = store.get_item(active_task.id).await?.value.card;
    check_refusal(
        "the answer of an active option wait",
        store
            .answer_wait(
                &target,
                active_task.id,
                board_core::AnswerWait {
                    wait: active_wait,
                    answers: vec![WaitAnswer {
                        question_id: "choice".to_owned(),
                        selected: vec![1],
                        freeform: None,
                    }],
                },
                Precondition::default(),
            )
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, active_head);
    assert_eq!(
        store.get_item(active_task.id).await?.value.card,
        active_card
    );

    let active_key = "reactivate-active-refused";
    let ctx = keyed(asker.clone(), active_key, "reactivate_wait", 41)?;
    check_refusal(
        "an active option wait",
        store
            .reactivate_wait(&ctx, active_task.id, active_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, active_head);
    assert_eq!(
        store.get_item(active_task.id).await?.value.card,
        active_card
    );
    let stored = store
        .lookup_idempotency(
            asker_id,
            &board_core::IdempotencyKey::parse(active_key)?,
            "reactivate_wait",
            &board_core::Fingerprint::from_bytes([41; 32]),
            Timestamp(706),
        )
        .await?;
    assert!(
        stored.is_none(),
        "refused active wait must not record an idempotency row"
    );

    let clean_task = make_item(&store, board.id, None, "Clean active wait", 706)
        .await?
        .item;
    let clean_wait = store
        .set_waiting(
            &asker,
            clean_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Which option should we choose?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let clean_head = store.head().await?;
    let clean_card = store.get_item(clean_task.id).await?.value.card;
    let clean_key = "reactivate-active-clean";
    let ctx = keyed(asker.clone(), clean_key, "reactivate_wait", 42)?;
    let clean_result = store
        .reactivate_wait(&ctx, clean_task.id, clean_wait, Precondition::default())
        .await?;
    assert_eq!(clean_result.value.wait_id, clean_wait);
    assert!(matches!(clean_result.events.as_slice(), []));
    assert_eq!(store.head().await?, clean_head);
    assert_eq!(store.get_item(clean_task.id).await?.value.card, clean_card);
    let clean_stored = store
        .lookup_idempotency(
            asker_id,
            &board_core::IdempotencyKey::parse(clean_key)?,
            "reactivate_wait",
            &board_core::Fingerprint::from_bytes([42; 32]),
            Timestamp(706),
        )
        .await?;
    assert!(
        clean_stored.is_some(),
        "a clean keyed no-op records its result"
    );

    // Structured task wait whose question id is text that a new wait would refuse.
    let id_task = make_item(&store, board.id, None, "Question id stored text wait", 704)
        .await?
        .item;
    let (id_questions, id_rendered) = board_core::render_wait_questions(vec![WaitQuestion {
        id: refused_text.clone(),
        header: "Choice".to_owned(),
        question: "Pick one option".to_owned(),
        options: vec![WaitOption {
            label: "Safe option".to_owned(),
            description: None,
        }],
        multi_select: false,
        recommended: None,
        context: None,
    }])?;
    let id_wait = store
        .set_waiting(
            &asker,
            id_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: id_rendered,
                questions: Some(id_questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &target,
            id_task.id,
            CommentBody::parse("Cleared id wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let before_head = store.head().await?;
    let before_card = store.get_item(id_task.id).await?.value.card;
    check_refusal(
        "a question id",
        store
            .reactivate_wait(&asker, id_task.id, id_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);
    assert_eq!(store.get_item(id_task.id).await?.value.card, before_card);

    // Project plain wait goes through the same check.
    let mut project_input = super::item_input(
        board.id,
        None,
        "Project stored text wait",
        Position::default(),
        None,
        None,
    )?;
    project_input.kind = board_core::ItemKind::Project;
    let project = store
        .create_item(&asker, project_input, None)
        .await?
        .value
        .item;
    let project_wait = store
        .set_waiting(
            &asker,
            project.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse(&format!("prompt {refused_text}"))?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &target,
            project.id,
            CommentBody::parse("Cleared project wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let before_head = store.head().await?;
    let before_card = store.get_item(project.id).await?.value.card;
    check_refusal(
        "a project wait",
        store
            .reactivate_wait(&asker, project.id, project_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);
    assert_eq!(store.get_item(project.id).await?.value.card, before_card);

    let refused_agent = context_as(store.as_ref(), &refused_text, 707).await?;
    let refused_agent_id = actor_id(&refused_agent)?;
    store.join_board(&refused_agent, board.id).await?;

    let asker_task = make_item(&store, board.id, None, "Asker name wait", 708)
        .await?
        .item;
    let asker_wait = store
        .set_waiting(
            &refused_agent,
            asker_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Clean question")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &target,
            asker_task.id,
            CommentBody::parse("Cleared asker name wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let before_head = store.head().await?;
    let before_card = store.get_item(asker_task.id).await?.value.card;
    check_refusal(
        "a restored asker name",
        store
            .reactivate_wait(&asker, asker_task.id, asker_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);
    assert_eq!(store.get_item(asker_task.id).await?.value.card, before_card);

    let target_task = make_item(&store, board.id, None, "Waited-on name wait", 709)
        .await?
        .item;
    let target_wait = store
        .set_waiting(
            &asker,
            target_task.id,
            board_core::SetWaiting {
                agent: refused_agent_id,
                question: WaitingQuestion::parse("Clean question")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &refused_agent,
            target_task.id,
            CommentBody::parse("Cleared waited-on name wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let before_head = store.head().await?;
    let before_card = store.get_item(target_task.id).await?.value.card;
    check_refusal(
        "a waited-on agent name",
        store
            .reactivate_wait(&asker, target_task.id, target_wait, Precondition::default())
            .await
            .map(|_| ()),
    )?;
    assert_eq!(store.head().await?, before_head);
    assert_eq!(
        store.get_item(target_task.id).await?.value.card,
        before_card
    );

    let (clean_questions, clean_rendered) =
        board_core::render_wait_questions(vec![WaitQuestion {
            id: "choice".to_owned(),
            header: "Choice".to_owned(),
            question: "Pick one option".to_owned(),
            options: vec![WaitOption {
                label: "Safe option".to_owned(),
                description: None,
            }],
            multi_select: false,
            recommended: None,
            context: None,
        }])?;
    let clean_answer = |wait| board_core::AnswerWait {
        wait,
        answers: vec![WaitAnswer {
            question_id: "choice".to_owned(),
            selected: vec![0],
            freeform: None,
        }],
    };

    let title_task = make_item(
        &store,
        board.id,
        None,
        &format!("title {refused_text}"),
        710,
    )
    .await?
    .item;
    let key_input = super::item_input(
        board.id,
        None,
        "Clean title with refused key",
        Position::default(),
        None,
        Some(&refused_text),
    )?;
    let key_task = store
        .create_item(
            &asker,
            key_input,
            Some(board_core::Fingerprint::from_bytes([47; 32])),
        )
        .await?
        .value
        .item;
    let mut owner_input = super::item_input(
        board.id,
        None,
        "Clean title with refused owner",
        Position::default(),
        None,
        None,
    )?;
    owner_input.owner = Some(refused_agent_id);
    let owner_task = store
        .create_item(&asker, owner_input, None)
        .await?
        .value
        .item;

    for (what, item_id, ra_key, fp) in [
        (
            "refused item title",
            title_task.id,
            "reactivate-active-refused-title",
            43,
        ),
        (
            "refused item key",
            key_task.id,
            "reactivate-active-refused-key",
            44,
        ),
        (
            "refused item owner name",
            owner_task.id,
            "reactivate-active-refused-owner",
            45,
        ),
    ] {
        let wait = store
            .set_waiting(
                &asker,
                item_id,
                board_core::SetWaiting {
                    agent: target_id,
                    question: clean_rendered.clone(),
                    questions: Some(clean_questions.clone()),
                },
                Precondition::default(),
            )
            .await?
            .value
            .wait_id;
        let before_head = store.head().await?;
        let before_card = store.get_item(item_id).await?.value.card;
        check_refusal(
            &format!("{what}: active answer"),
            store
                .answer_wait(
                    &target,
                    item_id,
                    clean_answer(wait),
                    Precondition::default(),
                )
                .await
                .map(|_| ()),
        )?;
        assert_eq!(
            store.head().await?,
            before_head,
            "{what}: active answer wrote"
        );
        assert_eq!(
            store.get_item(item_id).await?.value.card,
            before_card,
            "{what}: active answer changed item"
        );

        let ra_ctx = keyed(asker.clone(), ra_key, "reactivate_wait", fp)?;
        check_refusal(
            &format!("{what}: active no-op"),
            store
                .reactivate_wait(&ra_ctx, item_id, wait, Precondition::default())
                .await
                .map(|_| ()),
        )?;
        assert_eq!(
            store.head().await?,
            before_head,
            "{what}: active no-op wrote"
        );
        assert_eq!(
            store.get_item(item_id).await?.value.card,
            before_card,
            "{what}: active no-op changed item"
        );
        let ra_stored = store
            .lookup_idempotency(
                asker_id,
                &board_core::IdempotencyKey::parse(ra_key)?,
                "reactivate_wait",
                &board_core::Fingerprint::from_bytes([fp; 32]),
                Timestamp(715),
            )
            .await?;
        assert!(
            ra_stored.is_none(),
            "{what}: refused active no-op recorded an idempotency row"
        );

        store
            .add_comment(
                &target,
                item_id,
                CommentBody::parse("Cleared clean wait")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        let cleared_head = store.head().await?;
        let cleared_card = store.get_item(item_id).await?.value.card;
        check_refusal(
            &format!("{what}: reactivation"),
            store
                .reactivate_wait(&asker, item_id, wait, Precondition::default())
                .await
                .map(|_| ()),
        )?;
        assert_eq!(
            store.head().await?,
            cleared_head,
            "{what}: reactivation wrote"
        );
        assert_eq!(
            store.get_item(item_id).await?.value.card,
            cleared_card,
            "{what}: reactivation changed item"
        );

        check_refusal(
            &format!("{what}: late answer"),
            store
                .answer_wait(
                    &target,
                    item_id,
                    clean_answer(wait),
                    Precondition::default(),
                )
                .await
                .map(|_| ()),
        )?;
        assert_eq!(
            store.head().await?,
            cleared_head,
            "{what}: late answer wrote"
        );
        assert_eq!(
            store.get_item(item_id).await?.value.card,
            cleared_card,
            "{what}: late answer changed item"
        );
    }

    let actor_task = make_item(&store, board.id, None, "Clean wait for refused actor", 713)
        .await?
        .item;
    let actor_wait = store
        .set_waiting(
            &asker,
            actor_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: clean_rendered,
                questions: Some(clean_questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let before_head = store.head().await?;
    let before_card = store.get_item(actor_task.id).await?.value.card;
    let actor_ra_key = "reactivate-active-refused-actor";
    let actor_ra_ctx = keyed(refused_agent.clone(), actor_ra_key, "reactivate_wait", 46)?;
    check_refusal(
        "refused acting member: active no-op",
        store
            .reactivate_wait(
                &actor_ra_ctx,
                actor_task.id,
                actor_wait,
                Precondition::default(),
            )
            .await
            .map(|_| ()),
    )?;
    assert_eq!(
        store.head().await?,
        before_head,
        "refused acting member: active no-op wrote"
    );
    assert_eq!(
        store.get_item(actor_task.id).await?.value.card,
        before_card,
        "refused acting member: active no-op changed item"
    );
    let actor_ra_stored = store
        .lookup_idempotency(
            refused_agent_id,
            &board_core::IdempotencyKey::parse(actor_ra_key)?,
            "reactivate_wait",
            &board_core::Fingerprint::from_bytes([46; 32]),
            Timestamp(715),
        )
        .await?;
    assert!(
        actor_ra_stored.is_none(),
        "refused acting member: active no-op recorded an idempotency row"
    );
    store
        .add_comment(
            &target,
            actor_task.id,
            CommentBody::parse("Cleared actor wait")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let cleared_head = store.head().await?;
    let cleared_card = store.get_item(actor_task.id).await?.value.card;
    check_refusal(
        "refused acting member: reactivation",
        store
            .reactivate_wait(
                &refused_agent,
                actor_task.id,
                actor_wait,
                Precondition::default(),
            )
            .await
            .map(|_| ()),
    )?;
    assert_eq!(
        store.head().await?,
        cleared_head,
        "refused acting member: reactivation wrote"
    );
    assert_eq!(
        store.get_item(actor_task.id).await?.value.card,
        cleared_card,
        "refused acting member: reactivation changed item"
    );
    Ok(())
}

async fn expiring_context(
    store: &dyn Store,
    name: &str,
    kind: AgentKind,
    now: i64,
    ttl_secs: u64,
    tag: u8,
) -> CaseResult<WriteCtx> {
    let name = AgentName::parse(name)?;
    let mut bytes = [0; 32];
    for (index, byte) in name.as_str().bytes().enumerate() {
        bytes[index % bytes.len()] ^= byte;
    }
    bytes[31] ^= tag;
    let token_digest = TokenDigest::new(bytes);
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let agent = store
        .register_agent(
            &admin,
            NewAgent {
                name,
                kind,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: Some(ttl_secs),
            },
            token_digest,
        )
        .await?
        .value;
    Ok(WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef {
                id: agent.id,
                name: agent.name,
                presence: None,
            },
            token_digest,
        },
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    })
}

/// Expiring a non-human wait target marks active waits once and notifies only
/// the asker without echoing question text; cleared, answered and human waits
/// are skipped.
pub async fn wait_target_expired_contract(store: Arc<dyn Store>) -> CaseResult {
    const EXPIRED_TARGET_REFUSAL: &str = "owners, subscribers and waited-on agents must be active";
    let base_now = Timestamp::now().0;
    let expires_at = Timestamp(base_now + 60_000);

    let asker = context_as(store.as_ref(), "exp-wait-asker", base_now).await?;
    let asker_id = actor_id(&asker)?;
    let owner = context_as(store.as_ref(), "exp-wait-owner", base_now + 1).await?;
    let owner_id = actor_id(&owner)?;
    let subscriber = context_as(store.as_ref(), "exp-wait-sub", base_now + 2).await?;
    let subscriber_id = actor_id(&subscriber)?;
    let live_target = context_as(store.as_ref(), "exp-wait-live", base_now + 3).await?;
    let live_target_id = actor_id(&live_target)?;
    let pick_target = expiring_context(
        store.as_ref(),
        "exp-pick-target",
        AgentKind::Agent,
        base_now,
        60,
        1,
    )
    .await?;
    let pick_target_id = actor_id(&pick_target)?;
    let sweep_target = expiring_context(
        store.as_ref(),
        "exp-sweep-target",
        AgentKind::Agent,
        base_now,
        60,
        2,
    )
    .await?;
    let sweep_target_id = actor_id(&sweep_target)?;

    let board = make_board(&store, "wait-target-expired", base_now)
        .await?
        .board;
    for member in [
        &asker,
        &owner,
        &subscriber,
        &live_target,
        &pick_target,
        &sweep_target,
    ] {
        store.join_board(member, board.id).await?;
    }

    // Pick check before any sweep: an agent whose expiry has passed is refused
    // by set_waiting and reactivate_wait, while a live agent is accepted.
    let pick_item = make_item(&store, board.id, None, "Pick check task", base_now + 4)
        .await?
        .item;
    let pick_wait_id = store
        .set_waiting(
            &asker,
            pick_item.id,
            board_core::SetWaiting {
                agent: pick_target_id,
                question: WaitingQuestion::parse("Can you review this?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .add_comment(
            &pick_target,
            pick_item.id,
            CommentBody::parse("Clearing before expiry")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let asker_after = WriteCtx {
        now: expires_at,
        ..asker.clone()
    };
    let set_refused = store
        .set_waiting(
            &asker_after,
            pick_item.id,
            board_core::SetWaiting {
                agent: pick_target_id,
                question: WaitingQuestion::parse("Too late to ask")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await;
    assert!(
        matches!(
            &set_refused,
            Err(StoreError::Invalid(message)) if message == EXPIRED_TARGET_REFUSAL
        ),
        "expected invalid refusal for expired target in set_waiting, got {set_refused:?}"
    );
    let reactivate_refused = store
        .reactivate_wait(
            &asker_after,
            pick_item.id,
            pick_wait_id,
            Precondition::default(),
        )
        .await;
    assert!(
        matches!(
            &reactivate_refused,
            Err(StoreError::Invalid(message)) if message == EXPIRED_TARGET_REFUSAL
        ),
        "expected invalid refusal for expired target in reactivate_wait, got {reactivate_refused:?}"
    );
    store
        .set_waiting(
            &asker_after,
            pick_item.id,
            board_core::SetWaiting {
                agent: live_target_id,
                question: WaitingQuestion::parse("Live target still works")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;

    // Sweep marks: one active wait on the expiring agent, plus a cleared wait
    // and an answered wait that must not receive events.
    let active_task = make_item(&store, board.id, None, "Active wait task", base_now + 5)
        .await?
        .item;
    store
        .set_owner(
            &asker,
            active_task.id,
            board_core::SetOwner {
                owner: Some(owner_id),
                ..board_core::SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .add_subscribers(
            &asker,
            active_task.id,
            vec![subscriber_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let secret_question = "Question text for the notice check";
    store
        .set_waiting(
            &asker,
            active_task.id,
            board_core::SetWaiting {
                agent: sweep_target_id,
                question: WaitingQuestion::parse(secret_question)?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;

    let cleared_task = make_item(&store, board.id, None, "Cleared wait task", base_now + 6)
        .await?
        .item;
    store
        .set_waiting(
            &asker,
            cleared_task.id,
            board_core::SetWaiting {
                agent: sweep_target_id,
                question: WaitingQuestion::parse("Will be cleared")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    store
        .add_comment(
            &sweep_target,
            cleared_task.id,
            CommentBody::parse("Cleared by comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;

    let answered_task = make_item(&store, board.id, None, "Answered wait task", base_now + 7)
        .await?
        .item;
    let (questions, rendered) = board_core::render_wait_questions(structured_questions())?;
    let answered_wait_id = store
        .set_waiting(
            &asker,
            answered_task.id,
            board_core::SetWaiting {
                agent: sweep_target_id,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .answer_wait(
            &sweep_target,
            answered_task.id,
            board_core::AnswerWait {
                wait: answered_wait_id,
                answers: structured_answers(),
            },
            Precondition::default(),
        )
        .await?;

    for recipient in [&asker, &owner, &subscriber, &sweep_target] {
        store.mark_read(recipient, None).await?;
    }
    let before_card = store.get_item(active_task.id).await?.value.card;
    let admin_sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: expires_at,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let swept = store.expire_agents(&admin_sweep, 10).await?;
    assert!(swept.value.contains(&sweep_target_id));
    // The marker and the disable are one write: the events of this call hold
    // the marker of the active wait and the update of the disabled agent.
    assert!(swept.events.iter().any(|event| matches!(
        &event.body,
        EventBody::AgentUpdated { agent }
            if agent.id == sweep_target_id
                && agent.state == board_core::AgentState::Disabled
    )));

    let after_card = store.get_item(active_task.id).await?.value.card;
    assert_eq!(after_card.version, before_card.version);
    assert_eq!(after_card.wait_id, before_card.wait_id);
    assert_eq!(after_card.waiting_on, before_card.waiting_on);
    assert_eq!(after_card.waiting_question, before_card.waiting_question);

    let updated_events: Vec<_> = swept
        .events
        .iter()
        .filter(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
        .collect();
    assert_eq!(updated_events.len(), 1);
    assert!(matches!(
        &updated_events[0].body,
        EventBody::ItemUpdated {
            item,
            fields,
            changes: Some(changes), ..
        } if item.id == active_task.id
            && fields == &["waiting_on"]
            && changes.iter().any(|change| matches!(
                change,
                ItemChange::WaitingOn {
                    from: Some(from),
                    to: Some(to),
                    comment: None,
                    answers: None,
                    reactivated: false,
                    target_expired: true,
                    ..
                } if from == to
                    && to.agent.id == sweep_target_id
                    && to.wait_id == before_card.wait_id
            ))
    ));
    assert!(
        !swept
            .events
            .iter()
            .any(|event| event.item == Some(cleared_task.id)),
        "cleared wait must not receive a target_expired event"
    );
    assert!(
        !swept
            .events
            .iter()
            .any(|event| event.item == Some(answered_task.id)),
        "answered wait must not receive a target_expired event"
    );

    let asker_notices = store
        .list_inbox(
            asker_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(asker_notices.items.len(), 1);
    assert_eq!(
        asker_notices.items[0]
            .subject
            .as_ref()
            .map(MessageSubject::as_str),
        Some("Wait target expired")
    );
    let notice_body = asker_notices.items[0].body.as_str();
    assert_eq!(
        notice_body,
        format!(
            "@exp-sweep-target cannot answer the wait on {}#{}: its credential expired. Ask another agent or clear the wait.",
            board.slug, active_task.number
        )
    );
    assert!(!notice_body.contains(secret_question));
    assert_eq!(
        asker_notices.items[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.item),
        Some(active_task.id)
    );
    assert!(
        !asker_notices.items[0]
            .subject
            .as_ref()
            .is_some_and(|subject| subject.as_str().contains(secret_question))
    );
    for bystander in [sweep_target_id, owner_id, subscriber_id] {
        assert_eq!(
            unread_topic_count(store.as_ref(), bystander, Topic::WaitingOn).await?,
            0
        );
    }

    // Second sweep writes no event and no notice.
    let before_second_head = store.head().await?;
    let second = store.expire_agents(&admin_sweep, 10).await?;
    assert!(matches!(second.value.as_slice(), []));
    assert!(matches!(second.events.as_slice(), []));
    assert_eq!(store.head().await?, before_second_head);
    assert_eq!(
        unread_topic_count(store.as_ref(), asker_id, Topic::WaitingOn).await?,
        1
    );

    // Deleting the item scrubs the notice that refers to it.
    store
        .delete_item(
            &asker,
            active_task.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let scrubbed = store
        .list_inbox(
            asker_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    let about_the_item: Vec<_> = scrubbed
        .items
        .iter()
        .filter(|message| {
            message
                .reference
                .as_ref()
                .and_then(|reference| reference.item)
                == Some(active_task.id)
        })
        .collect();
    assert_eq!(about_the_item.len(), 1);
    assert_eq!(about_the_item[0].body.as_str(), "(deleted item)");
    assert_eq!(
        about_the_item[0]
            .subject
            .as_ref()
            .map(MessageSubject::as_str),
        Some("(deleted item)")
    );

    // Human target is skipped by the sweep mark.
    let human_now = base_now + 100_000;
    let human_expires_at = Timestamp(human_now + 60_000);
    let human_target = expiring_context(
        store.as_ref(),
        "exp-human-target",
        AgentKind::Human,
        human_now,
        60,
        3,
    )
    .await?;
    let human_target_id = actor_id(&human_target)?;
    let human_task = make_item(&store, board.id, None, "Human wait task", human_now + 1)
        .await?
        .item;
    let asker_human = WriteCtx {
        now: Timestamp(human_now + 2),
        ..asker.clone()
    };
    store
        .set_waiting(
            &asker_human,
            human_task.id,
            board_core::SetWaiting {
                agent: human_target_id,
                question: WaitingQuestion::parse("Waiting on a human")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    store.mark_read(&asker_human, None).await?;
    let before_human_card = store.get_item(human_task.id).await?.value.card;
    let admin_human_sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: human_expires_at,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let swept_human = store.expire_agents(&admin_human_sweep, 10).await?;
    assert!(swept_human.value.contains(&human_target_id));
    assert!(
        !swept_human
            .events
            .iter()
            .any(|event| event.item == Some(human_task.id)),
        "human wait target must be skipped"
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), asker_id, Topic::WaitingOn).await?,
        0
    );
    assert_eq!(
        store.get_item(human_task.id).await?.value.card,
        before_human_card
    );
    Ok(())
}

/// A wait whose stored text or card fields the guard refuses is skipped by the sweep.
pub async fn wait_target_expired_stored_text_contract(store: Arc<dyn Store>) -> CaseResult {
    let refused_text = format!("bat_{}", "a".repeat(52));
    assert!(
        board_core::holds_token(&refused_text),
        "the fixture has the refused shape"
    );
    let base_now = Timestamp::now().0;
    let expires_at = Timestamp(base_now + 60_000);
    let asker = context_as(store.as_ref(), "exp-stored-asker", base_now).await?;
    let asker_id = actor_id(&asker)?;
    let target = expiring_context(
        store.as_ref(),
        "exp-stored-target",
        AgentKind::Agent,
        base_now,
        60,
        4,
    )
    .await?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-expired-stored", base_now)
        .await?
        .board;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;

    let refused_task = make_item(&store, board.id, None, "Refused stored wait", base_now + 1)
        .await?
        .item;
    store
        .set_waiting(
            &asker,
            refused_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse(&format!("prompt {refused_text}"))?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let field_refused_task = make_item(&store, board.id, None, "Refused field wait", base_now + 2)
        .await?
        .item;
    store
        .update_item(
            &asker,
            field_refused_task.id,
            ItemPatch {
                set_fields: board_core::ItemFields::from([(
                    board_core::FieldKey::parse("note")?,
                    board_core::FieldValue::parse(&format!("field {refused_text}"))?,
                )]),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .set_waiting(
            &asker,
            field_refused_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Waiting on field task?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let clean_task = make_item(&store, board.id, None, "Clean stored wait", base_now + 3)
        .await?
        .item;
    store
        .set_waiting(
            &asker,
            clean_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Still waiting?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    store.mark_read(&asker, None).await?;
    let before_refused = store.get_item(refused_task.id).await?.value.card;
    let before_field_refused = store.get_item(field_refused_task.id).await?.value.card;

    let admin_sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: expires_at,
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let swept = store.expire_agents(&admin_sweep, 10).await?;
    assert!(swept.value.contains(&target_id));
    assert!(
        !swept
            .events
            .iter()
            .any(|event| event.item == Some(refused_task.id)),
        "the skipped wait has no new event"
    );
    assert_eq!(
        store.get_item(refused_task.id).await?.value.card,
        before_refused
    );
    assert!(
        !swept
            .events
            .iter()
            .any(|event| event.item == Some(field_refused_task.id)),
        "the skipped wait has no new event"
    );
    assert_eq!(
        store.get_item(field_refused_task.id).await?.value.card,
        before_field_refused
    );
    assert!(swept.events.iter().any(|event| matches!(
        &event.body,
        EventBody::ItemUpdated {
            item,
            changes: Some(changes),
            ..
        } if item.id == clean_task.id
            && changes.iter().any(|change| matches!(
                change,
                ItemChange::WaitingOn {
                    target_expired: true,
                    ..
                }
            ))
    )));

    let notices = store
        .list_inbox(
            asker_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(notices.items.len(), 1);
    assert_eq!(
        notices.items[0]
            .subject
            .as_ref()
            .map(MessageSubject::as_str),
        Some("Wait target expired")
    );
    assert!(
        notices.items[0]
            .body
            .as_str()
            .contains(&format!("wait on {}#{}:", board.slug, clean_task.number))
    );
    assert_eq!(
        notices.items[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.item),
        Some(clean_task.id)
    );
    assert!(!notices.items[0].body.as_str().contains(&refused_text));
    Ok(())
}

/// Clearing a wait and sweeping its expiring target in any order leaves no
/// marker after the clear and ends with the wait cleared.
pub async fn wait_target_expired_concurrency_contract(store: Arc<dyn Store>) -> CaseResult {
    fn split_wait_events<'a>(
        events: impl IntoIterator<Item = &'a board_core::Event>,
    ) -> (Vec<board_core::Seq>, Vec<board_core::Seq>) {
        let mut markers = Vec::new();
        let mut clears = Vec::new();
        for event in events {
            let EventBody::ItemUpdated {
                changes: Some(changes),
                ..
            } = &event.body
            else {
                continue;
            };
            for change in changes {
                match change {
                    ItemChange::WaitingOn {
                        from: Some(from),
                        to: Some(to),
                        target_expired: true,
                        ..
                    } if from == to => markers.push(event.seq),
                    ItemChange::WaitingOn {
                        from: Some(_),
                        to: None,
                        target_expired: false,
                        ..
                    } => clears.push(event.seq),
                    _ => {}
                }
            }
        }
        (markers, clears)
    }

    let base_now = Timestamp::now().0;
    let expires_at = Timestamp(base_now + 3_600_000);
    let asker = context_as(store.as_ref(), "exp-race-asker", base_now).await?;
    let asker_id = actor_id(&asker)?;
    let board = make_board(&store, "wait-expired-race", base_now)
        .await?
        .board;
    store.join_board(&asker, board.id).await?;
    let admin_sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: expires_at,
        idempotency: None,
        surface: None,
        client_session: None,
    };

    // Pinned order 1: clear by the target's comment, then sweep.
    let comment_target = expiring_context(
        store.as_ref(),
        "exp-race-comment-first",
        AgentKind::Agent,
        base_now,
        3600,
        11,
    )
    .await?;
    let comment_target_id = actor_id(&comment_target)?;
    store.join_board(&comment_target, board.id).await?;
    let comment_item = make_item(&store, board.id, None, "Clear then sweep", base_now + 1)
        .await?
        .item;
    store
        .set_waiting(
            &asker,
            comment_item.id,
            board_core::SetWaiting {
                agent: comment_target_id,
                question: WaitingQuestion::parse("Can you answer before expiry?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    store.mark_read(&asker, None).await?;
    store
        .add_comment(
            &comment_target,
            comment_item.id,
            CommentBody::parse("Answering before the sweep")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store.expire_agents(&admin_sweep, 10).await?;
    let history = store
        .item_history(comment_item.id, PageRequest::first())
        .await?
        .items;
    let (markers, clears) = split_wait_events(history.iter());
    assert!(matches!(markers.as_slice(), []));
    assert_eq!(clears.len(), 1);
    let notices = store
        .list_inbox(
            asker_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .filter(|message| {
            message
                .body
                .as_str()
                .contains(&format!("wait on {}#{}:", board.slug, comment_item.number))
                && message.subject.as_ref().map(MessageSubject::as_str)
                    == Some("Wait target expired")
        })
        .count();
    assert_eq!(notices, 0);
    assert_eq!(
        store.get_item(comment_item.id).await?.value.card.waiting_on,
        None
    );

    // Pinned order 2: sweep, then clear.
    let sweep_target = expiring_context(
        store.as_ref(),
        "exp-race-sweep-first",
        AgentKind::Agent,
        base_now,
        3600,
        12,
    )
    .await?;
    let sweep_target_id = actor_id(&sweep_target)?;
    store.join_board(&sweep_target, board.id).await?;
    let sweep_item = make_item(&store, board.id, None, "Sweep then clear", base_now + 2)
        .await?
        .item;
    let sweep_wait_id = store
        .set_waiting(
            &asker,
            sweep_item.id,
            board_core::SetWaiting {
                agent: sweep_target_id,
                question: WaitingQuestion::parse("Will expire before clear")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store.mark_read(&asker, None).await?;
    store.expire_agents(&admin_sweep, 10).await?;
    store
        .clear_waiting(
            &asker,
            sweep_item.id,
            sweep_wait_id,
            Precondition::default(),
        )
        .await?;
    let history = store
        .item_history(sweep_item.id, PageRequest::first())
        .await?
        .items;
    let (markers, clears) = split_wait_events(history.iter());
    assert_eq!(markers.len(), 1);
    assert_eq!(clears.len(), 1);
    assert!(markers[0] < clears[0]);
    let notices = store
        .list_inbox(
            asker_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .filter(|message| {
            message
                .body
                .as_str()
                .contains(&format!("wait on {}#{}:", board.slug, sweep_item.number))
                && message.subject.as_ref().map(MessageSubject::as_str)
                    == Some("Wait target expired")
        })
        .count();
    assert_eq!(notices, 1);
    assert_eq!(
        store.get_item(sweep_item.id).await?.value.card.waiting_on,
        None
    );

    // Thirty concurrent rounds racing clear against the expiry sweep.
    for round in 0_u8..30 {
        // A fresh time for each round: the target expires an hour after it, so
        // a slow round never sets a wait on an agent that has expired.
        let round_now = Timestamp::now().0;
        let target = expiring_context(
            store.as_ref(),
            &format!("exp-race-t-{round}"),
            AgentKind::Agent,
            round_now,
            3600,
            20 + round,
        )
        .await?;
        let target_id = actor_id(&target)?;
        store.join_board(&target, board.id).await?;
        let item = make_item(
            &store,
            board.id,
            None,
            &format!("Race wait {round}"),
            round_now + 10,
        )
        .await?
        .item;
        let wait_id = store
            .set_waiting(
                &asker,
                item.id,
                board_core::SetWaiting {
                    agent: target_id,
                    question: WaitingQuestion::parse(&format!("Race question {round}?"))?,
                    questions: None,
                },
                Precondition::default(),
            )
            .await?
            .value
            .wait_id;
        store.mark_read(&asker, None).await?;

        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let clear_task = {
            let barrier = Arc::clone(&barrier);
            let store = Arc::clone(&store);
            let asker = asker.clone();
            let item_id = item.id;
            tokio::spawn(async move {
                barrier.wait().await;
                store
                    .clear_waiting(&asker, item_id, wait_id, Precondition::default())
                    .await
            })
        };
        let sweep_task = {
            let barrier = Arc::clone(&barrier);
            let store = Arc::clone(&store);
            let admin_sweep = WriteCtx {
                now: Timestamp(round_now + 3_600_000),
                ..admin_sweep.clone()
            };
            tokio::spawn(async move {
                barrier.wait().await;
                store.expire_agents(&admin_sweep, 10).await
            })
        };
        let cleared = clear_task
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))??;
        let swept = sweep_task
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))??;
        let disable_seq = swept
            .events
            .iter()
            .find_map(|event| match &event.body {
                EventBody::AgentUpdated { agent } if agent.id == target_id => Some(event.seq),
                _ => None,
            })
            .ok_or_else(|| StoreError::Internal("the sweep did not disable the target".into()))?;
        let committed_clear = split_wait_events(cleared.events.iter().map(|event| &**event))
            .1
            .first()
            .copied()
            .ok_or_else(|| StoreError::Internal("the clear wrote no event".into()))?;

        let history = store
            .item_history(item.id, PageRequest::first())
            .await?
            .items;
        let (markers, clears) = split_wait_events(history.iter());
        assert_eq!(clears.len(), 1, "round {round}: expected one clear event");
        assert!(
            markers.len() <= 1,
            "round {round}: expected at most one marker"
        );
        let clear_seq = clears[0];
        assert_eq!(clear_seq, committed_clear, "round {round}: the clear event");
        // A marker exists exactly when the sweep committed after the wait was
        // set and before the clear.
        assert_eq!(
            markers.len(),
            usize::from(disable_seq < clear_seq),
            "round {round}: a marker exists exactly when the sweep committed first"
        );
        for &marker_seq in &markers {
            assert!(
                marker_seq < clear_seq,
                "round {round}: marker must precede clear"
            );
        }
        let notices = store
            .list_inbox(
                asker_id,
                InboxFilter {
                    topic: Some(Topic::WaitingOn),
                    unread_only: true,
                    ..InboxFilter::default()
                },
                PageRequest::first(),
            )
            .await?
            .items
            .into_iter()
            .filter(|message| {
                message
                    .body
                    .as_str()
                    .contains(&format!("wait on {}#{}:", board.slug, item.number))
                    && message.subject.as_ref().map(MessageSubject::as_str)
                        == Some("Wait target expired")
            })
            .count();
        assert_eq!(
            notices,
            markers.len(),
            "round {round}: notice count must match marker count"
        );
        assert!(notices <= 1, "round {round}: at most one expired notice");
        assert_eq!(
            store.get_item(item.id).await?.value.card.waiting_on,
            None,
            "round {round}: card must end with no wait"
        );
    }
    Ok(())
}

/// Deleting a structured answer comment removes its text while keeping the
/// wait answered, so it cannot be reactivated or answered again and a second
/// delete leaves the rewritten event unchanged.
pub async fn wait_answered_comment_delete_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "answered-del-asker", 720).await?;
    let target = context_as(store.as_ref(), "answered-del-target", 721).await?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-answered-delete", 720).await?.board;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;
    let item = make_item(&store, board.id, None, "Answered delete", 722)
        .await?
        .item;

    let (questions, rendered) = board_core::render_wait_questions(structured_questions())?;
    let wait = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: target_id,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("structured wait has no id".into()))?;
    let answer_comment = store
        .answer_wait(
            &target,
            item.id,
            board_core::AnswerWait {
                wait: Some(wait),
                answers: structured_answers(),
            },
            Precondition::default(),
        )
        .await?
        .value
        .comment
        .id;

    store.delete_comment(&target, answer_comment).await?;

    let view = store
        .get_wait(item.id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("answered wait missing after delete".into()))?;
    assert_eq!(view.state, board_core::WaitState::Answered);
    assert_eq!(view.wait_id, wait);
    assert_eq!(view.comment, Some(answer_comment));

    assert!(matches!(
        store
            .reactivate_wait(&asker, item.id, None, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert!(matches!(
        store
            .reactivate_wait(&asker, item.id, Some(wait), Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert!(matches!(
        store
            .answer_wait(
                &target,
                item.id,
                board_core::AnswerWait {
                    wait: Some(wait),
                    answers: structured_answers(),
                },
                Precondition::default(),
            )
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));

    let find_answer_event = |events: &[board_core::Event]| -> CaseResult<board_core::Event> {
        events
            .iter()
            .find(|event| {
                matches!(
                    &event.body,
                    EventBody::ItemUpdated {
                        changes: Some(changes),
                        ..
                    } if changes.iter().any(|change| matches!(
                        change,
                        ItemChange::WaitingOn {
                            comment: Some(comment),
                            ..
                        } if *comment == answer_comment
                    ))
                )
            })
            .cloned()
            .ok_or_else(|| StoreError::Internal("answer wait-clear event missing".into()))
    };

    let first_events = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items;
    let first_event = find_answer_event(&first_events)?;
    assert!(first_event.redacted);
    assert!(matches!(
        &first_event.body,
        EventBody::ItemUpdated {
            changes: Some(changes),
            ..
        } if changes.iter().any(|change| matches!(
            change,
            ItemChange::WaitingOn {
                comment: Some(comment),
                answers: Some(answers),
                ..
            } if *comment == answer_comment && answers.is_empty()
        ))
    ));

    // A second delete leaves the rewritten event identical.
    store.delete_comment(&target, answer_comment).await?;
    let second_events = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items;
    let second_event = find_answer_event(&second_events)?;
    assert_eq!(second_event, first_event);
    Ok(())
}

/// A custom item field named `field` with the value `waiting_on` does not hide
/// a cleared wait from `get_wait` or `reactivate_wait`.
pub async fn wait_lookup_ignores_custom_field_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "field-lookup-asker", 740).await?;
    let target = context_as(store.as_ref(), "field-lookup-target", 741).await?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-custom-field", 740).await?.board;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;
    let item = make_item(&store, board.id, None, "Custom field wait", 742)
        .await?
        .item;

    let wait = store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Ready to proceed?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id
        .ok_or_else(|| StoreError::Internal("wait has no id".into()))?;
    store
        .clear_waiting(&target, item.id, Some(wait), Precondition::default())
        .await?;

    let mut set_fields = board_core::ItemFields::new();
    set_fields.insert(
        board_core::FieldKey::parse("field")?,
        board_core::FieldValue::parse("waiting_on")?,
    );
    store
        .update_item(
            &asker,
            item.id,
            ItemPatch {
                set_fields,
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;

    let view = store
        .get_wait(item.id)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("custom field hid cleared wait".into()))?;
    assert_eq!(view.state, board_core::WaitState::Cleared);
    assert_eq!(view.wait_id, wait);

    let restored = store
        .reactivate_wait(&asker, item.id, Some(wait), Precondition::default())
        .await?
        .value;
    assert_eq!(restored.wait_id, Some(wait));
    assert_eq!(
        restored.waiting_on.as_ref().map(|agent| agent.id),
        Some(target_id)
    );
    Ok(())
}

/// A duplicate item is refused by `reactivate_wait` with `wait_cleared` even
/// when it has an active wait, and nothing is written.
pub async fn wait_reactivate_duplicate_active_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context_as(store.as_ref(), "dup-wait-asker", 760).await?;
    let target = context_as(store.as_ref(), "dup-wait-target", 761).await?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-duplicate-active", 760)
        .await?
        .board;
    store.join_board(&asker, board.id).await?;
    store.join_board(&target, board.id).await?;
    let canonical = make_item(&store, board.id, None, "Canonical task", 762)
        .await?
        .item;
    let duplicate = make_item(&store, board.id, None, "Duplicate task", 763)
        .await?
        .item;

    store
        .mark_duplicate(
            &asker,
            duplicate.id,
            canonical.id,
            board_core::MarkDuplicate {
                repoint_deps: false,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    let waiting = store
        .set_waiting(
            &asker,
            duplicate.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Question on duplicate?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value;
    assert!(waiting.duplicate_of.is_some());
    assert!(waiting.waiting_on.is_some());
    let wait = waiting.wait_id;

    let before_head = store.head().await?;
    let before_card = store.get_item(duplicate.id).await?.value.card;
    assert!(matches!(
        store
            .reactivate_wait(&asker, duplicate.id, None, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert!(matches!(
        store
            .reactivate_wait(&asker, duplicate.id, wait, Precondition::default())
            .await,
        Err(StoreError::Conflict(ConflictReason::WaitCleared))
    ));
    assert_eq!(store.head().await?, before_head);
    assert_eq!(store.get_item(duplicate.id).await?.value.card, before_card);
    Ok(())
}

pub async fn multi_wait_duplicate_contract(store: Arc<dyn Store>) -> CaseResult {
    let asker = context(store.as_ref(), 760).await?;
    let board = make_board(&store, "mw-dup", 760).await?.board.id;
    let source = make_item(&store, board, None, "Source", 762).await?.item.id;
    let copy = make_item(&store, board, None, "Copy", 763).await?.item.id;
    let pre = Precondition::default();
    let group = (0..7)
        .map(|index| WaitQuestion {
            id: format!("part-{index}"),
            question: "\"".repeat(2000),
            ..structured_questions()[0].clone()
        })
        .collect();
    let (questions, question) = board_core::render_wait_questions(group)?;
    for index in 0..32 {
        let agent = super::owner(store.as_ref(), &format!("duplicate-recipient-{index}")).await?;
        let ask = board_core::SetWaiting {
            agent,
            question: question.clone(),
            questions: Some(questions.clone()),
        };
        store
            .set_waiting_with_replace(&asker, copy, ask, None, pre)
            .await?;
    }
    let card = store.get_item(copy).await?.value.card;
    let mut waits = card.waits;
    assert_eq!(waits.len(), 32);
    let resume = Some(waits[0].wait_id);
    let target = context_as(store.as_ref(), waits[1].agent.name.as_str(), 764).await?;
    let answer = board_core::AnswerWait {
        wait: Some(waits[1].wait_id),
        answers: questions
            .iter()
            .map(|part| WaitAnswer {
                question_id: part.id.clone(),
                selected: vec![0],
                freeform: None,
            })
            .collect(),
    };
    let options = MarkDuplicate {
        repoint_deps: false,
        message: None,
        precondition: pre,
    };
    let marked = store.mark_duplicate(&asker, copy, source, options).await?;
    let transition = marked
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemMoved { .. }))
        .ok_or_else(|| StoreError::Internal("missing duplicate move".into()))?;
    let size = serde_json::to_vec(transition.as_ref())
        .map_err(|error| StoreError::Internal(error.to_string()))?
        .len();
    assert!(size < 1024 * 1024, "duplicate event: {size} bytes");
    let preview = board_core::wait_question_preview(question.as_str()).0;
    if let EventBody::ItemMoved { changes, .. } = &transition.body {
        let changes = changes.as_deref().unwrap_or_default();
        for change in changes {
            if let ItemChange::WaitingOn {
                from: Some(from),
                clear_kind: Some(board_core::WaitClearKind::Duplicate),
                ..
            } = change
            {
                assert_eq!(from.question, preview);
                assert_eq!(from.questions, None);
                waits.retain(|entry| Some(entry.wait_id) != from.wait_id);
            }
        }
    }
    assert_eq!(waits, []);
    let ended = store
        .get_wait(copy)
        .await?
        .wait
        .ok_or_else(|| StoreError::Internal("missing ended wait".into()))?;
    assert_eq!(ended.questions, Some(questions));
    assert_eq!(ended.state, board_core::WaitState::Cleared);
    assert_eq!(ended.clear_kind, Some(board_core::WaitClearKind::Duplicate));
    let open = MoveTo {
        status: card.status_id,
        position: Position::Bottom,
    };
    store.move_item(&asker, copy, open, None, pre).await?;
    let active = store.reactivate_wait(&asker, copy, resume, pre).await;
    let late = store.answer_wait(&target, copy, answer, pre).await;
    assert_eq!([active.is_ok(), late.is_ok()], [true, true]);
    assert_eq!(active?.value.wait_id, resume);
    assert!(late?.value.comment.structured.is_some());
    Ok(())
}

/// Restoring a structured wait whose attachment context belongs to another
/// board after the item moved is refused with the same error as `set_waiting`.
pub async fn wait_reactivate_attachment_context_board_contract(
    store: Arc<dyn Store>,
) -> CaseResult {
    let actor = context(store.as_ref(), 780).await?;
    let target = context_as(store.as_ref(), "att-move-target", 781).await?;
    let target_id = actor_id(&target)?;
    let board_a = make_board(&store, "wait-att-board-a", 780).await?.board;
    let board_b = make_board(&store, "wait-att-board-b", 781).await?.board;
    store.join_board(&target, board_a.id).await?;
    store.join_board(&target, board_b.id).await?;

    // Put the attachment on a sibling item on board A so moving `item` to
    // board B leaves the attachment on board A.
    let holder = make_item(&store, board_a.id, None, "Attachment holder", 782)
        .await?
        .item;
    let attachment = store
        .add_attachment(
            &actor,
            super::attachments::attachment_input(
                holder.id,
                None,
                "wait-reactivate-cross-board",
                "spec.txt",
                12,
                u64::MAX,
                None,
            )?,
        )
        .await?
        .value;

    let item = make_item(&store, board_a.id, None, "Moved wait task", 783)
        .await?
        .item;
    let (questions, rendered) = board_core::render_wait_questions(vec![WaitQuestion {
        id: "review".to_owned(),
        header: "Spec".to_owned(),
        question: "Approve the attached spec?".to_owned(),
        options: vec![
            WaitOption {
                label: "Approve".to_owned(),
                description: None,
            },
            WaitOption {
                label: "Revise".to_owned(),
                description: None,
            },
        ],
        multi_select: false,
        recommended: Some(0),
        context: Some(attachment.id.to_string()),
    }])?;
    let wait = store
        .set_waiting(
            &actor,
            item.id,
            board_core::SetWaiting {
                agent: target_id,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .clear_waiting(&actor, item.id, wait, Precondition::default())
        .await?;
    store
        .move_item_board(
            &actor,
            item.id,
            board_b.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;

    let before_head = store.head().await?;
    let before_card = store.get_item(item.id).await?.value.card;
    let refused = store
        .reactivate_wait(&actor, item.id, wait, Precondition::default())
        .await;
    assert!(matches!(
        refused,
        Err(StoreError::Invalid(message))
            if message == "question.context must name an attachment on the item's board"
    ));
    assert_eq!(store.head().await?, before_head);
    assert_eq!(store.get_item(item.id).await?.value.card, before_card);
    Ok(())
}

/// A send to several recipients checks each one at the write time: a
/// recipient whose `expires_at` is the write time is expired, though its
/// stored state is active, and the whole send is refused with no change
/// to any inbox. One tick before the expiry the same send goes through.
pub async fn send_message_expired_recipient_contract(store: Arc<dyn Store>) -> CaseResult {
    let base_now = Timestamp::now().0;
    let mut sender = context_as(store.as_ref(), "exp-send", base_now).await?;
    let active = context_as(store.as_ref(), "exp-active", base_now).await?;
    let target = expiring_context(
        store.as_ref(),
        "exp-target",
        AgentKind::Agent,
        base_now,
        3600,
        7,
    )
    .await?;
    let (active_id, target_id) = (actor_id(&active)?, actor_id(&target)?);
    let expiry = store
        .get_agent(&AgentLookup::Id(target_id))
        .await?
        .expires_at
        .ok_or_else(|| StoreError::Internal("the target has no expiry".into()))?;
    let to_both = || -> CaseResult<SendMessage> {
        Ok(SendMessage {
            recipients: vec![active_id, target_id],
            subject: Some(MessageSubject::parse("Atomic send")?),
            body: MessageBody::parse("body")?,
            reference: None,
            urgent: false,
        })
    };

    sender.now = Timestamp(expiry.0 - 1);
    store.send_message(&sender, to_both()?).await?;
    assert_eq!(store.unread_count(active_id).await?, 1);
    assert_eq!(store.unread_count(target_id).await?, 1);
    let active_head = store.inbox_head(active_id).await?;
    let target_head = store.inbox_head(target_id).await?;

    sender.now = expiry;
    let refused = store.send_message(&sender, to_both()?).await;
    assert!(
        matches!(refused, Err(StoreError::Invalid(_))),
        "expected Invalid for an expired recipient, got {refused:?}"
    );
    assert_eq!(store.unread_count(active_id).await?, 1);
    assert_eq!(store.unread_count(target_id).await?, 1);
    assert_eq!(store.inbox_head(active_id).await?, active_head);
    assert_eq!(store.inbox_head(target_id).await?, target_head);

    store.send_message(&sender, direct(active_id)?).await?;
    assert_eq!(store.unread_count(active_id).await?, 2);
    assert_eq!(store.unread_count(target_id).await?, 1);
    Ok(())
}

/// Retention uses injected time, preserves unread rows, and keeps latest cursor valid.
pub async fn inbox_retention_horizon_contract(store: Arc<dyn Store>) -> CaseResult {
    let mut a = context_as(store.as_ref(), "sender", 100).await?;
    let mut b = context_as(store.as_ref(), "reader", 100).await?;
    let mut settings = store.get_settings().await?.value;
    settings.inbox.read_retention = 3600;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.set_settings(&admin, (&settings).into()).await?;
    store.send_message(&a, direct(actor_id(&b)?)?).await?;
    let list = store
        .list_inbox(actor_id(&b)?, InboxFilter::default(), PageRequest::first())
        .await?;
    let received_cursor = list.cursor;
    store.read_messages(&b, vec![list.items[0].id]).await?;
    store.send_message(&a, direct(actor_id(&b)?)?).await?;
    a.now = Timestamp(3_600_101);
    store.send_message(&a, direct(actor_id(&b)?)?).await?;
    assert!(
        store
            .read_messages(&b, vec![list.items[0].id])
            .await
            .is_err()
    );
    assert_eq!(store.unread_count(actor_id(&b)?).await?, 2);
    let old_head = store.inbox_head(actor_id(&b)?).await?;
    b.now = Timestamp(31 * 86_400_000);
    store.mark_read(&b, Some(vec![])).await?;
    assert!(matches!(
        store
            .inbox_after(actor_id(&b)?, &received_cursor, 100)
            .await,
        Err(StoreError::SnapshotRequired)
    ));
    assert_eq!(store.inbox_after(actor_id(&b)?, &old_head, 100).await?, []);
    let relisted = store
        .list_inbox(actor_id(&b)?, InboxFilter::default(), PageRequest::first())
        .await?;
    assert_eq!(relisted.cursor, old_head);
    assert_eq!(
        store
            .inbox_after(actor_id(&b)?, &relisted.cursor, 100)
            .await?,
        []
    );
    Ok(())
}

/// Overflow replaces the digest and keeps each removal notice in its own row.
pub async fn inbox_overflow_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = context(store.as_ref(), 10).await?;
    let b = context_as(store.as_ref(), "full-recipient", 11).await?;
    let h = human_context(store.as_ref(), "full-human", 11).await?;
    let (recipient, human) = (actor_id(&b)?, actor_id(&h)?);
    let board = make_board(&store, "overflow", 10).await?;
    let mut items = Vec::new();
    for i in 0..60 {
        let item = make_item(&store, board.board.id, None, &format!("fold {i}"), 12)
            .await?
            .item;
        store
            .set_owner(
                &a,
                item.id,
                board_core::SetOwner {
                    owner: Some(recipient),
                    ..board_core::SetOwner::default()
                },
                Precondition::default(),
            )
            .await?;
        items.push(item.id);
    }
    let answer_item = items
        .last()
        .copied()
        .ok_or_else(|| StoreError::Internal("overflow fixture has no items".into()))?;
    let subscriber = context_as(store.as_ref(), "other-subscriber", 12).await?;
    let other = actor_id(&subscriber)?;
    store
        .add_subscribers(
            &a,
            items[0],
            vec![other],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store.mark_read(&subscriber, None).await?;
    store.join_board(&b, board.board.id).await?;
    store.join_board(&h, board.board.id).await?;
    store.mark_read(&h, None).await?;
    store
        .set_waiting(
            &b,
            answer_item,
            board_core::SetWaiting {
                agent: actor_id(&a)?,
                question: WaitingQuestion::parse("Which option?")?,
                questions: Some(vec![WaitQuestion {
                    id: "digest-answer".to_owned(),
                    header: "Choice".to_owned(),
                    question: "Which option should be used?".to_owned(),
                    options: vec![WaitOption {
                        label: "First".to_owned(),
                        description: None,
                    }],
                    multi_select: false,
                    recommended: Some(0),
                    context: None,
                }]),
            },
            Precondition::default(),
        )
        .await?;
    store.mark_read(&b, None).await?;
    // Concurrent admission must stop at exactly 10,000, including requests
    // queued together in one backend group commit.
    let mut accepted = 0;
    for _ in 0..101 {
        let mut jobs = tokio::task::JoinSet::new();
        for _ in 0..100 {
            let store = Arc::clone(&store);
            let a = a.clone();
            let mut command = direct(recipient)?;
            command.recipients.push(human);
            jobs.spawn(async move { store.send_message(&a, command).await });
        }
        while let Some(result) = jobs.join_next().await {
            match result.map_err(|e| StoreError::Internal(e.to_string()))? {
                Ok(_) => accepted += 1,
                Err(StoreError::Conflict(ConflictReason::InboxFull { .. })) => {}
                Err(error) => return Err(error),
            }
        }
    }
    assert_eq!(accepted, 10_000);
    assert_eq!(store.unread_count(recipient).await?, 10_000);
    assert_eq!(store.unread_count(human).await?, 10_000);
    let mut send = direct(other)?;
    send.recipients.push(recipient);
    assert!(matches!(store.send_message(&a, send).await,
        Err(StoreError::Conflict(ConflictReason::InboxFull { recipient: full })) if full == recipient));
    assert_eq!(store.unread_count(other).await?, 0);
    let start = store.inbox_head(recipient).await?;
    for &item in &items {
        if item == answer_item {
            let wait_id = store
                .get_item(item)
                .await?
                .value
                .card
                .wait_id
                .ok_or_else(|| StoreError::Internal("overflow fixture wait has no id".into()))?;
            store
                .answer_wait(
                    &a,
                    item,
                    board_core::AnswerWait {
                        wait: Some(wait_id),
                        answers: vec![WaitAnswer {
                            question_id: "digest-answer".to_owned(),
                            selected: vec![0],
                            freeform: None,
                        }],
                    },
                    Precondition::default(),
                )
                .await?;
        } else {
            store
                .add_comment(
                    &a,
                    item,
                    CommentBody::parse("folded progress")?,
                    CommentKind::Comment,
                    None,
                    board_core::Precondition::default(),
                )
                .await?;
        }
    }
    // Rule 4: waiting_on and mentioned keep rows through 10,500 regular unread for agents.
    let pre = Precondition::default();
    let body = CommentBody::parse("check @full-recipient @full-human")?;
    let mention = store
        .add_comment(&a, items[0], body, CommentKind::Comment, None, pre)
        .await?
        .value
        .comment;
    assert_eq!(store.unread_count(recipient).await?, 10_003);
    assert_eq!(
        (
            unread_topic_count(store.as_ref(), human, Topic::Mentioned).await?,
            unread_topic_count(store.as_ref(), human, Topic::Overflow).await?,
        ),
        (0, 1)
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), other, Topic::Comment).await?,
        2
    );
    assert_eq!(
        unread_topic_count(store.as_ref(), other, Topic::Overflow).await?,
        0
    );
    let by_topic = |t| {
        let f = InboxFilter {
            topic: Some(t),
            unread_only: true,
            ..Default::default()
        };
        store.list_inbox(recipient, f, PageRequest::first())
    };
    let kept_wait = by_topic(Topic::WaitingOn).await?.items;
    let kept_mention = by_topic(Topic::Mentioned).await?.items;
    assert_eq!((kept_wait.len(), kept_mention.len()), (1, 1));
    assert!(
        kept_wait[0]
            .reference
            .as_ref()
            .and_then(|r| r.wait)
            .is_some()
    );
    assert_eq!(
        kept_mention[0].reference.as_ref().and_then(|r| r.comment),
        Some(mention.id)
    );
    let page = store
        .list_inbox(
            recipient,
            InboxFilter {
                topic: Some(Topic::Overflow),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(page.items.len(), 1);
    let digest = &page.items[0];
    assert!(
        digest.answers.is_none(),
        "overflow digest must not retain per-notice answers"
    );
    assert_eq!(digest.role, Some(board_core::RecipientRole::Member));
    assert_eq!(digest.urgency, Some(board_core::Urgency::Digest));
    assert!(digest.body.as_str().contains("and 10 more items"));
    assert!(digest.body.as_str().len() < 16 * 1024);
    assert_eq!(digest.body.as_str().matches("tsk_").count(), 50);
    let events = store.inbox_after(recipient, &start, 500).await?;
    assert_eq!(events.len(), 121);
    let superseded = events
        .iter()
        .filter(|event| {
            matches!(
                event.body,
                board_core::InboxEventBody::MessagesRemoved {
                    reason: board_core::MessageRemovalReason::Superseded,
                    ..
                }
            )
        })
        .count();
    assert_eq!(superseded, 59);
    assert!(store.send_message(&a, direct(recipient)?).await.is_err());
    let (a_id, one) = (actor_id(&a)?, PageRequest::new(Some(1), None)?);
    let first_dm = || {
        let f = InboxFilter {
            unread_only: true,
            sender: Some(a_id),
            ..Default::default()
        };
        store.list_inbox(recipient, f, one.clone())
    };
    let regular = first_dm().await?;
    let to_read = vec![regular.items[0].id, kept_wait[0].id, kept_mention[0].id];
    store.read_messages(&b, to_read).await?;
    store
        .add_comment(
            &a,
            items[0],
            CommentBody::parse("admitted after read")?,
            CommentKind::Comment,
            None,
            board_core::Precondition::default(),
        )
        .await?;
    assert_eq!(store.unread_count(recipient).await?, 10_001);
    // A human's change folded last keeps the aggregate at
    // digest. It covers many actors, not the one of the last fold.
    let overflow = || {
        store.list_inbox(
            recipient,
            InboxFilter {
                topic: Some(Topic::Overflow),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
    };
    let folded = overflow().await?.items;
    let human = human_context(store.as_ref(), "overflow-human", 13).await?;
    store.join_board(&human, board.board.id).await?;
    store
        .add_comment(
            &human,
            items[1],
            CommentBody::parse("human progress")?,
            CommentKind::Comment,
            None,
            board_core::Precondition::default(),
        )
        .await?;
    let refolded = overflow().await?.items;
    assert_eq!((folded.len(), refolded.len()), (1, 1));
    assert_ne!(refolded[0].id, folded[0].id, "the human's notice folded");
    assert_eq!(refolded[0].urgency, Some(board_core::Urgency::Digest));

    // Rule 4 cap: 500 waiting_on notices above 10,000 keep own rows; the 501st folds.
    let wq = board_core::SetWaiting {
        agent: recipient,
        question: WaitingQuestion::parse("priority cap")?,
        questions: None,
    };
    for _ in 0..250 {
        store.set_waiting(&a, items[1], wq.clone(), pre).await?;
        store.clear_waiting(&a, items[1], None, pre).await?;
    }
    assert_eq!(store.unread_count(recipient).await?, 10_501);
    assert_eq!(overflow().await?.items[0].id, refolded[0].id);
    store.set_waiting(&a, items[1], wq, pre).await?;
    let capped = overflow().await?.items;
    assert_eq!(store.unread_count(recipient).await?, 10_501);
    assert_ne!(capped[0].id, refolded[0].id, "501st priority notice folded");
    assert!(capped[0].body.as_str().contains("- waiting_on: 1"));

    let before_removal = store.inbox_head(recipient).await?;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(100),
        ..a.clone()
    };
    store
        .remove_member(&admin, board.board.id, AgentLookup::Id(recipient), false)
        .await?;
    let page = store
        .list_inbox(
            recipient,
            InboxFilter {
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    let notice = page
        .items
        .iter()
        .find(|message| message.topic == Some(Topic::MemberRemoved))
        .ok_or_else(|| {
            StoreError::Internal("the unread list includes a removal notice above the limit".into())
        })?;
    assert!(overflow().await?.items == capped, "the digest is unchanged");
    assert_eq!(store.unread_count(recipient).await?, 10_502);
    let direct_row = first_dm()
        .await?
        .items
        .into_iter()
        .next()
        .ok_or_else(|| StoreError::Internal("the unread list has no direct message".into()))?;
    store.read_messages(&b, vec![direct_row.id]).await?;
    assert!(matches!(
        store.send_message(&a, direct(recipient)?).await,
        Err(StoreError::Conflict(ConflictReason::InboxFull { .. }))
    ));

    // Mark all can run before a client reads the stream from its old cursor.
    let reader = WriteCtx {
        now: Timestamp(101),
        ..b.clone()
    };
    let marked = store.mark_read(&reader, None).await?;
    assert!(marked.value.contains(&notice.id));
    assert_eq!(marked.value.len(), 10_501);
    assert_eq!(store.unread_count(recipient).await?, 0);
    let all = store
        .list_inbox(recipient, InboxFilter::default(), PageRequest::first())
        .await?;
    assert!(
        all.items
            .iter()
            .any(|message| message.id == notice.id && message.read_at == Some(reader.now))
    );
    let replay = store.inbox_after(recipient, &before_removal, 100).await?;
    let received = replay
        .first()
        .ok_or_else(|| StoreError::Internal("the private stream has no events to replay".into()))?;
    assert!(
        matches!(&received.body, InboxEventBody::MessageReceived { message }
        if message.id == notice.id && message.topic == Some(Topic::MemberRemoved))
    );
    assert!(replay[1..].iter().any(|event| matches!(&event.body,
        InboxEventBody::MessagesRead { ids } if ids.contains(&notice.id))));
    Ok(())
}

/// Concurrent instructions/join and assignment/disable observe one transaction order.
pub async fn inbox_races_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = context(store.as_ref(), 10).await?;
    let board = make_board(&store, "inbox-races", 10).await?;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(20),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    for i in 0..12 {
        let b = context_as(store.as_ref(), &format!("joining-{i}"), 20).await?;
        let recipient = actor_id(&b)?;
        let item = make_item(&store, board.board.id, None, "race", 20)
            .await?
            .item;
        let instructions = format!("race revision {i}");
        let left = Arc::clone(&store);
        let right = Arc::clone(&store);
        let ctx = a.clone();
        let edit_ctx = a.clone();
        let new_instructions = Instructions::parse(&instructions)?;
        let board_id = board.board.id;
        let (assignment, edit) = tokio::join!(
            async move {
                left.set_owner(
                    &ctx,
                    item.id,
                    board_core::SetOwner {
                        owner: Some(recipient),
                        ..board_core::SetOwner::default()
                    },
                    Precondition::default(),
                )
                .await
            },
            async move {
                right
                    .update_board(
                        &edit_ctx,
                        board_id,
                        BoardPatch {
                            instructions: Some(new_instructions),
                            ..BoardPatch::default()
                        },
                    )
                    .await
            }
        );
        assignment?;
        edit?;
        let messages = store
            .list_inbox(recipient, InboxFilter::default(), PageRequest::first())
            .await?
            .items;
        let revision = messages
            .iter()
            .filter(|m| {
                matches!(
                    m.topic,
                    Some(Topic::BoardJoined | Topic::InstructionsChanged)
                )
            })
            .max_by_key(|m| m.reference.as_ref().and_then(|r| r.instruction_version))
            .ok_or_else(|| StoreError::Internal("join race lost instructions".into()))?;
        let read = store.read_messages(&b, vec![revision.id]).await?;
        assert_eq!(
            read.value[0].instructions.as_deref(),
            Some(instructions.as_str())
        );
        let unowned = make_item(&store, board.board.id, None, "assignment disable race", 20)
            .await?
            .item;
        let left = Arc::clone(&store);
        let right = Arc::clone(&store);
        let ctx = a.clone();
        let admin = admin.clone();
        let (assigned, disabled) = tokio::join!(
            async move {
                left.set_owner(
                    &ctx,
                    unowned.id,
                    board_core::SetOwner {
                        owner: Some(recipient),
                        ..board_core::SetOwner::default()
                    },
                    Precondition::default(),
                )
                .await
            },
            async move { right.disable_agent(&admin, recipient).await }
        );
        disabled?;
        match assigned {
            Ok(_) | Err(StoreError::Invalid(_)) => {}
            Err(error) => return Err(error),
        }
        assert!(matches!(
            store.mark_read(&b, None).await,
            Err(StoreError::Unauthorized)
        ));
    }
    Ok(())
}

fn keyed(mut ctx: WriteCtx, key: &str, method: &str, fingerprint: u8) -> CaseResult<WriteCtx> {
    ctx.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse(key)?,
        method: method.to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([fingerprint; 32]),
    });
    Ok(ctx)
}

/// Keyed inbox mutations replay their first result and change nothing; a
/// settings patch changes only the values it names, merged in the write.
pub async fn inbox_keyed_replay_and_settings_patch_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = context_as(store.as_ref(), "keyed-sender", 100).await?;
    let b = context_as(store.as_ref(), "keyed-reader", 100).await?;
    let reader = actor_id(&b)?;

    let send = keyed(a.clone(), "send-1", "send_message", 1)?;
    let first = store.send_message(&send, direct(reader)?).await?;
    let again = store.send_message(&send, direct(reader)?).await?;
    assert!(!first.replayed);
    assert!(again.replayed);
    assert_eq!(again.value.ids, first.value.ids);
    assert_eq!(again.cursor, first.cursor);
    assert_eq!(again.events, []);
    assert_eq!(
        store.unread_count(reader).await?,
        1,
        "a replay delivers no copy"
    );

    let read = keyed(b.clone(), "read-1", "read_messages", 2)?;
    let first_read = store.read_messages(&read, first.value.ids.clone()).await?;
    let again_read = store.read_messages(&read, first.value.ids.clone()).await?;
    assert!(again_read.replayed);
    assert_eq!(again_read.value, first_read.value);

    store.send_message(&a, direct(reader)?).await?;
    let mark = keyed(b.clone(), "mark-1", "mark_read", 3)?;
    let first_mark = store.mark_read(&mark, None).await?;
    store.send_message(&a, direct(reader)?).await?;
    let again_mark = store.mark_read(&mark, None).await?;
    assert!(again_mark.replayed);
    assert_eq!(again_mark.value, first_mark.value);
    assert_eq!(
        store.unread_count(reader).await?,
        1,
        "the replay did not mark the newer message"
    );

    exercise_settings_patch(store.as_ref()).await?;

    // Pages walk one recipient's messages exactly once, newest first, even
    // when several share a timestamp, while other inboxes take messages.
    let c = context_as(store.as_ref(), "keyed-paged", 500).await?;
    let paged = actor_id(&c)?;
    let mut sent = Vec::new();
    for n in 0..5 {
        let mut at = a.clone();
        at.now = Timestamp(500 + n / 2);
        sent.extend(store.send_message(&at, direct(paged)?).await?.value.ids);
        store.send_message(&at, direct(reader)?).await?;
    }
    let mut seen = Vec::new();
    let mut page = board_core::PageRequest::new(Some(2), None)?;
    loop {
        let listed = store
            .list_inbox(paged, InboxFilter::default(), page)
            .await?;
        seen.extend(listed.items.iter().map(|m| (m.created_at, m.id)));
        match listed.next {
            Some(next) => page = board_core::PageRequest::new(Some(2), Some(next))?,
            None => break,
        }
    }
    assert_eq!(seen.len(), 5, "every message once: {seen:?}");
    let mut sorted = seen.clone();
    sorted.sort_by(|x, y| y.cmp(x));
    assert_eq!(seen, sorted, "newest first, ties by id");
    let mut ids: Vec<_> = seen.into_iter().map(|(_, id)| id).collect();
    ids.sort_unstable();
    sent.sort_unstable();
    assert_eq!(ids, sent);
    Ok(())
}

pub async fn settings_patch_contract(store: Arc<dyn Store>) -> CaseResult {
    exercise_settings_patch(store.as_ref()).await
}

async fn exercise_settings_patch(store: &dyn Store) -> CaseResult {
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let retention = board_core::SettingsPatch {
        inbox: board_core::InboxSettingsPatch {
            read_retention: Some(7_200),
            notify_self: None,
        },
        ..board_core::SettingsPatch::default()
    };
    let notify = board_core::SettingsPatch {
        inbox: board_core::InboxSettingsPatch {
            read_retention: None,
            notify_self: Some(true),
        },
        ..board_core::SettingsPatch::default()
    };
    let written = store.set_settings(&admin, retention).await?;
    assert!(
        matches!(&written.events[0].body, EventBody::SettingsChanged { key, value }
        if key == "inbox.read_retention" && *value == serde_json::json!(7_200))
    );
    let merged = store.set_settings(&admin, notify).await?.value;
    assert_eq!(
        merged.inbox.read_retention, 7_200,
        "an absent field is kept"
    );
    assert!(merged.inbox.notify_self);
    let out_of_range = board_core::SettingsPatch {
        inbox: board_core::InboxSettingsPatch {
            read_retention: Some(1),
            notify_self: None,
        },
        ..board_core::SettingsPatch::default()
    };
    assert!(store.set_settings(&admin, out_of_range).await.is_err());
    assert_eq!(store.get_settings().await?.value, merged);

    // Concurrent patches of different keys both land: the merge happens in
    // the write, so neither writer undoes the other.
    for round in 0..16u64 {
        let retention = board_core::SettingsPatch {
            inbox: board_core::InboxSettingsPatch {
                read_retention: Some(3_600 + round),
                notify_self: None,
            },
            ..board_core::SettingsPatch::default()
        };
        let notify = board_core::SettingsPatch {
            inbox: board_core::InboxSettingsPatch {
                read_retention: None,
                notify_self: Some(round % 2 == 0),
            },
            ..board_core::SettingsPatch::default()
        };
        let (first, second) = tokio::join!(
            store.set_settings(&admin, retention),
            store.set_settings(&admin, notify)
        );
        first?;
        second?;
        let settings = store.get_settings().await?.value;
        assert_eq!(settings.inbox.read_retention, 3_600 + round);
        assert_eq!(settings.inbox.notify_self, round % 2 == 0);
    }

    Ok(())
}

/// Claims every due delivery batch and returns, for each waiting-on notice in
/// them, its item reference, its item title and whether the frozen payload
/// holds `title` anywhere.
async fn claimed_waiting_notices(
    store: &dyn Store,
    now: i64,
    title: &str,
) -> CaseResult<Vec<(Option<String>, Option<String>, bool)>> {
    let mut found = Vec::new();
    while let Some(batch) = store
        .claim_delivery(Timestamp(now), &crate::ChannelExclusion::new())
        .await?
    {
        let payload = serde_json::to_string(&batch.payload)
            .map_err(|error| StoreError::Internal(error.to_string()))?;
        // The hosted names of the same payload, set from the current state.
        let content = board_core::DeliveryContent::Notice;
        let scoped = store
            .scope_delivery_items(batch.agent.id, batch.payload.clone(), content)
            .await?;
        for (message, scoped) in batch.payload.messages.iter().zip(&scoped.messages) {
            if message.topic == Some(Topic::WaitingOn) {
                assert_eq!(
                    (&scoped.item_ref, &scoped.item_title),
                    (&message.item_ref, &message.item_title),
                    "the hosted names match the frozen names"
                );
                found.push((
                    message.item_ref.clone(),
                    message.item_title.clone(),
                    payload.contains(title),
                ));
            }
        }
        store
            .finish_delivery(&batch, crate::DeliveryOutcome::Delivered, Timestamp(now))
            .await?;
    }
    Ok(found)
}

/// The frozen delivery of the notice of an expired wait target keeps the item
/// reference and has no item title; the frozen delivery of the notice of an
/// ordinary wait keeps both.
pub async fn wait_target_expired_delivery_contract(store: Arc<dyn Store>) -> CaseResult {
    let base_now = Timestamp::now().0;
    let asker = context_as(store.as_ref(), "exp-title-asker", base_now).await?;
    let asker_id = actor_id(&asker)?;
    let target = expiring_context(
        store.as_ref(),
        "exp-title-target",
        AgentKind::Agent,
        base_now,
        60,
        3,
    )
    .await?;
    let target_id = actor_id(&target)?;
    let board = make_board(&store, "wait-expired-title", base_now)
        .await?
        .board;
    for member in [&asker, &target] {
        store.join_board(member, board.id).await?;
    }
    let admin = |now: i64| WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    for agent in [asker_id, target_id] {
        store
            .update_agent(
                &admin(base_now + 1),
                agent,
                board_core::AgentPatch {
                    delivery_channels: Some(vec![board_core::DeliveryChannelRegistration::Exec {
                        argv: vec!["/unused/test-relay".to_owned()],
                        cwd: None,
                        timeout_secs: 30,
                        env: vec![],
                        content: board_core::DeliveryContent::Notice,
                        escalate_to: None,
                    }]),
                    ..board_core::AgentPatch::default()
                },
            )
            .await?;
    }
    let title = "Quarterly roadmap with a private title";
    let item = make_item(&store, board.id, None, title, base_now + 2)
        .await?
        .item;
    let reference = format!("wait-expired-title#{}", item.number);
    store
        .set_waiting(
            &asker,
            item.id,
            board_core::SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Which option should we use?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;

    let ordinary = claimed_waiting_notices(store.as_ref(), base_now + 3, title).await?;
    assert_eq!(
        ordinary,
        vec![(Some(reference.clone()), Some(title.to_owned()), true)],
        "the notice of an ordinary wait keeps its item title"
    );

    let swept = store.expire_agents(&admin(base_now + 60_000), 10).await?;
    assert_eq!(swept.value, vec![target_id]);
    let expired = claimed_waiting_notices(store.as_ref(), base_now + 60_001, title).await?;
    assert_eq!(
        expired,
        vec![(Some(reference), None, false)],
        "the notice of an expired wait target keeps the item reference and has no title"
    );
    Ok(())
}

/// Answered comments and succeeded fleet deliveries clear eligible notices.
pub async fn inbox_auto_read_contract(store: Arc<dyn Store>) -> CaseResult {
    use crate::{ChannelExclusion, DeliveryOutcome as Out};
    use board_core::{AgentPatch, DeliveryFailure, DeliveryFailureReason::MaybeStarted};

    let (peer, worker, owner) = (
        context_as(store.as_ref(), "peer-agent", 10).await?,
        context_as(store.as_ref(), "worker-agent", 11).await?,
        human_context(store.as_ref(), "owner-human", 13).await?,
    );
    let (w_id, o_id) = (actor_id(&worker)?, actor_id(&owner)?);
    let board = make_board(&store, "auto-read", 10).await?;
    for ctx in [&peer, &worker, &owner] {
        store.join_board(ctx, board.board.id).await?;
    }
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(14),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let set_ch = |ag, v: serde_json::Value| {
        let reg = serde_json::from_value(v).map_err(|e| StoreError::Internal(e.to_string()));
        let (st, admin) = (Arc::clone(&store), admin.clone());
        async move {
            let p = AgentPatch {
                delivery_channels: Some(vec![reg?]),
                ..Default::default()
            };
            st.update_agent(&admin, ag, p).await
        }
    };
    let fleet = |c: &str, f: &str| serde_json::json!({"kind":"fleet","session":"ses_test","wake":["idle"],"content":c,"format":f});
    for ag in [w_id, o_id] {
        set_ch(ag, fleet("notice", "text")).await?;
    }
    let t1 = make_item(&store, board.board.id, None, "T1", 15)
        .await?
        .item;
    let t2 = make_item(&store, board.board.id, None, "T2", 15)
        .await?
        .item;
    let pre = Precondition::default();
    store
        .add_subscribers(
            &peer,
            t1.id,
            vec![w_id, o_id],
            Some(SubscriptionLevel::All),
            pre,
        )
        .await?;
    let say = |ctx: &WriteCtx, id: ItemId, s: &'static str| {
        let (st, ctx) = (Arc::clone(&store), ctx.clone());
        async move {
            let body = CommentBody::parse(s)?;
            st.add_comment(&ctx, id, body, CommentKind::Comment, None, pre)
                .await
        }
    };
    let drain = |now: i64, out: Out, fail: Option<DeliveryFailure>| {
        let st = Arc::clone(&store);
        async move {
            let (mut n, ex) = (0, ChannelExclusion::new());
            while let Some(b) = st.claim_delivery(Timestamp(now), &ex).await? {
                st.finish_delivery_with_failure(&b, out, fail.clone(), Timestamp(now + 1))
                    .await?;
                n += 1;
            }
            Ok::<_, StoreError>(n)
        }
    };
    let cnt = |ag, topic| unread_topic_count(store.as_ref(), ag, topic);
    let clr = |ag| store.cleared_by_answer_since(ag, Timestamp(0));
    for ctx in [&worker, &owner] {
        store.mark_read(ctx, None).await?;
    }
    drain(20, Out::Delivered, None).await?;

    // Rule 1: delivered agent comment/mention clear on answer; mention arriving
    // between last delivery and comment stays unread; human and local_admin stay unread.
    say(&peer, t1.id, "progress").await?;
    say(&peer, t1.id, "hey @worker-agent").await?;
    let on_behalf = WriteCtx {
        actor: ActorRef::LocalAdminOnBehalfOf {
            agent: peer
                .actor
                .as_agent()
                .cloned()
                .ok_or_else(|| StoreError::Internal("no peer".into()))?,
        },
        now: Timestamp(25),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    say(&on_behalf, t1.id, "admin-attr @worker-agent").await?;
    assert!(drain(30, Out::Delivered, None).await? >= 1);
    let peer2 = context_as(store.as_ref(), "peer-two", 31).await?;
    store.join_board(&peer2, board.board.id).await?;
    let late = say(&peer2, t1.id, "late @worker-agent")
        .await?
        .value
        .comment;
    say(&owner, t1.id, "owner @worker-agent").await?;
    let w40 = WriteCtx {
        now: Timestamp(40),
        ..worker.clone()
    };
    say(&w40, t1.id, "answering").await?;
    assert_eq!(clr(w_id).await?, 2);
    let uf = InboxFilter {
        unread_only: true,
        ..Default::default()
    };
    let unread = store
        .list_inbox(w_id, uf, PageRequest::first())
        .await?
        .items;
    assert!(
        unread
            .iter()
            .any(|m| m.reference.as_ref().and_then(|r| r.comment) == Some(late.id))
    );
    assert!(drain(50, Out::Delivered, None).await? >= 1);
    let w60 = WriteCtx {
        now: Timestamp(60),
        ..worker.clone()
    };
    say(&w60, t1.id, "answering again").await?;
    assert_eq!(
        (
            clr(w_id).await?,
            cnt(w_id, Topic::Mentioned).await?,
            cnt(w_id, Topic::Comment).await?,
        ),
        (3, 1, 1)
    );

    // Rule 1: failed/unknown delivery clears nothing; unacked hook stays; acked hook clears.
    store.mark_read(&worker, None).await?;
    say(&peer, t2.id, "ping @worker-agent").await?;
    let maybe = Some(DeliveryFailure {
        reason: MaybeStarted,
        at: Timestamp(70),
        exit_code: None,
        http_status: None,
        detail: None,
    });
    let retry = Out::Retry {
        next_at: Timestamp(999_999),
    };
    assert!(drain(70, retry, maybe).await? >= 1);
    say(&worker, t2.id, "blind").await?;
    assert_eq!(cnt(w_id, Topic::Mentioned).await?, 1);
    let hooked = store.inbox_hook(w_id, "s1", 20).await?;
    say(&worker, t2.id, "unacked").await?;
    assert_eq!(cnt(w_id, Topic::Mentioned).await?, 1);
    store
        .ack_inbox_hook(&worker, "s1".into(), hooked.through)
        .await?;
    say(&worker, t2.id, "acked").await?;
    assert_eq!(cnt(w_id, Topic::Mentioned).await?, 0);

    // Rule 1: human recipient never auto-clears.
    store.mark_read(&owner, None).await?;
    say(&peer, t2.id, "hi @owner-human").await?;
    assert!(drain(100, Out::Delivered, None).await? >= 1);
    say(&owner, t2.id, "human reply").await?;
    assert_eq!(cnt(o_id, Topic::Mentioned).await?, 1);

    // Rule 2: fleet Delivered clears agent-authored status/owner/deps_cleared for agents only;
    // direct/waiting_on, human author/recipient, exec channel and failed fleet stay unread.
    let exec_ag = context_as(store.as_ref(), "exec-agent", 101).await?;
    let (peer_id, e_id) = (actor_id(&peer)?, actor_id(&exec_ag)?);
    store.join_board(&exec_ag, board.board.id).await?;
    set_ch(
        e_id,
        serde_json::json!({"kind":"exec","argv":["/bin/true"]}),
    )
    .await?;
    let dep = make_item(&store, board.board.id, None, "Dep", 102)
        .await?
        .item;
    let ItemId::Task(dep_t) = dep.id else {
        unreachable!();
    };
    let mut t3_in = super::item_input(board.board.id, None, "T3", Position::Bottom, None, None)?;
    t3_in.dependencies.push(dep_t);
    let t3 = store.create_item(&peer, t3_in, None).await?.value.item;
    let subs = vec![w_id, o_id, e_id];
    store
        .add_subscribers(&peer, t3.id, subs, Some(SubscriptionLevel::All), pre)
        .await?;
    for ctx in [&worker, &owner, &exec_ag] {
        store.mark_read(ctx, None).await?;
    }
    drain(110, Out::Delivered, None).await?;
    let before = clr(w_id).await?;
    let status = |c| {
        board
            .task_statuses
            .iter()
            .find(|s| s.category == c)
            .map(|s| s.id)
    };
    let active = status(StatusCategory::Active).ok_or(StoreError::Internal("no active".into()))?;
    let done = status(StatusCategory::Done).ok_or(StoreError::Internal("no done".into()))?;
    let mv = |ctx: &WriteCtx, id: ItemId, status| {
        let (st, ctx) = (Arc::clone(&store), ctx.clone());
        let to = MoveTo {
            status,
            position: Position::Bottom,
        };
        async move { st.move_item(&ctx, id, to, None, pre).await }
    };
    mv(&peer, t3.id, active).await?;
    let status_ids = |ag| {
        let st = Arc::clone(&store);
        let f = InboxFilter {
            topic: Some(Topic::Status),
            unread_only: true,
            ..Default::default()
        };
        async move {
            Ok::<_, StoreError>(
                st.list_inbox(ag, f, PageRequest::first())
                    .await?
                    .items
                    .into_iter()
                    .map(|m| m.id)
                    .collect::<Vec<_>>(),
            )
        }
    };
    let o_msg = *status_ids(o_id)
        .await?
        .first()
        .ok_or_else(|| StoreError::Internal("missing human status notice".into()))?;
    let e_msg = *status_ids(e_id)
        .await?
        .first()
        .ok_or_else(|| StoreError::Internal("missing exec status notice".into()))?;
    mv(&on_behalf, t3.id, done).await?;
    let own = board_core::SetOwner {
        owner: Some(peer_id),
        ..Default::default()
    };
    store.set_owner(&peer, t3.id, own, pre).await?;
    mv(&peer, dep.id, done).await?;
    store.send_message(&peer, direct(w_id)?).await?;
    let wq = board_core::SetWaiting {
        agent: w_id,
        question: WaitingQuestion::parse("ok?")?,
        questions: None,
    };
    store.set_waiting(&peer, t3.id, wq, pre).await?;
    mv(&owner, t3.id, active).await?;
    assert!(drain(200, Out::Delivered, None).await? >= 1);
    assert_eq!(
        (
            clr(w_id).await?,
            cnt(w_id, Topic::Owner).await?,
            cnt(w_id, Topic::DepsCleared).await?,
            cnt(w_id, Topic::Status).await?,
            cnt(w_id, Topic::WaitingOn).await?,
            store.unread_count(w_id).await?,
        ),
        (before, 1, 0, 2, 1, 5)
    );
    assert!(status_ids(o_id).await?.contains(&o_msg));
    assert!(status_ids(e_id).await?.contains(&e_msg));
    store.mark_read(&worker, None).await?;
    // Fleet JSON notice strips status values; summary mode keeps owner unread.
    set_ch(w_id, fleet("notice", "json")).await?;
    mv(&peer, t3.id, done).await?;
    assert!(drain(240, Out::Delivered, None).await? >= 1);
    assert_eq!(cnt(w_id, Topic::Status).await?, 1);
    store.mark_read(&worker, None).await?;
    set_ch(w_id, fleet("notice", "text")).await?;
    mv(&peer, t3.id, active).await?;
    assert!(drain(300, Out::Dead, None).await? >= 1);
    assert_eq!(cnt(w_id, Topic::Status).await?, 1);
    // Rule 1 retention: 1h prune keeps answered-today rows until UTC day ends.
    let mut sp = board_core::SettingsPatch::default();
    sp.inbox.read_retention = Some(3600);
    store.set_settings(&admin, sp).await?;
    let w_later = WriteCtx {
        now: Timestamp(4_000_000),
        ..worker.clone()
    };
    store.mark_read(&w_later, None).await?;
    assert_eq!(clr(w_id).await?, before);
    let w_next = WriteCtx {
        now: Timestamp(90_000_000),
        ..worker.clone()
    };
    store.mark_read(&w_next, None).await?;
    assert_eq!(clr(w_id).await?, 0);
    Ok(())
}
