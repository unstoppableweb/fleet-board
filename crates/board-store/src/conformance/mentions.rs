//! Mention side effects, current-occurrence queries and transactional races.
use super::{
    AgentId, Arc, CaseResult, CommentBody, CommentKind, PageRequest, Position, Precondition, Store,
    StoreError, Timestamp, WriteCtx, context, context_as, context_with_idempotency, item_input,
    make_board,
};
use crate::{ActivityQuery, CommentOptions, FindItemsQuery, InboxFilter, ItemSearch};
use board_core::{
    ActivityKind, ActivityScope, AgentRef, Description, EventBody, ItemChange, ItemPatch,
    ItemTitle, MentionNoticeStatus, MentionSource, SubscriptionLevel, Topic, input::NewItem,
};

fn actor_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

fn actor_ref(ctx: &WriteCtx) -> CaseResult<AgentRef> {
    ctx.actor
        .as_agent()
        .cloned()
        .ok_or(StoreError::Unauthorized)
}

fn mention_item(
    board: board_core::BoardId,
    title: &str,
    description: &str,
    key: Option<&str>,
) -> CaseResult<NewItem> {
    let mut item = item_input(board, None, title, Position::Bottom, None, key)?;
    item.description = Description::parse(description)?;
    Ok(item)
}

/// Checks that resolution rejects a target past its expiry that the sweep has
/// not disabled yet, and that a text of thousands of distinct handles is
/// resolved in bounded time on the writer, each name reported once.
pub async fn mentions_resolution_bounds_contract(store: Arc<dyn Store>) -> CaseResult {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    use board_core::{
        ActorRef, AgentKind, AgentName, MAX_MENTION_OCCURRENCES, MAX_REPORTED_UNRESOLVED, NewAgent,
        TokenDigest, UnresolvedMention, UnresolvedMentionReason,
        limits::{MAX_COMMENT_BYTES, MAX_DESCRIPTION_BYTES},
    };
    let board = make_board(&store, "mentions-bounds", 2).await?;
    let expiring = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(3),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("mention-expiring")?,
                parent: None,
                ttl_secs: Some(60),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([93; 32]),
        )
        .await?
        .value;
    // Past its expiry (3 + 60,000 ms) but not swept: its stored state is still active.
    let created = store
        .create_item(
            &context(store.as_ref(), 70_000).await?,
            mention_item(board.board.id, "Ask @mention-expiring", "", None)?,
            None,
        )
        .await?;
    assert_eq!(created.value.mentions.mentioned, []);
    assert_eq!(
        created.value.mentions.unresolved_mentions,
        [UnresolvedMention {
            name: "mention-expiring".parse()?,
            reason: UnresolvedMentionReason::Disabled,
        }]
    );
    let detail = store.get_item(created.value.item.id).await?.value;
    assert_eq!(detail.mentions.len(), 0);
    assert!(!detail.card.subscriber_ids.contains(&expiring.id));

    // A full description of distinct unknown handles, and a title repeating
    // some of them: the first 20 are looked up, the rest are over the limit.
    let mut description = String::new();
    let mut names = Vec::new();
    // Three-character handles (`@abc `) are the densest distinct ones.
    while description.len() + 5 <= MAX_DESCRIPTION_BYTES {
        let n = names.len();
        let name = [CHARS[n / 1296 % 26], CHARS[n / 36 % 36], CHARS[n % 36]]
            .into_iter()
            .map(char::from)
            .collect::<String>();
        description.push('@');
        description.push_str(&name);
        description.push(' ');
        names.push(name);
    }
    let created = store
        .create_item(
            &context(store.as_ref(), 71_000).await?,
            mention_item(board.board.id, "@aaa @aab @aaa", &description, None)?,
            None,
        )
        .await?;
    // The first 20 names are reported, in order, each once; the rest are
    // counted (the parser reports each name once: no quadratic de-duplication).
    let outcome = &created.value.mentions;
    let reported = outcome
        .unresolved_mentions
        .iter()
        .map(|mention| mention.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(reported, names[..MAX_REPORTED_UNRESOLVED]);
    assert!(
        outcome
            .unresolved_mentions
            .iter()
            .all(|mention| mention.reason == UnresolvedMentionReason::Unknown)
    );
    assert_eq!(
        outcome.unresolved_omitted,
        u64::try_from(names.len() - MAX_REPORTED_UNRESOLVED).unwrap_or(u64::MAX)
    );

    // A resolvable handle repeated across a whole description and a whole
    // comment: each source stores at most `MAX_MENTION_OCCURRENCES`, the rest
    // stay plain text, and nothing is reported unresolved.
    let repeat = actor_ref(&context_as(store.as_ref(), "mention-repeat", 72_000).await?)?;
    let repeated_description = "@mention-repeat ".repeat(MAX_DESCRIPTION_BYTES / 16);
    let item = store
        .create_item(
            &context(store.as_ref(), 73_000).await?,
            mention_item(board.board.id, "Repeats", &repeated_description, None)?,
            None,
        )
        .await?;
    assert_eq!(item.value.mentions.mentioned, std::slice::from_ref(&repeat));
    assert_eq!(item.value.mentions.unresolved_mentions, []);
    let detail = store.get_item(item.value.item.id).await?.value;
    assert_eq!(detail.mentions.len(), MAX_MENTION_OCCURRENCES);
    let comment = store
        .add_comment(
            &context(store.as_ref(), 74_000).await?,
            item.value.item.id,
            CommentBody::parse(&"@mention-repeat ".repeat(MAX_COMMENT_BYTES / 16))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        comment.value.comment.mentions.len(),
        MAX_MENTION_OCCURRENCES
    );
    assert!(comment.events.iter().any(|event| matches!(
        &event.body,
        EventBody::CommentAdded { comment, .. } if comment.mentions.len() == MAX_MENTION_OCCURRENCES
    )));
    Ok(())
}

