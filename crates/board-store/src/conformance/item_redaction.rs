//! Item and board deletes redact the deleted items' text,
//! shared by every backend. These cases are security boundaries: after a
//! delete, the removed text is in no event, keyed result or notice that the
//! store serves; every event keeps its seq, kind and order, a rewritten
//! event carries the marker, and the `item_deleted` and `board_deleted`
//! events hold no text.

use super::{
    Arc, BoardPatch, CaseResult, CommentBody, CommentKind, Cursor, Event, EventBody, EventFilter,
    EventKind, ItemId, ItemPatch, MoveTo, NewBoard, Position, Precondition, Seq, Store, StoreError,
    Timestamp, WriteCtx, context_as, item_input,
};
use crate::InboxFilter;
use board_core::{
    AgentId, BoardSlug, FieldKey, FieldValue, Instructions, Link, LinkKind, LinkTarget,
    PageRequest, StatusMessage, SubscriptionLevel, WaitingQuestion,
};

fn text_of(value: &impl serde::Serialize) -> CaseResult<String> {
    serde_json::to_string(value).map_err(|error| StoreError::Internal(error.to_string()))
}

fn keyed(mut ctx: WriteCtx, key: &str, method: &str, fingerprint: u8) -> CaseResult<WriteCtx> {
    ctx.idempotency = Some(crate::Idempotency {
        key: board_core::IdempotencyKey::parse(key)?,
        method: method.to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([fingerprint; 32]),
    });
    Ok(ctx)
}

fn at(mut ctx: WriteCtx, now: i64) -> WriteCtx {
    ctx.now = Timestamp(now);
    ctx
}

fn agent_id(ctx: &WriteCtx) -> CaseResult<AgentId> {
    ctx.actor.id().ok_or(StoreError::Unauthorized)
}

async fn all_events(store: &dyn Store) -> CaseResult<Vec<Event>> {
    let mut cursor = Cursor::start(store.store_id());
    let mut events = Vec::new();
    loop {
        let page = store
            .events_after(&cursor, &EventFilter::default(), 500)
            .await?;
        let Some(last) = page.last() else {
            return Ok(events);
        };
        cursor = Cursor {
            seq: last.seq,
            tag: last.tag,
            ..cursor
        };
        events.extend(page.iter().map(|event| event.as_ref().clone()));
    }
}

fn contains_any(text: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| text.contains(marker))
}

/// The redaction rules for every event that existed before a delete: seq,
/// kind, actor and time stay, the marker is set exactly on the events that
/// held removed text (or had it already, from an earlier comment delete),
/// and no event holds removed text after the delete.
fn assert_redacted(before: &[Event], after: &[Event], markers: &[&str]) -> CaseResult {
    let shape = |events: &[Event]| -> Vec<(Seq, EventKind, Option<AgentId>, Timestamp)> {
        events
            .iter()
            .map(|event| (event.seq, event.body.kind(), event.actor, event.at))
            .collect()
    };
    assert!(after.len() >= before.len());
    assert_eq!(shape(&after[..before.len()]), shape(before));
    for (old, new) in before.iter().zip(after) {
        assert_eq!(
            new.redacted,
            old.redacted || contains_any(&text_of(old)?, markers),
            "the marker of event {} ({})",
            new.seq.0,
            new.body.kind().as_str()
        );
    }
    for event in after {
        assert!(
            !contains_any(&text_of(event)?, markers),
            "event {} ({}) holds removed text",
            event.seq.0,
            event.body.kind().as_str()
        );
    }
    Ok(())
}

