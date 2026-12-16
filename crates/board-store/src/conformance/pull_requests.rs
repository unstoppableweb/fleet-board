//! Pull-request metadata contracts shared by every backend.
use super::{CaseResult, context, item_input, item_query, make_board, make_item, owner};
use crate::{FindItemsQuery, FindItemsSelector, Idempotency, ItemSearch, Store, StoreError};
use board_core::{
    EventBody, Fingerprint, IdempotencyKey, ItemKind, ItemSort, PageRequest, PullRequestRef,
    RepoRef, WaitingQuestion,
    input::{ItemPatch, Position, Precondition},
};
use std::sync::Arc;

fn find_query(selector: FindItemsSelector) -> FindItemsQuery {
    FindItemsQuery {
        selector: Some(selector),
        active_before: None,
        owner_state: None,
        search: crate::ItemSearch::default(),
        sort: ItemSort::Rank,
        kind: None,
        prefer_board: None,
    }
}

async fn waiting_search_item(
    store: &dyn Store,
    ctx: &crate::WriteCtx,
    board: board_core::BoardId,
    title: &str,
    field_value: &str,
    waiting_on: board_core::AgentId,
) -> CaseResult<board_core::ItemCard> {
    let mut input = item_input(board, None, title, Position::Bottom, None, None)?;
    input.fields.insert(
        board_core::FieldKey::parse("scope")?,
        board_core::FieldValue::parse(field_value)?,
    );
    let item = store.create_item(ctx, input, None).await?.value.item;
    store
        .set_waiting(
            ctx,
            item.id,
            board_core::SetWaiting {
                agent: waiting_on,
                question: WaitingQuestion::parse("Which choice should I make?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await
        .map(|written| written.value)
}

/// Creation, set deltas, cap enforcement, task-only validation, and keyed replay.
pub async fn pull_request_mutations_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "prs", 1).await?.board.id;
    let ctx = context(store.as_ref(), 2).await?;
    let reference = PullRequestRef::parse("OpenAI/Board#12")?;
    let second = PullRequestRef::parse("openai/board#13")?;
    let mut input = item_input(board, None, "PR work", Position::Bottom, None, None)?;
    input.pull_requests = vec![reference.clone(), reference.clone()];
    let create_ctx = crate::WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("create-pr")?,
            method: "create_item".into(),
            fingerprint: Fingerprint::from_bytes([22; 32]),
        }),
        ..ctx.clone()
    };
    let created = store.create_item(&create_ctx, input.clone(), None).await?;
    let create_replay = store.create_item(&create_ctx, input.clone(), None).await?;
    assert!(create_replay.replayed);
    assert_eq!(create_replay.events.len(), 0);
    assert_eq!(create_replay.value, created.value);
    assert_eq!(create_replay.cursor, created.cursor);
    let item = created.value.item;
    assert_eq!(
        item.pull_requests.as_slice(),
        std::slice::from_ref(&reference)
    );
    assert!(created.events.iter().any(|event| matches!(&event.body, EventBody::ItemCreated { item, .. } if item.pull_requests.as_slice() == std::slice::from_ref(&reference))));
    let added = store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                add_pull_requests: vec![second.clone()],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(added.value.item.version, item.version + 1);
    assert!(added.events.iter().any(|event| matches!(&event.body, EventBody::ItemUpdated { fields, .. } if fields == &["pull_requests"])));
    let absent = PullRequestRef::parse("openai/board#999")?;
    let noop = store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                add_pull_requests: vec![second.clone()],
                remove_pull_requests: vec![absent],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(noop.value, added.value);
    assert_eq!(noop.events.len(), 0);
    assert_eq!(noop.cursor, added.cursor);
    let keyed = crate::WriteCtx {
        idempotency: Some(Idempotency {
            key: IdempotencyKey::parse("remove-pr")?,
            method: "update_item".into(),
            fingerprint: Fingerprint::from_bytes([21; 32]),
        }),
        ..ctx.clone()
    };
    let patch = ItemPatch {
        remove_pull_requests: vec![reference.clone()],
        ..ItemPatch::default()
    };
    let removed = store
        .update_item(&keyed, item.id, patch.clone(), Precondition::default())
        .await?;
    assert_eq!(removed.value.item.pull_requests, [second]);
    let replay = store
        .update_item(&keyed, item.id, patch, Precondition::default())
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.events.len(), 0);
    assert_eq!(replay.value, removed.value);
    assert_eq!(replay.cursor, removed.cursor);
    let cleared = store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                remove_pull_requests: removed.value.item.pull_requests,
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(cleared.value.item.pull_requests.len(), 0);
    // The card (an `ItemUpdated` answer carries it under `item`) omits an empty list.
    let wire = serde_json::to_value(cleared.value.item)
        .map_err(|error| StoreError::Internal(error.to_string()))?;
    assert!(wire.get("pull_requests").is_none());
    let refs = (1..=32)
        .map(|n| PullRequestRef::parse(&format!("a/b#{n}")))
        .collect::<Result<Vec<_>, _>>()?;
    input.pull_requests = refs.clone();
    let full = store
        .create_item(&ctx, input.clone(), None)
        .await?
        .value
        .item;
    let extra = PullRequestRef::parse("a/b#33")?;
    assert!(matches!(
        store
            .update_item(
                &ctx,
                full.id,
                ItemPatch {
                    add_pull_requests: vec![extra.clone()],
                    ..ItemPatch::default()
                },
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(store.get_item(full.id).await?.value.card, full);
    input.pull_requests.push(extra.clone());
    assert!(matches!(
        store.create_item(&ctx, input.clone(), None).await,
        Err(StoreError::Invalid(_))
    ));
    // The bound applies to the resulting set; a remove plus add at the cap succeeds.
    let swapped = store
        .update_item(
            &ctx,
            full.id,
            ItemPatch {
                add_pull_requests: vec![extra],
                remove_pull_requests: vec![refs[0].clone()],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(swapped.value.item.pull_requests.len(), 32);
    input.kind = ItemKind::Project;
    input.pull_requests = vec![reference.clone()];
    assert!(matches!(
        store.create_item(&ctx, input.clone(), None).await,
        Err(StoreError::Invalid(_))
    ));
    input.pull_requests.clear();
    let project = store.create_item(&ctx, input, None).await?.value.item;
    for patch in [
        ItemPatch {
            add_pull_requests: vec![reference.clone()],
            ..ItemPatch::default()
        },
        ItemPatch {
            remove_pull_requests: vec![reference],
            ..ItemPatch::default()
        },
    ] {
        assert!(matches!(
            store
                .update_item(&ctx, project.id, patch, Precondition::default())
                .await,
            Err(StoreError::Invalid(_))
        ));
    }
    Ok(())
}

/// Indexed filters, deduplicated cross-board pages, and deletion cleanup.
pub async fn pull_request_search_contract(store: Arc<dyn Store>) -> CaseResult {
    let a = make_board(&store, "pr-a", 1).await?.board.id;
    let b = make_board(&store, "pr-b", 2).await?.board.id;
    let ctx = context(store.as_ref(), 3).await?;
    let reference = PullRequestRef::parse("a/b#1")?;
    let other = PullRequestRef::parse("a/b#2")?;
    let mut expected = Vec::new();
    for board in [a, b] {
        for _ in 0..2 {
            let mut input = item_input(board, None, "Linked", Position::Bottom, None, None)?;
            input.pull_requests = vec![reference.clone(), other.clone()];
            expected.push(store.create_item(&ctx, input, None).await?.value.item);
        }
        make_item(&store, board, None, "Unlinked", 4).await?;
    }
    let mut query = item_query(a, None);
    query.pull_request = Some(reference.clone());
    assert_eq!(
        store
            .list_items(query.clone(), PageRequest::first())
            .await?
            .items
            .len(),
        2
    );
    query.pull_request = Some(PullRequestRef::parse("x/y#3")?);
    assert_eq!(
        store
            .list_items(query.clone(), PageRequest::first())
            .await?
            .items
            .len(),
        0
    );
    query.pull_request = None;
    query.repo = Some(RepoRef::parse("A/B")?);
    assert_eq!(
        store
            .list_items(query, PageRequest::first())
            .await?
            .items
            .len(),
        2
    );
    expected.sort_by_key(|card| (card.board_id, card.number));
    for selector in [
        find_query(FindItemsSelector::PullRequest(reference)),
        find_query(FindItemsSelector::Repo(RepoRef::parse("a/b")?)),
    ] {
        let mut after = None;
        let mut actual = Vec::new();
        loop {
            let page = store
                .find_items(selector.clone(), PageRequest { limit: 1, after })
                .await?;
            actual.extend(page.items);
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(actual, expected);
    }

    let owner_id = owner(store.as_ref(), "agent:search-owner").await?;
    let subscriber_id = owner(store.as_ref(), "agent:search-subscriber").await?;
    let search_link = board_core::Link::parse_pair("session=ses-search")?;
    let session = board_core::FieldKey::parse("fleet.session")?;
    let model = board_core::FieldKey::parse("model")?;
    let mut search_items = Vec::new();
    for board in [a, b] {
        let mut input = item_input(board, None, "Search match", Position::Bottom, None, None)?;
        input.owner = Some(owner_id);
        input.subscribers = vec![subscriber_id];
        input.links = vec![search_link.clone()];
        input.fields = [
            (
                session.clone(),
                board_core::FieldValue::parse("ses-search")?,
            ),
            (model.clone(), board_core::FieldValue::parse("opus")?),
        ]
        .into();
        search_items.push(store.create_item(&ctx, input, None).await?.value.item);
    }
    search_items.sort_by_key(|card| (card.board_id, card.number));
    let mut field_only = item_input(a, None, "Field-only match", Position::Bottom, None, None)?;
    field_only.fields.insert(
        session.clone(),
        board_core::FieldValue::parse("ses-search")?,
    );
    let field_only = store.create_item(&ctx, field_only, None).await?.value.item;

    // Activity order changes the ordering, never the matches: an unowned
    // item carrying the field is found too, with its projected category.
    let mut by_field_activity = FindItemsQuery::from_search(ItemSearch {
        fields: vec!["fleet.session=ses-search".parse()?],
        ..ItemSearch::default()
    });
    by_field_activity.sort = board_core::ItemSort::Activity;
    let by_field_activity = store
        .find_items(by_field_activity, PageRequest::first())
        .await?;
    assert_eq!(by_field_activity.items.len(), search_items.len() + 1);
    assert!(
        by_field_activity
            .items
            .iter()
            .any(|card| card.id == field_only.id)
    );
    assert!(
        by_field_activity
            .items
            .iter()
            .all(|card| card.status_category.is_some())
    );
    // The field filter holds on the activity-ordered and stale listings.
    let on_a: Vec<_> = search_items
        .iter()
        .filter(|card| card.board_id == a)
        .map(|card| card.id)
        .collect();
    let mut listed = item_query(a, None);
    listed.fields = vec!["model=opus".parse()?];
    listed.sort = board_core::ItemSort::Activity;
    let activity_listed = store
        .list_items(listed.clone(), PageRequest::first())
        .await?;
    assert_eq!(
        activity_listed
            .items
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        on_a
    );
    assert!(
        activity_listed
            .items
            .iter()
            .all(|card| card.status_category.is_some())
    );
    listed.sort = board_core::ItemSort::Rank;
    listed.active_before = Some(board_core::Timestamp(i64::MAX));
    let stale_listed = store.list_items(listed, PageRequest::first()).await?;
    assert_eq!(
        stale_listed
            .items
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>(),
        on_a
    );
    assert!(
        stale_listed
            .items
            .iter()
            .all(|card| card.status_category.is_some())
    );

    let by_owner = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                owner: Some(owner_id),
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(by_owner.items, search_items);
    assert!(
        by_owner
            .items
            .iter()
            .all(|card| card.status_category == Some(board_core::StatusCategory::Backlog))
    );
    let by_subscriber = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                subscriber: Some(subscriber_id),
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(by_subscriber.items, search_items);
    let by_category = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                category: Some(board_core::StatusCategory::Backlog),
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert!(by_category.items.len() >= search_items.len());
    assert!(
        by_category
            .items
            .iter()
            .all(|card| card.status_category == Some(board_core::StatusCategory::Backlog))
    );

    let all_search = ItemSearch {
        fields: vec!["fleet.session=ses-search".parse()?, "model=opus".parse()?],
        link: Some("session=ses-search".parse()?),
        owner: Some(owner_id),
        subscriber: Some(subscriber_id),
        waiting_on: None,
        category: Some(board_core::StatusCategory::Backlog),
        mentioned: None,
        title: None,
    };
    let mut after = None;
    let mut paged = Vec::new();
    loop {
        let page = store
            .find_items(
                FindItemsQuery::from_search(all_search.clone()),
                PageRequest { limit: 1, after },
            )
            .await?;
        paged.extend(page.items);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(paged, search_items);
    assert_eq!(
        store
            .find_items(
                FindItemsQuery::from_search(ItemSearch {
                    link: Some("session=ses-other".parse()?),
                    ..ItemSearch::default()
                }),
                PageRequest::first(),
            )
            .await?
            .items,
        Vec::new()
    );
    store
        .update_item(
            &ctx,
            search_items[0].id,
            ItemPatch {
                remove_links: vec![search_link],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let after_link_removal = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                link: Some("session=ses-search".parse()?),
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(after_link_removal.items, vec![search_items[1].clone()]);
    let after_combined_removal = store
        .find_items(
            FindItemsQuery::from_search(all_search),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(after_combined_removal.items, vec![search_items[1].clone()]);

    store
        .delete_item(&ctx, expected[0].id, false, false, Precondition::default())
        .await?;
    let result = store
        .find_items(
            find_query(FindItemsSelector::Repo(RepoRef::parse("a/b")?)),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(result.items, expected[1..]);
    assert!(matches!(
        store
            .find_items(
                find_query(FindItemsSelector::Repo(RepoRef::parse("a/b")?)),
                PageRequest {
                    limit: 0,
                    after: None
                }
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    Ok(())
}

/// Waiting-on search is bounded, combines with other filters, pages across boards, and drops cleared waits.
pub async fn waiting_on_search_contract(store: Arc<dyn Store>) -> CaseResult {
    let board_a = make_board(&store, "waiting-search-a", 1).await?.board.id;
    let board_b = make_board(&store, "waiting-search-b", 2).await?.board.id;
    let ctx = context(store.as_ref(), 3).await?;
    let waiting_agent = owner(store.as_ref(), "waiting-search-target").await?;

    let selected_a = waiting_search_item(
        store.as_ref(),
        &ctx,
        board_a,
        "Selected on A",
        "selected",
        waiting_agent,
    )
    .await?;
    let selected_b = waiting_search_item(
        store.as_ref(),
        &ctx,
        board_b,
        "Selected on B",
        "selected",
        waiting_agent,
    )
    .await?;
    let other_field = waiting_search_item(
        store.as_ref(),
        &ctx,
        board_b,
        "Other field",
        "other",
        waiting_agent,
    )
    .await?;
    let cleared = waiting_search_item(
        store.as_ref(),
        &ctx,
        board_a,
        "Cleared wait",
        "selected",
        waiting_agent,
    )
    .await?;
    let mut no_wait_input = item_input(board_a, None, "No wait", Position::Bottom, None, None)?;
    let reference = PullRequestRef::parse("waiting/search#1")?;
    no_wait_input.pull_requests.push(reference.clone());
    no_wait_input.fields.insert(
        board_core::FieldKey::parse("scope")?,
        board_core::FieldValue::parse("selected")?,
    );
    let no_wait = store
        .create_item(&ctx, no_wait_input, None)
        .await?
        .value
        .item;

    let mut expected = vec![
        selected_a.clone(),
        selected_b.clone(),
        other_field.clone(),
        cleared.clone(),
    ];
    expected.sort_by_key(|item| (item.board_id, item.number));
    let waiting_search = ItemSearch {
        waiting_on: Some(waiting_agent),
        ..ItemSearch::default()
    };
    let alone = store
        .find_items(
            FindItemsQuery::from_search(waiting_search.clone()),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(alone.items, expected);
    assert!(alone.items.iter().any(|item| item.board_id == board_a));
    assert!(alone.items.iter().any(|item| item.board_id == board_b));
    assert!(!alone.items.iter().any(|item| item.id == no_wait.id));

    let combined_search = ItemSearch {
        fields: vec!["scope=selected".parse()?],
        ..waiting_search.clone()
    };
    let combined = store
        .find_items(
            FindItemsQuery::from_search(combined_search.clone()),
            PageRequest::first(),
        )
        .await?;
    let mut expected_combined = vec![selected_a.clone(), selected_b.clone(), cleared.clone()];
    expected_combined.sort_by_key(|item| (item.board_id, item.number));
    assert_eq!(combined.items, expected_combined);
    assert!(!combined.items.iter().any(|item| item.id == no_wait.id));

    let mut after = None;
    let mut paged = Vec::new();
    loop {
        let page = store
            .find_items(
                FindItemsQuery::from_search(waiting_search.clone()),
                PageRequest { limit: 1, after },
            )
            .await?;
        paged.extend(page.items);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(paged, expected);

    let clear = store
        .clear_waiting(&ctx, cleared.id, None, Precondition::default())
        .await?;
    assert_eq!(clear.value.waiting_on, None);
    expected.retain(|item| item.id != cleared.id);
    let after_clear = store
        .find_items(
            FindItemsQuery::from_search(waiting_search),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(after_clear.items, expected);
    let combined_after_clear = store
        .find_items(
            FindItemsQuery::from_search(combined_search),
            PageRequest::first(),
        )
        .await?;
    let mut expected_combined_after_clear = vec![selected_a, selected_b];
    expected_combined_after_clear.sort_by_key(|item| (item.board_id, item.number));
    assert_eq!(combined_after_clear.items, expected_combined_after_clear);

    let first = owner(store.as_ref(), "waiting-search-first").await?;
    let second = owner(store.as_ref(), "waiting-search-second").await?;
    let item = no_wait.id;
    let check = async |agent, present: bool| -> CaseResult {
        for with_selector in [true, false] {
            let mut query = FindItemsQuery::from_search(ItemSearch {
                waiting_on: Some(agent),
                ..ItemSearch::default()
            });
            if with_selector {
                query.selector = Some(FindItemsSelector::PullRequest(reference.clone()));
            }
            let page = store.find_items(query, PageRequest::first()).await?;
            assert_eq!(
                page.items.len(),
                usize::from(present),
                "recipient lookup with selector={with_selector}"
            );
            assert!(page.items.iter().all(|card| card.id == item));
            assert!(page.next.is_none());
        }
        Ok(())
    };
    let mut ctx = ctx;
    for (remove, keep) in [(first, second), (second, first)] {
        for agent in [first, second] {
            ctx.now.0 += 1;
            store
                .set_waiting_with_replace(
                    &ctx,
                    item,
                    board_core::SetWaiting {
                        agent,
                        question: WaitingQuestion::parse("Ready?")?,
                        questions: None,
                    },
                    None,
                    Precondition::default(),
                )
                .await?;
        }
        let card = store.get_item(item).await?.value.card;
        assert_eq!(card.waiting_on.map(|agent| agent.id), Some(first));
        check(second, true).await?;
        check(first, true).await?;
        for agent in [remove, keep] {
            let wait = card
                .waits
                .iter()
                .find(|entry| entry.agent.id == agent)
                .ok_or_else(|| StoreError::Internal("missing recipient wait".into()))?;
            ctx.now.0 += 1;
            store
                .clear_waiting(&ctx, item, Some(wait.wait_id), Precondition::default())
                .await?;
            check(remove, false).await?;
            check(keep, agent == remove).await?;
        }
    }
    Ok(())
}

/// Two concurrent writers adding the same ref produce one mutation and one no-op.
pub async fn pull_request_add_race_contract(store: Arc<dyn Store>) -> CaseResult {
    let board = make_board(&store, "pr-race", 1).await?.board.id;
    let item = make_item(&store, board, None, "Racing", 2).await?.item;
    let ctx = context(store.as_ref(), 3).await?;
    let reference = PullRequestRef::parse("a/b#1")?;
    let patch = ItemPatch {
        add_pull_requests: vec![reference.clone()],
        ..ItemPatch::default()
    };
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let patch = patch.clone();
        let ctx = ctx.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            store
                .update_item(&ctx, item.id, patch, Precondition::default())
                .await
        }));
    }
    let mut events = 0;
    for task in tasks {
        events += task
            .await
            .map_err(|error| StoreError::Internal(error.to_string()))??
            .events
            .len();
    }
    assert_eq!(events, 1);
    let final_card = store.get_item(item.id).await?.value.card;
    assert_eq!(final_card.pull_requests, [reference]);
    assert_eq!(final_card.version, item.version + 1);
    Ok(())
}