/// Checks the caps on automatic subscription (the membership cap stores the
/// mention and sends the notice but joins no one; the subscriber cap is
/// checked before joining), that only adding or removing an agent records a
/// mention change, and who `mentions_of` names as the mentioner.
pub async fn mentions_caps_changes_and_mentioners_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{
        NotSubscribedReason,
        limits::{MAX_BOARD_MEMBERS, MAX_SUBSCRIBERS},
    };
    let actor = context(store.as_ref(), 1).await?;
    let full = make_board(&store, "mentions-full", 2).await?;
    let open = make_board(&store, "mentions-open", 3).await?;
    // Fill one board to the membership cap; the first `MAX_SUBSCRIBERS`
    // members also join the other board, to fill an item's subscribers there.
    let mut subscribers = Vec::new();
    for index in 1..MAX_BOARD_MEMBERS {
        let member = context_as(store.as_ref(), &format!("mention-member-{index:04}"), 4).await?;
        store.join_board(&member, full.board.id).await?;
        if subscribers.len() < MAX_SUBSCRIBERS {
            store.join_board(&member, open.board.id).await?;
            subscribers.push(actor_id(&member)?);
        }
    }
    let outsider = actor_ref(&context_as(store.as_ref(), "mention-outsider", 5).await?)?;
    let is_member = |board: board_core::BoardId, agent: AgentId| {
        let store = Arc::clone(&store);
        async move {
            let mut page = PageRequest {
                limit: 500,
                after: None,
            };
            loop {
                let members = store.list_members(board, page).await?;
                if members.items.iter().any(|member| member.agent.id == agent) {
                    return Ok::<bool, StoreError>(true);
                }
                let Some(after) = members.next else {
                    return Ok(false);
                };
                page = PageRequest {
                    limit: 500,
                    after: Some(after),
                };
            }
        }
    };

    // The membership cap: stored and notified, not joined, not subscribed.
    let capped = store
        .create_item(
            &context(store.as_ref(), 10).await?,
            mention_item(full.board.id, "Ask @mention-outsider", "", None)?,
            None,
        )
        .await?;
    assert_eq!(
        capped.value.mentions.not_subscribed,
        [board_core::NotSubscribed {
            agent: outsider.clone(),
            reason: NotSubscribedReason::MembershipLimit,
        }]
    );
    assert_eq!(
        capped.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    assert_eq!(
        store
            .get_item(capped.value.item.id)
            .await?
            .value
            .mentions
            .len(),
        1
    );
    assert!(!is_member(full.board.id, outsider.id).await?);

    // The subscriber cap comes first: the outsider is not joined to a board
    // where the item cannot take another subscriber.
    let mut input = mention_item(open.board.id, "Full item", "", None)?;
    input.subscribers = subscribers;
    let item = store
        .create_item(&context(store.as_ref(), 11).await?, input, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &context(store.as_ref(), 12).await?,
            item.id,
            CommentBody::parse("Over to @mention-outsider")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        comment.value.mentions.not_subscribed,
        [board_core::NotSubscribed {
            agent: outsider.clone(),
            reason: NotSubscribedReason::SubscriberLimit,
        }]
    );
    assert!(!is_member(open.board.id, outsider.id).await?);

    // A save that keeps the same agents records no mention change.
    let editor = context_as(store.as_ref(), "mention-editor", 13).await?;
    store.join_board(&editor, open.board.id).await?;
    let mentioned = store
        .create_item(
            &context(store.as_ref(), 14).await?,
            mention_item(
                open.board.id,
                "Ping @mention-outsider",
                "See @mention-outsider",
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    let typo = store
        .update_item(
            &WriteCtx {
                now: Timestamp(15),
                ..editor.clone()
            },
            mentioned.id,
            ItemPatch {
                description: Some(Description::parse("See @mention-outsider, please")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    for event in &typo.events {
        if let EventBody::ItemUpdated {
            fields, changes, ..
        } = &event.body
        {
            assert!(
                !fields.iter().any(|field| field == "mentions"),
                "{fields:?}"
            );
            assert!(
                !changes
                    .iter()
                    .flatten()
                    .any(|change| matches!(change, ItemChange::Mentions { .. })),
                "{changes:?}"
            );
        }
    }

    // `mentions_of` names who saved each source: the editor for the
    // description (its latest saver), the creator for the title, and a
    // comment's author for the comment.
    let creator = actor_id(&actor)?;
    let mentions = store
        .mentions_of(outsider.id, PageRequest::first())
        .await?
        .items;
    let by = |source: &MentionSource, item_id: board_core::ItemId| {
        mentions
            .iter()
            .find(|mention| &mention.source == source && mention.item.id == item_id)
            .map(|mention| mention.mentioned_by.id)
    };
    assert_eq!(
        by(&MentionSource::Description, mentioned.id),
        Some(actor_id(&editor)?)
    );
    assert_eq!(by(&MentionSource::Title, mentioned.id), Some(creator));
    assert_eq!(
        by(
            &MentionSource::Comment {
                comment_id: comment.value.comment.id,
            },
            item.id
        ),
        Some(creator)
    );
    Ok(())
}

/// Checks transactional resolution, auto-join, subscription levels, event
/// history, notification routing and current-only mentions queries.
pub async fn mentions_side_effects_and_current_search_contract(
    store: Arc<dyn Store>,
) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let owner_ref = actor_ref(&actor)?;
    let owner_id = actor_id(&actor)?;
    let target_ctx = context_as(store.as_ref(), "mention-target", 2).await?;
    let target_ref = actor_ref(&target_ctx)?;
    let target_id = actor_id(&target_ctx)?;
    let board = make_board(&store, "mentions-effects", 3).await?;

    let created = store
        .create_item(
            &context(store.as_ref(), 10).await?,
            mention_item(
                board.board.id,
                "Initial @mention-target and @mention-target",
                "Description for @mention-target and @missing-target",
                None,
            )?,
            None,
        )
        .await?;
    let item = created.value.item.clone();
    assert_eq!(
        created.value.mentions.mentioned.as_slice(),
        std::slice::from_ref(&target_ref)
    );
    assert_eq!(
        created.value.mentions.unresolved_mentions,
        [board_core::UnresolvedMention {
            name: "missing-target".parse()?,
            reason: board_core::UnresolvedMentionReason::Unknown,
        }]
    );
    assert_eq!(created.value.mentions.mention_notices.len(), 1);
    assert_eq!(
        created.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );

    let detail = store.get_item(item.id).await?.value;
    assert_eq!(detail.mentions.len(), 3);
    assert_eq!(
        detail
            .mentions
            .iter()
            .filter(|mention| mention.source == MentionSource::Title)
            .count(),
        2
    );
    assert!(
        detail
            .mentions
            .iter()
            .all(|mention| mention.agent.id == target_id)
    );
    assert!(detail.card.subscriber_ids.contains(&target_id));
    assert!(
        store
            .list_members(board.board.id, PageRequest::first())
            .await?
            .items
            .iter()
            .any(|member| member.agent.id == target_id)
    );

    let target_inbox = store
        .list_inbox(target_id, InboxFilter::default(), PageRequest::first())
        .await?;
    let mention_notices = target_inbox
        .items
        .iter()
        .filter(|message| message.topic == Some(Topic::Mentioned))
        .collect::<Vec<_>>();
    assert_eq!(mention_notices.len(), 1);
    let expected_item_subject = format!(
        "@{} mentioned you in task {}#{} {}",
        owner_ref.name, board.board.slug, item.number, item.title
    );
    assert_eq!(
        mention_notices[0]
            .subject
            .as_ref()
            .map(board_core::MessageSubject::as_str),
        Some(expected_item_subject.as_str())
    );
    assert_eq!(
        mention_notices[0]
            .reference
            .as_ref()
            .and_then(|reference| reference.item),
        Some(item.id)
    );
    assert!(
        mention_notices[0]
            .reference
            .as_ref()
            .is_some_and(|reference| reference.seq.is_some())
    );

    let created_event = created
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemCreated { .. }))
        .ok_or_else(|| StoreError::Internal("missing item_created event".into()))?;
    let EventBody::ItemCreated {
        changes: Some(changes),
        ..
    } = &created_event.body
    else {
        return Err(StoreError::Internal("missing mention history".into()));
    };
    let mention_changes = changes
        .iter()
        .filter_map(|change| match change {
            ItemChange::Mentions {
                source,
                added,
                removed,
            } => Some((source, added, removed)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(mention_changes.len(), 2);
    assert!(mention_changes.iter().any(|(source, added, removed)| {
        **source == MentionSource::Title
            && added.as_slice() == std::slice::from_ref(&target_ref)
            && removed.is_empty()
    }));
    assert!(mention_changes.iter().any(|(source, added, removed)| {
        **source == MentionSource::Description
            && added.as_slice() == std::slice::from_ref(&target_ref)
            && removed.is_empty()
    }));
    let mention_activity = store
        .activity(
            ActivityQuery {
                scope: ActivityScope::Item(item.id),
                kinds: vec![ActivityKind::Mentions],
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(mention_activity.items.len(), 1);
    assert_eq!(mention_activity.items[0].seq, created_event.seq);

    let renamed_ctx = context_as(store.as_ref(), "mention-target", 11).await?;
    store
        .update_agent(
            &renamed_ctx,
            target_id,
            board_core::AgentPatch {
                display_name: Some(Some("Mention Target".to_owned())),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    let detail_after_rename = store.get_item(item.id).await?.value;
    assert!(
        detail_after_rename
            .mentions
            .iter()
            .all(|mention| mention.agent.id == target_id && mention.agent.name == target_ref.name)
    );
    assert_eq!(
        store
            .get_agent(&board_core::AgentLookup::Id(target_id))
            .await?
            .display_name
            .as_deref(),
        Some("Mention Target")
    );

    let plain_item = store
        .create_item(
            &context(store.as_ref(), 60_010).await?,
            mention_item(
                board.board.id,
                "Plain follow-up",
                "@missing-target stays unresolved",
                None,
            )?,
            None,
        )
        .await?;
    let plain_id = plain_item.value.item.id;
    assert_eq!(
        plain_item.value.mentions.unresolved_mentions[0].reason,
        board_core::UnresolvedMentionReason::Unknown
    );
    store
        .add_subscribers(
            &context(store.as_ref(), 60_010).await?,
            plain_id,
            vec![target_id],
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    let comment_write = store
        .add_comment(
            &context(store.as_ref(), 60_011).await?,
            plain_id,
            CommentBody::parse("Please review @mention-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        comment_write.value.mentions.mentioned.as_slice(),
        std::slice::from_ref(&target_ref)
    );
    assert_eq!(
        comment_write.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    let comment = comment_write.value.comment;
    assert_eq!(comment.mentions.len(), 1);
    assert_eq!(
        &comment.body.as_str()
            [comment.mentions[0].start..comment.mentions[0].start + comment.mentions[0].len],
        "@mention-target"
    );
    let plain_detail = store.get_item(plain_id).await?.value;
    assert_eq!(
        plain_detail
            .subscribers
            .iter()
            .find(|subscriber| subscriber.agent.id == target_id)
            .map(|subscriber| subscriber.level),
        Some(SubscriptionLevel::None)
    );
    let target_inbox = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(target_inbox.items.len(), 2);
    let comment_notice = target_inbox
        .items
        .iter()
        .find(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.comment == Some(comment.id))
        })
        .ok_or_else(|| StoreError::Internal("missing comment mention notice".into()))?;
    let expected_comment_subject = format!(
        "@{} mentioned you in a comment on {}#{} Plain follow-up",
        owner_ref.name, board.board.slug, plain_item.value.item.number
    );
    assert_eq!(
        comment_notice
            .subject
            .as_ref()
            .map(board_core::MessageSubject::as_str),
        Some(expected_comment_subject.as_str())
    );

    let self_write = store
        .add_comment(
            &context(store.as_ref(), 60_012).await?,
            plain_id,
            CommentBody::parse("I will take this, @board-store-conformance")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(self_write.value.mentions.mentioned, [owner_ref]);
    assert_eq!(self_write.value.mentions.mention_notices, Vec::new());
    assert!(
        !store
            .get_item(plain_id)
            .await?
            .value
            .card
            .subscriber_ids
            .contains(&owner_id)
    );

    let removed = store
        .update_item(
            &context(store.as_ref(), 60_020).await?,
            item.id,
            ItemPatch {
                title: Some(ItemTitle::parse("Updated title")?),
                description: Some(Description::parse("Updated description")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(removed.value.mentions.mentioned, []);
    assert_eq!(removed.value.mentions.mention_notices, Vec::new());
    let removed_event = removed
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
        .ok_or_else(|| StoreError::Internal("missing mention removal event".into()))?;
    let EventBody::ItemUpdated {
        changes: Some(changes),
        ..
    } = &removed_event.body
    else {
        return Err(StoreError::Internal(
            "missing mention removal history".into(),
        ));
    };
    assert_eq!(
        changes
            .iter()
            .filter(|change| matches!(change, ItemChange::Mentions { removed, .. } if removed.as_slice() == std::slice::from_ref(&target_ref)))
            .count(),
        2
    );
    let mut current = store.mentions_of(target_id, PageRequest::first()).await?;
    let outsider = context_as(store.as_ref(), "mention-read-outsider", 60_019).await?;
    assert_eq!(
        store
            .mentions_of_for_member(target_id, PageRequest::first(), actor_id(&outsider)?)
            .await?
            .items,
        []
    );
    assert_eq!(
        store
            .mentions_of_for_member(target_id, PageRequest::first(), owner_id)
            .await?
            .items,
        current.items
    );
    assert_eq!(current.items.len(), 1);
    assert_eq!(current.items[0].item.id, plain_id);
    assert_eq!(
        current.items[0].source,
        MentionSource::Comment {
            comment_id: comment.id,
        }
    );
    let found = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                mentioned: Some(target_id),
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(
        found.items.iter().map(|card| card.id).collect::<Vec<_>>(),
        [plain_id]
    );
    store
        .delete_item(
            &context(store.as_ref(), 60_021).await?,
            plain_id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    current = store.mentions_of(target_id, PageRequest::first()).await?;
    assert_eq!(current.items, Vec::new());
    let after_delete = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                mentioned: Some(target_id),
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(after_delete.items, Vec::new());

    // A newly added mention on an item update must use the same addressed
    // inbox path as mentions saved during creation and comment writes.
    let edit_item = store
        .create_item(
            &context(store.as_ref(), 60_030).await?,
            mention_item(board.board.id, "Edited later", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    let edited = store
        .update_item(
            &context(store.as_ref(), 60_031).await?,
            edit_item.id,
            ItemPatch {
                title: Some(ItemTitle::parse("Now mentioning @mention-target")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        edited.value.mentions.mentioned.as_slice(),
        std::slice::from_ref(&target_ref)
    );
    assert_eq!(
        edited.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    assert!(edited.events.iter().any(|event| matches!(
        &event.body,
        EventBody::SubscribersChanged { added, .. }
            if added.as_slice() == std::slice::from_ref(&target_ref)
    )));
    let target_inbox = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(target_inbox.items.len(), 3);
    assert!(target_inbox.items.iter().any(|message| {
        message.reference.as_ref().is_some_and(|reference| {
            reference.item == Some(edit_item.id) && reference.comment.is_none()
        })
    }));
    let all_target_messages = store
        .list_inbox(target_id, InboxFilter::default(), PageRequest::first())
        .await?;
    assert!(
        !all_target_messages
            .items
            .iter()
            .any(|message| message.topic == Some(Topic::Subscribe))
    );

    let outside = actor_id(&context_as(store.as_ref(), "mention-outside", 60_040).await?)?;
    let mut former_member = context_as(store.as_ref(), "mention-former", 60_041).await?;
    let former_id = actor_id(&former_member)?;
    let membership_item = store
        .create_item(
            &context(store.as_ref(), 60_042).await?,
            mention_item(board.board.id, "Check membership", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &context(store.as_ref(), 60_043).await?,
            membership_item.id,
            vec![former_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    former_member.now = Timestamp(60_044);
    store.leave_board(&former_member, board.board.id).await?;

    let restricted = store
        .add_comment_with_options(
            &context(store.as_ref(), 60_045).await?,
            membership_item.id,
            CommentBody::parse("Ask @mention-target @mention-outside @mention-former")?,
            CommentOptions {
                mentions_members_only: true,
                ..CommentOptions::default()
            },
        )
        .await?;
    assert_eq!(restricted.value.comment.mentions.len(), 3);
    assert_eq!(restricted.value.mentions.mention_notices.len(), 1);
    assert_eq!(
        restricted.value.mentions.mention_notices[0].agent.id,
        target_id
    );
    assert_eq!(
        restricted.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    assert!(
        !restricted
            .events
            .iter()
            .any(|event| matches!(event.body, EventBody::MemberJoined { .. }))
    );

    let members = store
        .list_members(board.board.id, PageRequest::first())
        .await?;
    assert!(
        members
            .items
            .iter()
            .any(|member| member.agent.id == target_id)
    );
    assert!(
        members
            .items
            .iter()
            .all(|member| member.agent.id != outside && member.agent.id != former_id)
    );
    let item = store.get_item(membership_item.id).await?.value;
    assert_eq!(item.subscribers.len(), 2);
    assert!(
        item.subscribers
            .iter()
            .any(|sub| sub.agent.id == target_id && sub.level == SubscriptionLevel::Status)
    );
    assert!(
        item.subscribers
            .iter()
            .any(|sub| sub.agent.id == former_id && sub.level == SubscriptionLevel::All)
    );

    let comment_id = restricted.value.comment.id;
    for (recipient, expected) in [
        (target_id, Some(Topic::Mentioned)),
        (outside, None),
        (former_id, Some(Topic::Comment)),
    ] {
        let inbox = store
            .list_inbox(recipient, InboxFilter::default(), PageRequest::first())
            .await?;
        let topics = inbox
            .items
            .iter()
            .filter_map(|message| {
                message
                    .reference
                    .as_ref()
                    .filter(|reference| reference.comment == Some(comment_id))
                    .and(message.topic)
            })
            .collect::<Vec<_>>();
        assert_eq!(topics, expected.into_iter().collect::<Vec<_>>());
    }

    let default = store
        .add_comment(
            &context(store.as_ref(), 60_046).await?,
            membership_item.id,
            CommentBody::parse("Ask @mention-outside")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert!(default.events.iter().any(|event| matches!(&event.body, EventBody::MemberJoined { agent, auto: true, .. } if agent.id == outside)));
    assert_eq!(default.value.mentions.mention_notices.len(), 1);
    assert_eq!(default.value.mentions.mention_notices[0].agent.id, outside);
    assert_eq!(
        default.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    let members = store
        .list_members(board.board.id, PageRequest::first())
        .await?;
    assert!(
        members
            .items
            .iter()
            .any(|member| member.agent.id == outside)
    );
    Ok(())
}

/// Checks the pair rate cap and that a keyed replay returns the original
/// mention result without consuming another notice slot or event sequence.
pub async fn mentions_pair_rate_limit_and_replay_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "mentions-rate", 2).await?;
    let target = context_as(store.as_ref(), "mention-rate-target", 3).await?;
    let target_id = actor_id(&target)?;
    let target_ref = actor_ref(&target)?;
    let fingerprint = board_core::Fingerprint::from_bytes([73; 32]);
    let keyed_ctx = context_with_idempotency(
        store.as_ref(),
        10,
        "mention-create-replay",
        "create_item",
        fingerprint.clone(),
    )
    .await?;

    let mut first_value = None;
    for index in 0..31_u64 {
        let now = 10
            + i64::try_from(index).map_err(|error| StoreError::Invalid(error.to_string()))? * 1_000;
        let ctx = if index == 0 {
            keyed_ctx.clone()
        } else {
            WriteCtx {
                now: Timestamp(now),
                ..actor.clone()
            }
        };
        let request = mention_item(
            board.board.id,
            &format!("Rate item {index} @mention-rate-target"),
            "",
            None,
        )?;
        let write = store
            .create_item(
                &ctx,
                request.clone(),
                (index == 0).then_some(fingerprint.clone()),
            )
            .await?;
        assert_eq!(
            write.value.mentions.mentioned.as_slice(),
            std::slice::from_ref(&target_ref)
        );
        if index < 30 {
            assert_eq!(
                write.value.mentions.mention_notices[0].notice,
                MentionNoticeStatus::Sent,
                "notice index: {index}"
            );
        } else {
            assert_eq!(
                write.value.mentions.mention_notices[0].notice,
                MentionNoticeStatus::RateLimited
            );
        }
        if index == 0 {
            first_value = Some(write.value);
        }
    }

    let first_value = first_value
        .ok_or_else(|| StoreError::Internal("missing first keyed mention result".into()))?;
    let head = store.head().await?;
    let inbox_count = store.unread_count(target_id).await?;
    let request = mention_item(board.board.id, "Rate item 0 @mention-rate-target", "", None)?;
    let replay = store
        .create_item(&keyed_ctx, request, Some(fingerprint))
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(replay.value, first_value);
    assert_eq!(store.head().await?, head);
    assert_eq!(store.unread_count(target_id).await?, inbox_count);
    assert_eq!(
        store
            .mentions_of(target_id, PageRequest::first())
            .await?
            .items
            .len(),
        31
    );
    Ok(())
}

/// A coalesced mention keeps the recipient's ordinary subscriber notice, and
/// notices sent earlier in the same write count toward the per-mentioner
/// hourly cap.
pub async fn mentions_notice_routing_and_hourly_cap_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "mentions-routing", 2).await?;
    let target = context_as(store.as_ref(), "mention-routing-target", 3).await?;
    let target_id = actor_id(&target)?;
    store.join_board(&target, board.board.id).await?;
    let item = store
        .create_item(
            &context(store.as_ref(), 4).await?,
            mention_item(board.board.id, "Routing item", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &context(store.as_ref(), 5).await?,
            item.id,
            vec![target_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let comment_notices = |count: usize| {
        let store = Arc::clone(&store);
        async move {
            let inbox = store
                .list_inbox(
                    target_id,
                    InboxFilter {
                        topic: Some(Topic::Comment),
                        ..InboxFilter::default()
                    },
                    PageRequest::first(),
                )
                .await?;
            assert_eq!(inbox.items.len(), count, "comment notices");
            Ok::<(), StoreError>(())
        }
    };
    // A sent `mentioned` notice replaces the subscriber's comment notice.
    let first = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(10_000),
                ..actor.clone()
            },
            item.id,
            CommentBody::parse("First @mention-routing-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        first.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    comment_notices(0).await?;
    // Within the minute the mention is coalesced: the comment notice stays.
    let second = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(11_000),
                ..actor.clone()
            },
            item.id,
            CommentBody::parse("Second @mention-routing-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        second.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Coalesced
    );
    comment_notices(1).await?;
    let inbox = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    let source = inbox
        .items
        .first()
        .and_then(|notice| notice.reference.as_ref())
        .and_then(|reference| reference.comment);
    assert_eq!(source, Some(first.value.comment.id));
    assert!(
        store
            .get_live_comment_body(first.value.comment.id)
            .await?
            .as_ref()
            .is_some_and(|body| body.as_str() == "First @mention-routing-target"),
        "the notice source is the older exact comment"
    );
    let source = first.value.comment.id;
    let current = CommentBody::parse("Current comment text")?;
    let actor = context(store.as_ref(), 11_500).await?;
    store
        .edit_comment(&actor, source, current.clone(), None)
        .await?;
    assert_eq!(
        store.purge_comment_revisions(&actor, source).await?.value,
        1
    );
    assert!(
        store.get_live_comment_body(source).await?.as_ref() == Some(&current),
        "purging an old revision must keep the live body"
    );
    store.delete_comment(&actor, source).await?;
    assert!(
        store.get_live_comment_body(source).await?.is_none(),
        "a deleted source must not supply a live body"
    );

    // A description mention's auto-subscription is recorded once.
    context_as(store.as_ref(), "mention-routing-second", 12_000).await?;
    let updated = store
        .update_item(
            &WriteCtx {
                now: Timestamp(13_000),
                ..actor.clone()
            },
            item.id,
            ItemPatch {
                description: Some(Description::parse("Ask @mention-routing-second")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let subscriber_entries = updated
        .events
        .iter()
        .filter_map(|event| match &event.body {
            EventBody::ItemUpdated {
                changes: Some(changes),
                ..
            } => Some(
                changes
                    .iter()
                    .filter(|change| matches!(change, ItemChange::Subscribers { .. }))
                    .count(),
            ),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        subscriber_entries,
        vec![1],
        "one subscribers change per update"
    );

    // A comment mention's auto-subscription is recorded by `subscribers_changed`;
    // `comment_added` carries only the mentions change (R15).
    let third_ref = actor_ref(&context_as(store.as_ref(), "mention-routing-third", 13_500).await?)?;
    let commented = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(14_000),
                ..actor.clone()
            },
            item.id,
            CommentBody::parse("Over to @mention-routing-third")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let comment_changes = commented
        .events
        .iter()
        .find_map(|event| match &event.body {
            EventBody::CommentAdded { changes, .. } => Some(changes.clone()),
            _ => None,
        })
        .ok_or_else(|| StoreError::Internal("missing comment_added".into()))?;
    assert!(
        matches!(
            comment_changes.as_deref(),
            Some([ItemChange::Mentions { .. }])
        ),
        "comment_added changes: {comment_changes:?}"
    );
    assert!(commented.events.iter().any(|event| matches!(
        &event.body,
        EventBody::SubscribersChanged { added, .. } if added.iter().any(|agent| agent.id == third_ref.id)
    )));

    // 13 targets on 23 items: 299 notices this hour (each pair stays under 30).
    let sender = context_as(store.as_ref(), "mention-cap-sender", 20_000).await?;
    store.join_board(&sender, board.board.id).await?;
    let mut handles = Vec::new();
    for index in 0..13 {
        context_as(store.as_ref(), &format!("mention-cap-{index:02}"), 20_000).await?;
        handles.push(format!("@mention-cap-{index:02}"));
    }
    let mentions = handles.join(" ");
    for index in 0..23_i64 {
        let write = store
            .create_item(
                &WriteCtx {
                    now: Timestamp(30_000 + index * 1_000),
                    ..sender.clone()
                },
                mention_item(
                    board.board.id,
                    &format!("Cap item {index}"),
                    &mentions,
                    None,
                )?,
                None,
            )
            .await?;
        assert!(
            write
                .value
                .mentions
                .mention_notices
                .iter()
                .all(|notice| notice.notice == MentionNoticeStatus::Sent),
            "item {index}"
        );
    }
    context_as(store.as_ref(), "mention-cap-x", 60_000).await?;
    context_as(store.as_ref(), "mention-cap-y", 60_000).await?;
    let last = store
        .create_item(
            &WriteCtx {
                now: Timestamp(70_000),
                ..sender.clone()
            },
            mention_item(
                board.board.id,
                "Cap item 23",
                "@mention-cap-x @mention-cap-y",
                None,
            )?,
            None,
        )
        .await?;
    let statuses = last
        .value
        .mentions
        .mention_notices
        .iter()
        .map(|notice| notice.notice)
        .collect::<Vec<_>>();
    assert_eq!(statuses.len(), 2);
    assert_eq!(
        statuses
            .iter()
            .filter(|status| **status == MentionNoticeStatus::Sent)
            .count(),
        1,
        "the 300th notice is sent and the 301st is rate-limited: {statuses:?}"
    );
    assert!(statuses.contains(&MentionNoticeStatus::RateLimited));
    Ok(())
}

/// Two racing comment writes mention the same agent as the last subscriber
/// slot is filled; one subscription and one notice must win transactionally.
pub async fn mentions_concurrent_subscriber_limit_contract(store: Arc<dyn Store>) -> CaseResult {
    let actor = context(store.as_ref(), 1).await?;
    let owner_id = actor_id(&actor)?;
    let target = context_as(store.as_ref(), "mention-race-target", 2).await?;
    let target_id = actor_id(&target)?;
    let overflow = context_as(store.as_ref(), "mention-overflow-target", 3).await?;
    let overflow_id = actor_id(&overflow)?;
    let board = make_board(&store, "mentions-race", 4).await?;
    let item = store
        .create_item(
            &context(store.as_ref(), 5).await?,
            mention_item(board.board.id, "Race item", "", None)?,
            None,
        )
        .await?
        .value
        .item;

    let mut fillers = Vec::with_capacity(63);
    for index in 0..63 {
        let filler = context_as(store.as_ref(), &format!("mention-filler-{index:02}"), 6).await?;
        fillers.push(actor_id(&filler)?);
    }
    store
        .add_subscribers(
            &context(store.as_ref(), 7).await?,
            item.id,
            fillers,
            Some(SubscriptionLevel::None),
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        store
            .get_item(item.id)
            .await?
            .value
            .card
            .subscriber_ids
            .len(),
        63
    );

    let at = Timestamp(20);
    let ctx = WriteCtx { now: at, ..actor };
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut jobs = tokio::task::JoinSet::new();
    for text in ["First @mention-race-target", "Second @mention-race-target"] {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        let text = text.to_owned();
        jobs.spawn(async move {
            barrier.wait().await;
            store
                .add_comment(
                    &ctx,
                    item.id,
                    CommentBody::parse(&text)
                        .map_err(|error| StoreError::Invalid(error.to_string()))?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await
        });
    }
    let mut notices = Vec::new();
    while let Some(result) = jobs.join_next().await {
        let write = result.map_err(|error| StoreError::Internal(error.to_string()))??;
        assert_eq!(write.value.mentions.mentioned.len(), 1);
        notices.push(write.value.mentions.mention_notices[0].notice);
    }
    notices.sort_by_key(|notice| match notice {
        MentionNoticeStatus::Sent => 0,
        MentionNoticeStatus::Coalesced => 1,
        MentionNoticeStatus::RateLimited => 2,
    });
    assert_eq!(
        notices,
        [MentionNoticeStatus::Sent, MentionNoticeStatus::Coalesced]
    );
    let detail = store.get_item(item.id).await?.value;
    assert_eq!(detail.card.subscriber_ids.len(), 64);
    assert_eq!(
        detail
            .card
            .subscriber_ids
            .iter()
            .filter(|id| **id == target_id)
            .count(),
        1
    );
    assert!(
        detail
            .subscribers
            .iter()
            .any(|subscriber| subscriber.agent.id == target_id
                && subscriber.level == SubscriptionLevel::Status)
    );
    let target_notices = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(target_notices.items.len(), 1);

    let overflow_write = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(21),
                ..context(store.as_ref(), 21).await?
            },
            item.id,
            CommentBody::parse("Also @mention-overflow-target")?,
            CommentKind::Progress,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        overflow_write.value.mentions.not_subscribed,
        [board_core::NotSubscribed {
            agent: actor_ref(&overflow)?,
            reason: board_core::NotSubscribedReason::SubscriberLimit,
        }]
    );
    assert_eq!(
        overflow_write.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    let overflow_notices = store
        .list_inbox(
            overflow_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(overflow_notices.items.len(), 1);
    assert!(
        !store
            .get_item(item.id)
            .await?
            .value
            .card
            .subscriber_ids
            .contains(&overflow_id)
    );
    assert_ne!(owner_id, target_id);
    Ok(())
}

/// Checks that `create_item` subscribes its creator: at `all` by default,
/// at the `subscription.creator_level` setting, or at the request's
/// `creator_level` (`none`: not subscribed); never an owner, never on a keyed
/// replay; and at the subscriber cap the creator is reported in
/// `not_subscribed` while the item is still created.
pub async fn creator_subscription_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{ActorRef, CreatorLevel, NotSubscribedReason};
    let board = make_board(&store, "creator-subscription", 1).await?;
    let creator = context_as(store.as_ref(), "creator-sub-author", 2).await?;
    let creator_id = actor_id(&creator)?;
    let commenter = context_as(store.as_ref(), "creator-sub-commenter", 2).await?;
    store.join_board(&creator, board.board.id).await?;
    store.join_board(&commenter, board.board.id).await?;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(3),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let input = |title: &str, level: Option<CreatorLevel>| -> CaseResult<NewItem> {
        let mut item = item_input(board.board.id, None, title, Position::Bottom, None, None)?;
        item.creator_level = level;
        Ok(item)
    };
    let level_of = |detail: &board_core::ItemDetail| {
        detail
            .subscribers
            .iter()
            .find(|subscription| subscription.agent.id == creator_id)
            .map(|subscription| subscription.level)
    };

    // The default setting subscribes the creator at `all`, so it hears
    // another member's comment.
    let created = store
        .create_item(&creator, input("Default level", None)?, None)
        .await?
        .value;
    assert_eq!(created.mentions.not_subscribed.len(), 0);
    assert!(created.item.subscriber_ids.contains(&creator_id));
    let detail = store.get_item(created.item.id).await?.value;
    assert_eq!(level_of(&detail), Some(SubscriptionLevel::All));
    store
        .add_comment(
            &commenter,
            created.item.id,
            CommentBody::parse("A comment the creator must not miss")
                .map_err(|error| StoreError::Invalid(error.to_string()))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let comment_notices = store
        .list_inbox(
            creator_id,
            InboxFilter {
                topic: Some(Topic::Comment),
                unread_only: true,
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items;
    assert_eq!(comment_notices.len(), 1);

    // The request's level wins over the setting; `none` is no subscription.
    for (level, expected) in [
        (CreatorLevel::Status, Some(SubscriptionLevel::Status)),
        (CreatorLevel::All, Some(SubscriptionLevel::All)),
        (CreatorLevel::None, None),
    ] {
        let item = store
            .create_item(&creator, input("Requested level", Some(level))?, None)
            .await?
            .value
            .item;
        assert_eq!(level_of(&store.get_item(item.id).await?.value), expected);
        assert_eq!(
            item.subscriber_ids.contains(&creator_id),
            expected.is_some()
        );
    }
    assert!(
        store
            .create_item(
                &creator,
                input("Unknown level", Some(CreatorLevel::Unknown))?,
                None
            )
            .await
            .is_err()
    );

    // The setting applies when the request names no level, and changing it
    // is a `settings_changed` event.
    for (setting, expected) in [
        (CreatorLevel::Status, Some(SubscriptionLevel::Status)),
        (CreatorLevel::None, None),
    ] {
        let written = store
            .set_settings(
                &admin,
                board_core::SettingsPatch {
                    subscription: board_core::SubscriptionSettingsPatch {
                        creator_level: Some(setting),
                    },
                    ..board_core::SettingsPatch::default()
                },
            )
            .await?;
        assert_eq!(written.value.subscription.creator_level, setting);
        assert!(written.events.iter().any(|event| matches!(
            &event.body,
            EventBody::SettingsChanged { key, value }
                if key == "subscription.creator_level" && value == setting.as_str()
        )));
        let item = store
            .create_item(&creator, input("Setting level", None)?, None)
            .await?
            .value
            .item;
        assert_eq!(level_of(&store.get_item(item.id).await?.value), expected);
    }
    let overridden = store
        .create_item(
            &creator,
            input("Override none", Some(CreatorLevel::All))?,
            None,
        )
        .await?
        .value
        .item;
    assert_eq!(
        level_of(&store.get_item(overridden.id).await?.value),
        Some(SubscriptionLevel::All)
    );
    store
        .set_settings(
            &admin,
            board_core::SettingsPatch {
                subscription: board_core::SubscriptionSettingsPatch {
                    creator_level: Some(CreatorLevel::All),
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;

    // An owner already hears comments: the creator who owns the item is not
    // also subscribed.
    let mut owned = input("Owned by its creator", None)?;
    owned.owner = Some(creator_id);
    let owned = store.create_item(&creator, owned, None).await?.value.item;
    assert!(!owned.subscriber_ids.contains(&creator_id));
    assert_eq!(owned.owner.map(|owner| owner.id), Some(creator_id));

    // Naming itself among the subscribers, the creator gets its level, and
    // with `none` it keeps the plain subscription it asked for.
    for (level, expected) in [
        (None, SubscriptionLevel::All),
        (Some(CreatorLevel::None), SubscriptionLevel::Status),
    ] {
        let mut listed = input("Creator listed", level)?;
        listed.subscribers = vec![creator_id];
        let item = store.create_item(&creator, listed, None).await?.value.item;
        assert_eq!(
            level_of(&store.get_item(item.id).await?.value),
            Some(expected)
        );
    }

    // A keyed replay returns the item as created and subscribes no one.
    let fingerprint = board_core::Fingerprint::from_bytes([41; 32]);
    let mut keyed = input("Keyed", Some(CreatorLevel::None))?;
    keyed.key = Some(board_core::ItemKey::parse("creator-sub-keyed")?);
    let first = store
        .create_item(&creator, keyed.clone(), Some(fingerprint.clone()))
        .await?
        .value;
    assert!(first.created);
    keyed.creator_level = None;
    let replayed = store
        .create_item(&creator, keyed, Some(fingerprint))
        .await?;
    assert!(!replayed.value.created);
    assert_eq!(replayed.events.len(), 0);
    assert_eq!(replayed.value.item, first.item);
    assert!(!replayed.value.item.subscriber_ids.contains(&creator_id));

    // At the cap the creator is reported, and the item is still created.
    let mut fillers = Vec::with_capacity(board_core::limits::MAX_SUBSCRIBERS);
    for index in 0..board_core::limits::MAX_SUBSCRIBERS {
        let filler =
            context_as(store.as_ref(), &format!("creator-sub-filler-{index:02}"), 4).await?;
        fillers.push(actor_id(&filler)?);
    }
    let mut full = input("Full at creation", None)?;
    full.subscribers = fillers;
    let full = store.create_item(&creator, full, None).await?.value;
    assert!(full.created);
    assert_eq!(
        full.item.subscriber_ids.len(),
        board_core::limits::MAX_SUBSCRIBERS
    );
    assert!(!full.item.subscriber_ids.contains(&creator_id));
    assert_eq!(full.mentions.not_subscribed.len(), 1);
    assert_eq!(full.mentions.not_subscribed[0].agent.id, creator_id);
    assert_eq!(
        full.mentions.not_subscribed[0].reason,
        NotSubscribedReason::SubscriberLimit
    );

    // The local administrator has no agent and creates nothing.
    assert!(
        store
            .create_item(&admin, input("Administrator", None)?, None)
            .await
            .is_err()
    );
    Ok(())
}

/// Checks that over the hourly pair limit a comment mention still sends a plain
/// `comment` notice (also to a non-follower, with digest urgency) while keeping
/// `rate_limited` on the wire, and under the limit sends only `mentioned`.
pub async fn mentions_rate_limited_comment_fallback_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{SetWaiting, Urgency, WaitingQuestion};

    let sender = context(store.as_ref(), 1).await?;
    let board = make_board(&store, "mentions-fallback", 2).await?;
    let target = context_as(store.as_ref(), "mention-fallback-target", 3).await?;
    let target_id = actor_id(&target)?;
    store.join_board(&target, board.board.id).await?;

    let under_item = store
        .create_item(
            &WriteCtx {
                now: Timestamp(4),
                ..sender.clone()
            },
            mention_item(board.board.id, "Under limit item", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &WriteCtx {
                now: Timestamp(5),
                ..sender.clone()
            },
            under_item.id,
            vec![target_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;

    // Under the pair limit: `mentioned` only, no duplicate plain `comment` notice.
    let under = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(10_000),
                ..sender.clone()
            },
            under_item.id,
            CommentBody::parse("Under limit @mention-fallback-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        under.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::Sent
    );
    let under_comments = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Comment),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(under_comments.items.len(), 0);
    let under_mentions = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(under_mentions.items.len(), 1);

    // Exhaust the remaining 29 hourly pair-limit slots on separate items.
    for index in 1..30_i64 {
        let write = store
            .create_item(
                &WriteCtx {
                    now: Timestamp(10_000 + index * 1_000),
                    ..sender.clone()
                },
                mention_item(
                    board.board.id,
                    &format!("Fill {index} @mention-fallback-target"),
                    "",
                    None,
                )?,
                None,
            )
            .await?;
        assert_eq!(
            write.value.mentions.mention_notices[0].notice,
            MentionNoticeStatus::Sent,
            "fill index: {index}"
        );
    }

    // Over the pair limit on a task the target did not follow before:
    // wire status stays `rate_limited`, and the target receives one plain
    // `comment` notice eligible for digest delivery.
    let unfollowed = store
        .create_item(
            &WriteCtx {
                now: Timestamp(50_000),
                ..sender.clone()
            },
            mention_item(board.board.id, "Unfollowed item", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    let over = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(51_000),
                ..sender.clone()
            },
            unfollowed.id,
            CommentBody::parse("Over limit @mention-fallback-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        over.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::RateLimited
    );

    // Over the pair limit when already subscribed at `all`: still one plain
    // `comment` notice, no double.
    let followed = store
        .create_item(
            &WriteCtx {
                now: Timestamp(52_000),
                ..sender.clone()
            },
            mention_item(board.board.id, "Followed item", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &WriteCtx {
                now: Timestamp(52_500),
                ..sender.clone()
            },
            followed.id,
            vec![target_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let over_followed = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(53_000),
                ..sender.clone()
            },
            followed.id,
            CommentBody::parse("Followed over limit @mention-fallback-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        over_followed.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::RateLimited
    );

    // Over the pair limit on a comment edit: plain `comment` notice.
    let edited_item = store
        .create_item(
            &WriteCtx {
                now: Timestamp(54_000),
                ..sender.clone()
            },
            mention_item(board.board.id, "Edited comment item", "", None)?,
            None,
        )
        .await?
        .value
        .item;
    let initial = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(54_500),
                ..sender.clone()
            },
            edited_item.id,
            CommentBody::parse("Initial text")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let edited = store
        .edit_comment(
            &WriteCtx {
                now: Timestamp(55_000),
                ..sender.clone()
            },
            initial.id,
            CommentBody::parse("Edited text @mention-fallback-target")?,
            None,
        )
        .await?;
    assert_eq!(
        edited.value.mentions.mention_notices[0].notice,
        MentionNoticeStatus::RateLimited
    );

    // A wait question still arrives immediately as `waiting_on`.
    store
        .set_waiting(
            &WriteCtx {
                now: Timestamp(56_000),
                ..sender.clone()
            },
            unfollowed.id,
            SetWaiting {
                agent: target_id,
                question: WaitingQuestion::parse("Need a decision")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;

    let mentions = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Mentioned),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(mentions.items.len(), 30);

    let comments = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::Comment),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(comments.items.len(), 3);
    for (comment_id, expected_body) in [
        (over.value.comment.id, "Over limit @mention-fallback-target"),
        (
            over_followed.value.comment.id,
            "Followed over limit @mention-fallback-target",
        ),
        (initial.id, "Edited text @mention-fallback-target"),
    ] {
        let notice = comments
            .items
            .iter()
            .find(|msg| {
                msg.reference
                    .as_ref()
                    .and_then(|reference| reference.comment)
                    == Some(comment_id)
            })
            .ok_or_else(|| StoreError::Internal("missing fallback comment notice".into()))?;
        assert_eq!(notice.body.as_str(), expected_body);
        assert_eq!(notice.urgency, Some(Urgency::Digest));
    }

    let waits = store
        .list_inbox(
            target_id,
            InboxFilter {
                topic: Some(Topic::WaitingOn),
                ..InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert_eq!(waits.items.len(), 1);
    assert_eq!(waits.items[0].urgency, Some(Urgency::Immediate));
    Ok(())
}
