use super::{context, item_input, item_query};
use crate::{FindItemsQuery, ItemSearch, Store, StoreError};
use board_core::{
    BoardSlug, Description, EventBody, ItemTitle, Link, PageRequest, Priority, Timestamp,
    input::{
        ClaimItem, ItemPatch, MoveTo, NewBoard, NewItem, Position, Precondition, ReleaseItem,
        SetOwner,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
type Result<T = ()> = std::result::Result<T, StoreError>;
/// Checks effective field patches, claim/completion timestamps, steals,
/// repeated move/release no-ops, and paginated item-history envelopes.
pub async fn item_patch_and_timestamps_contract(store: Arc<dyn Store>) -> Result {
    let board = store
        .create_board(
            &context(store.as_ref(), 1).await?,
            NewBoard {
                slug: BoardSlug::parse("patches")?,
                name: "Patches".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
                instructions: board_core::Instructions::empty(),
            },
        )
        .await?
        .value;
    let backlog = board.task_statuses[0].id;
    let done = board.task_statuses[5].id;
    let colored = store
        .update_status(
            &context(store.as_ref(), 2).await?,
            backlog,
            board_core::input::StatusPatch {
                color: Some(Some(board_core::Color::parse("#abc")?)),
                ..board_core::input::StatusPatch::default()
            },
        )
        .await?;
    let same_status = store
        .update_status(
            &context(store.as_ref(), 3).await?,
            backlog,
            board_core::input::StatusPatch::default(),
        )
        .await?;
    assert_eq!(same_status.events.len(), 0);
    assert_eq!(same_status.value, colored.value);
    let cleared = store
        .update_status(
            &context(store.as_ref(), 4).await?,
            backlog,
            board_core::input::StatusPatch {
                color: Some(None),
                ..board_core::input::StatusPatch::default()
            },
        )
        .await?;
    assert_eq!(cleared.value.color, None);
    assert!(matches!(
        store
            .reorder_statuses(
                &context(store.as_ref(), 5).await?,
                board.board.id,
                board_core::ItemKind::Task,
                vec![backlog]
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    let old_link = Link::parse_pair("branch=old")?;
    let new_link = Link::parse_pair("branch=new")?;
    let item = store
        .create_item(
            &context(store.as_ref(), 10).await?,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(board_core::CreatorLevel::None),
                pull_requests: Vec::new(),
                board: board.board.id,
                kind: board_core::ItemKind::Task,
                project: None,
                subscribers: vec![],
                create_missing: true,
                title: ItemTitle::parse("Fields")?,
                description: Description::parse("old detail")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::Low,
                labels: vec![board_core::LabelRef::parse("old")?],
                links: vec![old_link.clone()],
                fields: BTreeMap::from([
                    (
                        board_core::FieldKey::parse("fleet.session")?,
                        board_core::FieldValue::parse("ses-old")?,
                    ),
                    (
                        board_core::FieldKey::parse("brief")?,
                        board_core::FieldValue::parse("old brief")?,
                    ),
                ]),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let patch = ItemPatch {
        description: Some(Description::parse("new detail")?),
        priority: Some(Priority::High),
        create_missing: true,
        add_labels: vec![board_core::LabelRef::parse("new")?],
        remove_labels: vec![board_core::LabelRef::parse("old")?],
        add_links: vec![new_link.clone()],
        remove_links: vec![old_link],
        set_fields: BTreeMap::from([
            (
                board_core::FieldKey::parse("fleet.session")?,
                board_core::FieldValue::parse("ses-new")?,
            ),
            (
                board_core::FieldKey::parse("model")?,
                board_core::FieldValue::parse("opus")?,
            ),
        ]),
        unset_fields: BTreeSet::from([board_core::FieldKey::parse("brief")?]),
        ..ItemPatch::default()
    };
    let written = store
        .update_item(
            &context(store.as_ref(), 20).await?,
            item.id,
            patch.clone(),
            Precondition::default(),
        )
        .await?;
    assert_eq!(written.value.item.version, 2);
    assert_eq!(written.value.item.created_at, Timestamp(10));
    assert_eq!(written.value.item.updated_at, Timestamp(20));
    assert_eq!(written.value.item.status_changed_at, Timestamp(10));
    assert_eq!(written.value.item.priority, Priority::High);
    assert_eq!(
        written.value.item.labels,
        vec![
            store
                .resolve_label(board.board.id, &board_core::LabelRef::parse("new")?)
                .await?
        ]
    );
    let fields = written.events.iter().find_map(|e| {
        if let EventBody::ItemUpdated { fields, .. } = &e.body {
            Some(fields.iter().map(String::as_str).collect::<BTreeSet<_>>())
        } else {
            None
        }
    });
    assert_eq!(
        fields,
        Some(BTreeSet::from([
            "description",
            "priority",
            "labels",
            "links",
            "fields"
        ]))
    );
    assert_eq!(written.value.item.fields.len(), 2);
    assert_eq!(
        written.value.item.status_category,
        Some(board_core::StatusCategory::Backlog)
    );
    let field_change = written.events.iter().find_map(|event| match &event.body {
        EventBody::ItemUpdated {
            changes: Some(changes),
            ..
        } => changes.iter().find_map(|change| match change {
            board_core::ItemChange::Fields { set, unset } => Some((set, unset)),
            _ => None,
        }),
        _ => None,
    });
    let (set, unset) = field_change
        .ok_or_else(|| StoreError::Internal("field update history was missing".into()))?;
    assert_eq!(
        set.get(&board_core::FieldKey::parse("fleet.session")?),
        Some(&board_core::FieldValueChange {
            from: Some(board_core::FieldValue::parse("ses-old")?),
            to: board_core::FieldValue::parse("ses-new")?,
        })
    );
    assert_eq!(
        set.get(&board_core::FieldKey::parse("model")?),
        Some(&board_core::FieldValueChange {
            from: None,
            to: board_core::FieldValue::parse("opus")?,
        })
    );
    assert_eq!(
        unset.get(&board_core::FieldKey::parse("brief")?),
        Some(&board_core::FieldValue::parse("old brief")?)
    );
    let detail = store.get_item(item.id).await?.value;
    assert_eq!(detail.description.as_str(), "new detail");
    assert_eq!(detail.links, vec![new_link]);
    assert_eq!(detail.card.fields, written.value.item.fields);
    assert_eq!(
        detail.card.status_category,
        Some(board_core::StatusCategory::Backlog)
    );
    let repeated = store
        .update_item(
            &context(store.as_ref(), 21).await?,
            item.id,
            patch,
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated.events.len(), 0);
    assert_eq!(repeated.value, written.value);
    assert_eq!(repeated.cursor, written.cursor);

    let unchanged_fields = store
        .update_item(
            &context(store.as_ref(), 22).await?,
            item.id,
            ItemPatch {
                set_fields: BTreeMap::from([(
                    board_core::FieldKey::parse("fleet.session")?,
                    board_core::FieldValue::parse("ses-new")?,
                )]),
                unset_fields: BTreeSet::from([board_core::FieldKey::parse("absent")?]),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(unchanged_fields.events, Vec::new());
    assert_eq!(
        unchanged_fields.value.item.version,
        written.value.item.version
    );

    let mut partial = item_input(
        board.board.id,
        None,
        "Partial field match",
        Position::Bottom,
        None,
        None,
    )?;
    partial.fields.insert(
        board_core::FieldKey::parse("fleet.session")?,
        board_core::FieldValue::parse("ses-partial")?,
    );
    let partial = store
        .create_item(&context(store.as_ref(), 23).await?, partial, None)
        .await?
        .value;
    let mut field_query = item_query(board.board.id, None);
    field_query.fields = vec!["fleet.session=ses-new".parse()?, "model=opus".parse()?];
    let and_matches = store.list_items(field_query, PageRequest::first()).await?;
    assert_eq!(and_matches.items, vec![written.value.item.clone()]);
    assert_eq!(
        and_matches.items[0].status_category,
        Some(board_core::StatusCategory::Backlog)
    );
    let board_view = store
        .get_board_view(board.board.id, board_core::ItemKind::Task, 20, None)
        .await?;
    assert!(board_view.columns.iter().all(|column| {
        column
            .items
            .iter()
            .all(|card| card.status_category == Some(column.status.category))
    }));
    store
        .delete_item(
            &context(store.as_ref(), 24).await?,
            partial.item.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let deleted_field_search = store
        .find_items(
            FindItemsQuery::from_search(ItemSearch {
                fields: vec!["fleet.session=ses-partial".parse()?],
                ..ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await?;
    assert_eq!(deleted_field_search.items, Vec::new());

    let owner = super::owner(store.as_ref(), "agent:owner").await?;
    let assigned = store
        .set_owner(
            &context(store.as_ref(), 30).await?,
            item.id,
            SetOwner {
                owner: Some(owner),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(assigned.value.version, 3);
    assert_eq!(assigned.value.claimed_at, None);
    assert!(
        assigned
            .events
            .iter()
            .any(|e| matches!(&e.body, EventBody::OwnerChanged { .. }))
    );
    let thief = super::owner(store.as_ref(), "agent:thief").await?;
    let stolen = store
        .claim_item(
            &context(store.as_ref(), 40).await?,
            item.id,
            ClaimItem {
                message: None,
                owner: thief,
                to_status: Some(backlog),
                steal: true,
                reopen: false,
            },
            Precondition {
                if_version: Some(3),
                if_status: Some(backlog),
                ..Precondition::default()
            },
        )
        .await?;
    assert_eq!(stolen.value.version, 4);
    assert_eq!(stolen.value.claimed_at, Some(Timestamp(40)));
    assert!(
        stolen.events.iter().any(|e|matches!(&e.body,EventBody::ItemClaimed {previous_owner:Some(previous),reason:Some(board_core::HandOffReason::Stolen),..} if previous.id==owner))
    );

    let completed = store
        .move_item(
            &context(store.as_ref(), 50).await?,
            item.id,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(completed.value.version, 5);
    assert_eq!(completed.value.completed_at, Some(Timestamp(50)));
    assert_eq!(completed.value.status_changed_at, Timestamp(50));
    let board = store
        .get_board_view(board.board.id, board_core::ItemKind::Task, 10, None)
        .await?;
    assert_eq!(
        board
            .columns
            .iter()
            .find(|c| c.status.id == done)
            .map(|c| c.total),
        Some(1)
    );
    assert_eq!(
        board
            .columns
            .iter()
            .find(|c| c.status.id == backlog)
            .map(|c| c.total),
        Some(0)
    );
    let repeated = store
        .move_item(
            &context(store.as_ref(), 51).await?,
            item.id,
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated.events.len(), 0);
    assert_eq!(repeated.value, completed.value);
    let reopened = store
        .move_item(
            &context(store.as_ref(), 60).await?,
            item.id,
            MoveTo {
                status: backlog,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(reopened.value.version, 6);
    assert_eq!(reopened.value.completed_at, None);
    assert_eq!(reopened.value.status_changed_at, Timestamp(60));
    let released = store
        .release_item(
            &context(store.as_ref(), 70).await?,
            item.id,
            ReleaseItem {
                steal: true,
                ..ReleaseItem::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(released.value.version, 7);
    assert_eq!(released.value.owner, None);
    assert_eq!(released.value.claimed_at, None);
    let repeated = store
        .release_item(
            &context(store.as_ref(), 71).await?,
            item.id,
            ReleaseItem::default(),
            Precondition::default(),
        )
        .await?;
    assert_eq!(repeated.events.len(), 0);
    assert_eq!(repeated.value, released.value);
    assert!(matches!(
        store
            .update_item(
                &context(store.as_ref(), 72).await?,
                item.id,
                ItemPatch {
                    parent: Some(Some(super::task_id(item.id)?)),
                    ..ItemPatch::default()
                },
                Precondition::default()
            )
            .await,
        Err(StoreError::Invalid(_))
    ));
    let mut after = None;
    let mut events = vec![];
    loop {
        let page = store
            .item_history(item.id, PageRequest { limit: 2, after })
            .await?;
        events.extend(page.items);
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    assert_eq!(events.len(), 7);
    assert!(events.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    assert!(
        events
            .iter()
            .all(|e| e.board == Some(board.board.id) && e.item == Some(item.id))
    );
    Ok(())
}