/// D1, D3, D4 and D10: a task with a secret in its title (and an earlier
/// title), description (and an earlier description), a field key and value,
/// a link title, a wait question, a move message and comments (one deleted
/// before), with a sub-task that has its own comment and a dependent task
/// on the same board. `delete_item --cascade` removes all of that text.
pub async fn item_delete_redaction_contract(store: Arc<dyn Store>) -> CaseResult {
    const OLD_TITLE: &str = "sk-live-112OldTitleMarker0123456789";
    const TITLE: &str = "sk-live-112TitleMarker0123456789";
    const OLD_DESCRIPTION: &str = "sk-live-112OldDescriptionMarker0123";
    const DESCRIPTION: &str = "sk-live-112DescriptionMarker0123456789";
    const FIELD_KEY: &str = "fkey112marker0123456789";
    const FIELD_VALUE: &str = "sk-live-112FieldValueMarker0123456789";
    const LINK_TITLE: &str = "sk-live-112LinkTitleMarker0123456789";
    const QUESTION: &str = "sk-live-112QuestionMarker0123456789";
    const MESSAGE: &str = "sk-live-112MoveMessageMarker0123456789";
    const COMMENT: &str = "sk-live-112CommentMarker0123456789";
    const EARLIER_COMMENT: &str = "sk-live-112DeletedFirstMarker0123456";
    const CHILD_TITLE: &str = "sk-live-112ChildTitleMarker0123456789";
    const CHILD_COMMENT: &str = "sk-live-112ChildCommentMarker0123456";
    const MARKERS: [&str; 13] = [
        OLD_TITLE,
        TITLE,
        OLD_DESCRIPTION,
        DESCRIPTION,
        FIELD_KEY,
        FIELD_VALUE,
        LINK_TITLE,
        QUESTION,
        MESSAGE,
        COMMENT,
        EARLIER_COMMENT,
        CHILD_TITLE,
        CHILD_COMMENT,
    ];
    let admin = context_as(store.as_ref(), "item-redaction-admin", 100).await?;
    let watcher = context_as(store.as_ref(), "item-redaction-watcher", 100).await?;
    let board = store
        .create_board(&admin, super::board_input("item-redaction", None)?)
        .await?
        .value;
    store.join_board(&watcher, board.board.id).await?;
    let watcher_id = agent_id(&watcher)?;

    let mut input = item_input(
        board.board.id,
        None,
        OLD_TITLE,
        Position::default(),
        None,
        None,
    )?;
    input.description = board_core::Description::parse(OLD_DESCRIPTION)?;
    input
        .fields
        .insert(FieldKey::parse(FIELD_KEY)?, FieldValue::parse(FIELD_VALUE)?);
    input.links = vec![Link {
        kind: LinkKind::Url,
        target: LinkTarget::parse("https://example.invalid/fleet-board-112")?,
        title: Some(LINK_TITLE.to_owned()),
    }];
    let keyed_create = keyed(at(admin.clone(), 101), "secret-create", "create_item", 3)?;
    let item = store
        .create_item(&keyed_create, input.clone(), None)
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &watcher,
            item.id,
            vec![watcher_id],
            Some(SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &at(admin.clone(), 102),
            item.id,
            ItemPatch {
                title: Some(board_core::ItemTitle::parse(TITLE)?),
                description: Some(board_core::Description::parse(DESCRIPTION)?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .set_waiting(
            &at(admin.clone(), 103),
            item.id,
            board_core::SetWaiting {
                agent: watcher_id,
                question: WaitingQuestion::parse(QUESTION)?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let status = board
        .task_statuses
        .get(1)
        .ok_or(StoreError::NotFound { what: "status" })?
        .id;
    store
        .move_item(
            &at(admin.clone(), 104),
            item.id,
            MoveTo {
                status,
                position: Position::default(),
            },
            Some(StatusMessage::parse(MESSAGE)?),
            Precondition::default(),
        )
        .await?;
    // D4: a comment deleted before the item delete is skipped, not redacted
    // again.
    let earlier = store
        .add_comment(
            &at(admin.clone(), 105),
            item.id,
            CommentBody::parse(EARLIER_COMMENT)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    store
        .delete_comment(&at(admin.clone(), 106), earlier.id)
        .await?;
    let keyed_comment = keyed(at(admin.clone(), 107), "secret-comment", "add_comment", 4)?;
    store
        .add_comment(
            &keyed_comment,
            item.id,
            CommentBody::parse(COMMENT)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    // D3: a sub-task with its own comment goes with the cascade.
    let ItemId::Task(parent) = item.id else {
        return Err(StoreError::Invalid("task fixture expected".into()));
    };
    let child = store
        .create_item(
            &at(admin.clone(), 108),
            item_input(
                board.board.id,
                None,
                CHILD_TITLE,
                Position::default(),
                Some(parent),
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    store
        .add_comment(
            &at(admin.clone(), 109),
            child.id,
            CommentBody::parse(CHILD_COMMENT)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    // D10: a task that depends on the item, and is related to it, copies
    // the item's title in its own events.
    let dependent = store
        .create_item(
            &at(admin.clone(), 110),
            item_input(
                board.board.id,
                None,
                "A dependent task",
                Position::default(),
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    store
        .update_item(
            &at(admin.clone(), 111),
            dependent.id,
            ItemPatch {
                add_dependencies: vec![parent],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .relate_items(&at(admin.clone(), 112), dependent.id, item.id)
        .await?;
    // A task on another board depended on the item and then stopped: its
    // events keep a snapshot of the title, and no link row names the item.
    let elsewhere = store
        .create_board(&admin, super::board_input("item-redaction-other", None)?)
        .await?
        .value;
    let former = store
        .create_item(
            &at(admin.clone(), 113),
            item_input(
                elsewhere.board.id,
                None,
                "A former dependent on another board",
                Position::default(),
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    // A sub-task that moved to the other board before the delete: its
    // arrival row there copies its earlier parent (the item's title), and
    // the item has no event that names it.
    let mover = store
        .create_item(
            &at(admin.clone(), 113),
            item_input(
                board.board.id,
                None,
                "A sub-task that moves away",
                Position::default(),
                Some(parent),
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    store
        .move_item_board(
            &at(admin.clone(), 113),
            mover.id,
            elsewhere.board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    for (now, patch) in [
        (
            114,
            ItemPatch {
                add_dependencies: vec![parent],
                ..ItemPatch::default()
            },
        ),
        (
            115,
            ItemPatch {
                remove_dependencies: vec![parent],
                ..ItemPatch::default()
            },
        ),
    ] {
        store
            .update_item(
                &at(admin.clone(), now),
                former.id,
                patch,
                Precondition::default(),
            )
            .await?;
    }

    // R1-D01: the item depends on a task that is then marked a duplicate.
    // The relation's transfer record copies the item (the repointed
    // dependent), and a clear of the relation after the delete writes that
    // copy into a new event.
    let mut duplicates = Vec::new();
    for title in ["A duplicate dependency", "The canonical dependency"] {
        duplicates.push(
            store
                .create_item(
                    &at(admin.clone(), 116),
                    item_input(board.board.id, None, title, Position::default(), None, None)?,
                    None,
                )
                .await?
                .value
                .item,
        );
    }
    let [duplicate, canonical] = duplicates.as_slice() else {
        return Err(StoreError::Invalid("two tasks expected".into()));
    };
    let ItemId::Task(duplicate_task) = duplicate.id else {
        return Err(StoreError::Invalid("task fixture expected".into()));
    };
    store
        .update_item(
            &at(admin.clone(), 117),
            item.id,
            ItemPatch {
                add_dependencies: vec![duplicate_task],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let marked = store
        .mark_duplicate(
            &at(admin.clone(), 118),
            duplicate.id,
            canonical.id,
            board_core::input::MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;
    assert_eq!(marked.value.repointed.len(), 1);

    let before = all_events(store.as_ref()).await?;
    assert!(contains_any(&text_of(&before)?, &MARKERS));
    let inbox = store
        .list_inbox(watcher_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    assert!(
        text_of(&inbox)?.contains(TITLE),
        "a notice quotes the title"
    );

    let deleted = store
        .delete_item(
            &at(admin.clone(), 120),
            item.id,
            true,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(deleted.value, 2);
    let published = deleted
        .events
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<&Event>>();
    assert!(
        !contains_any(&text_of(&published)?, &MARKERS),
        "the published events hold no removed text"
    );
    let audit = published
        .iter()
        .filter(|event| matches!(event.body, EventBody::ItemDeleted { .. }))
        .collect::<Vec<_>>();
    assert_eq!(audit.len(), 2);
    assert!(audit.iter().all(|event| !event.redacted));

    let after = all_events(store.as_ref()).await?;
    assert_redacted(&before, &after, &MARKERS)?;
    // D4: the delete leaves the events of a comment deleted before as they
    // were (no second redaction).
    let earlier_events = |events: &[Event]| -> CaseResult<Vec<String>> {
        events
            .iter()
            .filter(|event| {
                matches!(&event.body, EventBody::CommentAdded { comment, .. } if comment.id == earlier.id)
            })
            .map(text_of)
            .collect()
    };
    let earlier_before = earlier_events(&before)?;
    assert_eq!(earlier_before.len(), 1);
    assert_eq!(earlier_events(&after)?, earlier_before);
    // The dependent's snapshots keep the item's id and number.
    let snapshot = after
        .iter()
        .filter(|event| event.item == Some(dependent.id))
        .flat_map(|event| match &event.body {
            EventBody::ItemUpdated {
                changes: Some(changes),
                ..
            } => changes.clone(),
            _ => Vec::new(),
        })
        .find_map(|change| match change {
            board_core::ItemChange::Dependencies { added, .. } => added.into_iter().next(),
            _ => None,
        })
        .ok_or(StoreError::NotFound { what: "snapshot" })?;
    assert_eq!(snapshot.id, item.id);
    assert_eq!(snapshot.number, item.number);
    assert_eq!(snapshot.title.as_str(), "(deleted item)");

    // A replay of the create key answers the tombstone: the card keeps its
    // id, number and kind, holds no text and says that it is deleted.
    let replay = store.create_item(&keyed_create, input, None).await?;
    assert!(replay.replayed);
    assert_eq!(replay.value.item.id, item.id);
    assert_eq!(replay.value.item.number, item.number);
    assert_eq!(replay.value.item.kind, item.kind);
    assert!(replay.value.item.deleted, "the keyed card is a tombstone");
    assert_eq!(replay.value.item.title.as_str(), "(deleted item)");
    assert!(!contains_any(&text_of(&replay.value)?, &MARKERS));
    // A replay of the comment key answers a comment tombstone, as after a
    // comment delete: the parent delete set its `deleted_at` (R2-D04).
    let comment_replay = store
        .add_comment(
            &keyed_comment,
            item.id,
            CommentBody::parse(COMMENT)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert!(comment_replay.replayed);
    let tombstone = &comment_replay.value.comment;
    assert_eq!(tombstone.deleted_at, Some(Timestamp(120)));
    assert!(tombstone.redacted);
    assert_eq!(tombstone.body.as_str(), board_core::DELETED_COMMENT_TEXT);
    assert!(!contains_any(&text_of(&comment_replay.value)?, &MARKERS));
    // The notices hold no removed text.
    let inbox = store
        .list_inbox(watcher_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    assert!(!contains_any(&text_of(&inbox)?, &MARKERS));
    // R1-D01: a reopen of the duplicate clears the relation and reports its
    // repointed dependent: the deleted item, with its id and number and no
    // removed text.
    let reopened = store
        .move_item(
            &at(admin.clone(), 121),
            duplicate.id,
            MoveTo {
                status: board
                    .task_statuses
                    .first()
                    .ok_or(StoreError::NotFound { what: "status" })?
                    .id,
                position: Position::default(),
            },
            None,
            Precondition::default(),
        )
        .await?;
    let reopened = reopened
        .events
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<&Event>>();
    let repointed = reopened
        .iter()
        .flat_map(|event| match &event.body {
            EventBody::ItemMoved {
                changes: Some(changes),
                ..
            }
            | EventBody::ItemUpdated {
                changes: Some(changes),
                ..
            } => changes.clone(),
            _ => Vec::new(),
        })
        .flat_map(|change| match change {
            board_core::ItemChange::Relations { repointed, .. } => repointed,
            _ => Vec::new(),
        })
        .collect::<Vec<_>>();
    assert_eq!(repointed.len(), 1, "the clear reports the repointed edge");
    let dependent_copy = repointed
        .first()
        .ok_or(StoreError::NotFound { what: "repointed" })?;
    assert_eq!(dependent_copy.id, item.id);
    assert_eq!(dependent_copy.number, item.number);
    assert_eq!(dependent_copy.title.as_str(), "(deleted item)");
    assert!(
        !contains_any(&text_of(&reopened)?, &MARKERS),
        "a duplicate clear after the delete writes no removed text"
    );
    Ok(())
}

/// R1-D03: an item delete and a board delete leave for erasure each blob
/// file that only the deleted items used, owned by that delete; a file that
/// a remaining item also uses stays.
pub async fn delete_blob_erasure_contract(store: Arc<dyn Store>) -> CaseResult {
    use super::attachments::{attachment_input, fixture_blob_digest};
    use crate::{BlobErasure, ErasureSource};

    let admin = context_as(store.as_ref(), "delete-erasure-admin", 100).await?;
    let mut boards = Vec::new();
    for slug in ["delete-erasure", "delete-erasure-kept"] {
        boards.push(
            store
                .create_board(&admin, super::board_input(slug, None)?)
                .await?
                .value
                .board,
        );
    }
    let [board, kept_board] = boards.as_slice() else {
        return Err(StoreError::Invalid("two boards expected".into()));
    };
    let mut items = Vec::new();
    for (board_id, title) in [
        (board.id, "an item to delete"),
        (board.id, "an item that goes with its board"),
        (kept_board.id, "a remaining item"),
    ] {
        items.push(
            store
                .create_item(
                    &admin,
                    item_input(board_id, None, title, Position::default(), None, None)?,
                    None,
                )
                .await?
                .value
                .item,
        );
    }
    let [deleted, with_board, kept] = items.as_slice() else {
        return Err(StoreError::Invalid("three items expected".into()));
    };
    let item_key = fixture_blob_digest("item-delete-exclusive", 3)?.key;
    let board_key = fixture_blob_digest("board-delete-exclusive", 3)?.key;
    for (item, label) in [
        (deleted.id, "item-delete-exclusive"),
        (deleted.id, "delete-shared"),
        (with_board.id, "board-delete-exclusive"),
        (with_board.id, "delete-shared"),
        (kept.id, "delete-shared"),
    ] {
        store
            .add_attachment(
                &admin,
                attachment_input(item, None, label, "file.bin", 3, u64::MAX, None)?,
            )
            .await?;
    }
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    // Leave pending erasures for a comment on the item and for an item on
    // the board. The later item or board delete also owns those records.
    let comment = super::attachments::add_comment(store.as_ref(), &admin, deleted.id, 100).await?;
    for (item, comment, key) in [
        (deleted.id, Some(comment), "item-delete-earlier"),
        (with_board.id, None, "board-delete-earlier"),
    ] {
        let added = store
            .add_attachment(
                &admin,
                attachment_input(item, comment, key, "file.bin", 3, u64::MAX, None)?,
            )
            .await?;
        store
            .delete_attachment(&admin, added.value.id, None)
            .await?;
    }
    let board_pending = fixture_blob_digest("board-delete-earlier", 3)?.key;
    let mut item_keys = vec![fixture_blob_digest("item-delete-earlier", 3)?.key, item_key];
    let mut board_keys = vec![board_pending.clone(), board_key.clone()];
    item_keys.sort_unstable();
    board_keys.sort_unstable();
    let item_source = ErasureSource::Item(deleted.id);
    let board_source = ErasureSource::Board(board.id);

    store
        .delete_item(&admin, deleted.id, false, false, Precondition::default())
        .await?;
    let mut expected = item_keys.clone();
    expected.push(board_pending);
    expected.sort_unstable();
    assert_eq!(store.pending_blob_erasures().await?, expected);
    assert_eq!(store.delete_blob_erasures(item_source).await?, item_keys);

    store.delete_board(&admin, board.id).await?;
    expected.push(board_key);
    expected.sort_unstable();
    assert_eq!(store.pending_blob_erasures().await?, expected);
    // The board delete does not own files from the earlier item delete.
    assert_eq!(store.delete_blob_erasures(board_source).await?, board_keys);
    assert_eq!(store.delete_blob_erasures(item_source).await?, item_keys);
    store
        .finish_blob_erasures(
            item_keys
                .into_iter()
                .chain(board_keys)
                .map(BlobErasure::Erased)
                .collect(),
        )
        .await?;
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    for source in [item_source, board_source] {
        assert_eq!(
            store.delete_blob_erasures(source).await?,
            Vec::<String>::new()
        );
    }
    Ok(())
}

/// D2 and D11: a board with a secret in its name, description and
/// instructions (and an earlier version of them), two items with comments,
/// and an item on another board that relates to one of them.
/// `delete_board` removes all of that text; the other board's item stays.
pub async fn board_delete_redaction_contract(store: Arc<dyn Store>) -> CaseResult {
    const NAME: &str = "sk-live-112BoardNameMarker0123456789";
    const DESCRIPTION: &str = "sk-live-112BoardDescriptionMarker0123";
    const INSTRUCTIONS: &str = "sk-live-112InstructionsMarker0123456";
    const NEW_INSTRUCTIONS: &str = "sk-live-112NewInstructionsMarker0123";
    const FIRST: &str = "sk-live-112BoardItemOneMarker0123456";
    const SECOND: &str = "sk-live-112BoardItemTwoMarker0123456";
    const COMMENT: &str = "sk-live-112BoardCommentMarker0123456";
    const LEAVER: &str = "sk-live-112MemberRemovedMarker012345";
    const MARKERS: [&str; 12] = [
        NAME,
        DESCRIPTION,
        INSTRUCTIONS,
        NEW_INSTRUCTIONS,
        FIRST,
        SECOND,
        COMMENT,
        LEAVER,
        "tree-pine",
        "#112233",
        "circuit-board",
        "#aaccff",
    ];
    let admin = context_as(store.as_ref(), "board-redaction-admin", 100).await?;
    let member = context_as(store.as_ref(), "board-redaction-member", 100).await?;
    let keyed_create = keyed(at(admin.clone(), 101), "secret-board", "create_board", 5)?;
    let input = NewBoard {
        slug: BoardSlug::parse("board-redaction")?,
        name: NAME.to_owned(),
        description: DESCRIPTION.to_owned(),
        icon: Some("tree-pine".into()),
        color: Some(board_core::Color::parse("#123")?),
        task_statuses: None,
        project_statuses: None,
        instructions: Instructions::parse(INSTRUCTIONS)?,
    };
    let board = store
        .create_board(&keyed_create, input.clone())
        .await?
        .value
        .board;
    store.join_board(&member, board.id).await?;
    let keyed_update = keyed(at(admin.clone(), 102), "board-update", "update_board", 6)?;
    let patch = BoardPatch {
        instructions: Some(Instructions::parse(NEW_INSTRUCTIONS)?),
        icon: Some(Some("circuit-board".into())),
        color: Some(Some(board_core::Color::parse("#AcF")?)),
        ..BoardPatch::default()
    };
    let updated = store
        .update_board(&keyed_update, board.id, patch.clone())
        .await?;
    let replay = store
        .update_board(&keyed_update, board.id, patch.clone())
        .await?;
    assert!(replay.replayed && replay.events.is_empty());
    assert_eq!(replay.value.board, updated.value.board);
    let other = store
        .create_board(&admin, super::board_input("board-redaction-other", None)?)
        .await?
        .value
        .board;
    let mut items = Vec::new();
    for (n, title) in [FIRST, SECOND].into_iter().enumerate() {
        let now = 110 + i64::try_from(n).map_err(|_| StoreError::Invalid("n".into()))?;
        let item = store
            .create_item(
                &at(admin.clone(), now),
                item_input(board.id, None, title, Position::default(), None, None)?,
                None,
            )
            .await?
            .value
            .item;
        store
            .add_comment(
                &at(member.clone(), now),
                item.id,
                CommentBody::parse(&format!("{COMMENT} on {n}"))?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
        items.push(item);
    }
    let kept = store
        .create_item(
            &at(admin.clone(), 120),
            item_input(other.id, None, "Kept task", Position::default(), None, None)?,
            None,
        )
        .await?
        .value
        .item;
    let first = items.first().ok_or(StoreError::NotFound { what: "item" })?;
    store
        .relate_items(&at(admin.clone(), 121), kept.id, first.id)
        .await?;
    // R2-D01: a notice about a task on the board (its `ref` names the board
    // and the task), and then the task moves to the other board. Its notice
    // copies are found by the board, although their task stays.
    // The member owns it: the owner notice names the board and the task.
    let member_id = agent_id(&member)?;
    store.join_board(&member, other.id).await?;
    let mut mover_input = item_input(
        board.id,
        None,
        "A task that moves away",
        Position::default(),
        None,
        None,
    )?;
    mover_input.owner = Some(member_id);
    let mover = store
        .create_item(&at(admin.clone(), 122), mover_input, None)
        .await?
        .value
        .item;
    store
        .move_item_board(
            &at(admin.clone(), 124),
            mover.id,
            other.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    let notices_on_board = |events: &[Arc<board_core::InboxEvent>]| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match &event.body {
                board_core::InboxEventBody::MessageReceived { message }
                    if message.reference.as_ref().is_some_and(|reference| {
                        reference.board == Some(board.id) && reference.item == Some(mover.id)
                    }) =>
                {
                    Some(text_of(message).unwrap_or_default())
                }
                _ => None,
            })
            .collect()
    };
    let member_log = store
        .inbox_after(member_id, &Cursor::start(store.store_id()), 500)
        .await?;
    let moved_notices = notices_on_board(&member_log);
    assert!(
        moved_notices.iter().any(|text| text.contains("moves away")),
        "the inbox log holds a notice about the task on the board"
    );

    // R3-D02: an agent owns a task on the other board and is removed from
    // that board (the notice lists the task's title, with a copy in the
    // agent's inbox log). The task then moves to the deleted board.
    let leaver = context_as(store.as_ref(), "board-redaction-leaver", 100).await?;
    let leaver_id = agent_id(&leaver)?;
    store.join_board(&leaver, other.id).await?;
    store.join_board(&leaver, board.id).await?;
    let mut claim_input = item_input(other.id, None, LEAVER, Position::default(), None, None)?;
    claim_input.owner = Some(leaver_id);
    let claim = store
        .create_item(&at(admin.clone(), 125), claim_input, None)
        .await?
        .value
        .item;
    store
        .remove_member(
            &at(admin.clone(), 126),
            other.id,
            board_core::AgentLookup::Id(leaver_id),
            false,
        )
        .await?;
    store
        .move_item_board(
            &at(admin.clone(), 127),
            claim.id,
            board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    let removed_copies = |log: &[Arc<board_core::InboxEvent>]| -> CaseResult<Vec<String>> {
        log.iter()
            .filter(|event| {
                matches!(&event.body, board_core::InboxEventBody::MessageReceived { message }
                    if message.topic == Some(board_core::Topic::MemberRemoved))
            })
            .map(|event| text_of(event.as_ref()))
            .collect()
    };
    let leaver_log = store
        .inbox_after(leaver_id, &Cursor::start(store.store_id()), 500)
        .await?;
    // An inbox copy is a summary (subject, no body), and this subject names
    // the board only: the title is in the stored notice.
    let before_copies = removed_copies(&leaver_log)?;
    assert_eq!(before_copies.len(), 1);
    assert!(before_copies.iter().all(|text| !text.contains(LEAVER)));

    let before = all_events(store.as_ref()).await?;
    assert!(contains_any(&text_of(&before)?, &MARKERS));
    let deleted = store
        .delete_board(&at(admin.clone(), 130), board.id)
        .await?;
    let activity = board_core::ActivityQuery {
        scope: board_core::ActivityScope::AllBoards,
        kinds: Vec::new(),
        since: None,
        filters: board_core::ActivityFilters::default(),
    };
    let mut request = PageRequest::first();
    let mut found = false;
    loop {
        let page = store.activity(activity.clone(), request.clone()).await?;
        for event in page.items {
            assert!(
                event.board == Some(other.id),
                "activity requires a current board"
            );
            found |= event.item == Some(kept.id);
        }
        request.after = page.next;
        if request.after.is_none() {
            break;
        }
    }
    assert!(found, "activity includes the retained task");
    // The two items and the claim that moved onto the board.
    assert_eq!(deleted.value, 3);
    let published = deleted
        .events
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<&Event>>();
    assert!(!contains_any(&text_of(&published)?, &MARKERS));
    assert!(published.iter().any(|event| matches!(
        event.body,
        EventBody::BoardDeleted { board_id } if board_id == board.id
    ) && !event.redacted));

    let after = all_events(store.as_ref()).await?;
    assert_redacted(&before, &after, &MARKERS)?;
    // R2-D01: the inbox log's copies of the notice about the task that moved
    // away get the placeholder, as the live notice does.
    let member_log = store
        .inbox_after(member_id, &Cursor::start(store.store_id()), 500)
        .await?;
    let moved_notices = notices_on_board(&member_log);
    assert!(
        moved_notices
            .iter()
            .any(|text| text.contains("(deleted board)")),
        "the notice copies get the placeholder"
    );
    for text in &moved_notices {
        assert!(
            !text.contains("moves away") && !text.contains("moved away"),
            "an inbox event about the moved task keeps its text: {text}"
        );
    }
    // R3-D02: the member-removed notice copy on the other board loses the
    // title of the task that the board delete removed.
    let leaver_log = store
        .inbox_after(leaver_id, &Cursor::start(store.store_id()), 500)
        .await?;
    let copies = removed_copies(&leaver_log)?;
    assert_eq!(copies.len(), 1);
    for text in copies.iter().chain([&text_of(
        &store
            .list_inbox(leaver_id, InboxFilter::default(), PageRequest::first())
            .await?
            .items,
    )?]) {
        assert!(
            !text.contains(LEAVER),
            "a member-removed notice or its inbox copy keeps the title: {text}"
        );
    }
    // A replay of the create key answers the redacted board.
    let replay = store.create_board(&keyed_create, input).await?;
    assert!(replay.replayed);
    assert_eq!(replay.value.board.id, board.id);
    assert_eq!(replay.value.board.name, "(deleted board)");
    assert!(
        replay.value.board.deleted,
        "a keyed board replay is a tombstone (R4-D05)"
    );
    assert!(!contains_any(&text_of(&replay.value)?, &MARKERS));
    let replay = store.update_board(&keyed_update, board.id, patch).await?;
    assert!(replay.replayed && replay.value.board.deleted);
    assert!(replay.value.board.icon.is_none() && replay.value.board.color.is_none());
    // The item on the other board stays, and its relation snapshot keeps
    // the deleted item's id with no title text.
    let kept_now = store.get_item(kept.id).await?.value;
    assert_eq!(kept_now.card.id, kept.id);
    let kept_events = after
        .iter()
        .filter(|event| event.item == Some(kept.id))
        .collect::<Vec<_>>();
    // Its events stay, and they still name the deleted item by id.
    assert!(text_of(&kept_events)?.contains(&first.id.to_string()));
    Ok(())
}

/// Quotes of a deleted title. A notice
/// that lists a deleted parent and its deleted sub-task, where the parent's
/// title quotes the sub-task, loses each quote whole (no part of a title
/// stays). Two copies keep their text byte for byte: the keyed result of a
/// task that stays and whose title quotes a deleted title (R2-D03), and the
/// frozen summary of an agent's direct message about the deleted item
/// (R2-D02, the accepted rule that a direct message keeps its subject and
/// body).
pub async fn item_delete_quote_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{
        ActorRef, AgentPatch, DeliveryChannelRegistration, DeliveryContent, MessageBody,
        MessageRef, MessageSubject, Topic,
    };
    const NEST: &str = "sk-live-112NestParentMarker0123456";
    const CHILD: &str = "sk-live-112NestChildMarker01234567";
    let admin = context_as(store.as_ref(), "quote-redaction-admin", 100).await?;
    let member = context_as(store.as_ref(), "quote-redaction-member", 100).await?;
    let member_id = agent_id(&member)?;
    let board = store
        .create_board(&admin, super::board_input("quote-redaction", None)?)
        .await?
        .value
        .board;
    store.join_board(&member, board.id).await?;
    // A summary channel: a claimed batch freezes the newest message's
    // subject and the start of its body.
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                ..at(admin.clone(), 100)
            },
            member_id,
            AgentPatch {
                delivery_channels: Some(vec![DeliveryChannelRegistration::Exec {
                    argv: vec!["/unused/test-relay".to_owned()],
                    cwd: None,
                    timeout_secs: 30,
                    env: vec![],
                    content: DeliveryContent::Summary,
                    escalate_to: None,
                }]),
                ..AgentPatch::default()
            },
        )
        .await?;
    // The parent (#1) quotes its sub-task (#2) in its title; the member
    // owns both, so the member-removed notice lists both titles.
    let mut parent_input = item_input(
        board.id,
        None,
        &format!("{NEST} quote-redaction#2 {CHILD}"),
        Position::default(),
        None,
        None,
    )?;
    parent_input.owner = Some(member_id);
    let parent = store
        .create_item(&at(admin.clone(), 101), parent_input, None)
        .await?
        .value
        .item;
    let ItemId::Task(parent_task) = parent.id else {
        return Err(StoreError::Invalid("task fixture expected".into()));
    };
    let mut child_input = item_input(
        board.id,
        None,
        CHILD,
        Position::default(),
        Some(parent_task),
        None,
    )?;
    child_input.owner = Some(member_id);
    let child = store
        .create_item(&at(admin.clone(), 102), child_input, None)
        .await?
        .value
        .item;
    assert_eq!((parent.number, child.number), (1, 2));
    // R2-D03: a task that stays quotes the sub-task in its title and names
    // it in a field, so the delete reads its keyed create result.
    let mut kept_input = item_input(
        board.id,
        None,
        &format!("Follow-up of quote-redaction#2 {CHILD}"),
        Position::default(),
        None,
        None,
    )?;
    kept_input.fields.insert(
        FieldKey::parse("about")?,
        FieldValue::parse(&child.id.to_string())?,
    );
    // R4-D02: the kept task's fields have the names of a record's fields,
    // with the sub-task's id: the passes must not read an item, a comment
    // or a board into them.
    for (key, value) in [
        ("id", child.id.to_string()),
        ("title", "Kept field title".to_owned()),
        ("description", "Kept field description".to_owned()),
        ("status_id", "Kept field status".to_owned()),
        ("slug", "kept-field".to_owned()),
        ("instructions", "Kept field instructions".to_owned()),
    ] {
        kept_input
            .fields
            .insert(FieldKey::parse(key)?, FieldValue::parse(&value)?);
    }
    let keyed_kept = keyed(at(admin.clone(), 103), "quote-kept", "create_item", 6)?;
    let kept = store
        .create_item(&keyed_kept, kept_input.clone(), None)
        .await?;
    // R2-D02: the newest message is an agent's direct message about the
    // sub-task that quotes its title; a claimed batch freezes its summary.
    store
        .send_message(
            &at(admin.clone(), 104),
            crate::SendMessage {
                recipients: vec![member_id],
                subject: Some(MessageSubject::parse(&format!(
                    "About quote-redaction#2 {CHILD}"
                ))?),
                body: MessageBody::parse(&format!(
                    "Please check quote-redaction#2 {CHILD} today."
                ))?,
                reference: Some(MessageRef {
                    board: Some(board.id),
                    item: Some(child.id),
                    ..MessageRef::default()
                }),
                urgent: false,
            },
        )
        .await?;
    let batch = store
        .claim_delivery(Timestamp(1_000_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    let summary = text_of(&batch.payload.summary)?;
    assert!(summary.contains(CHILD), "the summary quotes the title");
    store
        .finish_delivery(
            &batch,
            crate::DeliveryOutcome::Retry {
                next_at: Timestamp(1_000_100),
            },
            Timestamp(1_000_010),
        )
        .await?;
    store
        .remove_member(
            &at(admin.clone(), 105),
            board.id,
            board_core::AgentLookup::Id(member_id),
            false,
        )
        .await?;
    let removed_notice = |messages: &[board_core::Message]| -> CaseResult<String> {
        messages
            .iter()
            .find(|message| message.topic == Some(Topic::MemberRemoved))
            .map(text_of)
            .ok_or(StoreError::NotFound {
                what: "member-removed notice",
            })?
    };
    let inbox = store
        .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    let notice = removed_notice(&inbox)?;
    assert!(notice.contains(NEST) && notice.contains(CHILD));
    let kept_events = |events: Vec<Event>| -> CaseResult<Vec<String>> {
        events
            .iter()
            .filter(|event| event.item == Some(kept.value.item.id))
            .map(text_of)
            .collect()
    };
    let kept_before = kept_events(all_events(store.as_ref()).await?)?;

    store
        .delete_item(
            &at(admin.clone(), 110),
            parent.id,
            true,
            false,
            Precondition::default(),
        )
        .await?;
    // The notice loses both titles whole, also the sub-task's quote inside
    // the parent's title.
    let inbox = store
        .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items;
    let notice = removed_notice(&inbox)?;
    assert!(
        !contains_any(&notice, &[NEST, CHILD]),
        "the notice keeps a part of a deleted title: {notice}"
    );
    // R2-D03: the kept task's keyed result does not change, and nor do its
    // events (R4-D02).
    let replay = store.create_item(&keyed_kept, kept_input, None).await?;
    assert!(replay.replayed);
    assert_eq!(text_of(&replay.value)?, text_of(&kept.value)?);
    assert_eq!(kept_events(all_events(store.as_ref()).await?)?, kept_before);
    // R2-D02: the retry of the frozen batch keeps the sender's summary.
    let retry = store
        .claim_delivery(Timestamp(1_000_200), &crate::ChannelExclusion::new())
        .await?
        .ok_or(StoreError::NotFound { what: "retry" })?;
    assert_eq!(retry.payload.message_ids, batch.payload.message_ids);
    assert_eq!(text_of(&retry.payload.summary)?, summary);
    quote_by_recorded_ids(store.as_ref(), &admin, &member).await
}

/// A notice's quote of a deleted title is
/// found by the ids that the store recorded, never by a slug resolved
/// again. A member-removed notice on board A quotes two tasks under A's
/// slug. A is renamed and its old slug released (R3-D01); board B takes
/// the released slug, and B's task with the same number and title as A's
/// second task is deleted: A's notice, its inbox copy and its keyed read
/// stay byte for byte (R3-D04). Then A's first task is deleted: its line
/// goes in each copy, and the second line stays.
async fn quote_by_recorded_ids(
    store: &dyn Store,
    admin: &WriteCtx,
    member: &WriteCtx,
) -> CaseResult {
    use board_core::Message;
    const RELEASED: &str = "sk-live-112ReleasedSlugMarker012345";
    const SAME: &str = "A title under a reused slug";
    // R4-D01: a key can hold '/', so its claim line is `- quote-old/pr/178`.
    const SLASH_KEY: &str = "sk-live-112SlashKeyMarker0123456789";
    let member_id = agent_id(member)?;
    let a = store
        .create_board(admin, super::board_input("quote-old", None)?)
        .await?
        .value
        .board;
    store.join_board(member, a.id).await?;
    let mut tasks = Vec::new();
    for (now, title, key) in [
        (120, RELEASED, None),
        (121, SAME, None),
        (121, SLASH_KEY, Some("pr/178")),
    ] {
        let mut input = item_input(a.id, None, title, Position::default(), None, key)?;
        input.owner = Some(member_id);
        let fingerprint = key.map(|_| board_core::Fingerprint::from_bytes([3; 32]));
        tasks.push(
            store
                .create_item(&at(admin.clone(), now), input, fingerprint)
                .await?
                .value
                .item,
        );
    }
    let [released, same, slash_key] = tasks.as_slice() else {
        return Err(StoreError::Invalid("three tasks expected".into()));
    };
    assert_eq!((released.number, same.number), (1, 2));
    store
        .remove_member(
            &at(admin.clone(), 122),
            a.id,
            board_core::AgentLookup::Id(member_id),
            false,
        )
        .await?;
    let on_a = |message: &Message| on_board(message.topic, message.reference.as_ref(), a.id);
    let notice = store
        .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items
        .into_iter()
        .find(|message| on_a(message))
        .ok_or(StoreError::NotFound { what: "notice" })?;
    assert!(notice.body.as_str().contains("- quote-old#1 sk-live-112"));
    let keyed_read = keyed(at(member.clone(), 123), "quote-read", "read_messages", 7)?;
    let read = store.read_messages(&keyed_read, vec![notice.id]).await?;
    let copies = || notice_copies(store, &keyed_read, notice.id, a.id);
    let (copy_before, read_before, live_before) = copies().await?;
    assert_eq!(copy_before.len(), 1);
    assert_eq!(read_before, text_of(&read.value)?);
    // A rename, and the release of the old slug.
    store
        .update_board(
            &at(admin.clone(), 124),
            a.id,
            BoardPatch {
                slug: Some(BoardSlug::parse("quote-new")?),
                ..BoardPatch::default()
            },
        )
        .await?;
    store
        .release_board_alias(
            &at(admin.clone(), 125),
            a.id,
            BoardSlug::parse("quote-old")?,
        )
        .await?;
    // R3-D04: B reuses the slug; its #2 has the title of A's #2.
    let b = store
        .create_board(admin, super::board_input("quote-old", None)?)
        .await?
        .value
        .board;
    let mut reused = Vec::new();
    for (now, title) in [(126, "A first task on the reused slug"), (127, SAME)] {
        reused.push(
            store
                .create_item(
                    &at(admin.clone(), now),
                    item_input(b.id, None, title, Position::default(), None, None)?,
                    None,
                )
                .await?
                .value
                .item,
        );
    }
    let twin = reused.get(1).ok_or(StoreError::NotFound { what: "twin" })?;
    assert_eq!(twin.number, 2);
    store
        .delete_item(
            &at(admin.clone(), 128),
            twin.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        copies().await?,
        (copy_before, read_before, live_before),
        "a delete on the board that reused the slug changed another board's notice"
    );
    // R3-D01: A's #1 goes under its released slug, in every copy.
    store
        .delete_item(
            &at(admin.clone(), 129),
            released.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let (copy, read, live) = copies().await?;
    for text in &copy {
        assert!(
            !text.contains(RELEASED),
            "an inbox copy holds the title: {text}"
        );
    }
    for text in live.iter().chain([&read]) {
        assert!(
            !text.contains(RELEASED),
            "a quote under a released slug stays: {text}"
        );
        assert!(
            text.contains("quote-old#2 A title under a reused slug"),
            "the line of the task that stays changed: {text}"
        );
    }
    assert!(
        live.iter()
            .all(|text| text.contains("\n- quote-old#1 (deleted item)\n")),
        "the deleted task's line keeps its reference: {live:?}"
    );
    // R4-D01: the claim of a key with '/' goes too.
    assert!(live.iter().all(|text| text.contains(SLASH_KEY)));
    store
        .delete_item(
            &at(admin.clone(), 130),
            slash_key.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let (_, read, live) = copies().await?;
    for text in live.iter().chain([&read]) {
        assert!(
            !text.contains(SLASH_KEY),
            "the claim of a key with '/' keeps its title: {text}"
        );
    }
    assert!(
        live.iter()
            .all(|text| text.ends_with("\n- quote-old/pr/178 (deleted item)")),
        "the deleted keyed task's line keeps its reference: {live:?}"
    );
    Ok(())
}

/// Whether a notice (`topic`, `reference`) is a member-removed notice on
/// `board`.
fn on_board(
    topic: Option<board_core::Topic>,
    reference: Option<&board_core::MessageRef>,
    board: board_core::BoardId,
) -> bool {
    topic == Some(board_core::Topic::MemberRemoved)
        && reference.is_some_and(|reference| reference.board == Some(board))
}

/// The reader's member-removed notice on `board`: its inbox log copies (a
/// summary with no body), its keyed read (replayed), and the live notice's
/// body.
async fn notice_copies(
    store: &dyn Store,
    keyed_read: &WriteCtx,
    notice: board_core::MessageId,
    board: board_core::BoardId,
) -> CaseResult<(Vec<String>, String, Vec<String>)> {
    use board_core::InboxEventBody;
    let reader = agent_id(keyed_read)?;
    let log = store
        .inbox_after(reader, &Cursor::start(store.store_id()), 500)
        .await?;
    let copy = log
        .iter()
        .filter_map(|event| match &event.body {
            InboxEventBody::MessageReceived { message }
                if on_board(message.topic, message.reference.as_ref(), board) =>
            {
                Some(text_of(event.as_ref()))
            }
            _ => None,
        })
        .collect::<CaseResult<Vec<_>>>()?;
    let replay = store.read_messages(keyed_read, vec![notice]).await?;
    assert!(replay.replayed);
    let live = store
        .list_inbox(reader, InboxFilter::default(), PageRequest::first())
        .await?
        .items
        .into_iter()
        .filter(|message| on_board(message.topic, message.reference.as_ref(), board))
        .map(|message| message.body.as_str().to_owned())
        .collect::<Vec<_>>();
    Ok((copy, text_of(&replay.value)?, live))
}

/// R3-D03: a task that stays quotes a deleted task in its title, and its
/// notice subject is cut at the 200-character limit. The delete leaves the
/// subject as it is (it is the kept task's text), so the stored notice
/// still decodes.
pub async fn item_delete_quote_subject_contract(store: Arc<dyn Store>) -> CaseResult {
    let admin = context_as(store.as_ref(), "quote-limit-admin", 100).await?;
    let member = context_as(store.as_ref(), "quote-limit-member", 100).await?;
    let member_id = agent_id(&member)?;
    let board = store
        .create_board(&admin, super::board_input("quote-limit", None)?)
        .await?
        .value
        .board;
    store.join_board(&member, board.id).await?;
    let short = store
        .create_item(
            &at(admin.clone(), 130),
            item_input(board.id, None, "Ab", Position::default(), None, None)?,
            None,
        )
        .await?
        .value
        .item;
    let title = format!("quote-limit#1 Ab {}", "x".repeat(190));
    let mut kept_input = item_input(board.id, None, &title, Position::default(), None, None)?;
    kept_input.owner = Some(member_id);
    let kept = store
        .create_item(&at(admin.clone(), 131), kept_input, None)
        .await?
        .value
        .item;
    store
        .relate_items(&at(admin.clone(), 132), kept.id, short.id)
        .await?;
    let subject_of = |messages: Vec<board_core::Message>| {
        messages
            .into_iter()
            .filter(|message| {
                message
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.item == Some(kept.id))
            })
            .filter_map(|message| message.subject.map(|subject| subject.as_str().to_owned()))
            .collect::<Vec<_>>()
    };
    let subjects = subject_of(
        store
            .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
            .await?
            .items,
    );
    assert!(
        subjects.iter().any(|subject| subject.chars().count() == 200
            && subject.ends_with('…')
            && subject.contains("quote-limit#1 Ab ")),
        "a notice subject at the limit quotes the task: {subjects:?}"
    );
    store
        .delete_item(
            &at(admin.clone(), 133),
            short.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let after = subject_of(
        store
            .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
            .await?
            .items,
    );
    assert_eq!(after, subjects, "the kept task's notice subjects changed");
    Ok(())
}

/// R4-D06: a duplicate notice names the pair that its event added. A task
/// is marked a duplicate of A (board X, #1) and then of B (board Y, #1,
/// the same title), so it gets two notices. A delete of A rewrites the
/// first notice, and the notice about B stays byte for byte.
pub async fn item_delete_former_canonical_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::Topic;
    const SAME: &str = "A canonical title on two boards";
    let admin = context_as(store.as_ref(), "former-canonical-admin", 100).await?;
    let member = context_as(store.as_ref(), "former-canonical-member", 100).await?;
    let member_id = agent_id(&member)?;
    let mut boards = Vec::new();
    for slug in ["canon-x", "canon-y"] {
        let board = store
            .create_board(&admin, super::board_input(slug, None)?)
            .await?
            .value
            .board;
        store.join_board(&member, board.id).await?;
        boards.push(board.id);
    }
    let [x, y] = boards.as_slice() else {
        return Err(StoreError::Invalid("two boards expected".into()));
    };
    let mut items = Vec::new();
    for (now, board, title, owner) in [
        (101, *x, SAME, None),
        (102, *y, SAME, None),
        (103, *y, "The duplicate task", Some(member_id)),
    ] {
        let mut input = item_input(board, None, title, Position::default(), None, None)?;
        input.owner = owner;
        items.push(
            store
                .create_item(&at(admin.clone(), now), input, None)
                .await?
                .value
                .item,
        );
    }
    let [a, b, duplicate] = items.as_slice() else {
        return Err(StoreError::Invalid("three tasks expected".into()));
    };
    assert_eq!((a.number, b.number, duplicate.number), (1, 1, 2));
    // The mark releases the owner and moves the subscribers to the
    // canonical: the member subscribes again for the re-mark's notice.
    for (now, canonical) in [(104, a.id), (105, b.id)] {
        store
            .add_subscribers(
                &at(admin.clone(), now),
                duplicate.id,
                vec![member_id],
                Some(SubscriptionLevel::All),
                Precondition::default(),
            )
            .await?;
        store
            .mark_duplicate(
                &at(admin.clone(), now),
                duplicate.id,
                canonical,
                board_core::input::MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await?;
    }
    let bodies = |messages: Vec<board_core::Message>| {
        messages
            .into_iter()
            .filter(|message| message.topic == Some(Topic::Duplicate))
            .map(|message| message.body.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    let about_b =
        format!("canon-y#2 The duplicate task was marked as a duplicate of canon-y#1 {SAME}.");
    let before = bodies(
        store
            .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
            .await?
            .items,
    );
    assert!(before.contains(&about_b), "{before:?}");
    // A keyed read of the notice about `a`. It names only the duplicate by
    // id and quotes the title of `a`.
    let about_a = store
        .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
        .await?
        .items
        .into_iter()
        .find(|message| message.body.as_str().contains("of canon-x#1 "))
        .ok_or(StoreError::NotFound { what: "notice" })?;
    let keyed_read = keyed(at(member.clone(), 105), "about-a", "read_messages", 7)?;
    let read = store.read_messages(&keyed_read, vec![about_a.id]).await?;
    assert!(text_of(&read.value)?.contains(SAME));
    store
        .delete_item(
            &at(admin.clone(), 106),
            a.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    let after = bodies(
        store
            .list_inbox(member_id, InboxFilter::default(), PageRequest::first())
            .await?
            .items,
    );
    assert!(
        after.contains(&about_b),
        "the notice about the surviving canonical changed: {after:?}"
    );
    assert!(
        after
            .iter()
            .any(|body| body.ends_with("of canon-x#1 (deleted item).")),
        "the notice about the deleted canonical keeps its title: {after:?}"
    );
    let replay = store.read_messages(&keyed_read, vec![about_a.id]).await?;
    assert!(replay.replayed);
    let replayed = text_of(&replay.value)?;
    assert!(
        replayed.contains("of canon-x#1 (deleted item).") && !replayed.contains(SAME),
        "the replay keeps the title of the deleted canonical: {replayed}"
    );
    Ok(())
}

/// R4-D04: a frozen batch whose newest notice was read and then purged
/// keeps its summary when the delete is not about that notice. The batch
/// holds an unread direct message (so reading the notice does not cancel
/// it) and a member-removed notice of another board. A week later the
/// writer purges the read notice in the batch of an unrelated item delete;
/// a retry of the batch sends the summary that it froze.
pub async fn item_delete_purged_summary_contract(store: Arc<dyn Store>) -> CaseResult {
    use board_core::{
        ActorRef, AgentPatch, DeliveryChannelRegistration, DeliveryContent, MessageBody, Topic,
    };
    let admin = context_as(store.as_ref(), "purged-summary-admin", 100).await?;
    let member = context_as(store.as_ref(), "purged-summary-member", 100).await?;
    let member_id = agent_id(&member)?;
    let mut boards = Vec::new();
    for slug in ["purged-left", "purged-other"] {
        boards.push(
            store
                .create_board(&admin, super::board_input(slug, None)?)
                .await?
                .value
                .board
                .id,
        );
    }
    let [left, other] = boards.as_slice() else {
        return Err(StoreError::Invalid("two boards expected".into()));
    };
    store.join_board(&member, *left).await?;
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                ..at(admin.clone(), 101)
            },
            member_id,
            AgentPatch {
                delivery_channels: Some(vec![DeliveryChannelRegistration::Exec {
                    argv: vec!["/unused/test-relay".to_owned()],
                    cwd: None,
                    timeout_secs: 30,
                    env: vec![],
                    content: DeliveryContent::Summary,
                    escalate_to: None,
                }]),
                ..AgentPatch::default()
            },
        )
        .await?;
    store
        .send_message(
            &at(admin.clone(), 102),
            crate::SendMessage {
                recipients: vec![member_id],
                subject: None,
                body: MessageBody::parse("An unrelated note")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    store
        .remove_member(
            &at(admin.clone(), 103),
            *left,
            board_core::AgentLookup::Id(member_id),
            false,
        )
        .await?;
    let batch = store
        .claim_delivery(Timestamp(1_000), &crate::ChannelExclusion::new())
        .await?
        .ok_or(StoreError::NotFound { what: "batch" })?;
    assert_eq!(
        batch
            .payload
            .messages
            .iter()
            .map(|message| message.topic)
            .collect::<Vec<_>>(),
        vec![None, Some(Topic::MemberRemoved)],
        "the batch holds the note and then the notice"
    );
    let summary = text_of(&batch.payload.summary)?;
    store
        .finish_delivery(
            &batch,
            crate::DeliveryOutcome::Retry {
                next_at: Timestamp(1_100),
            },
            Timestamp(1_010),
        )
        .await?;
    let notice = batch
        .payload
        .message_ids
        .last()
        .copied()
        .ok_or(StoreError::NotFound { what: "notice" })?;
    store
        .read_messages(&at(member.clone(), 1_200), vec![notice])
        .await?;
    let doomed = store
        .create_item(
            &at(admin.clone(), 2_000),
            item_input(
                *other,
                None,
                "A task on another board",
                Position::default(),
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item;
    // Past the 7-day read retention: the writer purges the read notice in
    // the delete's batch, before the delete runs.
    store
        .delete_item(
            &at(admin.clone(), 1_000_000_000),
            doomed.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert!(
        matches!(
            store
                .read_messages(&at(member.clone(), 1_000_000_010), vec![notice])
                .await,
            Err(StoreError::NotFound { .. })
        ),
        "the read notice was purged"
    );
    let retry = store
        .claim_delivery(Timestamp(1_000_000_100), &crate::ChannelExclusion::new())
        .await?
        .ok_or(StoreError::NotFound { what: "retry" })?;
    assert_eq!(retry.payload.message_ids, batch.payload.message_ids);
    assert_eq!(
        text_of(&retry.payload.summary)?,
        summary,
        "an unrelated delete changed the frozen summary"
    );
    Ok(())
}
