use board_core::{
    ActorRef, AgentKind, AgentName, AgentRef, BoardId, BoardSlug, CommentBody, CommentKind, Cursor,
    Description, ItemKey, ItemKind, ItemTitle, NewAgent, PageRequest, Priority, StatusCategory,
    StatusName, Timestamp, TokenDigest,
    input::{
        ClaimItem, ItemPatch, MarkDuplicate, MoveTo, NewBoard, NewItem, NewStatus, Position,
        Precondition, SetOwner,
    },
};
use board_store::{
    EventFilter, Idempotency, Store, StoreError, WriteCtx, conformance::fixture_blob_digest,
};
use board_store_sqlite::{
    SCHEMA_VERSION, SqliteStore,
    test_support::{self, CompactionCounts},
};
use rusqlite::{Connection, params};
use std::sync::Arc;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// Undoes `0014` (item fields) and `0013` (subscription levels); every
/// downgrade below version 13 runs it after the newer migrations.
const V13_DOWNGRADE: &str = "DROP INDEX item_links_target;
     DROP INDEX item_fields_lookup;
     DROP INDEX items_owner_board_number;
     DROP INDEX statuses_category;
     DROP TABLE item_fields;
     ALTER TABLE item_links DROP COLUMN kind;
     ALTER TABLE item_links DROP COLUMN target;
     ALTER TABLE item_subscribers DROP COLUMN level;";

/// Undoes migrations 0038 through 0021 (the 0036 estimate column stays; its step checks for it) before removing mention tables, leaving version 18.
const V19_DOWNGRADE: &str = "DROP TABLE IF EXISTS agent_board_order; DROP TABLE blob_erasure_sources; DROP TABLE blob_erasures; ALTER TABLE events DROP COLUMN redacted; DROP INDEX inbox_events_message_item; DROP INDEX idempotency_method; DROP INDEX deliveries_batch_data; DROP TRIGGER comments_resolved_by_comment_set_null; DROP INDEX messages_comment; DROP TABLE comment_reaction_notices; DROP TABLE comment_reactions; DROP TABLE comment_revisions; ALTER TABLE comments DROP COLUMN deleted_by; ALTER TABLE comments DROP COLUMN deleted_at; ALTER TABLE comments DROP COLUMN edited_by; ALTER TABLE comments DROP COLUMN edited_at; ALTER TABLE comments DROP COLUMN revision; DROP INDEX items_board_kind_priority; DROP INDEX items_status_priority_owner_rank; DROP TABLE IF EXISTS comment_thread_participants; ALTER TABLE items DROP COLUMN open_child_count; UPDATE items SET card=json_remove(card,'$.open_child_count'),data=json_remove(data,'$.open_child_count'); DROP INDEX comments_thread_replies; DROP INDEX comments_resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by; ALTER TABLE comments DROP COLUMN resolved_at; ALTER TABLE comments DROP COLUMN reply_to; DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via;
     DROP INDEX items_status_priority;
     DROP TABLE board_watches;
     DROP INDEX item_relations_one_canonical;
     DROP INDEX item_relations_reverse;
     DROP TABLE item_relations;
     DROP INDEX statuses_duplicate_role;
     ALTER TABLE statuses DROP COLUMN role;
     DROP TABLE mention_sources;
     DROP TABLE mention_events;
     DROP TABLE mentions;";

/// Undoes `0016` (delegates); every downgrade below the current schema runs
/// it after `V18_DOWNGRADE` and `downgrade_v17_attachments`, before
/// `V15_DOWNGRADE`.
const V16_DOWNGRADE: &str = "DROP INDEX agents_parent_name;
     DROP INDEX agents_expiry_due;
     UPDATE agents SET data=json_remove(data,'$.parent','$.expires_at');
     UPDATE delivery_channels SET data=json_remove(data,'$.pending_session','$.repoint_refused');
     ALTER TABLE events DROP COLUMN actor_parent;
     ALTER TABLE delivery_channels DROP COLUMN pending_session;
     ALTER TABLE delivery_channels DROP COLUMN repoint_refused;
     ALTER TABLE agents DROP COLUMN parent;
     ALTER TABLE agents DROP COLUMN expires_at;";

/// Undoes `0015` (waiting state); every downgrade below 15 runs it after
/// `V18_DOWNGRADE`, `downgrade_v17_attachments` and `V16_DOWNGRADE`, before
/// `V14_DOWNGRADE` or `V13_DOWNGRADE`.
const V15_DOWNGRADE: &str = "DROP INDEX IF EXISTS items_waiting_since;
     DROP INDEX items_waiting_on;
     ALTER TABLE items DROP COLUMN waiting_since;
     ALTER TABLE items DROP COLUMN waiting_question;
     ALTER TABLE items DROP COLUMN waiting_by;
     ALTER TABLE items DROP COLUMN waiting_on;";

/// Undoes `0012` (board roles); every downgrade below 12 runs it after
/// `V13_DOWNGRADE`.
const V12_DOWNGRADE: &str = "UPDATE boards SET data=json_remove(data,'$.move_policy');
     ALTER TABLE board_members DROP COLUMN role;";

/// Undoes 0038 through 0021, `0019` (mentions) and `0018` (presence);
/// every older fixture runs it before the 0017 attachment downgrade.
const V18_DOWNGRADE: &str = "DROP TABLE IF EXISTS agent_board_order; DROP TABLE blob_erasure_sources; DROP TABLE blob_erasures; ALTER TABLE events DROP COLUMN redacted; DROP INDEX inbox_events_message_item; DROP INDEX idempotency_method; DROP INDEX deliveries_batch_data; DROP TRIGGER comments_resolved_by_comment_set_null; DROP INDEX messages_comment; DROP TABLE comment_reaction_notices; DROP TABLE comment_reactions; DROP TABLE comment_revisions; ALTER TABLE comments DROP COLUMN deleted_by; ALTER TABLE comments DROP COLUMN deleted_at; ALTER TABLE comments DROP COLUMN edited_by; ALTER TABLE comments DROP COLUMN edited_at; ALTER TABLE comments DROP COLUMN revision; DROP INDEX items_board_kind_priority; DROP INDEX items_status_priority_owner_rank; DROP TABLE IF EXISTS comment_thread_participants; ALTER TABLE items DROP COLUMN open_child_count; UPDATE items SET card=json_remove(card,'$.open_child_count'),data=json_remove(data,'$.open_child_count'); DROP INDEX comments_thread_replies; DROP INDEX comments_resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by; ALTER TABLE comments DROP COLUMN resolved_at; ALTER TABLE comments DROP COLUMN reply_to; DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via;
     DROP INDEX items_status_priority;
     DROP TABLE board_watches;
     DROP INDEX item_relations_one_canonical;
     DROP INDEX item_relations_reverse;
     DROP TABLE item_relations;
     DROP INDEX statuses_duplicate_role;
     ALTER TABLE statuses DROP COLUMN role;
     DROP TABLE mention_sources;
     DROP TABLE mention_events;
     DROP TABLE mentions;
     DROP INDEX agents_last_seen;";

/// Removes migration 0010's delivery columns (an older schema has none).
const V10_DOWNGRADE: &str = "DROP INDEX delivery_channels_probe_due;
     ALTER TABLE delivery_channels DROP COLUMN next_probe_at;
     ALTER TABLE deliveries DROP COLUMN failing_ms;
     ALTER TABLE deliveries DROP COLUMN interval_at;
     ALTER TABLE deliveries DROP COLUMN waits;";

/// Removes migration 0014 (item fields and the link index) alone, after
/// `V15_DOWNGRADE`, leaving version 13.
const V14_DOWNGRADE: &str = "DROP INDEX item_links_target;
     DROP INDEX item_fields_lookup;
     DROP INDEX items_owner_board_number;
     DROP INDEX statuses_category;
     DROP TABLE item_fields;
     ALTER TABLE item_links DROP COLUMN kind;
     ALTER TABLE item_links DROP COLUMN target;";

/// Removes fields introduced after schema 32 from persisted JSON.
fn strip_post_v32_fields(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove("open_child_count");
            map.remove("surface");
            map.values_mut().for_each(strip_post_v32_fields);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_post_v32_fields),
        _ => {}
    }
}

fn downgrade_open_child_count(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has_column: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name='open_child_count')",
        [],
        |row| row.get(0),
    )?;
    if has_column {
        conn.execute_batch(
            "ALTER TABLE items DROP COLUMN open_child_count;
             UPDATE items SET card=json_remove(card,'$.open_child_count'),
                 data=json_remove(data,'$.open_child_count');",
        )?;
    }
    Ok(())
}

/// Undoes migration 0038 (comment edits, deletes and reactions) when present.
fn downgrade_comment_edits(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has_revision: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('comments') WHERE name='revision')",
        [],
        |row| row.get(0),
    )?;
    if has_revision {
        conn.execute_batch(
            "DROP TABLE IF EXISTS agent_board_order; DROP TABLE blob_erasure_sources;
             DROP TABLE blob_erasures;
             ALTER TABLE events DROP COLUMN redacted;
             DROP INDEX inbox_events_message_item;
             DROP INDEX idempotency_method;
             DROP INDEX deliveries_batch_data;
             DROP TRIGGER comments_resolved_by_comment_set_null;
             DROP INDEX messages_comment;
             DROP TABLE comment_reaction_notices;
             DROP TABLE comment_reactions;
             DROP TABLE comment_revisions;
             ALTER TABLE comments DROP COLUMN deleted_by;
             ALTER TABLE comments DROP COLUMN deleted_at;
             ALTER TABLE comments DROP COLUMN edited_by;
             ALTER TABLE comments DROP COLUMN edited_at;
             ALTER TABLE comments DROP COLUMN revision;",
        )?;
    }
    Ok(())
}

fn downgrade_comment_threads(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has_reply_to: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('comments') WHERE name='reply_to')",
        [],
        |row| row.get(0),
    )?;
    if has_reply_to {
        conn.execute_batch(
            "DROP TABLE IF EXISTS comment_thread_participants; DROP INDEX IF EXISTS comments_thread_replies;
             DROP INDEX IF EXISTS comments_resolved_by_comment;
             ALTER TABLE comments DROP COLUMN resolved_by_comment;
             ALTER TABLE comments DROP COLUMN resolved_by;
             ALTER TABLE comments DROP COLUMN resolved_at;
             ALTER TABLE comments DROP COLUMN reply_to;",
        )?;
    }
    Ok(())
}

fn downgrade_v11_activity(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "DROP INDEX items_owner_activity;
         DROP INDEX items_board_kind_activity;
         DROP INDEX items_activity;
         UPDATE items
         SET card=json_remove(card,'$.owner_active_at'),
             data=json_remove(data,'$.owner_active_at');
         ALTER TABLE items DROP COLUMN owner_active_at;",
    )
}

fn downgrade_v8_history(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(conn)?;
    conn.execute_batch(V16_DOWNGRADE)?;
    conn.execute_batch(V15_DOWNGRADE)?;
    conn.execute_batch(V13_DOWNGRADE)?;
    conn.execute_batch(V12_DOWNGRADE)?;
    downgrade_v11_activity(conn)?;
    conn.execute_batch(V10_DOWNGRADE)?;
    conn.execute_batch(
        "DROP TABLE task_deps;
         DROP INDEX items_claim_next;
         ALTER TABLE items DROP COLUMN open_deps;
         ALTER TABLE items DROP COLUMN dep_count;
         CREATE INDEX items_claim_next
             ON items(board_id,status_id,priority DESC,rank,id)
             WHERE kind='task' AND owner IS NULL;
         DROP INDEX events_project;
         DROP INDEX events_from_project;
         DROP TABLE item_description_revisions;
         ALTER TABLE events DROP COLUMN project_id;
         ALTER TABLE events DROP COLUMN from_project_id;",
    )
}

/// Undoes `0017` (attachments), after `V18_DOWNGRADE` and before `V16_DOWNGRADE`.
fn downgrade_v17_attachments(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.execute_batch(
        "DROP TABLE attachments;
         ALTER TABLE items DROP COLUMN attachment_count;
         ALTER TABLE boards DROP COLUMN attachment_bytes;",
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn reopen_preserves_store_and_data() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let store = SqliteStore::open(&path)?;
    let board = store.store_id();
    let result = store
        .create_board(
            &WriteCtx {
                actor: test_actor(&store).await?,
                now: Timestamp(42),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("persist")?,
                name: "Persist".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?;
    store.close().await?;
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), board);
    assert_eq!(
        reopened.get_board(result.value.board.id).await?.value,
        result.value
    );
    assert_eq!(reopened.head().await?, result.cursor);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_reclaims_an_in_flight_batch_with_the_notice() -> TestResult {
    use board_core::{DeliveryChannelRegistration, DeliveryContent, InboxEventBody, MessageBody};
    use board_store::{ChannelExclusion, DeliveryOutcome, SendMessage};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-restart.db");
    let mut store = SqliteStore::open(&path)?;
    let actor = named_actor(&store, "delivery-restart", 43).await?;
    let agent = actor.id().ok_or("a registered agent has an id")?;
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(1),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            agent,
            board_core::AgentPatch {
                delivery_channels: Some(vec![DeliveryChannelRegistration::Exec {
                    argv: vec!["/unused/test-relay".into()],
                    cwd: None,
                    timeout_secs: 30,
                    env: vec![],
                    content: DeliveryContent::Notice,
                    escalate_to: None,
                }]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    let sent = store
        .send_message(
            &WriteCtx {
                actor,
                now: Timestamp(2),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![agent],
                subject: None,
                body: MessageBody::parse("delivery restart")?,
                reference: None,
                urgent: false,
            },
        )
        .await?
        .value;
    let excluded = ChannelExclusion::new();
    let first = store
        .claim_delivery(Timestamp(3), &excluded)
        .await?
        .ok_or("a queued batch is claimable")?;
    assert_eq!(first.attempt, 1);
    assert_eq!(first.payload.message_ids, sent.ids);
    let start = Cursor::start(store.store_id());
    let now = Timestamp(4);
    for _ in 0..2 {
        store.close().await?;
        store = SqliteStore::open(&path)?;
        assert!(store.claim_delivery(now, &excluded).await?.is_none());
        assert!(
            !store
                .inbox_after(agent, &start, 500)
                .await?
                .iter()
                .any(|event| matches!(&event.body, InboxEventBody::DeliveryMaybeStarted { .. }))
        );
    }
    assert!(!store.renew_delivery(&first, now).await?);
    store
        .finish_delivery(
            &first,
            DeliveryOutcome::Retry {
                next_at: Timestamp(0),
            },
            now,
        )
        .await?;
    assert!(store.claim_delivery(now, &excluded).await?.is_none());
    assert!(
        !store
            .inbox_after(agent, &start, 500)
            .await?
            .iter()
            .any(|event| matches!(&event.body, InboxEventBody::DeliveryMaybeStarted { .. }))
    );
    store.maintain_deliveries(now).await?;
    store.maintain_deliveries(now).await?;
    let retry = store
        .claim_delivery(now, &excluded)
        .await?
        .ok_or("a reclaimed batch is immediately claimable")?;
    assert_eq!(retry.key, first.key);
    assert_eq!(retry.attempt, 2);
    let notices: Vec<_> = store
        .inbox_after(agent, &start, 500)
        .await?
        .into_iter()
        .map(|event| event.body.clone())
        .filter(|body| matches!(body, InboxEventBody::DeliveryMaybeStarted { .. }))
        .collect();
    assert_eq!(
        notices,
        [InboxEventBody::DeliveryMaybeStarted {
            channel: first.channel.id,
            batch: first.key,
            attempt: 1,
            message_ids: sent.ids,
        }]
    );
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lease_claimed_at_time_zero_is_not_reclaimed_early() -> TestResult {
    use board_core::{DeliveryChannelRegistration, DeliveryContent, InboxEventBody, MessageBody};
    use board_store::{ChannelExclusion, SendMessage};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-zero-lease.db");
    let store = SqliteStore::open(&path)?;
    let actor = named_actor(&store, "delivery-zero-lease", 43).await?;
    let agent = actor.id().ok_or("a registered agent has an id")?;
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(0),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            agent,
            board_core::AgentPatch {
                delivery_channels: Some(vec![DeliveryChannelRegistration::Exec {
                    argv: vec!["/unused/test-relay".into()],
                    cwd: None,
                    timeout_secs: 30,
                    env: vec![],
                    content: DeliveryContent::Notice,
                    escalate_to: None,
                }]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    let sent = store
        .send_message(
            &WriteCtx {
                actor,
                now: Timestamp(0),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            SendMessage {
                recipients: vec![agent],
                subject: None,
                body: MessageBody::parse("delivery lease")?,
                reference: None,
                urgent: false,
            },
        )
        .await?
        .value;
    let excluded = ChannelExclusion::new();
    let batch = store
        .claim_delivery(Timestamp(0), &excluded)
        .await?
        .ok_or("a batch due at time zero is claimable")?;
    assert_eq!(batch.attempt, 1);
    let start = Cursor::start(store.store_id());
    let now = Timestamp(1);
    store.maintain_deliveries(now).await?;
    assert!(
        !store
            .inbox_after(agent, &start, 500)
            .await?
            .iter()
            .any(|event| matches!(&event.body, InboxEventBody::DeliveryMaybeStarted { .. }))
    );
    assert!(store.claim_delivery(now, &excluded).await?.is_none());
    assert!(store.renew_delivery(&batch, now).await?);

    store.close().await?;
    let store = SqliteStore::open(&path)?;
    store.maintain_deliveries(now).await?;
    let retry = store
        .claim_delivery(now, &excluded)
        .await?
        .ok_or("a reclaimed batch is immediately claimable")?;
    assert_eq!(retry.key, batch.key);
    assert_eq!(retry.attempt, 2);
    let notices: Vec<_> = store
        .inbox_after(agent, &start, 500)
        .await?
        .into_iter()
        .map(|event| event.body.clone())
        .filter(|body| matches!(body, InboxEventBody::DeliveryMaybeStarted { .. }))
        .collect();
    assert_eq!(
        notices,
        [InboxEventBody::DeliveryMaybeStarted {
            channel: batch.channel.id,
            batch: batch.key,
            attempt: 1,
            message_ids: sent.ids,
        }]
    );
    store.close().await?;
    Ok(())
}

struct DeliveryRow {
    agent: board_core::AgentId,
    batch: String,
    claimed: board_store::DeliveryBatch,
}

/// A registered agent with an exec channel and one queued message.
async fn queued_agent(
    store: &SqliteStore,
    name: &str,
    digest: u8,
) -> Result<board_core::AgentId, Box<dyn std::error::Error>> {
    queued_agent_with(store, name, digest, 1).await
}

/// A registered agent with an exec channel and `messages` queued messages.
async fn queued_agent_with(
    store: &SqliteStore,
    name: &str,
    digest: u8,
    messages: u8,
) -> Result<board_core::AgentId, Box<dyn std::error::Error>> {
    use board_core::{DeliveryChannelRegistration, DeliveryContent, MessageBody};
    use board_store::SendMessage;

    let actor = named_actor(store, name, digest).await?;
    let agent = actor.id().ok_or("a registered agent has an id")?;
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(1),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            agent,
            board_core::AgentPatch {
                delivery_channels: Some(vec![DeliveryChannelRegistration::Exec {
                    argv: vec!["/unused/test-relay".into()],
                    cwd: None,
                    timeout_secs: 30,
                    env: vec![],
                    content: DeliveryContent::Notice,
                    escalate_to: None,
                }]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    for number in 0..messages {
        store
            .send_message(
                &WriteCtx {
                    actor: actor.clone(),
                    now: Timestamp(2),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                SendMessage {
                    recipients: vec![agent],
                    subject: None,
                    body: MessageBody::parse(&format!("row isolation {number}"))?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
    }
    Ok(agent)
}

/// A registered agent with an exec channel, one message and a claimed batch.
async fn delivery_row(
    store: &SqliteStore,
    name: &str,
    digest: u8,
    claimed_at: i64,
) -> Result<DeliveryRow, Box<dyn std::error::Error>> {
    delivery_row_with(store, name, digest, claimed_at, 1).await
}

/// The same with `messages` messages, so the batch has that many rows.
async fn delivery_row_with(
    store: &SqliteStore,
    name: &str,
    digest: u8,
    claimed_at: i64,
    messages: u8,
) -> Result<DeliveryRow, Box<dyn std::error::Error>> {
    use board_store::ChannelExclusion;

    let agent = queued_agent_with(store, name, digest, messages).await?;
    let batch = store
        .claim_delivery(Timestamp(claimed_at), &ChannelExclusion::new())
        .await?
        .ok_or("a queued batch is claimable")?;
    Ok(DeliveryRow {
        agent,
        batch: batch.key.clone(),
        claimed: batch,
    })
}

/// Two in-flight batches in a closed database; `damage` edits it; the store
/// is opened again, which marks both rows for the first maintenance pass.
async fn two_rows_after(
    path: &std::path::Path,
    damage: impl FnOnce(&Connection, &DeliveryRow) -> Result<(), rusqlite::Error>,
) -> Result<(SqliteStore, DeliveryRow, DeliveryRow), Box<dyn std::error::Error>> {
    let store = SqliteStore::open(path)?;
    let damaged = delivery_row(&store, "row-damaged", 61, 3).await?;
    let sound = delivery_row(&store, "row-sound", 62, 4).await?;
    store.close().await?;
    damage(&Connection::open(path)?, &damaged)?;
    Ok((SqliteStore::open(path)?, damaged, sound))
}

fn delivery_state(path: &std::path::Path, batch: &str) -> Result<String, rusqlite::Error> {
    Connection::open(path)?.query_row(
        "SELECT state FROM deliveries WHERE batch_key=? LIMIT 1",
        [batch],
        |row| row.get(0),
    )
}

async fn maybe_started_notices(
    store: &SqliteStore,
    agent: board_core::AgentId,
) -> Result<usize, Box<dyn std::error::Error>> {
    use board_core::InboxEventBody;

    let start = Cursor::start(store.store_id());
    Ok(store
        .inbox_after(agent, &start, 500)
        .await?
        .iter()
        .filter(|event| matches!(&event.body, InboxEventBody::DeliveryMaybeStarted { .. }))
        .count())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_that_cannot_be_decoded_does_not_block_the_other_reclaims() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-undecodable.db");
    let mut original = String::new();
    let (store, damaged, sound) = two_rows_after(&path, |conn, damaged| {
        original = conn.query_row(
            "SELECT batch_data FROM deliveries WHERE batch_key=? LIMIT 1",
            [&damaged.batch],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE deliveries SET batch_data='{not json' WHERE batch_key=?",
            params![damaged.batch],
        )?;
        Ok(())
    })
    .await?;
    store.maintain_deliveries(Timestamp(10)).await?;
    assert_eq!(delivery_state(&path, &sound.batch)?, "retrying");
    assert_eq!(maybe_started_notices(&store, sound.agent).await?, 1);
    assert_eq!(delivery_state(&path, &damaged.batch)?, "in_flight");
    assert_eq!(maybe_started_notices(&store, damaged.agent).await?, 0);
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET batch_data=? WHERE batch_key=?",
        params![original, damaged.batch],
    )?;
    store.maintain_deliveries(Timestamp(20)).await?;
    assert_eq!(delivery_state(&path, &damaged.batch)?, "retrying");
    assert_eq!(maybe_started_notices(&store, damaged.agent).await?, 1);
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_notice_leaves_no_trace_and_does_not_block_the_other_reclaims() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-failed-notice.db");
    let (store, damaged, sound) = two_rows_after(&path, |conn, damaged| {
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_notice BEFORE INSERT ON inbox_events WHEN NEW.recipient='{}' BEGIN SELECT RAISE(ABORT,'failed'); END",
            damaged.agent
        ))?;
        Ok(())
    })
    .await?;
    store.maintain_deliveries(Timestamp(10)).await?;
    assert_eq!(delivery_state(&path, &sound.batch)?, "retrying");
    assert_eq!(maybe_started_notices(&store, sound.agent).await?, 1);
    assert_eq!(delivery_state(&path, &damaged.batch)?, "in_flight");
    assert_eq!(maybe_started_notices(&store, damaged.agent).await?, 0);
    store.close().await?;
    Ok(())
}

/// The write that fails comes after the notice was emitted: the notice is not
/// published, the sequence has no gap, and the next pass reclaims the row.
#[tokio::test(flavor = "multi_thread")]
async fn a_skipped_row_publishes_nothing_and_the_next_pass_reclaims_it() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-skipped-row.db");
    let (store, damaged, sound) = two_rows_after(&path, |conn, damaged| {
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_channel BEFORE UPDATE ON delivery_channels WHEN NEW.agent='{}' BEGIN SELECT RAISE(ABORT,'failed'); END",
            damaged.agent
        ))?;
        Ok(())
    })
    .await?;
    let mut feed = store.inbox_feed();
    store.maintain_deliveries(Timestamp(10)).await?;
    let mut published = Vec::new();
    while let Ok(Ok(event)) =
        tokio::time::timeout(std::time::Duration::from_millis(0), feed.recv()).await
    {
        published.push(event.recipient);
    }
    assert!(published.contains(&sound.agent));
    assert!(!published.contains(&damaged.agent));
    assert_eq!(delivery_state(&path, &damaged.batch)?, "in_flight");
    Connection::open(&path)?.execute_batch("DROP TRIGGER fail_channel")?;
    store.maintain_deliveries(Timestamp(20)).await?;
    assert_eq!(delivery_state(&path, &damaged.batch)?, "retrying");
    assert_eq!(maybe_started_notices(&store, damaged.agent).await?, 1);
    let start = Cursor::start(store.store_id());
    let sequence: Vec<u64> = store
        .inbox_after(damaged.agent, &start, 500)
        .await?
        .iter()
        .map(|event| event.seq.0)
        .collect();
    assert!(sequence.windows(2).all(|pair| pair[1] == pair[0] + 1));
    store.close().await?;
    Ok(())
}

/// Two in-flight batches; the store stays open while `damage` edits the
/// database, and the damaged batch has an expired lease of its own. One pass:
/// the sound batch is reclaimed with one notice, the damaged one stays in
/// flight with no notice.
async fn pass_over_damage(
    name: &str,
    damage: impl FnOnce(&Connection, &DeliveryRow, &DeliveryRow) -> Result<(), rusqlite::Error>,
) -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join(format!("{name}.db"));
    let (store, damaged, sound) = two_rows_after(&path, |_, _| Ok(())).await?;
    let conn = Connection::open(&path)?;
    conn.execute(
        "UPDATE deliveries SET started_at=1 WHERE batch_key=?",
        params![damaged.batch],
    )?;
    damage(&conn, &damaged, &sound)?;
    store.maintain_deliveries(Timestamp(200_000)).await?;
    assert_eq!(delivery_state(&path, &sound.batch)?, "retrying");
    assert_eq!(maybe_started_notices(&store, sound.agent).await?, 1);
    assert_eq!(delivery_state(&path, &damaged.batch)?, "in_flight");
    assert_eq!(maybe_started_notices(&store, damaged.agent).await?, 0);
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_channel_record_that_is_not_json_does_not_block_the_other_reclaims() -> TestResult {
    pass_over_damage("channel-not-json", |conn, damaged, _| {
        conn.execute(
            "UPDATE delivery_channels SET data='{not json' WHERE agent=?",
            params![damaged.agent.to_string()],
        )?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_stored_as_a_blob_does_not_block_the_other_reclaims() -> TestResult {
    pass_over_damage("batch-blob", |conn, damaged, _| {
        conn.execute(
            "UPDATE deliveries SET batch_data=CAST(batch_data AS BLOB) WHERE batch_key=?",
            params![damaged.batch],
        )?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn an_attempt_out_of_range_does_not_block_the_other_reclaims() -> TestResult {
    for (name, attempt) in [("attempt-negative", -1_i64), ("attempt-too-large", 1 << 32)] {
        pass_over_damage(name, |conn, damaged, _| {
            conn.execute(
                "UPDATE deliveries SET attempt=? WHERE batch_key=?",
                params![attempt, damaged.batch],
            )?;
            Ok(())
        })
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_with_invalid_text_does_not_block_the_other_reclaims() -> TestResult {
    pass_over_damage("batch-invalid-text", |conn, damaged, _| {
        conn.execute(
            "UPDATE deliveries SET batch_data=CAST(x'ff7b7d' AS TEXT) WHERE batch_key=?",
            params![damaged.batch],
        )?;
        Ok(())
    })
    .await
}

/// Two batches of two channels that carry one batch key are reclaimed by
/// their own channels, each with its own notice.
#[tokio::test(flavor = "multi_thread")]
async fn two_channels_with_one_batch_key_are_reclaimed_each_by_its_own_channel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-shared-key.db");
    let (store, first, second) = two_rows_after(&path, |_, _| Ok(())).await?;
    let conn = Connection::open(&path)?;
    let data: String = conn.query_row(
        "SELECT batch_data FROM deliveries WHERE batch_key=? AND batch_data IS NOT NULL",
        params![second.batch],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE deliveries SET batch_key=?, batch_data=? WHERE batch_key=?",
        params![
            first.batch,
            data.replace(&second.batch, &first.batch),
            second.batch
        ],
    )?;
    store.maintain_deliveries(Timestamp(10)).await?;
    for row in [&first, &second] {
        let state: String = conn.query_row(
            "SELECT state FROM deliveries WHERE batch_key=? AND channel_id=(SELECT id FROM delivery_channels WHERE agent=?)",
            params![first.batch, row.agent.to_string()],
            |found| found.get(0),
        )?;
        assert_eq!(state, "retrying");
        assert_eq!(maybe_started_notices(&store, row.agent).await?, 1);
    }
    store.close().await?;
    Ok(())
}

/// A batch record that names another agent as its owner is skipped: no notice
/// goes to that agent.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_that_names_another_owner_is_skipped() -> TestResult {
    pass_over_damage("batch-other-owner", |conn, damaged, sound| {
        let data: String = conn.query_row(
            "SELECT batch_data FROM deliveries WHERE batch_key=? AND batch_data IS NOT NULL",
            params![damaged.batch],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE deliveries SET batch_data=? WHERE batch_key=? AND batch_data IS NOT NULL",
            params![
                data.replace(&damaged.agent.to_string(), &sound.agent.to_string()),
                damaged.batch
            ],
        )?;
        Ok(())
    })
    .await
}

/// A channel record that names another channel than its row is skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_channel_record_of_another_channel_is_skipped() -> TestResult {
    pass_over_damage("channel-other-record", |conn, damaged, sound| {
        conn.execute(
            "UPDATE delivery_channels SET data=(SELECT data FROM delivery_channels WHERE agent=?) WHERE agent=?",
            params![sound.agent.to_string(), damaged.agent.to_string()],
        )?;
        Ok(())
    })
    .await
}

/// The claim path reads a channel record as it always did: a due head row whose
/// channel record names another channel does not stop the claims of the healthy
/// channels behind it.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_head_row_does_not_stop_the_claim_loop() -> TestResult {
    use board_store::ChannelExclusion;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-claim-loop.db");
    let store = SqliteStore::open(&path)?;
    let damaged = queued_agent(&store, "claim-damaged", 63).await?;
    let sound = queued_agent(&store, "claim-sound", 64).await?;
    Connection::open(&path)?.execute(
        "UPDATE delivery_channels SET data=(SELECT data FROM delivery_channels WHERE agent=?) WHERE agent=?",
        params![sound.to_string(), damaged.to_string()],
    )?;
    let mut claimed = Vec::new();
    for _ in 0..3 {
        if let Ok(Some(batch)) = store
            .claim_delivery(Timestamp(10), &ChannelExclusion::new())
            .await
        {
            claimed.push(batch.agent.id);
        }
    }
    assert!(claimed.contains(&sound), "the healthy channel is claimed");
    store.close().await?;
    Ok(())
}

/// Two claimed batches of two channels that carry one batch key.
async fn two_claimed_with_one_key(
    store: &SqliteStore,
    path: &std::path::Path,
) -> Result<(DeliveryRow, DeliveryRow), Box<dyn std::error::Error>> {
    let first = delivery_row(store, "key-first", 71, 3).await?;
    let mut second = delivery_row(store, "key-second", 72, 4).await?;
    Connection::open(path)?.execute(
        "UPDATE deliveries SET batch_key=? WHERE batch_key=?",
        params![first.batch, second.batch],
    )?;
    // The claimed copy follows the key that the rows now carry.
    second.batch.clone_from(&first.batch);
    second.claimed.key.clone_from(&first.batch);
    Ok((first, second))
}

/// The state and the failing time of the rows of one channel.
fn rows_of_channel(
    path: &std::path::Path,
    row: &DeliveryRow,
) -> Result<Vec<(String, i64, Option<i64>)>, rusqlite::Error> {
    let conn = Connection::open(path)?;
    let mut statement = conn.prepare(
        "SELECT state,failing_ms,started_at FROM deliveries WHERE channel_id=? ORDER BY seq",
    )?;
    statement
        .query_map([&row.claimed.channel.id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect()
}

/// A finish reads and changes the rows of its own channel only, also when
/// another channel carries the same batch key.
#[tokio::test(flavor = "multi_thread")]
async fn a_finish_leaves_the_batch_of_another_channel_with_the_same_key_alone() -> TestResult {
    use board_store::DeliveryOutcome;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-finish-scope.db");
    let store = SqliteStore::open(&path)?;
    let (first, second) = two_claimed_with_one_key(&store, &path).await?;
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET interval_at=NULL WHERE channel_id=?",
        params![second.claimed.channel.id],
    )?;
    // The second batch finishes while the first is still in flight: it has no
    // interval start, so its failing time counts from its own start (4), and
    // the first batch stays as it was.
    store
        .finish_delivery(
            &second.claimed,
            DeliveryOutcome::Retry {
                next_at: Timestamp(100),
            },
            Timestamp(10),
        )
        .await?;
    let rows = rows_of_channel(&path, &second)?;
    assert_eq!((rows[0].0.as_str(), rows[0].1), ("retrying", 6));
    assert_eq!(rows_of_channel(&path, &first)?[0].0, "in_flight");
    store
        .finish_delivery(&first.claimed, DeliveryOutcome::Delivered, Timestamp(11))
        .await?;
    assert_eq!(rows_of_channel(&path, &first)?[0].0, "delivered");
    assert_eq!(rows_of_channel(&path, &second)?[0].0, "retrying");
    store.close().await?;
    Ok(())
}

/// A renew reads and changes the rows of its own channel only.
#[tokio::test(flavor = "multi_thread")]
async fn a_renew_leaves_the_batch_of_another_channel_with_the_same_key_alone() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-renew-scope.db");
    let store = SqliteStore::open(&path)?;
    let (first, second) = two_claimed_with_one_key(&store, &path).await?;
    let started = rows_of_channel(&path, &first)?[0].2;
    assert!(store.renew_delivery(&second.claimed, Timestamp(7)).await?);
    assert_eq!(rows_of_channel(&path, &first)?[0].2, started);
    assert_eq!(rows_of_channel(&path, &second)?[0].2, Some(7));
    Connection::open(&path)?.execute(
        "UPDATE delivery_channels SET state='degraded' WHERE id=?",
        params![second.claimed.channel.id],
    )?;
    assert!(!store.renew_delivery(&second.claimed, Timestamp(8)).await?);
    assert_eq!(rows_of_channel(&path, &second)?[0].0, "retrying");
    assert_eq!(rows_of_channel(&path, &first)?[0].0, "in_flight");
    store.close().await?;
    Ok(())
}

/// A batch is current by its own rows: a row of another channel with the same
/// key does not make a finished batch current.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_is_not_current_because_another_channel_has_its_key() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-current-scope.db");
    let store = SqliteStore::open(&path)?;
    let (first, _second) = two_claimed_with_one_key(&store, &path).await?;
    assert!(store.delivery_is_current(&first.claimed).await?);
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET state='delivered',started_at=NULL WHERE channel_id=?",
        params![first.claimed.channel.id],
    )?;
    assert!(!store.delivery_is_current(&first.claimed).await?);
    store.close().await?;
    Ok(())
}

/// A batch record whose attempt differs from the attempt column is skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_with_another_attempt_is_skipped() -> TestResult {
    pass_over_damage("batch-other-attempt", |conn, damaged, _| {
        conn.execute(
            "UPDATE deliveries SET batch_data=json_set(batch_data,'$.attempt',9) WHERE batch_key=?",
            params![damaged.batch],
        )?;
        Ok(())
    })
    .await
}

/// A batch record whose payload names another recipient than the owner of the
/// channel is skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_for_another_recipient_is_skipped() -> TestResult {
    pass_over_damage("batch-other-recipient", |conn, damaged, sound| {
        conn.execute(
            "UPDATE deliveries SET batch_data=json_set(batch_data,'$.payload.agent.id',?) WHERE batch_key=?",
            params![sound.agent.to_string(), damaged.batch],
        )?;
        Ok(())
    })
    .await
}

/// A probe claim skips a channel whose record names another channel and
/// still claims the others; it writes nothing for the skipped one.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_claim_skips_a_channel_whose_record_names_another_channel() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-probe-claim.db");
    let store = SqliteStore::open(&path)?;
    let damaged = queued_agent(&store, "probe-damaged", 73).await?;
    let sound = queued_agent(&store, "probe-sound", 74).await?;
    let conn = Connection::open(&path)?;
    conn.execute("UPDATE delivery_channels SET state='degraded'", [])?;
    conn.execute(
        "UPDATE delivery_channels SET data=(SELECT data FROM delivery_channels WHERE agent=?) WHERE agent=?",
        params![sound.to_string(), damaged.to_string()],
    )?;
    let before: (String, Option<i64>) = conn.query_row(
        "SELECT data,next_probe_at FROM delivery_channels WHERE agent=?",
        params![damaged.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let probes = store.claim_channel_probes(Timestamp(10), None, 10).await?;
    assert_eq!(probes.len(), 1, "one channel is claimed");
    assert_eq!(probes[0].agent.id, sound);
    let after: (String, Option<i64>) = conn.query_row(
        "SELECT data,next_probe_at FROM delivery_channels WHERE agent=?",
        params![damaged.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(before, after, "the skipped channel is not written");
    store.close().await?;
    Ok(())
}

/// A batch with a member of another attempt stays whole: no member changes
/// and no notice is sent for it; the sound batch is reclaimed.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_with_a_member_of_another_attempt_stays_intact_in_recovery() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-member-attempt.db");
    let store = SqliteStore::open(&path)?;
    let damaged = delivery_row_with(&store, "row-damaged", 61, 3, 2).await?;
    let sound = delivery_row(&store, "row-sound", 62, 4).await?;
    store.close().await?;
    let store = SqliteStore::open(&path)?;
    let conn = Connection::open(&path)?;
    conn.execute(
        "UPDATE deliveries SET started_at=1 WHERE batch_key=?",
        params![damaged.batch],
    )?;
    conn.execute(
        "UPDATE deliveries SET attempt=9 WHERE batch_key=? AND batch_data IS NULL",
        params![damaged.batch],
    )?;
    store.maintain_deliveries(Timestamp(200_000)).await?;
    let members: Vec<(String, i64)> = conn
        .prepare("SELECT state,attempt FROM deliveries WHERE batch_key=? ORDER BY seq")?
        .query_map(params![damaged.batch], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    assert_eq!(
        members,
        vec![("in_flight".to_owned(), 1), ("in_flight".to_owned(), 9)]
    );
    assert_eq!(maybe_started_notices(&store, damaged.agent).await?, 0);
    assert_eq!(delivery_state(&path, &sound.batch)?, "retrying");
    assert_eq!(maybe_started_notices(&store, sound.agent).await?, 1);
    store.close().await?;
    Ok(())
}

/// A probe claim goes on past the channels it skips until it has claimed the
/// number asked for, in due order; the skipped channels are not written.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_claim_goes_on_past_skipped_channels_to_the_number_asked_for() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-probe-limit.db");
    let store = SqliteStore::open(&path)?;
    let bad_first = queued_agent(&store, "probe-bad-first", 75).await?;
    let bad_second = queued_agent(&store, "probe-bad-second", 76).await?;
    let good_first = queued_agent(&store, "probe-good-first", 77).await?;
    let good_second = queued_agent(&store, "probe-good-second", 78).await?;
    let good_third = queued_agent(&store, "probe-good-third", 79).await?;
    let conn = Connection::open(&path)?;
    conn.execute("UPDATE delivery_channels SET state='degraded'", [])?;
    for (due, agent) in [
        (1, bad_first),
        (2, bad_second),
        (3, good_first),
        (4, good_second),
        (5, good_third),
    ] {
        conn.execute(
            "UPDATE delivery_channels SET next_probe_at=? WHERE agent=?",
            params![due, agent.to_string()],
        )?;
    }
    for agent in [bad_first, bad_second] {
        conn.execute(
            "UPDATE delivery_channels SET data=(SELECT data FROM delivery_channels WHERE agent=?) WHERE agent=?",
            params![good_first.to_string(), agent.to_string()],
        )?;
    }
    let skipped_rows = |conn: &Connection| -> Result<Vec<(String, Option<i64>)>, rusqlite::Error> {
        conn.prepare("SELECT data,next_probe_at FROM delivery_channels WHERE agent IN (?,?) ORDER BY next_probe_at")?
            .query_map(
                params![bad_first.to_string(), bad_second.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect()
    };
    let before = skipped_rows(&conn)?;
    let probes = store.claim_channel_probes(Timestamp(10), None, 2).await?;
    let claimed: Vec<_> = probes.iter().map(|probe| probe.agent.id).collect();
    assert_eq!(claimed, vec![good_first, good_second]);
    assert_eq!(skipped_rows(&conn)?, before);
    // The third sound channel is past the number asked for: it is not touched,
    // and the next claim takes it.
    let third_due: Option<i64> = conn.query_row(
        "SELECT next_probe_at FROM delivery_channels WHERE agent=?",
        params![good_third.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(third_due, Some(5));
    let next = store.claim_channel_probes(Timestamp(10), None, 2).await?;
    let claimed: Vec<_> = next.iter().map(|probe| probe.agent.id).collect();
    assert_eq!(claimed, vec![good_third]);
    store.close().await?;
    Ok(())
}

/// A probe claim reads the due channels page by page: damaged channels that
/// fill more than a page, one with an id that cannot be read, do not keep the
/// sound channels behind them from being claimed.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_claim_goes_on_past_a_page_of_skipped_channels() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-probe-pages.db");
    let store = SqliteStore::open(&path)?;
    let mut bad = Vec::new();
    for number in 0..34_u8 {
        bad.push(queued_agent(&store, &format!("probe-page-bad-{number}"), 100 + number).await?);
    }
    let good_first = queued_agent(&store, "probe-page-good-first", 150).await?;
    let good_second = queued_agent(&store, "probe-page-good-second", 151).await?;
    let conn = Connection::open(&path)?;
    conn.execute("UPDATE delivery_channels SET state='degraded'", [])?;
    for (due, agent) in bad.iter().enumerate() {
        conn.execute(
            "UPDATE delivery_channels SET next_probe_at=? WHERE agent=?",
            params![i64::try_from(due)? + 1, agent.to_string()],
        )?;
        // Every damaged channel carries the record of a sound one, so its own
        // id does not match; the first one has an id that is not text.
        conn.execute(
            "UPDATE delivery_channels SET data=(SELECT data FROM delivery_channels WHERE agent=?) WHERE agent=?",
            params![good_first.to_string(), agent.to_string()],
        )?;
    }
    // A hand-damaged database does not keep its references: the id of the
    // first damaged channel is set to bytes that are not text.
    conn.execute_batch("PRAGMA foreign_keys=OFF")?;
    conn.execute(
        "UPDATE delivery_channels SET id=CAST(x'ff' AS BLOB) WHERE agent=?",
        params![bad[0].to_string()],
    )?;
    for (due, agent) in [(100, good_first), (101, good_second)] {
        conn.execute(
            "UPDATE delivery_channels SET next_probe_at=? WHERE agent=?",
            params![due, agent.to_string()],
        )?;
    }
    let probes = store.claim_channel_probes(Timestamp(200), None, 2).await?;
    let claimed: Vec<_> = probes.iter().map(|probe| probe.agent.id).collect();
    assert_eq!(claimed, vec![good_first, good_second]);
    store.close().await?;
    Ok(())
}

/// A sound channel at the end of a page and one at the start of the next page
/// are both claimed, behind damaged channels that were read before them: the
/// next page starts after the skipped channels, not after every channel read.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_claim_pages_on_after_a_claim_at_the_end_of_a_page() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-probe-boundary.db");
    let store = SqliteStore::open(&path)?;
    let mut bad = Vec::new();
    for number in 0..31_u8 {
        bad.push(queued_agent(&store, &format!("probe-edge-bad-{number}"), 100 + number).await?);
    }
    let good_first = queued_agent(&store, "probe-edge-good-first", 150).await?;
    let good_second = queued_agent(&store, "probe-edge-good-second", 151).await?;
    let conn = Connection::open(&path)?;
    conn.execute("UPDATE delivery_channels SET state='degraded'", [])?;
    for (due, agent) in bad.iter().enumerate() {
        conn.execute(
            "UPDATE delivery_channels SET next_probe_at=? WHERE agent=?",
            params![i64::try_from(due)? + 1, agent.to_string()],
        )?;
        conn.execute(
            "UPDATE delivery_channels SET data=(SELECT data FROM delivery_channels WHERE agent=?) WHERE agent=?",
            params![good_first.to_string(), agent.to_string()],
        )?;
    }
    // 31 damaged channels, then the first sound one is the 32nd row of the
    // first page and the second sound one the first row of the next page.
    for (due, agent) in [(32, good_first), (33, good_second)] {
        conn.execute(
            "UPDATE delivery_channels SET next_probe_at=? WHERE agent=?",
            params![due, agent.to_string()],
        )?;
    }
    let probes = store.claim_channel_probes(Timestamp(200), None, 2).await?;
    let claimed: Vec<_> = probes.iter().map(|probe| probe.agent.id).collect();
    assert_eq!(claimed, vec![good_first, good_second]);
    store.close().await?;
    Ok(())
}

/// A scheduled claim at the last timestamp, where a claimed channel stays due,
/// returns each channel once, also over more than one page.
#[tokio::test(flavor = "multi_thread")]
async fn a_probe_claim_at_the_last_timestamp_returns_each_channel_once() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-probe-last-time.db");
    let store = SqliteStore::open(&path)?;
    let mut agents = Vec::new();
    for number in 0..34_u8 {
        agents.push(queued_agent(&store, &format!("probe-late-{number}"), 100 + number).await?);
    }
    let conn = Connection::open(&path)?;
    conn.execute("UPDATE delivery_channels SET state='degraded'", [])?;
    for (due, agent) in agents.iter().enumerate() {
        conn.execute(
            "UPDATE delivery_channels SET next_probe_at=? WHERE agent=?",
            params![i64::try_from(due)? + 1, agent.to_string()],
        )?;
    }
    let probes = store
        .claim_channel_probes(Timestamp(i64::MAX), None, 40)
        .await?;
    let claimed: Vec<_> = probes.iter().map(|probe| probe.agent.id).collect();
    assert_eq!(claimed, agents);
    store.close().await?;
    Ok(())
}

/// A claimed batch that went back to retrying, due from time 10.
async fn retrying_row(
    store: &SqliteStore,
    name: &str,
    digest: u8,
) -> Result<DeliveryRow, Box<dyn std::error::Error>> {
    use board_store::DeliveryOutcome;

    let row = delivery_row(store, name, digest, 3).await?;
    store
        .finish_delivery(
            &row.claimed,
            DeliveryOutcome::Retry {
                next_at: Timestamp(10),
            },
            Timestamp(6),
        )
        .await?;
    Ok(row)
}

/// Rewrites a retrying batch into a Fleet summary comment batch so retry-path
/// message reads run on its claim.
fn fleet_comment_batch(
    conn: &Connection,
    row: &DeliveryRow,
) -> TestResult<board_store::DeliveryBatch> {
    let mut batch = row.claimed.clone();
    batch.channel.registration = board_core::DeliveryChannelRegistration::Fleet {
        session: "ses_test".into(),
        fleet_home: None,
        wake: vec![board_core::FleetSessionState::Idle],
        content: board_core::DeliveryContent::Summary,
        format_json: false,
        quiet_secs: 0,
        escalate_to: None,
    };
    batch.payload.messages[0].topic = Some(board_core::Topic::Comment);
    batch.payload.summary = Some(board_core::DeliverySummary {
        preamble: "frame".into(),
        subject: None,
        body_excerpt: "old".into(),
    });
    conn.execute(
        "UPDATE deliveries SET batch_data=? WHERE batch_key=? AND batch_data IS NOT NULL",
        params![serde_json::to_string(&batch)?, row.batch],
    )?;
    Ok(batch)
}

/// A claim that finds a damaged head channel skips it for this call and goes
/// on in `seq` order: the other channels claim in the same call, the damaged
/// rows stay as they were, and a call with nothing else due is not an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_skips_a_damaged_head_channel_and_keeps_the_order_of_the_others() -> TestResult {
    use board_store::ChannelExclusion;
    type BadRow = (String, String, i64, String, String, String);

    let dir = tempfile::tempdir()?;
    for (index, name) in [
        "undecodable",
        "missing",
        "another attempt",
        "another recipient",
        "another channel",
        "another key",
        "a text attempt",
        "negative failing_ms",
        "a text failing_ms",
        "retrying without batch key",
        "pending with batch key",
        "fleet comment excerpt message decode",
        "hosted scope summary message decode",
        "hosted scope item decode",
        "hosted scope wait event json",
        "hosted scope status event decode",
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("claim-skip-{index}.db"));
        let store = SqliteStore::open(&path)?;
        let bad = retrying_row(&store, "claim-bad", 81).await?;
        let first = retrying_row(&store, "claim-good-a", 82).await?;
        let second = retrying_row(&store, "claim-good-b", 83).await?;
        let conn = Connection::open(&path)?;
        if name == "fleet comment excerpt message decode" {
            let batch = fleet_comment_batch(&conn, &bad)?;
            conn.execute(
                "UPDATE messages SET data='{not json' WHERE id=?",
                params![batch.payload.messages[0].id.to_string()],
            )?;
        } else if name == "hosted scope summary message decode" {
            store.set_admin_grants_only(true);
            conn.execute(
                "UPDATE deliveries SET batch_data=json_set(batch_data,'$.channel.content','summary') WHERE batch_key=? AND batch_data IS NOT NULL",
                params![bad.batch],
            )?;
            conn.execute(
                "UPDATE messages SET data=CAST(x'ff' AS BLOB) WHERE id=?",
                params![bad.claimed.payload.messages[0].id.to_string()],
            )?;
        } else if matches!(
            name,
            "hosted scope item decode"
                | "hosted scope wait event json"
                | "hosted scope status event decode"
        ) {
            let admin = WriteCtx {
                actor: test_actor(&store).await?,
                now: Timestamp(11),
                idempotency: None,
                surface: None,
                client_session: None,
            };
            let board = scoped_fixture_board(&store, &admin, "scope").await?;
            let item = store
                .create_item(&admin, marker_new_item(board, "Scope target")?, None)
                .await?;
            store.set_admin_grants_only(true);
            let mut batch = bad.claimed.clone();
            batch.payload.messages[0].reference = Some(board_core::MessageRef {
                board: Some(board),
                item: Some(item.value.item.id),
                seq: Some(item.cursor.seq),
                ..board_core::MessageRef::default()
            });
            if name == "hosted scope item decode" {
                conn.execute(
                    "UPDATE items SET number='x' WHERE id=?",
                    params![item.value.item.id.to_string()],
                )?;
            } else {
                let (topic, kind, data) = if name == "hosted scope status event decode" {
                    (board_core::Topic::Status, "item_moved", "{}")
                } else {
                    (board_core::Topic::WaitingOn, "item_updated", "{not json")
                };
                batch.payload.messages[0].topic = Some(topic);
                conn.execute(
                    "INSERT INTO board_members(board_id,agent_id,joined_at) VALUES(?,?,12)",
                    params![board.to_string(), bad.agent.to_string()],
                )?;
                conn.execute(
                    "UPDATE events SET kind=?,data=? WHERE seq=?",
                    params![kind, data, i64::try_from(item.cursor.seq.0)?],
                )?;
            }
            conn.execute(
                "UPDATE deliveries SET batch_data=? WHERE batch_key=? AND batch_data IS NOT NULL",
                params![serde_json::to_string(&batch)?, bad.batch],
            )?;
        } else {
            let damage = match name {
                "undecodable" => "batch_data='{not json'".to_owned(),
                "missing" => "batch_data=NULL".to_owned(),
                "another attempt" => "batch_data=json_set(batch_data,'$.attempt',9)".to_owned(),
                "another recipient" => format!(
                    "batch_data=json_set(batch_data,'$.payload.agent.id','{}')",
                    first.agent
                ),
                "another channel" => format!(
                    "batch_data=json_set(batch_data,'$.channel.id','{}')",
                    first.claimed.channel.id
                ),
                "a text attempt" => "attempt='x'".to_owned(),
                "negative failing_ms" => "failing_ms=-1".to_owned(),
                "a text failing_ms" => "failing_ms='x'".to_owned(),
                "retrying without batch key" => "batch_key=NULL,batch_data=NULL".to_owned(),
                "pending with batch key" => "state='pending'".to_owned(),
                _ => "batch_data=json_set(batch_data,'$.key','batch_elsewhere')".to_owned(),
            };
            conn.execute(
                &format!("UPDATE deliveries SET {damage} WHERE batch_key=?"),
                params![bad.batch],
            )?;
        }
        let rows_of_bad = |conn: &Connection| -> Result<Vec<BadRow>, rusqlite::Error> {
            conn.prepare(
                    "SELECT state,quote(attempt),next_at,quote(batch_data),quote(failing_ms),quote(batch_key) FROM deliveries WHERE channel_id=?",
                )?
                .query_map(params![bad.claimed.channel.id], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect()
        };
        let before = rows_of_bad(&conn)?;
        for (turn, expected) in [first.agent, second.agent].into_iter().enumerate() {
            let claimed = store
                .claim_delivery(Timestamp(20), &ChannelExclusion::new())
                .await
                .map_err(|error| format!("{name}, claim {turn}: {error}"))?
                .ok_or_else(|| format!("{name}, claim {turn}: nothing was claimed"))?;
            assert_eq!(claimed.agent.id, expected, "{name}, claim {turn}");
            assert_eq!(claimed.attempt, 2, "{name}, claim {turn}");
        }
        assert!(
            store
                .claim_delivery(Timestamp(20), &ChannelExclusion::new())
                .await
                .map_err(|error| format!("{name}, last claim: {error}"))?
                .is_none(),
            "{name}: only the damaged channel is left"
        );
        assert_eq!(rows_of_bad(&conn)?, before, "{name}: the damaged rows");
        store.close().await?;
    }
    Ok(())
}

/// Claims that run at once while invalid heads are due (unreadable batch
/// data, negative or text `failing_ms`, and a keyless retrying head): each
/// healthy batch is claimed by exactly one call, and the invalid rows stay as
/// they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claims_at_once_skip_a_damaged_head_and_claim_each_healthy_batch_once() -> TestResult {
    use board_store::ChannelExclusion;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("claim-skip-concurrent.db");
    let store = std::sync::Arc::new(SqliteStore::open(&path)?);
    let bad_json = retrying_row(&store, "claim-bad-json", 91).await?;
    let bad_failing = retrying_row(&store, "claim-bad-failing", 95).await?;
    let bad_keyless = retrying_row(&store, "claim-bad-keyless", 96).await?;
    let mut healthy = Vec::new();
    for (name, digest) in [("claim-ok-a", 92), ("claim-ok-b", 93), ("claim-ok-c", 94)] {
        healthy.push(retrying_row(&store, name, digest).await?.agent);
    }
    let bad_fresh = queued_agent(&store, "claim-bad-fresh", 97).await?;
    let conn = Connection::open(&path)?;
    for (sql, key) in [
        (
            "UPDATE deliveries SET batch_data='{not json' WHERE batch_key=?",
            &bad_json.batch,
        ),
        (
            "UPDATE deliveries SET failing_ms=-1 WHERE batch_key=?",
            &bad_failing.batch,
        ),
        (
            "UPDATE deliveries SET batch_key=NULL,batch_data=NULL WHERE batch_key=?",
            &bad_keyless.batch,
        ),
    ] {
        conn.execute(sql, params![key])?;
    }
    let bad_fresh_channel: String = conn.query_row(
        "SELECT id FROM delivery_channels WHERE agent=?",
        params![bad_fresh.to_string()],
        |row| row.get(0),
    )?;
    let fresh_state: (String, Option<String>) = conn.query_row(
        "SELECT state,batch_key FROM deliveries WHERE channel_id=?",
        params![bad_fresh_channel],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(fresh_state, ("pending".to_owned(), None));
    conn.execute(
        "UPDATE deliveries SET failing_ms='x' WHERE channel_id=?",
        params![bad_fresh_channel],
    )?;
    let rows = |conn: &Connection| -> Result<Vec<String>, rusqlite::Error> {
        conn.prepare(
            "SELECT channel_id||':'||state||':'||quote(attempt)||':'||next_at||':'||quote(batch_data)||':'||quote(failing_ms)||':'||quote(batch_key) FROM deliveries WHERE channel_id IN (?1,?2,?3,?4) ORDER BY seq",
        )?
        .query_map(
            params![
                bad_json.claimed.channel.id,
                bad_failing.claimed.channel.id,
                bad_keyless.claimed.channel.id,
                bad_fresh_channel
            ],
            |row| row.get(0),
        )?
        .collect()
    };
    let before = rows(&conn)?;
    assert_eq!(before.len(), 4);
    let calls: Vec<_> = (0..5)
        .map(|_| {
            let store = std::sync::Arc::clone(&store);
            tokio::spawn(async move {
                store
                    .claim_delivery(Timestamp(20), &ChannelExclusion::new())
                    .await
            })
        })
        .collect();
    let mut claimed = Vec::new();
    for call in calls {
        if let Some(batch) = call.await?? {
            claimed.push(batch.agent.id);
        }
    }
    claimed.sort();
    healthy.sort();
    assert_eq!(claimed, healthy, "each healthy batch is claimed once");
    assert_eq!(rows(&conn)?, before, "the damaged rows");
    Ok(())
}

/// Two retrying batches of two channels that carry one batch key: each claim
/// serves the record of its own channel and moves only its own rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_serves_each_channel_its_own_record_when_two_channels_share_a_key() -> TestResult {
    use board_store::{ChannelExclusion, DeliveryOutcome};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("claim-shared-key.db");
    let store = SqliteStore::open(&path)?;
    let (first, second) = two_claimed_with_one_key(&store, &path).await?;
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET batch_data=json_set(batch_data,'$.key',?) WHERE batch_data IS NOT NULL",
        params![first.batch],
    )?;
    for row in [&first, &second] {
        store
            .finish_delivery(
                &row.claimed,
                DeliveryOutcome::Retry {
                    next_at: Timestamp(10),
                },
                Timestamp(6),
            )
            .await?;
    }
    // The failing time of each batch counts from its own claim (3 and 4).
    for (turn, (expected, failing_ms)) in [(&first, 3), (&second, 2)].into_iter().enumerate() {
        let claimed = store
            .claim_delivery(Timestamp(20), &ChannelExclusion::new())
            .await?
            .ok_or_else(|| format!("claim {turn}: nothing was claimed"))?;
        assert_eq!(
            claimed.channel.id, expected.claimed.channel.id,
            "claim {turn}"
        );
        assert_eq!(claimed.attempt, 2, "claim {turn}");
        assert_eq!(claimed.failing_ms, failing_ms, "claim {turn}");
    }
    // Each channel keeps its own record, written by its own claim.
    let conn = Connection::open(&path)?;
    for row in [&first, &second] {
        let (channel, attempt): (String, i64) = conn.query_row(
            "SELECT json_extract(batch_data,'$.channel.id'),json_extract(batch_data,'$.attempt') FROM deliveries WHERE channel_id=? AND batch_data IS NOT NULL",
            params![row.claimed.channel.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((channel, attempt), (row.claimed.channel.id.clone(), 2));
        let stored = store
            .delivery_batch(&row.claimed.channel.id, &first.batch)
            .await?
            .ok_or("each channel reads its own batch record")?;
        assert_eq!(stored.channel.id, row.claimed.channel.id);
        assert_eq!(stored.agent.id, row.agent);
        let states: Vec<(String, i64)> = conn
            .prepare("SELECT state,attempt FROM deliveries WHERE channel_id=?")?
            .query_map(params![row.claimed.channel.id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<_, _>>()?;
        assert_eq!(states, vec![("in_flight".to_owned(), 2)]);
    }
    store.close().await?;
    Ok(())
}

/// A fresh head (no batch yet) whose channel record or agent record cannot be
/// read is skipped, and the next channel claims in the same call.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_skips_a_fresh_head_whose_channel_or_agent_record_is_damaged() -> TestResult {
    use board_store::ChannelExclusion;

    let dir = tempfile::tempdir()?;
    for (index, (name, damage)) in [
        (
            "channel record",
            "UPDATE delivery_channels SET data='{not json' WHERE agent=?",
        ),
        (
            "agent record",
            "UPDATE agents SET data='{not json' WHERE id=?",
        ),
        (
            "channel record of another channel",
            "UPDATE delivery_channels SET data=(SELECT c.data FROM delivery_channels c JOIN agents a ON a.id=c.agent WHERE a.name='claim-good') WHERE agent=?",
        ),
        (
            "agent record of another agent",
            "UPDATE agents SET data=(SELECT data FROM agents WHERE name='claim-good') WHERE id=?",
        ),
        (
            "negative failing_ms",
            "UPDATE deliveries SET failing_ms=-1 WHERE channel_id IN (SELECT id FROM delivery_channels WHERE agent=?)",
        ),
        (
            "text failing_ms",
            "UPDATE deliveries SET failing_ms='x' WHERE channel_id IN (SELECT id FROM delivery_channels WHERE agent=?)",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("claim-fresh-{index}.db"));
        let store = SqliteStore::open(&path)?;
        let bad = queued_agent(&store, "claim-bad", 81).await?;
        let good = queued_agent(&store, "claim-good", 82).await?;
        let conn = Connection::open(&path)?;
        conn.execute(damage, params![bad.to_string()])?;
        let claimed = store
            .claim_delivery(Timestamp(20), &ChannelExclusion::new())
            .await
            .map_err(|error| format!("{name}: {error}"))?
            .ok_or_else(|| format!("{name}: nothing was claimed"))?;
        assert_eq!(claimed.agent.id, good, "{name}");
        let states: Vec<(String, Option<String>)> = conn
            .prepare("SELECT d.state,d.batch_key FROM deliveries d JOIN delivery_channels c ON c.id=d.channel_id WHERE c.agent=?")?
            .query_map(params![bad.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        assert_eq!(states, vec![("pending".to_owned(), None)], "{name}");
        store.close().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_claim_skips_a_channel_with_an_unreadable_status_event() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("status-delivery.db");
    let store = SqliteStore::open(&path)?;
    board_store::conformance::status_delivery_skips_unreadable_source(&store, |seq| {
        let conn = Connection::open(&path)
            .map_err(|_| StoreError::Internal("open SQLite fixture".into()))?;
        let seq = i64::try_from(seq.0)
            .map_err(|_| StoreError::Internal("status event sequence out of range".into()))?;
        let rows = conn
            .execute("UPDATE events SET data='{' WHERE seq=?", [seq])
            .map_err(|_| StoreError::Internal("set status event data".into()))?;
        assert_eq!(rows, 1);
        Ok(())
    })
    .await?;
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_wait_event_does_not_block_delivery_claims() -> TestResult {
    for (data, serde_valid) in [(r#"{"item":"\ud800"}"#, false), (r#"{"item":[]}"#, true)] {
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(data).is_ok(),
            serde_valid
        );
        claim_after_malformed_wait_event(data).await?;
    }
    Ok(())
}

async fn claim_after_malformed_wait_event(data: &str) -> TestResult {
    use board_core::{EventBody, SetWaiting, Topic, WaitingQuestion};
    use board_store::{ChannelExclusion, DeliveryOutcome};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("wait-delivery.db");
    let store = SqliteStore::open(&path)?;
    let asker = WriteCtx {
        actor: named_actor(&store, "wait-asker", 81).await?,
        now: Timestamp(2),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let answerer = queued_agent_with(&store, "wait-answerer", 82, 0).await?;
    let board = store
        .create_board(
            &asker,
            NewBoard {
                slug: BoardSlug::parse("wait-delivery")?,
                name: "Wait delivery".to_owned(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(&asker, marker_new_item(board.id, "Confirm the plan")?, None)
        .await?
        .value
        .item;
    let waiting = store
        .set_waiting(
            &asker,
            item.id,
            SetWaiting {
                agent: answerer,
                question: WaitingQuestion::parse("Can we ship?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let event = waiting
        .events
        .iter()
        .find(|event| matches!(event.body, EventBody::ItemUpdated { .. }))
        .ok_or("wait event missing")?;
    let healthy = queued_agent(&store, "healthy-channel", 83).await?;
    let conn = Connection::open(&path)?;
    assert!(conn.query_row("SELECT json_valid(?)", [data], |row| row.get::<_, bool>(0))?);
    assert_eq!(
        conn.execute(
            "UPDATE events SET data=? WHERE seq=?",
            params![data, i64::try_from(event.seq.0)?],
        )?,
        1
    );

    let excluded = ChannelExclusion::new();
    let first = store
        .claim_delivery(Timestamp(10), &excluded)
        .await
        .map_err(|_| "malformed wait event aborted the claim")?
        .ok_or("wait delivery missing")?;
    assert_eq!(first.agent.id, answerer);
    let notice = first
        .payload
        .messages
        .iter()
        .find(|message| message.topic == Some(Topic::WaitingOn))
        .ok_or("wait notice missing")?;
    assert_eq!(notice.wait_target, None);
    assert_eq!(notice.item_title.as_deref(), Some("Confirm the plan"));
    store
        .finish_delivery(&first, DeliveryOutcome::Delivered, Timestamp(11))
        .await?;
    let second = store
        .claim_delivery(Timestamp(12), &excluded)
        .await?
        .ok_or("healthy delivery missing")?;
    assert_eq!(second.agent.id, healthy);
    store.close().await?;
    Ok(())
}

/// A failure of the store is not a damaged record: the claim fails, and no
/// channel is skipped for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_claim_fails_when_a_write_of_the_store_fails() -> TestResult {
    use board_store::ChannelExclusion;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("claim-store-failure.db");
    let store = SqliteStore::open(&path)?;
    let bad = retrying_row(&store, "claim-bad", 81).await?;
    let _good = retrying_row(&store, "claim-good", 82).await?;
    let conn = Connection::open(&path)?;
    conn.execute_batch(&format!(
        "CREATE TRIGGER fail_freeze BEFORE UPDATE ON deliveries WHEN NEW.batch_key='{}' AND NEW.state='in_flight' BEGIN SELECT RAISE(ABORT,'failed'); END",
        bad.batch
    ))?;
    assert!(
        store
            .claim_delivery(Timestamp(20), &ChannelExclusion::new())
            .await
            .is_err(),
        "a failing write fails the claim"
    );
    store.close().await?;

    // A real SQLite failure on a retry-path read is also a store failure, not
    // a per-channel record skip.
    let read_path = dir.path().join("claim-store-read-failure.db");
    let store = SqliteStore::open(&read_path)?;
    let bad = retrying_row(&store, "claim-bad-read", 83).await?;
    let _good = retrying_row(&store, "claim-good-read", 84).await?;
    let conn = Connection::open(&read_path)?;
    fleet_comment_batch(&conn, &bad)?;
    conn.execute_batch("PRAGMA foreign_keys=OFF; ALTER TABLE messages RENAME TO messages_gone;")?;
    assert!(
        store
            .claim_delivery(Timestamp(20), &ChannelExclusion::new())
            .await
            .is_err(),
        "a failing retry-path read fails the claim"
    );
    store.close().await?;
    Ok(())
}

/// A finish whose agent record names another agent is an error and writes
/// nothing: the other agent's record and the batch stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_finish_with_an_agent_record_of_another_agent_writes_nothing() -> TestResult {
    use board_store::DeliveryOutcome;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-agent-record.db");
    let store = SqliteStore::open(&path)?;
    let damaged = delivery_row(&store, "row-damaged", 61, 3).await?;
    let sound = delivery_row(&store, "row-sound", 62, 4).await?;
    let conn = Connection::open(&path)?;
    let before: String = conn.query_row(
        "SELECT data FROM agents WHERE id=?",
        params![sound.agent.to_string()],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE agents SET data=replace(data,?,?) WHERE id=?",
        params![
            damaged.agent.to_string(),
            sound.agent.to_string(),
            damaged.agent.to_string()
        ],
    )?;
    let finished = store
        .finish_delivery(&damaged.claimed, DeliveryOutcome::Delivered, Timestamp(10))
        .await;
    assert!(finished.is_err());
    let after: String = conn.query_row(
        "SELECT data FROM agents WHERE id=?",
        params![sound.agent.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(after, before);
    assert_eq!(delivery_state(&path, &damaged.batch)?, "in_flight");
    store.close().await?;
    Ok(())
}

/// A finish whose channel record names another channel is an error and writes
/// nothing: the other channel's record and the batch stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_finish_with_a_channel_record_of_another_channel_writes_nothing() -> TestResult {
    use board_store::DeliveryOutcome;

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-channel-record.db");
    let store = SqliteStore::open(&path)?;
    let damaged = delivery_row(&store, "row-damaged", 61, 3).await?;
    let sound = delivery_row(&store, "row-sound", 62, 4).await?;
    let conn = Connection::open(&path)?;
    let before: String = conn.query_row(
        "SELECT data FROM delivery_channels WHERE agent=?",
        params![sound.agent.to_string()],
        |row| row.get(0),
    )?;
    conn.execute(
        "UPDATE delivery_channels SET data=? WHERE agent=?",
        params![before, damaged.agent.to_string()],
    )?;
    let finished = store
        .finish_delivery(&damaged.claimed, DeliveryOutcome::Delivered, Timestamp(10))
        .await;
    assert!(finished.is_err());
    let after: String = conn.query_row(
        "SELECT data FROM delivery_channels WHERE agent=?",
        params![sound.agent.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(after, before);
    assert_eq!(delivery_state(&path, &damaged.batch)?, "in_flight");
    store.close().await?;
    Ok(())
}

/// A batch record that names the key of another batch than its own row's is
/// skipped, and the other batch is not touched by it.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_that_names_another_batch_is_skipped() -> TestResult {
    pass_over_damage("batch-other-key", |conn, damaged, sound| {
        let data: String = conn.query_row(
            "SELECT batch_data FROM deliveries WHERE batch_key=? AND batch_data IS NOT NULL",
            params![damaged.batch],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE deliveries SET batch_data=? WHERE batch_key=? AND batch_data IS NOT NULL",
            params![data.replace(&damaged.batch, &sound.batch), damaged.batch],
        )?;
        Ok(())
    })
    .await
}

/// A batch record that names the channel of another batch than its own row's
/// is skipped.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_record_of_another_channel_is_skipped() -> TestResult {
    pass_over_damage("batch-other-channel", |conn, damaged, sound| {
        let own: String = conn.query_row(
            "SELECT channel_id FROM deliveries WHERE batch_key=? LIMIT 1",
            params![damaged.batch],
            |row| row.get(0),
        )?;
        let other: String = conn.query_row(
            "SELECT channel_id FROM deliveries WHERE batch_key=? LIMIT 1",
            params![sound.batch],
            |row| row.get(0),
        )?;
        let data: String = conn.query_row(
            "SELECT batch_data FROM deliveries WHERE batch_key=? AND batch_data IS NOT NULL",
            params![damaged.batch],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE deliveries SET batch_data=? WHERE batch_key=? AND batch_data IS NOT NULL",
            params![data.replace(&own, &other), damaged.batch],
        )?;
        Ok(())
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn presence_is_stripped_from_store_events_and_idempotency_results() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("presence-projection.db");
    let store = SqliteStore::open(&path)?;
    let mut actor = test_actor(&store).await?;
    if let ActorRef::Agent { agent, .. } = &mut actor {
        agent.presence = Some(board_core::Presence {
            state: board_core::PresenceState::Active,
            last_seen_at: Some(Timestamp(60_000)),
        });
    }
    let actor_ref = actor.as_agent().ok_or("agent actor missing")?;
    let agent_id_text = actor_ref.id.to_string();
    let agent_name = actor_ref.name.as_str().to_owned();
    let fields = board_core::ItemFields::from([
        (
            board_core::FieldKey::parse("id")?,
            board_core::FieldValue::parse(&agent_id_text)?,
        ),
        (
            board_core::FieldKey::parse("name")?,
            board_core::FieldValue::parse(&agent_name)?,
        ),
        (
            board_core::FieldKey::parse("presence")?,
            board_core::FieldValue::parse("keep as user data")?,
        ),
    ]);
    let written = store
        .create_board(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp(60_000),
                idempotency: Some(board_store::Idempotency {
                    key: board_core::IdempotencyKey::parse("presence-projection")?,
                    method: "create_board".into(),
                    fingerprint: board_core::Fingerprint::from_bytes([21; 32]),
                }),
                surface: None,
                client_session: None,
            },
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("presence-projection")?,
                name: "Presence projection".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?;
    let item = store
        .create_item(
            &WriteCtx {
                actor,
                now: Timestamp(60_000),
                idempotency: Some(board_store::Idempotency {
                    key: board_core::IdempotencyKey::parse("presence-fields")?,
                    method: "create_item".into(),
                    fingerprint: board_core::Fingerprint::from_bytes([22; 32]),
                }),
                surface: None,
                client_session: None,
            },
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: written.value.board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Fields with agent-shaped keys")?,
                description: Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: fields.clone(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?;
    assert_eq!(item.value.item.fields, fields);

    let result_json = serde_json::to_string(&written.value)?;
    assert!(result_json.contains("created_by"));
    assert!(!result_json.contains("\"presence\""));
    let event_json = written
        .events
        .iter()
        .map(|event| serde_json::to_string(event.as_ref()))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    assert!(event_json.contains("created_by"));
    assert!(!event_json.contains("\"presence\""));

    let connection = Connection::open(&path)?;
    let stored: String = connection.query_row(
        "SELECT result FROM idempotency WHERE key='presence-projection'",
        [],
        |row| row.get(0),
    )?;
    let event_data: String = connection.query_row(
        "SELECT data FROM events WHERE kind='board_created' ORDER BY seq DESC LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let board_data: String = connection.query_row(
        "SELECT data FROM boards WHERE slug='presence-projection'",
        [],
        |row| row.get(0),
    )?;
    let item_event_data: String = connection.query_row(
        "SELECT data FROM events WHERE kind='item_created' ORDER BY seq DESC LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let item_result_data: String = connection.query_row(
        "SELECT result FROM idempotency WHERE key='presence-fields'",
        [],
        |row| row.get(0),
    )?;
    for projection in [&stored, &event_data, &board_data] {
        assert!(projection.contains("created_by"));
        assert!(!projection.contains("\"presence\""));
    }
    let item_event: serde_json::Value = serde_json::from_str(&item_event_data)?;
    let item_result: serde_json::Value = serde_json::from_str(&item_result_data)?;
    let expected_fields = serde_json::json!({
        "id": agent_id_text,
        "name": agent_name,
        "presence": "keep as user data"
    });
    assert_eq!(item_event["item"]["fields"], expected_fields);
    assert_eq!(item_result["item"]["fields"], expected_fields);
    Ok(())
}

/// The newest-first comment and history pages are index range scans in
/// descending order, with no sort and no table scan (no extra index).
#[test]
fn newest_first_queries_use_the_item_indexes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("plan.db");
    let store = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    // The statements come from the builders that the production reads call:
    // every first page and continuation, and the history with a time `since`.
    let mut queries = Vec::new();
    for continuation in [false, true] {
        queries.push((
            test_support::comments_newest_first_sql(continuation),
            "comments_item",
        ));
        for since_at in [false, true] {
            queries.push((
                test_support::history_sql(true, continuation, since_at),
                "events_item",
            ));
        }
    }
    assert_eq!(queries.len(), 6);
    for (sql, index) in queries {
        let mut stmt = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan: Vec<String> = stmt
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(
                    rusqlite::types::Null,
                    stmt.parameter_count(),
                )),
                |row| row.get::<_, String>(3),
            )?
            .collect::<Result<_, _>>()?;
        let plan = plan.join(" | ");
        assert!(
            plan.contains(&format!("USING INDEX {index}")),
            "{sql}\n  -> {plan}"
        );
        assert!(!plan.contains("SCAN"), "{sql}\n  -> {plan}");
        assert!(!plan.contains("USE TEMP B-TREE"), "{sql}\n  -> {plan}");
    }
    drop(store);
    Ok(())
}

/// Every per-column query the writer and readers run is an index range
/// scan, never a full-table scan (ARCHITECTURE §10).
#[test]
fn column_queries_use_the_column_index() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("plan.db");
    let store = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    let queries = [
        "SELECT card FROM items WHERE status_id=?1 AND id<>?2 ORDER BY rank,id LIMIT 1",
        "SELECT card FROM items WHERE status_id=?1 AND id<>?2 AND (rank,id)<(?3,?4) ORDER BY rank DESC,id DESC LIMIT 1",
        "SELECT data FROM items WHERE status_id=?1 ORDER BY rank,id",
        "SELECT COUNT(*) FROM items WHERE status_id=?1",
        "SELECT card FROM items WHERE board_id=?1 AND status_id=?2 AND (rank,id)>(?3,?4) ORDER BY rank,id LIMIT 10",
        "SELECT card FROM items WHERE board_id=?1 AND status_id=?2 AND kind='task' AND owner IS NULL AND open_deps=0 ORDER BY priority DESC,rank,id LIMIT 1",
        // The unified column's segments: one range each, in rank order.
        "SELECT card FROM items INDEXED BY items_status_priority WHERE status_id=?1 AND priority=?2 AND (rank,id)>(?3,?4) ORDER BY rank,id LIMIT ?5",
    ];
    for sql in queries {
        let mut stmt = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan: Vec<String> = stmt
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(
                    rusqlite::types::Null,
                    stmt.parameter_count(),
                )),
                |row| row.get::<_, String>(3),
            )?
            .collect::<Result<_, _>>()?;
        let plan = plan.join(" | ");
        assert!(!plan.contains("SCAN items"), "{sql}\n  -> {plan}");
        assert!(!plan.contains("USE TEMP B-TREE"), "{sql}\n  -> {plan}");
    }
    // The unified column's statuses: the category's statuses by index; the
    // sort is over those statuses (boards times statuses), never over items.
    let sql = "SELECT b.slug,b.id,s.position,s.id FROM statuses s INDEXED BY statuses_category JOIN boards b ON b.id=s.board_id WHERE s.category=?1 AND s.kind='task' AND s.board_id IN (?2,?3) ORDER BY b.slug COLLATE BINARY,b.id,s.position,s.id";
    let mut stmt = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let plan: Vec<String> = stmt
        .query_map(
            rusqlite::params_from_iter(std::iter::repeat_n(
                rusqlite::types::Null,
                stmt.parameter_count(),
            )),
            |row| row.get::<_, String>(3),
        )?
        .collect::<Result<_, _>>()?;
    let plan = plan.join(" | ");
    assert!(
        plan.contains("USING INDEX statuses_category"),
        "{sql}\n  -> {plan}"
    );
    assert!(
        !plan.contains("SCAN items") && !plan.contains("SCAN b"),
        "{sql}\n  -> {plan}"
    );
    drop(store);
    Ok(())
}

/// The lookup of the latest cleared wait of an item (`get_wait`,
/// `reactivate_wait`) reads a bounded range of the item's events through the
/// `events(item_id, seq)` index: no table scan, no sort, never the whole
/// history of the item or of the board.
#[test]
fn wait_lookup_uses_the_item_event_index() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("wait-plan.db");
    let store = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    let scoped = format!(
        "SELECT wait_id {} ORDER BY ended_seq DESC,wait_id DESC LIMIT 1",
        test_support::BOARD_ENDED_SOURCE
    );
    let cascade = "SELECT wait_id FROM item_waits WHERE item_id=?";
    let mut plans = Vec::new();
    for sql in [
        board_store_sqlite::test_support::WAIT_BOUND_SQL,
        board_store_sqlite::test_support::ENDED_WAIT_SQL,
        test_support::MARK_ENDED_SQL,
        &scoped,
        cascade,
    ] {
        let mut stmt = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan: Vec<String> = stmt
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(
                    rusqlite::types::Null,
                    stmt.parameter_count(),
                )),
                |row| row.get::<_, String>(3),
            )?
            .collect::<Result<_, _>>()?;
        let plan = plan.join(" | ");
        if sql == scoped || sql == cascade {
            plans.push(plan);
            continue;
        }
        if sql == test_support::MARK_ENDED_SQL {
            assert!(plan.contains("item_waits_item_ended (item_id=?)"), "{plan}");
            assert!(!plan.contains("SCAN item_waits"), "{plan}");
            continue;
        }
        assert!(plan.contains("SEARCH events"), "{sql}\n  -> {plan}");
        assert!(plan.contains("item_id=?"), "{sql}\n  -> {plan}");
        assert!(!plan.contains("SCAN events"), "{sql}\n  -> {plan}");
        assert!(!plan.contains("USE TEMP B-TREE"), "{sql}\n  -> {plan}");
    }
    assert!(
        plans[0].contains("item_waits_board_ended (item_id=? AND board_id=?)")
            && !plans[0].contains("TEMP B-TREE")
            && plans[1].contains("item_waits_item (item_id=?)"),
        "{plans:?}"
    );
    drop(store);
    Ok(())
}

#[test]
fn clear_event_answers_is_idempotent() {
    let mut change = serde_json::json!({
        "field": "waiting_on",
        "comment": "cmt_00000000000000000000000001",
        "answers": [{"question_id": "q1", "selected": [], "freeform": "secret"}]
    });
    let map = change.as_object_mut().expect("change object");
    assert!(test_support::clear_event_answers(map));
    assert_eq!(map.get("answers"), Some(&serde_json::json!([])));
    let after_first = map.clone();
    assert!(!test_support::clear_event_answers(map));
    assert_eq!(*map, after_first);

    let mut plain = serde_json::json!({
        "field": "waiting_on",
        "comment": "cmt_00000000000000000000000002"
    });
    let plain_map = plain.as_object_mut().expect("plain change object");
    assert!(!test_support::clear_event_answers(plain_map));
    assert!(plain_map.get("answers").is_none());
}

#[tokio::test]
async fn item_searches_use_their_lookup_indexes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("search-plan.db");
    let store = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    let queries = [
        (
            "field",
            "SELECT i.card FROM item_fields AS f INDEXED BY item_fields_lookup
             CROSS JOIN items AS i ON i.id=f.item
             WHERE f.key=?1 AND f.value=?2 ORDER BY i.board_id,i.number LIMIT ?3",
            "item_fields_lookup",
        ),
        (
            "link",
            "SELECT i.card FROM (
                 SELECT DISTINCT item_id FROM item_links INDEXED BY item_links_target
                 WHERE kind=?1 AND target=?2
             ) AS l CROSS JOIN items AS i ON i.id=l.item_id
             ORDER BY i.board_id,i.number LIMIT ?3",
            "item_links_target",
        ),
        (
            "owner",
            "SELECT i.card FROM items AS i INDEXED BY items_owner_board_number
             WHERE i.owner=?1 ORDER BY i.board_id,i.number LIMIT ?2",
            "items_owner_board_number",
        ),
        (
            "category",
            "SELECT i.card FROM statuses AS s INDEXED BY statuses_category
             CROSS JOIN items AS i INDEXED BY items_column ON i.status_id=s.id
             WHERE s.category=?1 ORDER BY i.board_id,i.number LIMIT ?2",
            "statuses_category",
        ),
    ];
    for (name, sql, index) in queries {
        let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan = statement
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(
                    rusqlite::types::Value::Null,
                    statement.parameter_count(),
                )),
                |row| row.get::<_, String>(3),
            )?
            .collect::<Result<Vec<_>, _>>()?
            .join(" | ");
        assert!(
            plan.contains(index),
            "{name} search did not use {index}: {plan}"
        );
        assert!(
            !plan.contains("SCAN items"),
            "{name} search scans items: {plan}"
        );
        assert!(
            !plan.contains("SCAN i"),
            "{name} search scans items: {plan}"
        );
    }
    // A title alone reads items in (board, number) order (bounded per request
    // by TITLE_SCAN_BUDGET) from the unique index, never through a sort, and
    // every pass resumes with a range of that index, so a later page never
    // re-reads the rows before its token.
    let card = "SELECT i.card,(SELECT category FROM statuses WHERE id=i.status_id),i.board_id,i.number,i.title";
    for (name, sql, index) in [
        (
            "title by rank",
            format!(
                "{card} FROM items i WHERE 1=1 AND (i.board_id,i.number)>(?1,?2) ORDER BY i.board_id,i.number LIMIT ?3"
            ),
            "USING INDEX sqlite_autoindex_items_2",
        ),
        (
            "title, preferred board",
            format!(
                "{card} FROM items i WHERE 1=1 AND i.board_id=?1 ORDER BY i.board_id,i.number LIMIT ?2"
            ),
            "USING INDEX sqlite_autoindex_items_2 (board_id=?)",
        ),
        (
            "title, preferred board resumed",
            format!(
                "{card} FROM items i WHERE 1=1 AND i.board_id=?1 AND i.number>?2 ORDER BY i.board_id,i.number LIMIT ?3"
            ),
            "USING INDEX sqlite_autoindex_items_2 (board_id=? AND number>?)",
        ),
        (
            "title, boards before the preferred one",
            format!(
                "{card} FROM items i WHERE 1=1 AND i.board_id<?1 ORDER BY i.board_id,i.number LIMIT ?2"
            ),
            "USING INDEX sqlite_autoindex_items_2 (board_id<?)",
        ),
        (
            "title, boards before the preferred one resumed",
            format!(
                "{card} FROM items i WHERE 1=1 AND (i.board_id,i.number)>(?1,?2) AND i.board_id<?3 ORDER BY i.board_id,i.number LIMIT ?4"
            ),
            "USING INDEX sqlite_autoindex_items_2 ((board_id,number)>(?,?) AND board_id<?)",
        ),
        (
            "title, boards after the preferred one",
            format!(
                "{card} FROM items i WHERE 1=1 AND i.board_id>?1 ORDER BY i.board_id,i.number LIMIT ?2"
            ),
            "USING INDEX sqlite_autoindex_items_2 (board_id>?)",
        ),
    ] {
        let mut statement = connection.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let plan = statement
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(
                    rusqlite::types::Value::Null,
                    statement.parameter_count(),
                )),
                |row| row.get::<_, String>(3),
            )?
            .collect::<Result<Vec<_>, _>>()?
            .join(" | ");
        assert!(
            plan.contains(index),
            "{name} search did not use {index}: {plan}"
        );
        assert!(!plan.contains("TEMP B-TREE"), "{name} search sorts: {plan}");
    }
    let reader = fixture_actor(&store, "title-reader", 22, 10).await?;
    let member = reader.id().ok_or("missing reader")?;
    let admin = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = scoped_fixture_board(&store, &admin, "title-visible").await?;
    scoped_fixture_board(&store, &admin, "title-private").await?;
    let waiting = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
        waiting_on: Some(member),
        ..Default::default()
    });
    for after in [None, Some((board, 1))] {
        let plan = test_support::find_rank_plan(&connection, &waiting, None, after)?;
        let range = if after.is_some() {
            "(agent_id=? AND (board_id,item_number)>(?,?))"
        } else {
            "(agent_id=?)"
        };
        assert!(
            plan.iter().any(|step| step.starts_with("SEARCH w ")
                && step.contains("item_waits_active_agent_rank")
                && step.contains(range)),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }
    for granted in [false, true] {
        if granted {
            store
                .add_member(&admin, board, board_core::AgentLookup::Id(member), None)
                .await?;
        }
        let plan = test_support::hosted_title_plan(&connection, member)?;
        assert!(plan[0].contains("board_members_agent"), "{plan:?}");
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH i ") && step.contains("(board_id=?)")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("SCAN i ")),
            "{plan:?}"
        );
    }
    let mut task = task_input(board, "Fresh wait")?;
    task.owner = admin.actor.id();
    task.pull_requests
        .push(board_core::PullRequestRef::parse("wait/repo#1")?);
    let item = store.create_item(&admin, task, None).await?.value.item;
    store
        .set_waiting(
            &admin,
            item.id,
            board_core::SetWaiting {
                agent: member,
                question: board_core::WaitingQuestion::parse("Ready?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let mut stale = waiting.clone();
    stale.active_before = Some(Timestamp(admin.now.0 + 1));
    let page = store
        .find_items(stale.clone(), PageRequest::first())
        .await?;
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].id, item.id);
    stale.active_before = Some(admin.now);
    assert_eq!(
        store
            .find_items(stale.clone(), PageRequest::first())
            .await?
            .items,
        []
    );
    let plan = test_support::find_rank_plan(&connection, &stale, None, None)?;
    assert!(
        plan.iter().any(|step| step.starts_with("SEARCH i ")
            && step.contains("items_activity")
            && step.contains("<?")),
        "stale rank search must seek the activity cutoff: {plan:?}"
    );
    assert!(
        plan.iter()
            .any(|step| step.contains("item_waits_active_item")),
        "stale rank search must check the recipient by item: {plan:?}"
    );
    let mut exact = waiting.clone();
    exact.selector = Some(board_store::FindItemsSelector::PullRequest(
        board_core::PullRequestRef::parse("wait/repo#99")?,
    ));
    let mut repo = waiting.clone();
    repo.selector = Some(board_store::FindItemsSelector::Repo(
        board_core::RepoRef::parse("wait/missing")?,
    ));
    stale.selector = Some(board_store::FindItemsSelector::Repo(
        board_core::RepoRef::parse("wait/repo")?,
    ));
    let mut state = waiting.clone();
    state.owner_state = Some(board_core::AgentState::Active);
    let mut category = state.clone();
    category.owner_state = Some(board_core::AgentState::Disabled);
    category.search.category = Some(StatusCategory::Backlog);
    let mut field = waiting.clone();
    field.search.fields.push("scope=missing".parse()?);
    let mut title = waiting;
    title.search.title = Some(board_core::TitleQuery::parse("Absent title")?);
    let since = "item_waits_active_agent_since";
    let rank = "item_waits_active_agent_rank";
    let mut failures = Vec::new();
    for (name, query, index) in [
        ("exact", exact, "item_pull_requests_ref"),
        ("repo", repo, "item_pull_requests_repo"),
        ("repo-cutoff", stale, "items_activity"),
        ("state", state, since),
        ("state-category", category, since),
        ("field", field, since),
        ("title", title, rank),
    ] {
        let plan = test_support::find_rank_plan(&connection, &query, None, None)?;
        let page = store.find_items(query, PageRequest::first()).await?;
        let expected_len = usize::from(name == "state");
        assert_eq!(page.items.len(), expected_len, "{name}");
        let uses_index = plan.iter().any(|step| {
            step.starts_with("SEARCH ")
                && step.contains(index)
                && (name != "repo-cutoff" || step.contains("<?"))
        });
        if !uses_index || plan.iter().any(|step| step.contains(rank)) != (index == rank) {
            failures.push(format!("{name} expected {index}: {plan:?}"));
        }
    }
    assert_eq!(failures, Vec::<String>::new(), "{}", failures.join("\n"));
    drop(store);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn keyed_update_replays_a_result_stored_before_mentions() -> TestResult {
    // Before phase 15 `update_item` stored the bare card as its keyed result;
    // a retry after the upgrade must replay it, not fail to decode it.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy-update.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("legacy-update")?,
                name: "Legacy update".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Task,
                title: board_core::ItemTitle::parse("Before the upgrade")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let keyed = WriteCtx {
        now: Timestamp(20),
        idempotency: Some(board_store::Idempotency {
            key: board_core::IdempotencyKey::parse("legacy-update")?,
            method: "update_item".into(),
            fingerprint: board_core::Fingerprint::from_bytes([5; 32]),
        }),
        ..ctx.clone()
    };
    let patch = ItemPatch {
        title: Some(board_core::ItemTitle::parse("Renamed before the upgrade")?),
        ..ItemPatch::default()
    };
    let first = store
        .update_item(&keyed, item.id, patch.clone(), Precondition::default())
        .await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    let rewritten = connection.execute(
        "UPDATE idempotency SET result=json_extract(result,'$.item') WHERE key='legacy-update'",
        [],
    )?;
    assert_eq!(rewritten, 1);
    drop(connection);

    let reopened = SqliteStore::open(&path)?;
    let replay = reopened
        .update_item(&keyed, item.id, patch, Precondition::default())
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.value.item, first.value.item);
    assert_eq!(replay.value.mentions, board_core::MentionOutcome::default());
    reopened.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v13_upgrade_backfills_searchable_link_columns() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v13-links.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v10-links")?,
                name: "V10 links".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let link = board_core::Link::parse_pair("session=ses-upgrade")?;
    let item = store
        .create_item(
            &ctx,
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Task,
                title: board_core::ItemTitle::parse("Linked before upgrade")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: vec![link.clone()],
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let cursor = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&connection)?;
    connection.execute_batch(V16_DOWNGRADE)?;
    connection.execute_batch(V15_DOWNGRADE)?;
    connection.execute_batch(V14_DOWNGRADE)?;
    connection.execute_batch("PRAGMA user_version=13;")?;
    drop(connection);

    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.head().await?, cursor);
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT kind,target FROM item_links WHERE item_id=?",
            [item.id.to_string()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?,
        (
            link.kind.as_str().to_owned(),
            link.target.as_str().to_owned()
        )
    );
    let found = reopened
        .find_items(
            board_store::FindItemsQuery::from_search(board_store::ItemSearch {
                link: Some("session=ses-upgrade".parse()?),
                ..board_store::ItemSearch::default()
            }),
            board_core::PageRequest::first(),
        )
        .await?;
    assert_eq!(found.items, vec![item]);
    assert!(dir.path().join("v13-links.db.pre-14.bak").exists());
    reopened.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v18_upgrade_does_not_backfill_existing_mentions() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v14-mentions.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let target = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("legacy-target")?,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
                parent: None,
                ttl_secs: None,
            },
            TokenDigest::new([19; 32]),
        )
        .await?
        .value;
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v14-mentions")?,
                name: "v14 mentions".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("plain title")?,
                description: Description::parse("plain description")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("plain comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let head = store.head().await?;
    store.close().await?;

    // Recreate schema 18: old text contains handles, but there are no mention
    // tables, occurrence records, or notices in that version.
    let connection = Connection::open(&path)?;
    connection.execute_batch(V19_DOWNGRADE)?;
    let title = "Existing @legacy-target title";
    let description = "Existing @legacy-target description";
    let body = "Existing @legacy-target comment";
    connection.execute(
        "UPDATE items SET title=?,description=?,card=json_set(card,'$.title',?,'$.description',?),data=json_set(data,'$.title',?,'$.description',?) WHERE id=?",
        rusqlite::params![title, description, title, description, title, description, item.id.to_string()],
    )?;
    connection.execute(
        "UPDATE comments SET data=json_set(data,'$.body',?) WHERE id=?",
        rusqlite::params![body, comment.id.to_string()],
    )?;
    connection.execute(
        "UPDATE events SET data=json_set(data,'$.item.title',?) WHERE item_id=? AND kind='item_created'",
        rusqlite::params![title, item.id.to_string()],
    )?;
    connection.execute(
        "UPDATE events SET data=json_set(data,'$.comment.body',?) WHERE item_id=? AND kind='comment_added'",
        rusqlite::params![body, item.id.to_string()],
    )?;
    connection.execute_batch("PRAGMA user_version=18;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.head().await?, head);
    let detail = upgraded.get_item(item.id).await?.value;
    assert_eq!(detail.card.title.as_str(), title);
    assert_eq!(detail.description.as_str(), description);
    assert_eq!(detail.mentions, Vec::new());
    let comments = upgraded
        .list_comments(item.id, board_core::PageRequest::first())
        .await?;
    assert_eq!(comments.items[0].body.as_str(), body);
    assert_eq!(comments.items[0].mentions, Vec::new());
    assert!(!detail.card.subscriber_ids.contains(&target.id));
    let mentions = upgraded
        .mentions_of(target.id, board_core::PageRequest::first())
        .await?;
    assert_eq!(mentions.items, Vec::new());
    let found = upgraded
        .find_items(
            board_store::FindItemsQuery::from_search(board_store::ItemSearch {
                mentioned: Some(target.id),
                ..board_store::ItemSearch::default()
            }),
            board_core::PageRequest::first(),
        )
        .await?;
    assert_eq!(found.items, Vec::new());

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM mentions", [], |row| row
            .get::<_, u32>(0))?,
        0
    );
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM mention_events", [], |row| row
            .get::<_, u32>(0))?,
        0
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM messages WHERE topic='mentioned'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        0
    );
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );

    // The first save after the upgrade diffs against the old text, parsed
    // now: the existing @legacy-target is not announced as new (nor
    // subscribed), while a handle the edit adds is.
    let second = fixture_actor(&upgraded, "legacy-second", 23, 20).await?;
    let second_id = second.id().ok_or("second agent")?;
    let edited = upgraded
        .update_item(
            &WriteCtx {
                now: Timestamp(30),
                ..ctx.clone()
            },
            item.id,
            ItemPatch {
                title: Some(ItemTitle::parse("Edited @legacy-target title")?),
                description: Some(Description::parse(
                    "Edited @legacy-target description, now with @legacy-second",
                )?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        edited
            .value
            .mentions
            .mention_notices
            .iter()
            .map(|notice| notice.agent.id)
            .collect::<Vec<_>>(),
        [second_id]
    );
    let detail = upgraded.get_item(item.id).await?.value;
    assert!(!detail.card.subscriber_ids.contains(&target.id));
    assert!(detail.card.subscriber_ids.contains(&second_id));
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM messages WHERE topic='mentioned' AND recipient=?",
            [target.id.to_string()],
            |row| row.get::<_, u32>(0)
        )?,
        0
    );
    upgraded.close().await?;
    Ok(())
}

/// Undoes migrations 0038 through 0021 (the 0036 estimate column stays; its step checks for it), leaving schema version 20 intact.
const V21_DOWNGRADE: &str = "DROP TABLE IF EXISTS agent_board_order; DROP TABLE blob_erasure_sources; DROP TABLE blob_erasures; ALTER TABLE events DROP COLUMN redacted; DROP INDEX inbox_events_message_item; DROP INDEX idempotency_method; DROP INDEX deliveries_batch_data; DROP TRIGGER comments_resolved_by_comment_set_null; DROP INDEX messages_comment; DROP TABLE comment_reaction_notices; DROP TABLE comment_reactions; DROP TABLE comment_revisions; ALTER TABLE comments DROP COLUMN deleted_by; ALTER TABLE comments DROP COLUMN deleted_at; ALTER TABLE comments DROP COLUMN edited_by; ALTER TABLE comments DROP COLUMN edited_at; ALTER TABLE comments DROP COLUMN revision; DROP INDEX items_board_kind_priority; DROP INDEX items_status_priority_owner_rank; DROP TABLE IF EXISTS comment_thread_participants; ALTER TABLE items DROP COLUMN open_child_count; UPDATE items SET card=json_remove(card,'$.open_child_count'),data=json_remove(data,'$.open_child_count'); DROP INDEX comments_thread_replies; DROP INDEX comments_resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by; ALTER TABLE comments DROP COLUMN resolved_at; ALTER TABLE comments DROP COLUMN reply_to; DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via;
     DROP INDEX items_status_priority;
     DROP TABLE board_watches;
     DROP INDEX item_relations_one_canonical;
     DROP INDEX item_relations_reverse;
     DROP TABLE item_relations;
     DROP INDEX statuses_duplicate_role;
     ALTER TABLE statuses DROP COLUMN role;";

/// Undoes migrations 0038 through 0021 (the 0036 estimate column stays; its step checks for it), then removes 0020 (mention savers), leaving version 19.
const V20_DOWNGRADE: &str = "DROP TABLE IF EXISTS agent_board_order; DROP TABLE blob_erasure_sources; DROP TABLE blob_erasures; ALTER TABLE events DROP COLUMN redacted; DROP INDEX inbox_events_message_item; DROP INDEX idempotency_method; DROP INDEX deliveries_batch_data; DROP TRIGGER comments_resolved_by_comment_set_null; DROP INDEX messages_comment; DROP TABLE comment_reaction_notices; DROP TABLE comment_reactions; DROP TABLE comment_revisions; ALTER TABLE comments DROP COLUMN deleted_by; ALTER TABLE comments DROP COLUMN deleted_at; ALTER TABLE comments DROP COLUMN edited_by; ALTER TABLE comments DROP COLUMN edited_at; ALTER TABLE comments DROP COLUMN revision; DROP INDEX items_board_kind_priority; DROP INDEX items_status_priority_owner_rank; DROP TABLE IF EXISTS comment_thread_participants; ALTER TABLE items DROP COLUMN open_child_count; UPDATE items SET card=json_remove(card,'$.open_child_count'),data=json_remove(data,'$.open_child_count'); DROP INDEX comments_thread_replies; DROP INDEX comments_resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by_comment; ALTER TABLE comments DROP COLUMN resolved_by; ALTER TABLE comments DROP COLUMN resolved_at; ALTER TABLE comments DROP COLUMN reply_to; DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via;
     DROP INDEX items_status_priority;
     DROP TABLE board_watches;
     DROP INDEX item_relations_one_canonical;
     DROP INDEX item_relations_reverse;
     DROP TABLE item_relations;
     DROP INDEX statuses_duplicate_role;
     ALTER TABLE statuses DROP COLUMN role;
     DROP TABLE mention_sources;";

#[tokio::test(flavor = "multi_thread")]
async fn v19_upgrade_records_who_saved_each_mention_source() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v19-savers.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let target = fixture_actor(&store, "saver-target", 31, 10).await?;
    let target_id = target.id().ok_or("target agent")?;
    let commenter = fixture_actor(&store, "saver-commenter", 32, 10).await?;
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v19-savers")?,
                name: "v19 savers".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("Ask @saver-target")?,
                description: Description::parse("plain")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let commenter_ctx = WriteCtx {
        actor: commenter.clone(),
        now: Timestamp(20),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.join_board(&commenter_ctx, board.id).await?;
    store
        .add_comment(
            &commenter_ctx,
            item.id,
            CommentBody::parse("Also @saver-target")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store.close().await?;

    // Schema 19: the title's saver is only in the event log.
    let connection = Connection::open(&path)?;
    connection.execute_batch(V20_DOWNGRADE)?;
    connection.execute_batch("PRAGMA user_version=19;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    // Backfilled for the title, which holds an occurrence; not for the plain
    // description, which then takes its old text as the baseline.
    let savers = connection
        .prepare(
            "SELECT source_kind,saved_by FROM mention_sources WHERE item=? ORDER BY source_kind",
        )?
        .query_map([item.id.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let actor_id = actor.id().ok_or("actor")?;
    assert_eq!(savers, [("title".to_owned(), Some(actor_id.to_string()))]);
    let mentions = upgraded
        .mentions_of(target_id, PageRequest::first())
        .await?;
    let by = mentions
        .items
        .iter()
        .map(|mention| (mention.source.clone(), mention.mentioned_by.id))
        .collect::<Vec<_>>();
    assert_eq!(by.len(), 2);
    assert!(by.contains(&(board_core::MentionSource::Title, actor_id)));
    let commenter_id = commenter.id().ok_or("commenter")?;
    assert!(by.iter().any(|(source, agent)| matches!(
        source,
        board_core::MentionSource::Comment { .. }
    ) && *agent == commenter_id));
    upgraded.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v20_upgrade_adds_task_relations_without_seeding_statuses() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v20-task-relations.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v20-relations")?,
                name: "v20 relations".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("kept through relation migration")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let status_count = store
        .list_statuses(board.id, ItemKind::Task)
        .await?
        .value
        .len();
    let replay_key = board_core::IdempotencyKey::parse("legacy-move-v20")?;
    let mut replay_ctx = ctx.clone();
    replay_ctx.idempotency = Some(Idempotency {
        key: replay_key.clone(),
        method: "move_item".to_owned(),
        fingerprint: board_core::Fingerprint::from_bytes([23; 32]),
    });
    let legacy_move = store
        .move_item(
            &replay_ctx,
            item.id,
            MoveTo {
                status: item.status_id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    // Recreate schema 20 while retaining existing rows, store identity, and
    // event cursors.
    let connection = Connection::open(&path)?;
    connection.execute_batch(V21_DOWNGRADE)?;
    connection.execute(
        "UPDATE idempotency SET result=? WHERE agent=? AND key=?",
        rusqlite::params![
            serde_json::to_string(&legacy_move)?,
            actor.id().ok_or("actor")?.to_string(),
            replay_key.as_str(),
        ],
    )?;
    connection.execute_batch("PRAGMA user_version=20;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(
        upgraded.get_item(item.id).await?.value.card.title,
        item.title
    );
    assert_eq!(
        upgraded
            .list_statuses(board.id, ItemKind::Task)
            .await?
            .value
            .len(),
        status_count
    );
    let replayed_move = upgraded
        .move_item(
            &replay_ctx,
            item.id,
            MoveTo {
                status: item.status_id,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    assert!(replayed_move.replayed);
    assert_eq!(replayed_move.events.len(), 0);
    assert_eq!(replayed_move.value.item, legacy_move);

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='item_relations'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='mention_sources'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    let relation_columns = connection
        .prepare("PRAGMA table_info(item_relations)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        relation_columns,
        ["kind", "a", "b", "data", "created_by", "created_at"]
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('statuses') WHERE name='role'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='statuses_duplicate_role' AND sql LIKE '%UNIQUE%'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='item_relations_reverse' AND sql LIKE '%(b,kind,a)%'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='item_relations_one_canonical' AND sql LIKE '%WHERE kind=''duplicates''%'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    let cascading_foreign_keys = connection
        .prepare(
            "SELECT \"table\",\"from\",on_delete FROM pragma_foreign_key_list('item_relations')",
        )?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        cascading_foreign_keys,
        [
            (
                "agents".to_owned(),
                "created_by".to_owned(),
                "CASCADE".to_owned()
            ),
            ("items".to_owned(), "b".to_owned(), "CASCADE".to_owned()),
            ("items".to_owned(), "a".to_owned(), "CASCADE".to_owned()),
        ]
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM statuses WHERE role='duplicate'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        0
    );
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM events", [], |row| row
            .get::<_, i64>(0))?,
        i64::try_from(head.seq.0)?
    );
    upgraded.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v21_upgrade_preserves_data_through_watch_unified_and_attribution_migrations() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v21-board-watches.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v21-watches")?,
                name: "v21 watches".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("kept through board watch migration")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute_batch(
        "DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via; DROP INDEX items_status_priority; DROP TABLE board_watches; PRAGMA user_version=21;",
    )?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(upgraded.get_board(board.id).await?.value.board.id, board.id);
    assert_eq!(
        upgraded.get_item(item.id).await?.value.card.title,
        item.title
    );
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='board_watches'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('events') WHERE name='via'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='items_status_priority'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    drop(connection);
    upgraded.close().await?;

    // Version 22 to 38 applies `0023` through `0038`, keeping data and store id.
    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute_batch(
        "DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via; DROP INDEX items_status_priority; PRAGMA user_version=22;",
    )?;
    drop(connection);
    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(
        upgraded.get_item(item.id).await?.value.card.title,
        item.title
    );
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        board_store_sqlite::SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='items_status_priority'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('events') WHERE name='via'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    upgraded.close().await?;
    Ok(())
}

/// The migration files run `0001` through `SCHEMA_VERSION` with no gap and no
/// duplicate number: the migrator applies `if from < N` steps over one
/// `user_version`, so a gap or an out-of-order file would be skipped silently
/// on a database that is already past it.
#[test]
fn migration_files_are_contiguous_up_to_the_schema_version() -> TestResult {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut numbers = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|name| format!("{name:?}"))?;
        let Some(stem) = name.strip_suffix(".sql") else {
            continue;
        };
        let (number, _) = stem.split_once('_').ok_or(format!("unnumbered: {name}"))?;
        numbers.push(number.parse::<u32>()?);
    }
    numbers.sort_unstable();
    let expected: Vec<u32> = (1..=board_store_sqlite::SCHEMA_VERSION).collect();
    assert_eq!(
        numbers, expected,
        "migrations must be 0001..=SCHEMA_VERSION, each once"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v24_upgrade_adds_board_aliases_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v24-board-aliases.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v24-aliases")?,
                name: "v24 aliases".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("kept through board alias migration")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    // Remove 0037 through 0025, retaining the real 0023 index, 0024 attribution and rows.
    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute(
        "UPDATE events SET via='local_admin' WHERE seq=(SELECT MIN(seq) FROM events)",
        [],
    )?;
    connection.execute_batch(
        "DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases;
         PRAGMA user_version=24;",
    )?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(upgraded.get_board(board.id).await?.value.board, board);
    assert_eq!(upgraded.get_item(item.id).await?.value.card, item);
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM board_aliases", [], |row| row
            .get::<_, u32>(0))?,
        0
    );
    assert_eq!(connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='items_status_priority'",
        [], |row| row.get::<_, u32>(0))?, 1);
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('events') WHERE name='via'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection
            .query_row("SELECT via FROM events ORDER BY seq LIMIT 1", [], |row| row
                .get::<_, Option<String>>(0))?
            .as_deref(),
        Some("local_admin")
    );
    upgraded.check_cursor(&head).await?;
    upgraded.close().await?;
    Ok(())
}

/// The `0026` triggers, by name; dropping them undoes `0026`.
const ALIAS_TRIGGERS: [&str; 4] = [
    "boards_slug_not_alias_insert",
    "boards_slug_not_alias_update",
    "board_aliases_not_current_slug_insert",
    "board_aliases_not_current_slug_update",
];

/// Whether a direct write was refused by an `0026` trigger.
fn refused_as_slug_reserved(result: rusqlite::Result<usize>) -> bool {
    matches!(
        result,
        Err(rusqlite::Error::SqliteFailure(failure, Some(message)))
            if failure.code == rusqlite::ErrorCode::ConstraintViolation && message == "slug_reserved"
    )
}

/// Whether a direct write was refused by an item key alias trigger.
fn refused_as_key_exists(result: rusqlite::Result<usize>) -> bool {
    matches!(
        result,
        Err(rusqlite::Error::SqliteFailure(failure, Some(message)))
            if failure.code == rusqlite::ErrorCode::ConstraintViolation && message == "key_exists"
    )
}

/// The `0028` triggers, by name; dropping them undoes the migration.
const ITEM_KEY_ALIAS_TRIGGERS: [&str; 2] = [
    "items_key_alias_reserved_insert",
    "items_key_alias_reserved_update",
];
/// The `0029` triggers, by name; dropping them undoes `0029`.
const ITEM_KEY_ALIAS_GUARD_TRIGGERS: [&str; 2] = [
    "item_key_aliases_live_key_insert",
    "item_key_aliases_live_key_update",
];

/// Direct item writes cannot take a key reserved by a different item alias.
fn assert_item_key_alias_writes_refused(
    connection: &Connection,
    board: board_core::BoardId,
    candidate: board_core::ItemId,
    candidate_board: board_core::BoardId,
    key: &ItemKey,
) -> TestResult {
    let number: i64 = connection.query_row(
        "SELECT next_number FROM boards WHERE id=?",
        [board.to_string()],
        |row| row.get(0),
    )?;
    assert!(refused_as_key_exists(connection.execute(
        "INSERT INTO items(id,board_id,kind,status_id,number,key,key_fingerprint,title,description,priority,rank,version,comment_count,created_by,created_by_name,created_at,updated_at,status_changed_at,card,data)
         SELECT 'direct-key-insert',?1,kind,status_id,?2,?3,NULL,title,description,priority,rank,version,comment_count,created_by,created_by_name,created_at,updated_at,status_changed_at,card,data
         FROM items WHERE id=?4",
        params![board.to_string(), number, key.as_str(), candidate.to_string()],
    )));
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE items SET board_id=?1,number=?2,key=?3 WHERE id=?4",
        params![
            board.to_string(),
            number,
            key.as_str(),
            candidate.to_string()
        ],
    )));
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM items WHERE id='direct-key-insert'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        0
    );
    assert_eq!(
        connection.query_row(
            "SELECT board_id FROM items WHERE id=?",
            [candidate.to_string()],
            |row| row.get::<_, String>(0)
        )?,
        candidate_board.to_string()
    );
    assert_eq!(
        connection.query_row(
            "SELECT key FROM items WHERE id=?",
            [candidate.to_string()],
            |row| row.get::<_, Option<String>>(0)
        )?,
        None
    );
    Ok(())
}

fn rename_to(slug: &str) -> Result<board_core::input::BoardPatch, Box<dyn std::error::Error>> {
    Ok(board_core::input::BoardPatch {
        slug: Some(BoardSlug::parse(slug)?),
        ..board_core::input::BoardPatch::default()
    })
}

pub(crate) fn board_input(slug: &str) -> Result<NewBoard, Box<dyn std::error::Error>> {
    Ok(NewBoard {
        instructions: board_core::Instructions::empty(),
        project_statuses: None,
        slug: BoardSlug::parse(slug)?,
        name: slug.into(),
        description: String::new(),
        icon: None,
        color: None,
        task_statuses: None,
    })
}

struct ScopedReadFixture {
    dir: tempfile::TempDir,
    store: SqliteStore,
    admin: WriteCtx,
}

impl ScopedReadFixture {
    async fn new() -> TestResult<Self> {
        let dir = tempfile::tempdir()?;
        let store = SqliteStore::open(&dir.path().join("board.db"))?;
        let admin = WriteCtx {
            actor: test_actor(&store).await?,
            now: Timestamp(10),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        Ok(Self { dir, store, admin })
    }
}

async fn scoped_fixture_board(
    store: &SqliteStore,
    admin: &WriteCtx,
    slug: &str,
) -> TestResult<BoardId> {
    Ok(store
        .create_board(admin, board_input(slug)?)
        .await?
        .value
        .board
        .id)
}

#[tokio::test]
async fn a_writer_panic_reports_the_outcome_of_the_active_batch() -> TestResult {
    use board_store::FeedError;
    use std::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
        time::Duration,
    };
    use test_support::CommitFault;

    for (after_commit, first_replied) in [(false, false), (true, false), (true, true)] {
        let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
        let board = scoped_fixture_board(&store, &admin, "writer-batch").await?;
        let item = store
            .create_item(&admin, task_input(board, "Item to delete")?, None)
            .await?
            .value
            .item;
        let cursor = store.head().await?;
        let mut feed = store.feed();
        let mut inbox = store.inbox_feed();
        let fault = if first_replied {
            CommitFault::PanicBetweenReplies
        } else if after_commit {
            CommitFault::PanicAfterCommit
        } else {
            CommitFault::PanicBeforeCommit
        };
        test_support::set_commit_fault(&store, fault);
        let (release, reached) = test_support::hold_next_batch(&store);
        let mut first = pin!(store.create_item(&admin, task_input(board, "First item")?, None));
        let mut second = pin!(store.create_item(&admin, task_input(board, "Second item")?, None));
        let mut alone =
            pin!(store.delete_item(&admin, item.id, false, false, Precondition::default()));
        poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert!(second.as_mut().poll(cx).is_pending());
            assert!(alone.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        tokio::task::spawn_blocking(move || reached.recv_timeout(Duration::from_secs(5))).await??;
        assert_eq!(test_support::queued_jobs(&store), 2);
        release.send(())?;
        let (first, second, alone) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(first, second, alone)
        })
        .await?;
        if first_replied {
            let first = first?;
            let published = tokio::time::timeout(Duration::from_secs(5), feed.recv()).await??;
            assert_eq!(published.seq, first.cursor.seq);
        } else if after_commit {
            assert!(matches!(first, Err(StoreError::WriteOutcomeUnknown)));
        } else {
            assert!(matches!(first, Err(StoreError::Unavailable(_))));
        }
        if after_commit {
            assert!(matches!(second, Err(StoreError::WriteOutcomeUnknown)));
        } else {
            assert!(matches!(second, Err(StoreError::Unavailable(_))));
        }
        assert!(matches!(alone, Err(StoreError::Unavailable(_))));
        poll_fn(|cx| {
            let board = pin!(feed.recv()).poll(cx);
            let private = pin!(inbox.recv()).poll(cx);
            let expected = if after_commit {
                matches!(
                    (&board, &private),
                    (
                        Poll::Ready(Err(FeedError::Lagged(0))),
                        Poll::Ready(Err(FeedError::Lagged(0)))
                    )
                )
            } else {
                board.is_pending() && private.is_pending()
            };
            assert!(
                expected,
                "{fault:?}: board feed {board:?}, inbox feed {private:?}"
            );
            Poll::Ready(())
        })
        .await;
        let conn = rusqlite::Connection::open(dir.path().join("board.db"))?;
        let count: i64 = conn.query_row("SELECT count(*) FROM items", [], |row| row.get(0))?;
        assert_eq!(count, if after_commit { 3 } else { 1 });
        let replay = store
            .events_after(&cursor, &EventFilter::default(), 10)
            .await?;
        assert_eq!(replay.len(), if after_commit { 2 } else { 0 });
    }
    Ok(())
}

#[tokio::test]
async fn a_writer_panic_before_commit_ends_pending_read_watches() -> TestResult {
    check_read_watches_on_writer_panic(false).await
}

#[tokio::test]
async fn a_writer_panic_after_delete_commit_ends_pending_read_watches() -> TestResult {
    check_read_watches_on_writer_panic(true).await
}

async fn check_read_watches_on_writer_panic(after_commit: bool) -> TestResult {
    use board_core::{EventBody, Seq};
    use board_store::{ItemVisibility, VisibilityScope, WriteDependency};
    use std::{
        future::{Future, poll_fn},
        pin::pin,
        task::Poll,
        time::Duration,
    };
    use test_support::CommitFault;

    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let board = scoped_fixture_board(&store, &admin, "writer-delete").await?;
    let item = store
        .create_item(&admin, task_input(board, "Item to delete")?, None)
        .await?
        .value
        .item
        .id;
    let agent = admin.actor.id().ok_or("missing agent")?;
    let watch = store
        .watch_visibility(VisibilityScope::hosted(
            agent,
            vec![],
            ItemVisibility::Items(vec![item]),
        ))
        .await?;
    let reply = store
        .watch_visibility(VisibilityScope::hosted(
            agent,
            vec![],
            ItemVisibility::WriteReply,
        ))
        .await?;
    let dependency = reply.dependency(WriteDependency::Item(item));
    let cursor = store.head().await?;
    let own = Some(Seq(cursor.seq.0 + 1));
    let noted = store.redaction_generation().finished;
    let mut visible = pin!(watch.revoked_for(own));
    let mut reply_decision = pin!(dependency.revoked_for(own));
    let mut redaction = pin!(store.redaction_settled());
    let (at_hold, release) = test_support::hold_next_revoking_commit(&store);
    let fault = if after_commit {
        CommitFault::PanicAfterCommit
    } else {
        CommitFault::PanicBeforeCommit
    };
    test_support::set_commit_fault(&store, fault);
    let wait = Duration::from_secs(5);
    let check_pending = async {
        tokio::task::spawn_blocking(move || at_hold.recv_timeout(wait)).await??;
        poll_fn(|cx| {
            assert!(visible.as_mut().poll(cx).is_pending());
            assert!(reply_decision.as_mut().poll(cx).is_pending());
            assert!(redaction.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        release.send(())?;
        TestResult::Ok(())
    };
    let delete = store.delete_item(&admin, item, false, false, Precondition::default());
    let (result, checked) =
        tokio::time::timeout(wait, async { tokio::join!(delete, check_pending) }).await?;
    checked?;
    if after_commit {
        assert!(matches!(result, Err(StoreError::WriteOutcomeUnknown)));
        assert!(matches!(
            store.get_item(item).await,
            Err(StoreError::NotFound { .. })
        ));
        let events = store
            .events_after(&cursor, &EventFilter::default(), 10)
            .await?;
        assert!(events.iter().any(|event| Some(event.seq) == own
            && matches!(event.body, EventBody::ItemDeleted { item_id, .. } if item_id == item)));
    } else {
        assert!(matches!(result, Err(StoreError::Unavailable(_))));
        assert_eq!(store.get_item(item).await?.value.card.id, item);
        assert_eq!(store.head().await?, cursor);
    }
    poll_fn(|cx| {
        assert_eq!(
            visible.as_mut().poll(cx),
            Poll::Ready(true),
            "visibility decision"
        );
        assert_eq!(
            reply_decision.as_mut().poll(cx),
            Poll::Ready(true),
            "reply decision"
        );
        assert_eq!(
            redaction.as_mut().poll(cx),
            Poll::Ready(()),
            "redaction notification"
        );
        Poll::Ready(())
    })
    .await;
    let generation = store.redaction_generation();
    assert!(generation.settled() && generation.committed_since(noted));
    assert_eq!(generation.committed_except_item_deletes, generation.started);
    Ok(())
}

#[tokio::test]
async fn live_feeds_request_ordered_replay_after_an_unknown_outcome() -> TestResult {
    use board_core::Seq;
    use board_store::{DrainStatus, FeedError};
    use std::time::Duration;
    use test_support::CommitFault;

    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let board = scoped_fixture_board(&store, &admin, "feed-replay").await?;
    let item = store
        .create_item(&admin, task_input(board, "First task")?, None)
        .await?
        .value
        .item;
    let mut feed = store.feed();
    let mut inbox = store.inbox_feed();
    let cursor = store.head().await?;

    test_support::fail_next_revoking_commit(&store);
    let result = store
        .delete_item(&admin, item.id, false, false, Precondition::default())
        .await;
    assert!(matches!(result, Err(StoreError::Unavailable(_))));
    assert_eq!(feed.drain_ready(1), DrainStatus::Idle);
    assert_eq!(inbox.drain_ready(1), DrainStatus::Idle);

    test_support::set_commit_fault(&store, CommitFault::IoAfterCommit);
    let result = store
        .create_item(&admin, task_input(board, "Second task")?, None)
        .await;
    assert!(matches!(result, Err(StoreError::WriteOutcomeUnknown)));
    let next = store
        .create_item(&admin, task_input(board, "Third task")?, None)
        .await?;

    assert!(
        matches!(
            tokio::time::timeout(Duration::ZERO, feed.recv()).await,
            Ok(Err(FeedError::Lagged(0)))
        ),
        "the event feed requests replay before the next event"
    );
    assert!(matches!(
        tokio::time::timeout(Duration::ZERO, inbox.recv()).await,
        Ok(Err(FeedError::Lagged(0)))
    ));
    let _live = store.feed();
    let replay = store
        .events_after(&cursor, &EventFilter::default(), 10)
        .await?;
    let seqs: Vec<_> = replay.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, [Seq(cursor.seq.0 + 1), Seq(cursor.seq.0 + 2)]);
    assert_eq!(seqs[1], next.cursor.seq);
    Ok(())
}

/// The inbox scoping reads each message's item from the item's row: a
/// message about an item that has no row has no item and board reference, as
/// has a message about an item on a board without a grant. A direct message
/// keeps its subject and a board-generated notice does not.
#[tokio::test]
async fn inbox_scoping_clears_messages_about_a_missing_item() -> TestResult {
    use board_store::{SendMessage, Store};
    use board_store_sqlite::test_support::{self, Step};
    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let reader = fixture_actor(&store, "inbox-reader", 12, 10).await?;
    let reader = reader.id().ok_or("missing reader")?;
    let board = scoped_fixture_board(&store, &admin, "inbox-scoped").await?;
    let lookup = board_core::AgentLookup::Id(reader);
    store.add_member(&admin, board, lookup, None).await?;
    let item = store
        .create_item(&admin, task_input(board, "Present title")?, None)
        .await?
        .value
        .item
        .id;
    let direct = SendMessage {
        recipients: vec![reader],
        subject: Some(board_core::MessageSubject::parse("Written subject")?),
        body: board_core::MessageBody::parse("about")?,
        reference: Some(board_core::MessageRef {
            board: Some(board),
            item: Some(item),
            ..board_core::MessageRef::default()
        }),
        urgent: false,
    };
    store.send_message(&admin, direct).await?;
    let page = store
        .list_inbox(
            reader,
            board_store::InboxFilter::default(),
            board_core::PageRequest::first(),
        )
        .await?;
    let mut rows: Vec<_> = page
        .items
        .iter()
        .map(board_core::MessageSummary::from)
        .collect();
    let row = rows
        .iter()
        .find(|row| row.kind == board_core::MessageKind::Direct)
        .cloned()
        .ok_or("missing direct message")?;
    let scoped = store.scope_inbox_items(reader, vec![row.clone()]).await?;
    assert_eq!(scoped, std::slice::from_ref(&row), "an item with a grant");

    let mut missing = row.clone();
    if let Some(reference) = missing.reference.as_mut() {
        reference.item = Some(board_core::ItemId::Task(board_core::TaskId::new()));
    }
    let mut notice = missing.clone();
    notice.kind = board_core::MessageKind::Notification;
    rows = store
        .scope_inbox_items(reader, vec![missing, notice])
        .await?;
    for row in &rows {
        let reference = row.reference.as_ref().ok_or("missing reference")?;
        assert!(
            reference.item.is_none() && reference.board.is_none(),
            "{row:?}"
        );
    }
    assert_eq!(rows[0].subject, row.subject, "a direct message");
    assert!(rows[1].subject.is_none(), "a notice");

    // The read has its own time budget. A probe that pauses at the end of
    // the read's work spends it: the page budget does not apply.
    let pause = std::time::Duration::from_millis(400);
    test_support::set_scope_budget(&store, std::time::Duration::from_millis(300));
    let (_, probe) = watch(Step::End, 1, pause);
    test_support::set_query_probe(&store, Some(probe));
    let spent = store.scope_inbox_items(reader, vec![row.clone()]).await;
    test_support::set_query_probe(&store, None);
    assert!(
        matches!(spent, Err(StoreError::QueryBudget(_))),
        "{spent:?}"
    );
    test_support::set_scope_budget(&store, std::time::Duration::from_secs(60));
    let scoped = store.scope_inbox_items(reader, vec![row.clone()]).await?;
    assert_eq!(scoped, std::slice::from_ref(&row), "within the budget");
    Ok(())
}

/// `scope_inbox_items` uses its own 1-permit pool, separate from
/// `query_items`:
/// 1. With all query permits held, a scoping read completes under a
///    bounded watchdog.
/// 2. With the inbox scope permit held and a positive budget, a competing
///    scoping read blocks on the dedicated semaphore (observed via
///    `inbox_scope_permit_users == 2`) and completes after release.
/// 3. With a positive budget (150 ms) and the inbox scope permit held,
///    a competing read times out as `QueryBusy`, whereas the same budget
///    succeeds after the permit is released.
#[tokio::test]
async fn scope_inbox_items_has_its_own_permit_pool() -> TestResult {
    use board_store::{SendMessage, Store};
    use board_store_sqlite::test_support;
    use std::sync::Arc;
    use std::time::Duration;

    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let store = Arc::new(store);
    let reader = fixture_actor(&store, "scope-pool-reader", 12, 10).await?;
    let reader = reader.id().ok_or("missing reader")?;
    let board = scoped_fixture_board(&store, &admin, "scope-pool-board").await?;
    store
        .add_member(&admin, board, board_core::AgentLookup::Id(reader), None)
        .await?;
    let item = store
        .create_item(&admin, task_input(board, "Pool test task")?, None)
        .await?
        .value
        .item
        .id;
    store
        .send_message(
            &admin,
            SendMessage {
                recipients: vec![reader],
                subject: Some(board_core::MessageSubject::parse("pool test")?),
                body: board_core::MessageBody::parse("body")?,
                reference: Some(board_core::MessageRef {
                    board: Some(board),
                    item: Some(item),
                    ..board_core::MessageRef::default()
                }),
                urgent: false,
            },
        )
        .await?;
    let page = store
        .list_inbox(
            reader,
            board_store::InboxFilter::default(),
            board_core::PageRequest::first(),
        )
        .await?;
    let row: board_core::MessageSummary = page
        .items
        .iter()
        .map(board_core::MessageSummary::from)
        .find(|r| r.kind == board_core::MessageKind::Direct)
        .ok_or("missing direct message")?;

    // 1. Holding all query permits does not block scope_inbox_items.
    let held_query = test_support::hold_query_permits(&store).await?;
    let scoped = tokio::time::timeout(
        Duration::from_secs(5),
        store.scope_inbox_items(reader, vec![row.clone()]),
    )
    .await
    .map_err(|_| "scope_inbox_items timed out with query permits held")??;
    assert_eq!(
        scoped,
        std::slice::from_ref(&row),
        "scope_inbox_items completes with all query permits held"
    );
    drop(held_query);

    // 2. Two-sync-point handshake on the dedicated semaphore with a
    //    positive budget: observe the waiter, verify it stays blocked,
    //    then release and observe completion.
    let held_inbox = test_support::hold_inbox_scope_permits(&store).await?;
    assert_eq!(test_support::inbox_scope_permit_users(&store), 1);
    let store_task = Arc::clone(&store);
    let row_task = row.clone();
    let waiter =
        tokio::spawn(async move { store_task.scope_inbox_items(reader, vec![row_task]).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while test_support::inbox_scope_permit_users(&store) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| "scoping read never reached inbox_scope_permits wait")?;
    assert!(
        !waiter.is_finished(),
        "scoping read must wait while inbox_scope_permits is saturated"
    );
    drop(held_inbox);
    let scoped = tokio::time::timeout(Duration::from_secs(5), waiter)
        .await
        .map_err(|_| "scoping read timed out after permit release")???;
    assert_eq!(
        scoped,
        std::slice::from_ref(&row),
        "scoping read succeeds after dedicated permit release"
    );
    assert_eq!(test_support::inbox_scope_permit_users(&store), 0);

    // 3. Positive-budget saturation returns QueryBusy; releasing the
    //    permit lets the same positive budget succeed.
    test_support::set_scope_budget(&store, Duration::from_millis(150));
    let held_inbox = test_support::hold_inbox_scope_permits(&store).await?;
    let busy = tokio::time::timeout(
        Duration::from_secs(5),
        store.scope_inbox_items(reader, vec![row.clone()]),
    )
    .await
    .map_err(|_| "saturated scope_inbox_items hung past watchdog")?;
    assert!(
        matches!(busy, Err(StoreError::QueryBusy(_))),
        "positive-budget saturation: {busy:?}"
    );
    drop(held_inbox);
    let scoped = tokio::time::timeout(
        Duration::from_secs(5),
        store.scope_inbox_items(reader, vec![row.clone()]),
    )
    .await
    .map_err(|_| "scope_inbox_items hung after permit release")??;
    assert_eq!(
        scoped,
        std::slice::from_ref(&row),
        "same positive budget succeeds after permit release"
    );
    assert_eq!(test_support::inbox_scope_permit_users(&store), 0);
    Ok(())
}

#[tokio::test]
async fn hosted_activation_preserves_only_memberships_left_after_audit() -> TestResult {
    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let path = dir.path().join("board.db");
    let board = scoped_fixture_board(&store, &admin, "audited").await?;
    let other = scoped_fixture_board(&store, &admin, "other").await?;
    let retained = fixture_actor(&store, "retained", 12, 10).await?;
    let removed = fixture_actor(&store, "removed", 13, 10).await?;
    for actor in [&retained, &removed] {
        store
            .join_board(
                &WriteCtx {
                    actor: actor.clone(),
                    ..admin.clone()
                },
                board,
            )
            .await?;
    }
    let retained = retained.id().ok_or("missing retained agent")?;
    let removed = removed.id().ok_or("missing removed agent")?;
    board_store::conformance::inbox_board_access_contract(&store, &admin, board, other, removed)
        .await?;
    let cursor = store.head().await?;
    store.close().await?;

    let store = SqliteStore::open(&path)?;
    store.set_admin_grants_only(true);
    assert_eq!(store.head().await?, cursor);
    assert_eq!(
        store
            .get_board_for_member(board, retained)
            .await?
            .value
            .board
            .id,
        board
    );
    assert!(matches!(
        store.get_board_for_member(board, removed).await,
        Err(StoreError::NotFound { what: "board" })
    ));
    board_store::conformance::inbox_board_access_contract(&store, &admin, board, other, removed)
        .await?;
    store.close().await?;
    Ok(())
}

/// A blocker row with a malformed board id fails the write that clears the
/// last open blocker; the write changes nothing, and the same write succeeds
/// after the row is repaired.
#[tokio::test]
async fn deps_cleared_admission_fails_the_write_on_a_malformed_blocker_board() -> TestResult {
    for corrupt_first in [false, true] {
        malformed_blocker_board_case(corrupt_first).await?;
    }
    Ok(())
}

/// One run of the malformed blocker board case. The blocker with the
/// malformed board id is created first or second.
async fn malformed_blocker_board_case(corrupt_first: bool) -> TestResult {
    use board_core::{AgentLookup, ItemId};
    use board_store::write_scope::{Target, run};
    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let admin_id = admin.actor.id().ok_or("admin id")?;
    let reader = fixture_actor(&store, "deps-reader", 14, 10).await?;
    let reader_id = reader.id().ok_or("reader id")?;
    let granted = scoped_fixture_board(&store, &admin, "deps-granted").await?;
    let remote = scoped_fixture_board(&store, &admin, "deps-remote").await?;
    store
        .add_member(&admin, granted, AgentLookup::Id(reader_id), None)
        .await?;
    let done = |board| {
        let store = &store;
        async move {
            Ok::<_, board_store::StoreError>(
                store.get_board(board).await?.value.task_statuses[5].id,
            )
        }
    };
    let task = |item: board_core::ItemId| match item {
        ItemId::Task(task) => Ok(task),
        ItemId::Project(_) => Err("task expected"),
    };
    let open = store
        .create_item(&admin, task_input(granted, "Open blocker")?, None)
        .await?
        .value
        .item
        .id;
    // Two closed blockers on the board without a grant: one keeps its board;
    // the other gets a malformed board id below.
    let mut remote_blockers = Vec::new();
    for title in ["Closed blocker", "Corrupted blocker"] {
        let item = store
            .create_item(&admin, task_input(remote, title)?, None)
            .await?
            .value
            .item
            .id;
        store
            .move_item(
                &admin,
                item,
                MoveTo {
                    status: done(remote).await?,
                    position: Position::Bottom,
                },
                None,
                Precondition::default(),
            )
            .await?;
        remote_blockers.push(item);
    }
    let closed = remote_blockers[usize::from(!corrupt_first)];
    let mut dependent = task_input(granted, "Blocked task")?;
    dependent.subscribers = vec![reader_id];
    dependent.dependencies = vec![
        task(open)?,
        task(remote_blockers[0])?,
        task(remote_blockers[1])?,
    ];
    let dependent = store
        .create_item(&admin, dependent, None)
        .await?
        .value
        .item
        .id;
    let raw = Connection::open(dir.path().join("board.db"))?;
    raw.pragma_update(None, "foreign_keys", false)?;
    let set_board = |board: &str| {
        raw.execute(
            "UPDATE items SET board_id=? WHERE id=?",
            params![board, closed.to_string()],
        )
    };
    set_board("not-a-board")?;
    store.set_admin_grants_only(true);
    let close_open = || async {
        let to = MoveTo {
            status: done(granted).await?,
            position: Position::Bottom,
        };
        let target = Target::Item(board_core::ItemRef::Id(open), None);
        let moved = store.move_item(&admin, open, to, None, Precondition::default());
        tokio::time::timeout(
            std::time::Duration::from_secs(12),
            run(admin_id, "move_item", target, moved),
        )
        .await
        .map_err(|_| board_store::StoreError::Internal("timed out".into()))?
    };
    let head = store.head().await?;
    let failed = close_open().await;
    assert!(
        matches!(failed, Err(StoreError::Invalid(_))),
        "{:?}",
        failed.map(|_| ())
    );
    assert_eq!(store.head().await?, head, "a failed write adds no event");
    let unchanged = store.get_item(open).await?.value;
    assert_ne!(unchanged.card.status_id, done(granted).await?);
    assert_eq!(
        store.get_item(dependent).await?.value.card.open_deps,
        Some(1)
    );
    set_board(&remote.to_string())?;
    close_open().await?;
    assert_eq!(
        store.get_item(dependent).await?.value.card.open_deps,
        Some(0)
    );
    let notices = store
        .list_inbox(
            reader_id,
            board_store::InboxFilter {
                topic: Some(board_core::Topic::DepsCleared),
                ..board_store::InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?;
    assert!(
        notices.items.is_empty(),
        "the reader has no grant on the remote board"
    );
    Ok(())
}

/// A `deps_cleared` notice for a recipient at the unread limit is counted in the
/// overflow digest only when the recipient has a grant on every blocker board.
#[tokio::test]
async fn deps_cleared_overflow_digest_counts_only_recipients_with_every_blocker_board() -> TestResult
{
    use board_core::{AgentLookup, ItemId};
    use board_store::write_scope::{Target, run};
    // The topic counts, the digest item count and the message count.
    type Digest = (Vec<(String, i64)>, i64, i64);
    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let admin_id = admin.actor.id().ok_or("admin id")?;
    let inside = fixture_actor(&store, "digest-inside", 14, 10).await?;
    let outside = fixture_actor(&store, "digest-outside", 15, 10).await?;
    let ids = [inside.id().ok_or("inside id")?, outside.id().ok_or("id")?];
    let granted = scoped_fixture_board(&store, &admin, "digest-granted").await?;
    let remote = scoped_fixture_board(&store, &admin, "digest-remote").await?;
    for (agent, boards) in [(ids[0], vec![granted, remote]), (ids[1], vec![granted])] {
        for board in boards {
            store
                .add_member(&admin, board, AgentLookup::Id(agent), None)
                .await?;
        }
    }
    let done = store.get_board(granted).await?.value.task_statuses[5].id;
    let remote_done = store.get_board(remote).await?.value.task_statuses[5].id;
    let mut ends = Vec::new();
    for (board, status) in [(granted, done), (remote, remote_done)] {
        let item = store
            .create_item(&admin, task_input(board, "Blocker")?, None)
            .await?
            .value
            .item
            .id;
        ends.push((item, status));
    }
    // The blocker on the remote board is closed; the one on the granted board
    // is open.
    let (remote_item, remote_status) = ends[1];
    let move_to = |status| MoveTo {
        status,
        position: Position::Bottom,
    };
    store
        .move_item(
            &admin,
            remote_item,
            move_to(remote_status),
            None,
            Precondition::default(),
        )
        .await?;
    let ItemId::Task(open) = ends[0].0 else {
        return Err("task expected".into());
    };
    let ItemId::Task(closed) = remote_item else {
        return Err("task expected".into());
    };
    let mut dependent = task_input(granted, "Blocked task")?;
    dependent.subscribers = ids.to_vec();
    dependent.dependencies = vec![open, closed];
    store.create_item(&admin, dependent, None).await?;

    let raw = Connection::open(dir.path().join("board.db"))?;
    for agent in ids {
        raw.execute(
            "UPDATE agents SET unread_count=10000 WHERE id=?",
            [agent.to_string()],
        )?;
    }
    let digest = |agent: board_core::AgentId| -> TestResult<Digest> {
        let who = agent.to_string();
        let mut topics = raw.prepare(
            "SELECT topic,count FROM inbox_overflow_topics WHERE recipient=? ORDER BY topic",
        )?;
        let topics = topics
            .query_map([&who], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let items = raw.query_row(
            "SELECT overflow_item_count FROM agents WHERE id=?",
            [&who],
            |row| row.get(0),
        )?;
        let messages = raw.query_row(
            "SELECT COUNT(*) FROM messages WHERE recipient=?",
            [&who],
            |row| row.get(0),
        )?;
        Ok((topics, items, messages))
    };
    let before = (digest(ids[0])?, digest(ids[1])?);
    store.set_admin_grants_only(true);
    let target = Target::Item(board_core::ItemRef::Id(ends[0].0), None);
    let moved = store.move_item(
        &admin,
        ends[0].0,
        move_to(ends[0].1),
        None,
        Precondition::default(),
    );
    tokio::time::timeout(
        std::time::Duration::from_secs(12),
        run(admin_id, "move_item", target, moved),
    )
    .await
    .map_err(|_| board_store::StoreError::Internal("timed out".into()))??;

    let (topics, items, messages) = digest(ids[0])?;
    assert_eq!(topics, vec![("deps_cleared".to_owned(), 1)]);
    assert_eq!(items, before.0.1 + 1, "the item is counted in the digest");
    assert_eq!(messages, before.0.2 + 2, "one digest and one inbox_warning");
    assert_eq!(
        digest(ids[1])?,
        before.1,
        "no digest change without a grant"
    );
    store.close().await?;
    Ok(())
}

/// A read watch that a revoking write ends is pending from before the
/// commit until the writer settles it: a check right after the commit never
/// sees the access open, and a waiting check answers once the watch settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoking_commit_holds_its_read_watches_until_they_settle() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("board.db"))?);
    let agent = fixture_actor(&store, "watched-reader", 31, 10)
        .await?
        .id()
        .ok_or("missing agent")?;
    let scope = board_store::VisibilityScope::grants(agent, &[]);
    let watch = store.watch_visibility(scope).await?;
    assert!(watch.is_open());
    let (at_hold, release) = test_support::hold_next_revoking_commit(&store);
    let disable = tokio::spawn({
        let store = Arc::clone(&store);
        let admin = WriteCtx {
            actor: ActorRef::LocalAdmin,
            now: Timestamp(11),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        async move { store.disable_agent(&admin, agent).await }
    });
    let wait = std::time::Duration::from_secs(10);
    tokio::task::spawn_blocking(move || at_hold.recv_timeout(wait)).await??;
    assert!(!watch.is_open(), "the committed revocation reads as open");
    let mut check = tokio::spawn({
        let watch = Arc::clone(&watch);
        async move { watch.revoked().await }
    });
    let short = std::time::Duration::from_millis(200);
    assert!(tokio::time::timeout(short, &mut check).await.is_err());
    release.send(())?;
    assert!(tokio::time::timeout(wait, check).await??);
    tokio::time::timeout(wait, disable).await???;
    Ok(())
}

/// `ReadWatch::ended` waits while the access is open and through a
/// rolled-back end, and returns after a committed end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_watch_ends_only_after_a_committed_end() -> TestResult {
    let fixture = ScopedReadFixture::new().await?;
    let ScopedReadFixture { store, .. } = fixture;
    let agent = fixture_actor(&store, "ended-reader", 31, 10).await?;
    let agent = agent.id().ok_or("missing agent")?;
    let scope = board_store::VisibilityScope::grants(agent, &[]);
    let watch = store.watch_visibility(scope).await?;
    let ended = tokio::spawn({
        let watch = Arc::clone(&watch);
        async move { watch.ended().await }
    });
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(11),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let short = std::time::Duration::from_millis(100);
    tokio::time::sleep(short).await;
    assert!(!ended.is_finished(), "an open watch");
    test_support::fail_next_revoking_commit(&store);
    assert!(store.disable_agent(&admin, agent).await.is_err());
    tokio::time::sleep(short).await;
    assert!(watch.is_open() && !ended.is_finished(), "a rolled-back end");
    store.disable_agent(&admin, agent).await?;
    tokio::time::timeout(std::time::Duration::from_secs(2), ended).await??;
    Ok(())
}

/// A redacting commit publishes its redaction generation before the read
/// watches that it ends settle: a reader that `ReadWatch::ended` wakes
/// sees the committed delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_redacting_commit_publishes_its_generation_before_its_watches_settle() -> TestResult {
    use board_store::{ItemVisibility::Items, VisibilityScope};
    let fixture = ScopedReadFixture::new().await?;
    let ScopedReadFixture { store, admin, .. } = fixture;
    let store = Arc::new(store);
    let reader = fixture_actor(&store, "redaction-reader", 12, 10).await?;
    let reader = reader.id().ok_or("missing reader")?;
    let board = scoped_fixture_board(&store, &admin, "redacted").await?;
    store
        .add_member(&admin, board, board_core::AgentLookup::Id(reader), None)
        .await?;
    let input = task_input(board, "Deleted")?;
    let item = store.create_item(&admin, input, None).await?.value.item.id;
    let scope = VisibilityScope::hosted(reader, vec![], Items(vec![item]));
    let watch = store.watch_visibility(scope).await?;
    let noted = store.redaction_generation();
    let ended = tokio::spawn({
        let watch = Arc::clone(&watch);
        async move { watch.ended().await }
    });
    let (at_hold, release) = test_support::hold_next_revoking_commit(&store);
    let delete = tokio::spawn({
        let store = Arc::clone(&store);
        let precondition = Precondition::default();
        async move {
            store
                .delete_item(&admin, item, false, false, precondition)
                .await
        }
    });
    let wait = std::time::Duration::from_secs(10);
    tokio::task::spawn_blocking(move || at_hold.recv_timeout(wait)).await??;
    let generation = store.redaction_generation();
    let published = generation.committed_since(noted.finished) && generation.settled();
    release.send(())?;
    assert!(published, "the generation before the watch settles");
    tokio::time::timeout(std::time::Duration::from_secs(2), ended).await??;
    tokio::time::timeout(wait, delete).await???;
    Ok(())
}

/// The writer reads source board members for watches on specific items,
/// watches on item changes across readable boards, and write-reply watches.
/// The cascade delete needs one member read. A failed member read ends
/// both agents' watches on item changes.
#[tokio::test]
async fn item_watches_read_board_members_once_per_board() -> TestResult {
    use board_store::{ItemVisibility::AllItemMoves, VisibilityScope};
    let fixture = ScopedReadFixture::new().await?;
    let ScopedReadFixture { store, admin, .. } = fixture;
    let reader = fixture_actor(&store, "member-reader", 12, 10).await?;
    let reader = reader.id().ok_or("missing reader")?;
    let hidden = scoped_fixture_board(&store, &admin, "hidden").await?;
    let task = async |title, parent| -> TestResult<board_core::ItemId> {
        let mut input = task_input(hidden, title)?;
        input.parent = parent;
        Ok(store.create_item(&admin, input, None).await?.value.item.id)
    };
    let mut ids = Vec::new();
    for title in ["Grants only", "Failed read", "Parent"] {
        ids.push(task(title, None).await?);
    }
    let board_core::ItemId::Task(parent) = ids[2] else {
        return Err("the parent is not a task".into());
    };
    for title in ["Child one", "Child two"] {
        task(title, Some(parent)).await?;
    }
    let delete = |item, cascade| {
        let precondition = Precondition::default();
        store.delete_item(&admin, item, cascade, false, precondition)
    };
    let other = fixture_actor(&store, "member-other", 13, 10).await?;
    let other = other.id().ok_or("missing other")?;
    let all = |agent| store.watch_visibility(VisibilityScope::hosted(agent, vec![], AllItemMoves));

    let grants = store
        .watch_visibility(VisibilityScope::grants(reader, &[]))
        .await?;
    delete(ids[0], false).await?;
    assert_eq!(test_support::reader_queries(&store), 0, "a grant watch");
    let watch = all(reader).await?;
    delete(ids[2], true).await?;
    let reads = test_support::reader_queries(&store);
    assert_eq!(reads, 1, "one read per board");
    let checks = test_support::roster_checks(&store);
    assert_eq!(checks, 1, "one check per board");
    assert!(watch.is_open() && grants.is_open(), "an unread board");
    let other_watch = all(other).await?;
    test_support::fail_next_reader_query(&store);
    delete(ids[1], false).await?;
    assert!(watch.revoked().await, "a failed read ends the watch");
    assert!(other_watch.revoked().await, "another agent's watch");
    Ok(())
}

/// A write-reply watch skips the move of an item off a board that its agent
/// does not read. A failed board member read, alone or among the reads of
/// one batch for that board, keeps the move: the keys of the moved items
/// end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_member_read_ends_the_keys_of_a_write_reply_watch() -> TestResult {
    use board_store::{ItemVisibility::WriteReply, VisibilityScope, WriteDependency::Item};
    let fixture = ScopedReadFixture::new().await?;
    let ScopedReadFixture { store, admin, .. } = fixture;
    let store = Arc::new(store);
    let reader = fixture_actor(&store, "reply-reader", 12, 10).await?;
    let reader = reader.id().ok_or("missing reader")?;
    let source = scoped_fixture_board(&store, &admin, "reply-source").await?;
    let target = scoped_fixture_board(&store, &admin, "reply-target").await?;
    let mut tasks = Vec::new();
    for title in ["Read", "Failed read", "First of batch", "Second of batch"] {
        let input = task_input(source, title)?;
        tasks.push(store.create_item(&admin, input, None).await?.value.item.id);
    }
    let move_off = |item| {
        let precondition = Precondition::default();
        store.move_item_board(
            &admin,
            item,
            target,
            None,
            None,
            None,
            precondition,
            u64::MAX,
        )
    };
    let reply = store
        .watch_visibility(VisibilityScope::hosted(reader, vec![], WriteReply))
        .await?;
    let key = |index: usize| reply.dependency(Item(tasks[index]));

    move_off(tasks[0]).await?;
    assert_eq!(test_support::reader_queries(&store), 1, "one read");
    assert!(key(0).is_open(), "a board that the agent does not read");
    test_support::fail_next_reader_query(&store);
    move_off(tasks[1]).await?;
    assert!(!key(1).is_open(), "a failed read");

    // Two moves from one board in one batch: the first member read fails
    // and the second succeeds.
    let (entered, held) = std::sync::mpsc::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let gate = Arc::new(std::sync::Mutex::new(Some((entered, released))));
    test_support::set_commit_probe(
        &store,
        Some(Arc::new({
            let gate = Arc::clone(&gate);
            move |_, _| {
                let taken = gate.lock().ok().and_then(|mut slot| slot.take());
                if let Some((entered, released)) = taken {
                    let _ = entered.send(());
                    let _ = released.recv();
                }
            }
        })),
    );
    let holder = {
        let (store, admin) = (Arc::clone(&store), admin.clone());
        let input = task_input(source, "Holds the writer")?;
        tokio::spawn(async move { store.create_item(&admin, input, None).await })
    };
    tokio::task::spawn_blocking(move || held.recv()).await??;
    let before = test_support::reader_queries(&store);
    let queued = async { tokio::join!(move_off(tasks[2]), move_off(tasks[3])) };
    let mut queued = std::pin::pin!(queued);
    // One poll sends both moves to the writer queue.
    std::future::poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    test_support::fail_next_reader_query(&store);
    release.send(())?;
    holder.await??;
    let (first, second) = queued.await;
    test_support::set_commit_probe(&store, None);
    first?;
    second?;
    let reads = test_support::reader_queries(&store) - before;
    assert_eq!(reads, 2, "one read for each move of the batch");
    assert!(!key(2).is_open(), "the move of the failed read");
    assert!(!key(3).is_open(), "the move after the failed read");
    Ok(())
}

/// A watch that registers while the writer reads board members, with no
/// watch lock held, ends with the item change of that batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_registered_during_the_member_read_ends_with_the_batch() -> TestResult {
    use board_store::{ItemVisibility::AllItemMoves, VisibilityScope};
    let fixture = ScopedReadFixture::new().await?;
    let ScopedReadFixture { store, admin, .. } = fixture;
    let store = Arc::new(store);
    let actor = fixture_actor(&store, "gap-reader", 12, 10).await?;
    let reader = actor.id().ok_or("missing reader")?;
    let board = scoped_fixture_board(&store, &admin, "gap").await?;
    let member = WriteCtx {
        actor,
        ..admin.clone()
    };
    store.join_board(&member, board).await?;
    let input = task_input(board, "Deleted")?;
    let item = store.create_item(&admin, input, None).await?.value.item.id;
    let all = || store.watch_visibility(VisibilityScope::hosted(reader, vec![], AllItemMoves));
    let first = all().await?;
    let (at_hold, release) = test_support::hold_next_member_read(&store);
    let delete = tokio::spawn({
        let store = Arc::clone(&store);
        let precondition = Precondition::default();
        async move {
            store
                .delete_item(&admin, item, false, false, precondition)
                .await
        }
    });
    let wait = std::time::Duration::from_secs(10);
    tokio::task::spawn_blocking(move || at_hold.recv_timeout(wait)).await??;
    let registration = tokio::time::timeout(wait, all()).await;
    release.send(())?;
    tokio::time::timeout(wait, delete).await???;
    let late = registration??;
    assert!(first.revoked().await, "a watch from before the batch");
    assert!(late.revoked().await, "a watch from the member read");
    Ok(())
}

/// An item change on an unknown board ends every watch over item moves,
/// on named boards or not, and an attachment watch on an unknown item
/// ends with every item change.
#[test]
fn item_changes_on_unknown_boards_or_items_end_the_watch() {
    use board_store::{ItemVisibility::AllItemMoves, VisibilityScope};
    let agent = board_core::AgentId::new();
    let (named, other) = (BoardId::new(), BoardId::new());
    let item = board_core::ItemId::Task(board_core::TaskId::new());
    let on_named = VisibilityScope::hosted(agent, vec![named], AllItemMoves);
    let on_all = VisibilityScope::hosted(agent, vec![], AllItemMoves);
    let ends = test_support::item_change_ends;
    assert!(ends(&on_named, None, item), "a named watch, unknown board");
    assert!(ends(&on_all, None, item), "a watch on all boards");
    assert!(!ends(&on_named, Some(other), item), "another board");
    let any_item = VisibilityScope::Attachment {
        agent,
        board: named,
        item: None,
        attachment: board_core::AttachmentId::new(),
    };
    assert!(ends(&any_item, Some(other), item), "an unknown item");
}

/// A rolled-back redacting delete advances `started` and `finished`, and
/// leaves `committed` as it was until a retry commits.
#[tokio::test]
async fn a_rolled_back_redaction_is_not_committed() -> TestResult {
    use board_store::{ItemVisibility::Items, VisibilityScope};
    use std::time::Duration;

    let fixture = ScopedReadFixture::new().await?;
    let other = Connection::open(fixture.dir.path().join("board.db"))?;
    other.busy_timeout(Duration::ZERO)?;
    let ScopedReadFixture { store, admin, .. } = fixture;
    let board = scoped_fixture_board(&store, &admin, "rolled-back").await?;
    let input = task_input(board, "Deleted")?;
    let item = store.create_item(&admin, input, None).await?.value.item.id;
    let delete = || store.delete_item(&admin, item, false, false, Precondition::default());
    let agent = admin.actor.id().ok_or("missing agent")?;
    let scope = VisibilityScope::hosted(agent, vec![], Items(vec![item]));
    let watch = store.watch_visibility(scope).await?;
    let noted = store.redaction_generation();
    let reader = store.redaction_settled();
    let (at_hold, release) = test_support::hold_next_revoking_commit(&store);
    test_support::fail_next_revoking_commit(&store);
    let published = async move {
        tokio::task::spawn_blocking(move || at_hold.recv_timeout(Duration::from_secs(10)))
            .await??;
        tokio::time::timeout(Duration::from_secs(1), reader).await?;
        other.execute_batch("BEGIN IMMEDIATE; ROLLBACK")?;
        release.send(())?;
        TestResult::Ok(())
    };
    let (result, checked) = tokio::join!(delete(), published);
    checked?;
    assert!(result.is_err(), "the commit rolls back");
    assert!(watch.is_open());
    let failed = store.redaction_generation();
    assert!(failed.started > noted.started && failed.finished > noted.finished);
    assert_eq!(failed.committed, noted.committed);
    assert!(!failed.committed_since(noted.finished));
    delete().await?;
    assert!(!watch.is_open());
    let done = store.redaction_generation();
    assert!(done.started > failed.started && done.settled());
    assert_eq!(done.committed, done.started);
    assert!(done.committed_since(noted.finished));
    Ok(())
}

#[tokio::test]
async fn scoped_detail_rebuilds_dependencies_from_legacy_saved_data() -> TestResult {
    let fixture = ScopedReadFixture::new().await?;
    let path = fixture.dir.path().join("board.db");
    let ScopedReadFixture { store, admin, .. } = fixture;
    let visible = scoped_fixture_board(&store, &admin, "visible").await?;
    let private = scoped_fixture_board(&store, &admin, "private").await?;
    let reader = fixture_actor(&store, "saved-reader", 12, 10)
        .await?
        .id()
        .ok_or("missing reader")?;
    for board in [visible, private] {
        store
            .add_member(&admin, board, board_core::AgentLookup::Id(reader), None)
            .await?;
    }
    let blocker = store
        .create_item(&admin, task_input(private, "Private blocker")?, None)
        .await?
        .value
        .item
        .id;
    let mut parent = blocker;
    for (board, title) in [(visible, "Visible task"), (private, "Private dependent")] {
        let mut task = task_input(board, title)?;
        task.dependencies.push(parent.to_string().parse()?);
        parent = store.create_item(&admin, task, None).await?.value.item.id;
    }
    let item = store.resolve_item(&"visible#1".parse()?).await?;

    let legacy = store.get_item(item).await?.value;
    assert_eq!(legacy.dependencies.len(), 1);
    assert_eq!(legacy.dependents.len(), 1);
    assert_eq!(
        Connection::open(&path)?.execute(
            "UPDATE items SET data=?1 WHERE id=?2",
            params![serde_json::to_string(&legacy)?, item.to_string()],
        )?,
        1
    );
    let reference = board_core::ItemRef::Id(item);
    let before = store.get_item_for_member(&reference, reader).await?.value;
    assert_eq!(before.dependencies, legacy.dependencies);
    assert_eq!(before.dependents, legacy.dependents);

    store
        .remove_member(&admin, private, board_core::AgentLookup::Id(reader), false)
        .await?;
    let after = store.get_item_for_member(&reference, reader).await?.value;
    assert_eq!(after.card.id, item);
    assert_eq!(after.dependencies, [] as [board_core::DependencyRef; 0]);
    assert_eq!(after.dependents, [] as [board_core::DependencyRef; 0]);
    assert_eq!((after.card.dep_count, after.card.open_deps), (None, None));

    let patch = ItemPatch {
        title: Some(ItemTitle::parse("Renamed task")?),
        ..ItemPatch::default()
    };
    store
        .update_item(&admin, item, patch, Precondition::default())
        .await?;
    let data: String = Connection::open(&path)?.query_row(
        "SELECT data FROM items WHERE id=?1",
        [item.to_string()],
        |row| row.get(0),
    )?;
    let saved: board_core::ItemDetail = serde_json::from_str(&data)?;
    assert_eq!(saved.dependencies, [] as [board_core::DependencyRef; 0]);
    assert_eq!(saved.dependents, [] as [board_core::DependencyRef; 0]);
    store.close().await?;
    Ok(())
}

#[test]
fn hosted_gate_refuses_unknown_methods_and_malformed_results() -> TestResult {
    let conn = Connection::open_in_memory()?;
    for method in ["unknown", "create_item", "read_messages"] {
        assert!(matches!(
            test_support::hosted_reply(&conn, method, serde_json::Value::Null),
            Err(StoreError::Internal(_))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn scoped_reads_keep_one_snapshot_during_revocation_and_move() -> TestResult {
    let fixture = ScopedReadFixture::new().await?;
    let ScopedReadFixture { store, admin, .. } = fixture;
    test_support::set_query_deadline(&store, test_support::QueryDeadline::Disabled);
    let board = scoped_fixture_board(&store, &admin, "before-move").await?;
    let destination = scoped_fixture_board(&store, &admin, "after-move").await?;
    let reader = fixture_actor(&store, "snapshot-reader", 12, 10)
        .await?
        .id()
        .ok_or("missing reader")?;
    store
        .add_member(&admin, board, board_core::AgentLookup::Id(reader), None)
        .await?;
    let item = store
        .create_item(&admin, task_input(board, "Before move")?, None)
        .await?
        .value
        .item;
    let alias = format!("before-move#{}", item.number).parse()?;
    for body in ["First", "Second"] {
        store
            .add_comment(
                &admin,
                item.id,
                CommentBody::parse(body)?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?;
    }
    let first = store
        .list_comments_for_member(&alias, PageRequest::new(Some(1), None)?, false, reader)
        .await?;
    let page = PageRequest::new(Some(1), first.next)?;
    let (item_ready, recv_item) = tokio::sync::oneshot::channel();
    let (comments_ready, recv_comments) = tokio::sync::oneshot::channel();
    let (release_item, wait_item) = std::sync::mpsc::channel();
    let (release_comments, wait_comments) = std::sync::mpsc::channel();
    let probe = |ready: tokio::sync::oneshot::Sender<()>,
                 wait: std::sync::mpsc::Receiver<()>|
     -> Arc<dyn Fn() + Send + Sync> {
        let gate = std::sync::Mutex::new(Some((ready, wait)));
        Arc::new(move || {
            let Ok(mut gate) = gate.lock() else {
                return;
            };
            if let Some((ready, wait)) = gate.take() {
                let _ = ready.send(());
                let _ = wait.recv_timeout(std::time::Duration::from_secs(10));
            }
        })
    };
    let statuses = ["Done".parse()?, "Queued".parse()?];
    let resolve = |status| store.resolve_status(board, ItemKind::Task, status);
    let expected = [resolve(&statuses[0]).await?, resolve(&statuses[1]).await?];
    let prepared = test_support::interleave_member_read(
        probe(item_ready, wait_item),
        store.get_item_and_statuses_for_member(&alias, statuses.each_ref().map(Some), reader),
    );
    let project_page = test_support::interleave_member_read(
        probe(comments_ready, wait_comments),
        store.list_comments_for_member(&alias, page.clone(), false, reader),
    );
    let revoke_and_move = async {
        recv_item.await?;
        recv_comments.await?;
        store
            .remove_member(&admin, board, board_core::AgentLookup::Id(reader), false)
            .await?;
        store
            .move_item_board(
                &admin,
                item.id,
                destination,
                None,
                None,
                None,
                Precondition::default(),
                u64::MAX,
            )
            .await?;
        for (id, name) in expected.into_iter().zip(["Renamed done", "Renamed queued"]) {
            let patch = board_core::input::StatusPatch {
                name: Some(name.parse()?),
                ..Default::default()
            };
            store.update_status(&admin, id, patch).await?;
        }
        release_item.send(())?;
        release_comments.send(())?;
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (prepared, comments, changed) = tokio::join!(prepared, project_page, revoke_and_move);
    changed?;
    assert_eq!(comments?.items.len(), 1);
    let (prepared, resolved) = prepared?;
    assert_eq!(prepared.value.card.board_id, board);
    assert_eq!(resolved, expected.map(Some));
    assert!(matches!(
        store.get_item_for_member(&alias, reader).await,
        Err(StoreError::NotFound { what: "item" })
    ));
    assert!(matches!(
        store
            .list_comments_for_member(&alias, page, false, reader)
            .await,
        Err(StoreError::NotFound { what: "item" })
    ));
    store.close().await?;
    Ok(())
}

/// SQL itself keeps a board's current slug from being another board's alias:
/// writes that bypass `save_board` are refused, and a
/// clash on the alias primary key maps to `slug_reserved`, never `internal`.
#[tokio::test(flavor = "multi_thread")]
async fn alias_triggers_refuse_direct_writes_that_bypass_the_store() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("alias-triggers.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("trig-a")?)
        .await?
        .value
        .board;
    store
        .update_board(&ctx, board.id, rename_to("trig-b")?)
        .await?;
    let other = store
        .create_board(&ctx, board_input("trig-other")?)
        .await?
        .value
        .board;
    store.close().await?;

    let connection = Connection::open(&path)?;
    let (board_id, other_id) = (board.id.to_string(), other.id.to_string());
    // A new board whose slug (in any case) is another board's alias.
    assert!(refused_as_slug_reserved(connection.execute(
        "INSERT INTO boards(id,slug,name,description,instructions,instructions_version,version,created_by,created_at,updated_at,data)
         SELECT 'direct-board','TRIG-A',name,description,instructions,instructions_version,version,created_by,created_at,updated_at,data
         FROM boards WHERE id=?",
        [&other_id],
    )));
    // A board's slug updated to another board's alias.
    assert!(refused_as_slug_reserved(connection.execute(
        "UPDATE boards SET slug='trig-a' WHERE id=?",
        [&other_id],
    )));
    // An alias equal to another board's current slug, inserted or updated.
    assert!(refused_as_slug_reserved(connection.execute(
        "INSERT INTO board_aliases(slug,board_id) VALUES('Trig-Other',?)",
        [&board_id],
    )));
    assert!(refused_as_slug_reserved(connection.execute(
        "UPDATE board_aliases SET slug='trig-other' WHERE board_id=?",
        [&board_id],
    )));
    // Nothing changed, and writes that keep the rule still pass.
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM boards", [], |row| row
            .get::<_, u32>(0))?,
        2
    );
    assert_eq!(
        connection.query_row(
            "SELECT slug FROM board_aliases WHERE board_id=?",
            [&board_id],
            |row| row.get::<_, String>(0)
        )?,
        "trig-a"
    );
    connection.execute(
        "INSERT INTO board_aliases(slug,board_id) VALUES('trig-free',?)",
        [&other_id],
    )?;
    connection.execute(
        "UPDATE boards SET name='renamed directly' WHERE id=?",
        [&other_id],
    )?;

    // Break the rule behind the triggers' back, as a careless import might:
    // the other board's current slug becomes this board's alias. Renaming
    // the other board must then report the holder, not an internal error.
    connection.execute_batch("DROP TRIGGER board_aliases_not_current_slug_insert;")?;
    connection.execute(
        "INSERT INTO board_aliases(slug,board_id) VALUES('trig-other',?)",
        [&board_id],
    )?;
    drop(connection);
    let store = SqliteStore::open(&path)?;
    let refused = store
        .update_board(&ctx, other.id, rename_to("trig-new")?)
        .await;
    assert!(
        matches!(refused, Err(StoreError::Conflict(board_core::ConflictReason::SlugReserved { board: holder })) if holder == board.id),
        "{refused:?}"
    );
    assert_eq!(
        store.get_board(other.id).await?.value.board.slug.as_str(),
        "trig-other"
    );
    store.close().await?;
    Ok(())
}

/// SQL itself keeps a moved task's former key reserved on its old board.
#[tokio::test(flavor = "multi_thread")]
async fn item_key_alias_triggers_refuse_direct_writes_that_bypass_the_store() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("item-key-alias-triggers.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let source = store
        .create_board(&ctx, board_input("key-trig-source")?)
        .await?
        .value
        .board;
    let target = store
        .create_board(&ctx, board_input("key-trig-target")?)
        .await?
        .value
        .board;
    let third = store
        .create_board(&ctx, board_input("key-trig-third")?)
        .await?
        .value
        .board;
    let keyed = NewItem {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: None,
        due: None,
        creator_level: None,
        board: source.id,
        kind: ItemKind::Task,
        project: None,
        subscribers: Vec::new(),
        create_missing: false,
        title: ItemTitle::parse("reserved key")?,
        description: Description::empty(),
        status: None,
        position: Position::Bottom,
        owner: None,
        priority: Priority::None,
        labels: Vec::new(),
        pull_requests: Vec::new(),
        links: Vec::new(),
        fields: board_core::ItemFields::new(),
        parent: None,
        key: Some("reserved-key".parse()?),
        dependencies: Vec::new(),
    };
    let original = store
        .create_item(
            &ctx,
            keyed.clone(),
            Some(board_core::Fingerprint::from_bytes([11; 32])),
        )
        .await?
        .value
        .item;
    let other = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                key: None,
                title: ItemTitle::parse("direct write target")?,
                board: target.id,
                ..keyed.clone()
            },
            None,
        )
        .await?
        .value
        .item;
    store
        .move_item_board(
            &ctx,
            original.id,
            target.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    let key_only = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                board: source.id,
                key: Some("key-before".parse()?),
                title: ItemTitle::parse("key-only update target")?,
                ..keyed.clone()
            },
            Some(board_core::Fingerprint::from_bytes([12; 32])),
        )
        .await?
        .value
        .item;
    let board_only = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                board: third.id,
                key: Some("reserved-key".parse()?),
                title: ItemTitle::parse("board-only update target")?,
                ..keyed
            },
            Some(board_core::Fingerprint::from_bytes([13; 32])),
        )
        .await?
        .value
        .item;
    store.close().await?;

    let connection = Connection::open(&path)?;
    let key = original.key.as_ref().expect("keyed fixture");

    // Each guarded column independently activates the 0028 item update trigger.
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE items SET key=?1 WHERE id=?2",
        params![key.as_str(), key_only.id.to_string()],
    )));
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE items SET board_id=?1 WHERE id=?2",
        params![source.id.to_string(), board_only.id.to_string()],
    )));
    assert_eq!(
        connection.query_row(
            "SELECT key FROM items WHERE id=?",
            [key_only.id.to_string()],
            |row| row.get::<_, Option<String>>(0)
        )?,
        Some("key-before".to_owned())
    );
    assert_eq!(
        connection.query_row(
            "SELECT board_id FROM items WHERE id=?",
            [board_only.id.to_string()],
            |row| row.get::<_, String>(0)
        )?,
        third.id.to_string()
    );
    assert_item_key_alias_writes_refused(&connection, source.id, other.id, target.id, key)?;

    // The 0029 insert guard refuses an alias for a different live key holder.
    assert!(refused_as_key_exists(connection.execute(
        "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?1,?2,?3)",
        params![source.id.to_string(), "key-before", other.id.to_string()],
    )));
    // Each column in UPDATE OF board_id,key,item_id is covered independently.
    connection.execute(
        "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?1,?2,?3)",
        params![target.id.to_string(), "key-before", other.id.to_string()],
    )?;
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE item_key_aliases SET board_id=?1 WHERE board_id=?2 AND key=?3",
        params![source.id.to_string(), target.id.to_string(), "key-before"],
    )));
    connection.execute(
        "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?1,?2,?3)",
        params![
            target.id.to_string(),
            "free-alias-key",
            other.id.to_string()
        ],
    )?;
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE item_key_aliases SET key=?1 WHERE board_id=?2 AND key=?3",
        params!["reserved-key", target.id.to_string(), "free-alias-key"],
    )));
    // The live task may alias its own current key; another item may not take it.
    connection.execute(
        "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?1,?2,?3)",
        params![source.id.to_string(), "key-before", key_only.id.to_string()],
    )?;
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE item_key_aliases SET item_id=?1 WHERE board_id=?2 AND key=?3",
        params![other.id.to_string(), source.id.to_string(), "key-before"],
    )));
    Ok(())
}

/// A trigger refusal maps through `save_item` and rolls the attempted write back.
#[tokio::test(flavor = "multi_thread")]
async fn item_key_alias_trigger_conflict_maps_to_key_exists_and_rolls_back() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("item-key-alias-adapter.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let source = store
        .create_board(&ctx, board_input("adapter-key-source")?)
        .await?
        .value
        .board;
    let target = store
        .create_board(&ctx, board_input("adapter-key-target")?)
        .await?
        .value
        .board;
    let key = ItemKey::parse("adapter-reserved-key")?;
    let live = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: source.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("original live title")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: Some(key.clone()),
                dependencies: Vec::new(),
            },
            Some(board_core::Fingerprint::from_bytes([40; 32])),
        )
        .await?
        .value
        .item;
    let alias_holder = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: target.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("alias holder")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    store.close().await?;

    // Simulate a legacy direct-SQL collision so the item's BEFORE INSERT
    // trigger exercises the store adapter's holder lookup.
    let connection = Connection::open(&path)?;
    connection.execute_batch("DROP TRIGGER item_key_aliases_live_key_insert;")?;
    connection.execute(
        "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?,?,?)",
        params![
            source.id.to_string(),
            key.as_str(),
            alias_holder.id.to_string()
        ],
    )?;
    drop(connection);

    let store = SqliteStore::open(&path)?;
    let before = store.get_item(live.id).await?.value;
    let head = store.head().await?;
    let refused = store
        .update_item(
            &ctx,
            live.id,
            ItemPatch {
                title: Some(ItemTitle::parse("must roll back")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await;
    assert!(
        matches!(refused, Err(StoreError::Conflict(board_core::ConflictReason::KeyExists { item })) if item == alias_holder.id),
        "{refused:?}"
    );
    assert_eq!(store.get_item(live.id).await?.value, before);
    assert_eq!(store.head().await?, head);
    store.close().await?;
    Ok(())
}

/// JSON drift must still produce the alias-side conflict and roll back the move.
#[tokio::test(flavor = "multi_thread")]
async fn move_alias_trigger_conflict_maps_to_key_exists_and_rolls_back() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("move-alias-adapter.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let source = store
        .create_board(&ctx, board_input("drift-source")?)
        .await?
        .value
        .board;
    let target = store
        .create_board(&ctx, board_input("drift-target")?)
        .await?
        .value
        .board;
    let key = ItemKey::parse("adapter-reserved-key")?;
    let live = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: source.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("original live title")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: Some(key.clone()),
                dependencies: Vec::new(),
            },
            Some(board_core::Fingerprint::from_bytes([40; 32])),
        )
        .await?
        .value
        .item;
    let moving = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: source.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("alias holder")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: Some(ItemKey::parse("drift-original-key")?),
                dependencies: Vec::new(),
            },
            Some(board_core::Fingerprint::from_bytes([41; 32])),
        )
        .await?
        .value
        .item;
    store.close().await?;
    // Q8 detects this drift: the move decodes the key from data, not items.key.
    let connection = Connection::open(&path)?;
    connection.execute(
        "UPDATE items SET data=json_set(data,'$.key',?1),card=json_set(card,'$.key',?1) WHERE id=?2",
        params![key.as_str(), moving.id.to_string()],
    )?;
    drop(connection);
    let store = SqliteStore::open(&path)?;
    let before = store.get_item(moving.id).await?.value;
    let head = store.head().await?;
    let refused = store
        .move_item_board(
            &ctx,
            moving.id,
            target.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await;
    assert!(
        matches!(refused, Err(StoreError::Conflict(board_core::ConflictReason::KeyExists { item })) if item == live.id),
        "{refused:?}"
    );
    assert_eq!(store.head().await?, head);
    assert_eq!(store.get_item(moving.id).await?.value, before);
    assert_eq!(before.card.board_id, source.id);
    store.close().await?;
    Ok(())
}

/// Version 25 to 29 adds the alias schema and triggers, keeping data, aliases, the
/// store id, the head and cursors; the triggers fire after the upgrade.
#[tokio::test(flavor = "multi_thread")]
async fn v25_upgrade_adds_alias_triggers_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v25-alias-triggers.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v25-a")?)
        .await?
        .value
        .board;
    let board = store
        .update_board(&ctx, board.id, rename_to("v25-b")?)
        .await?
        .value
        .board;
    let other = store
        .create_board(&ctx, board_input("v25-other")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("kept through alias trigger migration")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    // Remove 0038 through 0026; valid alias data stays in place for the upgrade.
    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute_batch("DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases;")?;
    for trigger in ALIAS_TRIGGERS {
        connection.execute_batch(&format!("DROP TRIGGER {trigger};"))?;
    }
    connection.pragma_update(None, "user_version", 25)?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(upgraded.get_board(board.id).await?.value.board, board);
    assert_eq!(upgraded.get_item(item.id).await?.value.card, item);
    assert_eq!(upgraded.resolve_board(&"v25-a".parse()?).await?, board.id);
    upgraded.check_cursor(&head).await?;
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for trigger in ALIAS_TRIGGERS {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name=?",
                [trigger],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{trigger}"
        );
    }
    assert_eq!(
        connection.query_row("SELECT slug FROM board_aliases", [], |row| row
            .get::<_, String>(0))?,
        "v25-a"
    );
    assert!(refused_as_slug_reserved(connection.execute(
        "UPDATE boards SET slug='v25-a' WHERE id=?",
        [other.id.to_string()],
    )));
    assert!(refused_as_slug_reserved(connection.execute(
        "INSERT INTO board_aliases(slug,board_id) VALUES('v25-other',?)",
        [board.id.to_string()],
    )));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v23_upgrade_adds_event_attribution_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v23-admin-attribution.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v23-attribution")?,
                name: "v23 attribution".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let head = store.head().await?;
    let events = store
        .events_after(
            &Cursor::start(store_id),
            &EventFilter {
                boards: vec![board.id],
                item: None,
                member: None,
            },
            20,
        )
        .await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute_batch(
        "DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; DROP TRIGGER boards_slug_not_alias_insert; DROP TRIGGER boards_slug_not_alias_update; DROP TABLE board_aliases; ALTER TABLE events DROP COLUMN via; PRAGMA user_version=23;",
    )?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    let upgraded_events = upgraded
        .events_after(
            &Cursor::start(store_id),
            &EventFilter {
                boards: vec![board.id],
                item: None,
                member: None,
            },
            20,
        )
        .await?;
    assert_eq!(upgraded_events, events);
    assert!(upgraded_events.iter().all(|event| event.via.is_none()));
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        board_store_sqlite::SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('events') WHERE name='via'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    upgraded.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v26_upgrade_adds_item_aliases_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v26-item-aliases.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("v26-aliases-a")?,
                name: "v26 aliases".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let board = store
        .update_board(&ctx, board.id, rename_to("v26-aliases-b")?)
        .await?
        .value
        .board;
    let other = store
        .create_board(&ctx, board_input("v26-aliases-other")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("kept through item aliases migration")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute_batch(
        "DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; DROP INDEX item_key_aliases_item; DROP TABLE item_key_aliases; DROP INDEX item_aliases_item; DROP TABLE item_aliases; PRAGMA user_version=26;",
    )?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(upgraded.get_board(board.id).await?.value.board, board);
    assert_eq!(upgraded.get_item(item.id).await?.value.card, item);
    assert_eq!(
        upgraded.resolve_board(&"v26-aliases-a".parse()?).await?,
        board.id
    );
    upgraded.check_cursor(&head).await?;
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        board_store_sqlite::SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='item_aliases'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM item_aliases", [], |row| row
            .get::<_, u32>(0))?,
        0
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='item_key_aliases'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row("SELECT COUNT(*) FROM item_key_aliases", [], |row| row
            .get::<_, u32>(0))?,
        0
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='item_aliases_item'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    assert_eq!(
        connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='item_key_aliases_item'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        1
    );
    for trigger in ALIAS_TRIGGERS {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name=?",
                [trigger],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{trigger}"
        );
    }
    assert_eq!(
        connection.query_row("SELECT slug FROM board_aliases", [], |row| row
            .get::<_, String>(0))?,
        "v26-aliases-a"
    );
    assert!(refused_as_slug_reserved(connection.execute(
        "UPDATE boards SET slug='v26-aliases-a' WHERE id=?",
        [other.id.to_string()],
    )));
    assert!(refused_as_slug_reserved(connection.execute(
        "INSERT INTO board_aliases(slug,board_id) VALUES('v26-aliases-other',?)",
        [board.id.to_string()],
    )));
    Ok(())
}

/// Version 27 through 29 adds key-alias write guards without changing stored data.
#[tokio::test(flavor = "multi_thread")]
async fn v27_upgrade_adds_item_key_alias_triggers_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v27-item-key-alias-triggers.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let source = store
        .create_board(&ctx, board_input("v27-key-source")?)
        .await?
        .value
        .board;
    let target = store
        .create_board(&ctx, board_input("v27-key-target")?)
        .await?
        .value
        .board;
    let original = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: source.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("key survives trigger upgrade")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: Some("v27-reserved-key".parse()?),
                dependencies: Vec::new(),
            },
            Some(board_core::Fingerprint::from_bytes([28; 32])),
        )
        .await?
        .value
        .item;
    let other = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: target.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("direct write candidate")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let moved = store
        .move_item_board(
            &ctx,
            original.id,
            target.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    connection.execute_batch(
        "DROP INDEX items_kind_title; DROP INDEX items_board_kind_title; DROP INDEX items_kind_status_changed; DROP INDEX items_board_kind_status_changed; DROP INDEX items_kind_completed; DROP INDEX items_board_kind_completed; DROP INDEX items_kind_updated; DROP INDEX items_board_kind_updated; DROP INDEX items_kind_created; DROP INDEX items_board_kind_created; DROP INDEX items_kind_priority; DROP INDEX items_created_by; DROP TRIGGER item_key_aliases_live_key_insert; DROP TRIGGER item_key_aliases_live_key_update; DROP TRIGGER items_key_alias_reserved_insert; DROP TRIGGER items_key_alias_reserved_update; PRAGMA user_version=27;",
    )?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(upgraded.get_board(source.id).await?.value.board, source);
    assert_eq!(upgraded.get_board(target.id).await?.value.board, target);
    assert_eq!(upgraded.get_item(original.id).await?.value.card, moved);
    let old_key: board_core::ItemRef = "v27-key-source/v27-reserved-key".parse()?;
    assert_eq!(upgraded.resolve_item(&old_key).await?, original.id);
    upgraded.check_cursor(&head).await?;
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT item_id FROM item_key_aliases WHERE board_id=? AND key=?",
            params![source.id.to_string(), "v27-reserved-key"],
            |row| row.get::<_, String>(0)
        )?,
        original.id.to_string()
    );
    for trigger in ITEM_KEY_ALIAS_TRIGGERS {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name=?",
                [trigger],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{trigger}"
        );
    }
    let key = original.key.as_ref().expect("keyed fixture");
    assert_item_key_alias_writes_refused(&connection, source.id, other.id, target.id, key)?;
    Ok(())
}

/// The `0037` indexes, by name, as a current store has them: `0040` replaced
/// `items_status_priority_owner` with `items_status_priority_owner_rank`. To
/// drop them undoes both migrations, and an upgrade runs both again.
const QUERY_GROUPS_INDEXES: [&str; 2] = [
    "items_status_priority_owner_rank",
    "items_board_kind_priority",
];

/// The `0030` indexes, by name. To drop them undoes the migration.
const QUERY_ITEMS_INDEXES: [&str; 6] = [
    "items_kind_updated",
    "items_board_kind_updated",
    "items_kind_created",
    "items_board_kind_created",
    "items_kind_priority",
    "items_created_by",
];

/// The `0031` indexes, by name. To drop them undoes the migration.
const QUERY_ITEMS_ORDER_INDEXES: [&str; 6] = [
    "items_kind_title",
    "items_board_kind_title",
    "items_kind_status_changed",
    "items_board_kind_status_changed",
    "items_kind_completed",
    "items_board_kind_completed",
];

/// Version 28 to the current version adds the `0029` alias-side guards
/// without changing data or cursors.
#[tokio::test(flavor = "multi_thread")]
async fn v28_upgrade_adds_item_key_alias_guard_triggers_preserving_data_and_store_id() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v28-item-key-alias-guard-triggers.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let source = store
        .create_board(&ctx, board_input("v28-key-source")?)
        .await?
        .value
        .board;
    let target = store
        .create_board(&ctx, board_input("v28-key-target")?)
        .await?
        .value
        .board;
    let key = ItemKey::parse("v28-reserved-key")?;
    let original = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: source.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("key survives guard upgrade")?,
                description: Description::parse("existing data")?,
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: Some(key.clone()),
                dependencies: Vec::new(),
            },
            Some(board_core::Fingerprint::from_bytes([29; 32])),
        )
        .await?
        .value
        .item;
    let other = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: target.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("alias update target")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let moved = store
        .move_item_board(
            &ctx,
            original.id,
            target.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    for index in QUERY_ITEMS_ORDER_INDEXES.iter().chain(&QUERY_ITEMS_INDEXES) {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    for trigger in ITEM_KEY_ALIAS_GUARD_TRIGGERS {
        connection.execute_batch(&format!("DROP TRIGGER IF EXISTS {trigger};"))?;
    }
    connection.pragma_update(None, "user_version", 28)?;
    // Fail the second CREATE TRIGGER after the first one has run.
    connection.execute_batch(
        "CREATE TRIGGER item_key_aliases_live_key_update BEFORE UPDATE ON item_key_aliases
         BEGIN SELECT 1; END;",
    )?;
    let snapshot =
        |connection: &Connection| -> rusqlite::Result<Vec<Vec<Vec<rusqlite::types::Value>>>> {
            [
                "meta",
                "events",
                "boards",
                "items",
                "item_aliases",
                "item_key_aliases",
                "hook_cursors",
            ]
            .into_iter()
            .map(|table| {
                let mut statement =
                    connection.prepare(&format!("SELECT * FROM {table} ORDER BY 1"))?;
                let columns = statement.column_count();
                statement
                    .query_map([], |row| {
                        (0..columns).map(|column| row.get(column)).collect()
                    })?
                    .collect()
            })
            .collect()
        };
    let before = snapshot(&connection)?;
    drop(connection);

    assert!(SqliteStore::open(&path).is_err());
    let backup = dir
        .path()
        .join("v28-item-key-alias-guard-triggers.db.pre-29.bak");
    assert!(backup.exists());
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        28
    );
    assert_eq!(connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name='item_key_aliases_live_key_insert'",
        [], |row| row.get::<_, u32>(0),
    )?, 0, "the first trigger must roll back when the second trigger fails");
    // Compare without printing stored rows, which can contain private data.
    assert!(
        snapshot(&connection)? == before,
        "migration failure changed stored rows, identity, head or cursors"
    );
    connection.execute_batch("DROP TRIGGER item_key_aliases_live_key_update;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert!(backup.exists());
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(upgraded.get_board(source.id).await?.value.board, source);
    assert_eq!(upgraded.get_board(target.id).await?.value.board, target);
    assert_eq!(upgraded.get_item(original.id).await?.value.card, moved);
    let old_key: board_core::ItemRef = "v28-key-source/v28-reserved-key".parse()?;
    assert_eq!(upgraded.resolve_item(&old_key).await?, original.id);
    upgraded.check_cursor(&head).await?;
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for trigger in ITEM_KEY_ALIAS_GUARD_TRIGGERS {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='trigger' AND name=?",
                [trigger],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{trigger}"
        );
    }
    assert!(refused_as_key_exists(connection.execute(
        "INSERT INTO item_key_aliases(board_id,key,item_id) VALUES(?1,?2,?3)",
        params![target.id.to_string(), key.as_str(), other.id.to_string()],
    )));
    assert!(refused_as_key_exists(connection.execute(
        "UPDATE item_key_aliases SET board_id=?1,item_id=?2 WHERE board_id=?3 AND key=?4",
        params![
            target.id.to_string(),
            other.id.to_string(),
            source.id.to_string(),
            key.as_str()
        ],
    )));
    assert_eq!(
        connection.query_row(
            "SELECT item_id FROM item_key_aliases WHERE board_id=? AND key=?",
            params![source.id.to_string(), key.as_str()],
            |row| row.get::<_, String>(0)
        )?,
        original.id.to_string()
    );
    Ok(())
}

/// Version 29 to the current version adds the `query_items` indexes and
/// keeps the data, the store id and the cursor. Then `query_items` reads the
/// old rows.
#[tokio::test(flavor = "multi_thread")]
async fn v29_upgrade_adds_query_items_indexes_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v29-query-items.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let board = store
        .create_board(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_input("v29-query")?,
        )
        .await?
        .value
        .board;
    let mut created = Vec::new();
    for (n, priority) in [Priority::Low, Priority::Urgent, Priority::Medium]
        .into_iter()
        .enumerate()
    {
        let now = 20 + i64::try_from(n)?;
        let item = store
            .create_item(
                &WriteCtx {
                    actor: actor.clone(),
                    now: Timestamp(now),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    estimate: None,
                    due: None,
                    creator_level: None,
                    board: board.id,
                    kind: ItemKind::Task,
                    project: None,
                    subscribers: Vec::new(),
                    create_missing: false,
                    title: ItemTitle::parse(&format!("query fixture {n}"))?,
                    description: Description::empty(),
                    status: None,
                    position: Position::Bottom,
                    owner: None,
                    priority,
                    labels: Vec::new(),
                    pull_requests: Vec::new(),
                    links: Vec::new(),
                    fields: board_core::ItemFields::new(),
                    parent: None,
                    key: None,
                    dependencies: Vec::new(),
                },
                None,
            )
            .await?
            .value
            .item;
        created.push(item);
    }
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    for index in QUERY_ITEMS_ORDER_INDEXES.iter().chain(&QUERY_ITEMS_INDEXES) {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    connection.execute_batch("PRAGMA user_version=29;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    for item in &created {
        assert_eq!(upgraded.get_item(item.id).await?.value.card, *item);
    }
    upgraded.check_cursor(&head).await?;
    let page = upgraded
        .query_items(
            board_store::FilterQuery {
                boards: vec![board.id],
                kind: ItemKind::Task,
                filter: board_core::filter::ResolvedFilter::default(),
                order: board_core::filter::QueryOrder::Priority(
                    board_core::filter::Direction::Desc,
                ),
                now: Timestamp(100),
            },
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?;
    assert_eq!(
        page.items.iter().map(|card| card.id).collect::<Vec<_>>(),
        [created[1].id, created[2].id]
    );
    assert!(page.next.is_some());
    assert_eq!(page.cursor, head);
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for index in QUERY_ITEMS_INDEXES {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?",
                [index],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{index}"
        );
    }
    Ok(())
}

/// Version 30 to 31 adds the `title`, `status_changed` and `completed` order
/// indexes and keeps the data, the store id and the cursor. Then each of
/// those orders pages the old rows.
#[tokio::test(flavor = "multi_thread")]
async fn v30_upgrade_adds_query_items_order_indexes_preserving_data_and_store_id() -> TestResult {
    use board_core::filter::{Direction, QueryOrder};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v30-query-items-orders.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = |now: i64| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(10), board_input("v30-orders")?)
        .await?
        .value;
    let done = board
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .expect("a done status")
        .id;
    let mut created = Vec::new();
    for (n, title) in ["delta", "Alpha", "charlie"].into_iter().enumerate() {
        let now = 20 + i64::try_from(n)?;
        let item = store
            .create_item(
                &ctx(now),
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    estimate: None,
                    due: None,
                    creator_level: None,
                    board: board.board.id,
                    kind: ItemKind::Task,
                    project: None,
                    subscribers: Vec::new(),
                    create_missing: false,
                    title: ItemTitle::parse(title)?,
                    description: Description::empty(),
                    status: None,
                    position: Position::Bottom,
                    owner: None,
                    priority: Priority::None,
                    labels: Vec::new(),
                    pull_requests: Vec::new(),
                    links: Vec::new(),
                    fields: board_core::ItemFields::new(),
                    parent: None,
                    key: None,
                    dependencies: Vec::new(),
                },
                None,
            )
            .await?
            .value
            .item;
        created.push(item.id);
    }
    // The first card completes, so `completed` has both of its ranges.
    store
        .move_item(
            &ctx(40),
            created[0],
            MoveTo {
                status: done,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    let mut cards = Vec::new();
    for id in &created {
        cards.push(store.get_item(*id).await?.value.card);
    }
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    downgrade_comment_threads(&connection)?;
    for index in QUERY_ITEMS_ORDER_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    connection.execute_batch("PRAGMA user_version=30;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    for card in &cards {
        assert_eq!(upgraded.get_item(card.id).await?.value.card, *card);
    }
    upgraded.check_cursor(&head).await?;
    // Each order pages one card at a time to the end.
    let (open_low, open_high) = if created[1].to_string() < created[2].to_string() {
        (created[1], created[2])
    } else {
        (created[2], created[1])
    };
    for (order, expected) in [
        (
            QueryOrder::Title(Direction::Asc),
            [created[1], created[2], created[0]],
        ),
        (
            QueryOrder::StatusChanged(Direction::Desc),
            [created[0], created[2], created[1]],
        ),
        (
            QueryOrder::Completed(Direction::Desc),
            [created[0], open_high, open_low],
        ),
    ] {
        let mut listed = Vec::new();
        let mut after = None;
        loop {
            let page = upgraded
                .query_items(
                    board_store::FilterQuery {
                        boards: vec![board.board.id],
                        kind: ItemKind::Task,
                        filter: board_core::filter::ResolvedFilter::default(),
                        order,
                        now: Timestamp(100),
                    },
                    PageRequest { limit: 1, after },
                )
                .await?;
            assert_eq!(page.cursor, head);
            listed.extend(page.items.iter().map(|card| card.id));
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        assert_eq!(listed, expected, "{order}");
    }
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for index in QUERY_ITEMS_ORDER_INDEXES {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?",
                [index],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{index}"
        );
    }
    Ok(())
}

/// One board with `tasks` tasks for the `query_items` budget tests. Every
/// fourth task is complete (in a done status).
async fn budget_fixture(
    store: &SqliteStore,
    slug: &str,
    tasks: i64,
) -> Result<board_core::BoardId, Box<dyn std::error::Error>> {
    let actor = test_actor(store).await?;
    let ctx = |now: i64| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(10), board_input(slug)?)
        .await?
        .value;
    let done = board
        .task_statuses
        .iter()
        .find(|status| status.category == StatusCategory::Done)
        .ok_or("the default statuses have a done status")?
        .id;
    for n in 0..tasks {
        store
            .create_item(
                &ctx(20 + n),
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    estimate: None,
                    due: None,
                    creator_level: None,
                    board: board.board.id,
                    kind: ItemKind::Task,
                    project: None,
                    subscribers: Vec::new(),
                    create_missing: false,
                    title: ItemTitle::parse(&format!("budget task {n}"))?,
                    description: Description::empty(),
                    status: (n % 4 == 0).then_some(done),
                    position: Position::Bottom,
                    owner: None,
                    priority: Priority::None,
                    labels: Vec::new(),
                    pull_requests: Vec::new(),
                    links: Vec::new(),
                    fields: board_core::ItemFields::new(),
                    parent: None,
                    key: None,
                    dependencies: Vec::new(),
                },
                None,
            )
            .await?;
    }
    Ok(board.board.id)
}

/// The steps that a probe saw, in order.
type Seen = Arc<std::sync::Mutex<Vec<board_store_sqlite::test_support::Step>>>;

/// A probe that records each step. At the `nth` check of `target`, it first
/// waits `pause`, so the deadline passes at that check and at no other.
fn watch(
    target: board_store_sqlite::test_support::Step,
    nth: usize,
    pause: std::time::Duration,
) -> (Seen, board_store_sqlite::test_support::Probe) {
    let seen = Seen::default();
    let record = Arc::clone(&seen);
    let probe: board_store_sqlite::test_support::Probe = Arc::new(move |step, _| {
        let count = match record.lock() {
            Ok(mut steps) => {
                steps.push(step);
                steps.iter().filter(|&&seen| seen == target).count()
            }
            Err(_) => 0,
        };
        if step == target && count == nth {
            std::thread::sleep(pause);
        }
    });
    (seen, probe)
}

/// The time budget of a `query_items` page. Each case makes
/// the deadline pass at one check, with a probe that waits there:
///
/// - The checks: the `rank` walk, a keyed range and both `completed`
///   ranges. The tenth of many short segment statements. The small-set
///   probe, the small-set read of `unified` and the second small-set
///   statement of `completed`. A page that resumes from a token. The end
///   of the page's work. The commit. The catalog read of
///   `query_items_in_scope`.
/// - Each page stops at that check, with nothing after it, as
///   `QueryBudget` with a hint. A page that finished its statements after the
///   deadline fails too. The resumed page then runs again from the same
///   token and gives the same page as before.
/// - After the deadline, the progress handler stops a statement on the
///   page's connection. (`query_budget_ends_a_late_lock_wait_at_the_deadline`
///   forces the lock wait.)
/// - Then every pooled connection runs a long statement to its end, with the
///   usual busy timeout: no page left a handler or a short timeout.
#[tokio::test(flavor = "multi_thread")]
async fn query_budget_stops_at_each_check_and_leaves_every_connection_clean() -> TestResult {
    use board_core::filter::{Catalog, CatalogBoard, Direction, QueryOrder, ResolvedFilter};
    use board_store_sqlite::test_support::{self, Step};
    use std::time::Duration;
    const BUDGET: Duration = Duration::from_millis(300);
    const PAUSE: Duration = Duration::from_millis(400);

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("query-budget.db"))?;
    let board = budget_fixture(&store, "query-budget", 40).await?;
    let mut catalog = Catalog::new(None, Timestamp(1_000));
    catalog.boards.push(CatalogBoard {
        id: board,
        slug: "query-budget".into(),
    });
    let none = ResolvedFilter::default();
    // No title matches, so the unified walk reads every segment.
    let nothing = board_core::filter::resolve(
        &board_core::filter::parse("title:nothing-matches-this")?,
        &catalog,
    )?;
    let query = |order, filter: &ResolvedFilter, boards: Vec<board_core::BoardId>| {
        board_store::FilterQuery {
            boards,
            kind: ItemKind::Task,
            filter: filter.clone(),
            order,
            now: Timestamp(1_000),
        }
    };
    let first = |limit| PageRequest { limit, after: None };
    test_support::set_query_budget(&store, BUDGET);

    // The resumed page: page 2 of `updated_desc`, read once with no stop.
    let updated = query(QueryOrder::Updated(Direction::Desc), &none, Vec::new());
    let page_one = store.query_items(updated.clone(), first(5)).await?;
    let resumed = PageRequest {
        limit: 5,
        after: page_one.next.clone(),
    };
    let expected = store.query_items(updated.clone(), resumed.clone()).await?;
    assert!(resumed.after.is_some() && expected.next.is_some());
    // The creator of every task: 40 rows, a small set.
    let creator = page_one.items.first().ok_or("a first page")?.created_by.id;
    let mine = board_core::filter::resolve(
        &board_core::filter::parse("creator:@me")?,
        &Catalog::new(Some(creator), Timestamp(1_000)),
    )?;

    let cases = [
        (
            "the rank walk",
            query(QueryOrder::Rank, &none, vec![board]),
            first(50),
            Step::Segment,
            1,
        ),
        ("a keyed range", updated.clone(), first(5), Step::Keyed, 1),
        (
            "completed, the complete cards",
            query(QueryOrder::Completed(Direction::Desc), &none, Vec::new()),
            first(5),
            Step::CompletedDone,
            1,
        ),
        // Ten complete cards: the page reads the open cards too.
        (
            "completed, the open cards",
            query(QueryOrder::Completed(Direction::Desc), &none, Vec::new()),
            first(50),
            Step::CompletedOpen,
            1,
        ),
        (
            "many short statements",
            query(QueryOrder::Unified, &nothing, Vec::new()),
            first(50),
            Step::Segment,
            10,
        ),
        (
            "the small-set probe",
            query(QueryOrder::Updated(Direction::Desc), &mine, Vec::new()),
            first(5),
            Step::SmallSetProbe,
            1,
        ),
        (
            "the small-set read",
            query(QueryOrder::Unified, &mine, Vec::new()),
            first(5),
            Step::SmallSet,
            1,
        ),
        // Ten complete cards: the small set reads the open cards too.
        (
            "the second small-set statement",
            query(QueryOrder::Completed(Direction::Desc), &mine, Vec::new()),
            first(50),
            Step::SmallSet,
            2,
        ),
        (
            "a resumed page",
            updated.clone(),
            resumed.clone(),
            Step::Keyed,
            1,
        ),
        (
            "the end of the page's work",
            updated.clone(),
            first(5),
            Step::End,
            1,
        ),
        // The commit or the hand-back is late: no success after the
        // deadline.
        (
            "after the commit",
            updated.clone(),
            first(5),
            Step::Commit,
            1,
        ),
    ];
    for (name, query, page, target, nth) in cases {
        let (seen, probe) = watch(target, nth, PAUSE);
        test_support::set_query_probe(&store, Some(probe));
        let result = store.query_items(query, page).await;
        test_support::set_query_probe(&store, None);
        match result {
            Err(StoreError::QueryBudget(message)) => {
                assert!(message.contains("time budget"), "{name}: {message}");
                assert!(message.contains("narrow the filter"), "{name}: {message}");
            }
            other => panic!("{name}: expected a budget stop, got {other:?}"),
        }
        let seen = seen.lock().map_err(|e| e.to_string())?.clone();
        assert_eq!(
            seen.iter().filter(|&&step| step == target).count(),
            nth,
            "{name}: {seen:?}"
        );
        assert_eq!(seen.last(), Some(&target), "{name}: stops there: {seen:?}");
    }
    // The client sends the same token again and gets the same page.
    let again = store.query_items(updated.clone(), resumed).await?;
    assert_eq!(again, expected, "the resumed page after a stop");

    // The catalog read is inside the budget.
    let (seen, probe) = watch(Step::Catalog, 1, PAUSE);
    test_support::set_query_probe(&store, Some(probe));
    let scoped = store
        .query_items_in_scope(
            board_store::CatalogQuery {
                boards: None,
                member: None,
                statuses: false,
                labels: false,
                item_names: std::collections::BTreeSet::new(),
            },
            Box::new(move |scope| {
                Ok(board_store::FilterQuery {
                    boards: scope.boards.iter().map(|board| board.id).collect(),
                    kind: ItemKind::Task,
                    filter: ResolvedFilter::default(),
                    order: QueryOrder::Updated(Direction::Desc),
                    now: Timestamp(1_000),
                })
            }),
            first(5),
        )
        .await;
    test_support::set_query_probe(&store, None);
    assert!(
        matches!(
            scoped,
            Err(board_store::ScopedQueryError::Store(
                StoreError::QueryBudget(_)
            ))
        ),
        "{scoped:?}"
    );
    assert_eq!(*seen.lock().map_err(|e| e.to_string())?, [Step::Catalog]);

    // On the page's connection: after the deadline, the handler stops a
    // long statement.
    let checked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&checked);
    test_support::set_query_probe(
        &store,
        Some(Arc::new(move |step, connection: &Connection| {
            if step != Step::Keyed {
                return;
            }
            std::thread::sleep(PAUSE);
            let long = connection.query_row(
                "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<5000000) SELECT count(*) FROM c",
                [],
                |row| row.get::<_, i64>(0),
            );
            let interrupted = matches!(
                long.as_ref()
                    .err()
                    .and_then(rusqlite::Error::sqlite_error_code),
                Some(rusqlite::ErrorCode::OperationInterrupted)
            );
            if let Ok(mut checked) = record.lock() {
                checked.push(interrupted);
            }
        })),
    );
    let stopped = store.query_items(updated.clone(), first(5)).await;
    test_support::set_query_probe(&store, None);
    assert!(
        matches!(stopped, Err(StoreError::QueryBudget(_))),
        "{stopped:?}"
    );
    let checked = checked.lock().map_err(|e| e.to_string())?.clone();
    let [interrupted] = checked.as_slice() else {
        panic!("one keyed check: {checked:?}");
    };
    assert!(
        *interrupted,
        "the handler stops a statement after the deadline"
    );

    // Every connection, also those of the stopped pages, is clean.
    let readers = test_support::on_every_reader(&store, |connection| {
        let count: i64 = connection
            .query_row(
                "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM c WHERE n<200000) SELECT count(*) FROM c",
                [],
                |row| row.get(0),
            )
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        let timeout: i64 = connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        Ok((count, timeout))
    })
    .await?;
    assert_eq!(readers, vec![(200_000, 5_000); 5]);

    // With the production budget, the same pages run to their end.
    test_support::set_query_budget(
        &store,
        Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS),
    );
    let page = store.query_items(updated, first(5)).await?;
    assert_eq!(page.items.len(), 5);
    let none_match = store
        .query_items(query(QueryOrder::Unified, &nothing, Vec::new()), first(50))
        .await?;
    assert_eq!(none_match.items, Vec::new());
    let small = store
        .query_items(query(QueryOrder::Unified, &mine, Vec::new()), first(50))
        .await?;
    assert_eq!(small.items.len(), 40);
    Ok(())
}

/// Each page of a small-set test read: its ids and its next token.
type SmallSetPages = Vec<(Vec<board_core::ItemId>, Option<board_core::PageToken>)>;

/// Reads every page of `query`. Page `n` first sets the small-set cap to
/// `caps[n % caps.len()]`, so a token of one path can continue in the other.
async fn small_set_pages(
    store: &SqliteStore,
    query: &board_store::FilterQuery,
    limit: u32,
    caps: &[usize],
) -> Result<SmallSetPages, Box<dyn std::error::Error>> {
    let mut pages = Vec::new();
    let mut after = None;
    for n in 0..500 {
        board_store_sqlite::test_support::set_query_small_set_cap(store, caps[n % caps.len()]);
        let page = store
            .query_items(query.clone(), PageRequest { limit, after })
            .await?;
        let ids = page.items.iter().map(|card| card.id).collect();
        // The token goes into the result and into the next request.
        pages.push((ids, page.next.clone()));
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(pages),
        }
    }
    Err("the query never ended: a token repeats a page".into())
}

/// The probe counts at most `QUERY_SMALL_SET_PROBES` (8) candidates.
/// The filter has 9 candidates: the same
/// `label:common` condition 8 times, then `owner:@rare`. The test size cap
/// is 4. Each label candidate has 16 entries, more than the cap. The owner
/// has 3 tasks, so the 9th candidate would fit.
///
/// - Each page counts exactly 8 candidates ([`Step::SmallSetProbe`]). It
///   reads no small set ([`Step::SmallSet`]): the page never counts the 9th
///   candidate, so it uses the walk or the keyed range.
/// - The orders are `updated_desc`, `unified` and `rank`, in pages of 1, 2
///   and 50. The pages and tokens are the same as for the same filter in
///   OR groups, which never reads a small set.
#[tokio::test(flavor = "multi_thread")]
async fn the_probe_counts_at_most_eight_candidates() -> TestResult {
    use board_core::filter::{Catalog, Direction, QueryOrder, ResolvedFilter, ResolvedTerm};
    use board_store_sqlite::test_support::{self, Step};
    const SIZE_CAP: usize = 4;

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("probe-cap.db"))?;
    let actor = test_actor(&store).await?;
    let ctx = |actor: &ActorRef, now: i64| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let rare = fixture_actor(&store, "probe-rare", 50, 11).await?;
    let rare_id = rare.id().ok_or("an agent actor")?;
    let mut catalog = Catalog::new(None, Timestamp(1_000));
    catalog.agents.insert("@rare".into(), rare_id);
    let mut boards = Vec::new();
    for slug in ["probe-cap-b", "probe-cap-a"] {
        let board = store
            .create_board(&ctx(&actor, 10), board_input(slug)?)
            .await?
            .value;
        store.join_board(&ctx(&rare, 12), board.board.id).await?;
        let label = store
            .create_label(
                &ctx(&actor, 13),
                board.board.id,
                board_core::NewLabel {
                    name: board_core::LabelName::parse("common")?,
                    color: None,
                    description: None,
                    group: None,
                    applies_to: board_core::LabelAppliesTo::Any,
                },
            )
            .await?
            .value;
        catalog.labels.push(board_core::filter::CatalogLabel {
            id: label.id,
            name: "common".into(),
            group: None,
        });
        boards.push(board);
    }
    // 12 tasks on each board. `common` is on 8 of them (16 entries). The
    // rare owner has tasks 1 and 5 of the first board and task 2 of the
    // second board, and each of them has `common`.
    let mut now = 20;
    for (b, board) in boards.iter().enumerate() {
        for n in 0..12 {
            now += 1;
            let owned = matches!((b, n), (0, 1 | 5) | (1, 2));
            store
                .create_item(
                    &ctx(&actor, now),
                    NewItem {
                        appearance: board_core::appearance::ProjectAppearance::default(),
                        estimate: None,
                        due: None,
                        creator_level: None,
                        board: board.board.id,
                        kind: ItemKind::Task,
                        project: None,
                        subscribers: Vec::new(),
                        create_missing: false,
                        title: ItemTitle::parse(&format!("probe {n}"))?,
                        description: Description::empty(),
                        status: Some(board.task_statuses[n % board.task_statuses.len()].id),
                        position: Position::Bottom,
                        owner: owned.then_some(rare_id),
                        priority: Priority::ALL[n % Priority::ALL.len()],
                        labels: if n % 3 == 0 {
                            Vec::new()
                        } else {
                            vec![board_core::LabelRef::parse("common")?]
                        },
                        pull_requests: Vec::new(),
                        links: Vec::new(),
                        fields: board_core::ItemFields::new(),
                        parent: None,
                        key: None,
                        dependencies: Vec::new(),
                    },
                    None,
                )
                .await?;
        }
    }

    let term = |text: &str| -> Result<ResolvedTerm, Box<dyn std::error::Error>> {
        let filter = board_core::filter::resolve(&board_core::filter::parse(text)?, &catalog)?;
        filter
            .all
            .into_iter()
            .next()
            .ok_or_else(|| "one term".into())
    };
    // Built directly: the parser keeps each condition, but the test must
    // not depend on it.
    let mut all = vec![term("label:common")?; 8];
    all.push(term("owner:@rare")?);
    let filter = ResolvedFilter { all };
    let walk = ResolvedFilter {
        all: filter
            .all
            .iter()
            .map(|term| match term {
                ResolvedTerm::Condition(condition) => ResolvedTerm::Any {
                    any: vec![condition.clone(), condition.clone()],
                },
                other @ ResolvedTerm::Any { .. } => other.clone(),
            })
            .collect(),
    };

    let seen = Seen::default();
    let record = Arc::clone(&seen);
    test_support::set_query_probe(
        &store,
        Some(Arc::new(move |step, _| {
            if let Ok(mut steps) = record.lock() {
                steps.push(step);
            }
        })),
    );
    let steps = |seen: &Seen| -> Result<Vec<Step>, Box<dyn std::error::Error>> {
        let mut steps = seen.lock().map_err(|e| e.to_string())?;
        Ok(std::mem::take(&mut *steps))
    };
    test_support::set_query_small_set_cap(&store, SIZE_CAP);
    // The test checks the probe cap, not the time budget: a loaded machine
    // must not stop a page at the production budget.
    test_support::set_query_budget(&store, std::time::Duration::from_secs(60));
    for (order, scope) in [
        (QueryOrder::Updated(Direction::Desc), Vec::new()),
        (QueryOrder::Unified, Vec::new()),
        (QueryOrder::Rank, vec![boards[0].board.id]),
    ] {
        let query = board_store::FilterQuery {
            boards: scope.clone(),
            kind: ItemKind::Task,
            filter: filter.clone(),
            order,
            now: Timestamp(1_000),
        };
        let usual = board_store::FilterQuery {
            filter: walk.clone(),
            ..query.clone()
        };
        for limit in [1, 2, 50] {
            let expected = small_set_pages(&store, &usual, limit, &[SIZE_CAP]).await?;
            steps(&seen)?;
            assert!(
                !expected.is_empty() && !expected[0].0.is_empty(),
                "{order}: some tasks match"
            );
            // Page by page, so each page's steps are its own.
            let mut got = Vec::new();
            let mut after = None;
            loop {
                let page = store
                    .query_items(query.clone(), PageRequest { limit, after })
                    .await?;
                let read = steps(&seen)?;
                let probes = read
                    .iter()
                    .filter(|step| **step == Step::SmallSetProbe)
                    .count();
                assert_eq!(probes, 8, "{order}: 8 counts, not 9: {read:?}");
                assert!(
                    !read.contains(&Step::SmallSet),
                    "{order}: no small set: {read:?}"
                );
                got.push((
                    page.items.iter().map(|card| card.id).collect::<Vec<_>>(),
                    page.next.clone(),
                ));
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            assert_eq!(got, expected, "{order}: pages and tokens of {limit}");
        }
    }
    test_support::set_query_probe(&store, None);
    Ok(())
}

/// Codex re-check of #140: the small-set read must use the range that the
/// probe counted. Two `owner` conditions name a rare list and a list with a
/// common owner: `owner:@rare-a,@rare-b,@rare-c owner:@rare-b,@common`.
/// The probe counts the first list (4 tasks). If the read let SQLite take
/// the second list as its index range, it would walk the common owner's
/// 400 tasks.
///
/// - The test counts the virtual-machine steps of the small-set read. A
///   trace callback on each pooled read connection gets each statement
///   when it ends, with its step count (`SQLITE_STMTSTATUS_VM_STEP`). It
///   adds the steps of each statement that reads `items_owner`, except the
///   probe's count.
/// - Each order (a keyed order, `unified`, `rank`) lists the tasks of
///   `@rare-b` from the small set. Its steps stay within two times the
///   steps of the first list alone, which reads the same 4 index entries.
#[tokio::test(flavor = "multi_thread")]
async fn a_small_set_reads_only_the_counted_range() -> TestResult {
    use board_core::filter::{Catalog, Direction, QueryOrder};
    use board_store_sqlite::test_support;
    use rusqlite::{
        StatementStatus,
        trace::{TraceEvent, TraceEventCodes},
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("counted-range.db"))?;
    // The test counts steps, not time: a loaded machine must not stop a page
    // at the production budget.
    test_support::set_query_budget(&store, std::time::Duration::from_secs(60));
    let actor = test_actor(&store).await?;
    let ctx = |actor: &ActorRef, now: i64| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(&actor, 10), board_input("counted-range")?)
        .await?
        .value;
    let mut catalog = Catalog::new(None, Timestamp(1_000));
    let mut owners = Vec::new();
    for (n, name) in ["rare-a", "rare-b", "rare-c", "common"].iter().enumerate() {
        let owner = fixture_actor(&store, name, 40 + u8::try_from(n)?, 11).await?;
        store.join_board(&ctx(&owner, 12), board.board.id).await?;
        let id = owner.id().ok_or("an agent actor")?;
        catalog.agents.insert(format!("@{name}"), id);
        owners.push(id);
    }
    // rare-a 1, rare-b 2, rare-c 1 and common 400 tasks.
    let counts = [1, 2, 1, 400];
    let mut now = 20;
    let mut rare_b = Vec::new();
    for (owner, count) in owners.iter().zip(counts) {
        for n in 0..count {
            now += 1;
            let card = store
                .create_item(
                    &ctx(&actor, now),
                    NewItem {
                        appearance: board_core::appearance::ProjectAppearance::default(),
                        estimate: None,
                        due: None,
                        creator_level: None,
                        board: board.board.id,
                        kind: ItemKind::Task,
                        project: None,
                        subscribers: Vec::new(),
                        create_missing: false,
                        title: ItemTitle::parse(&format!("counted {n}"))?,
                        description: Description::empty(),
                        status: Some(board.task_statuses[n % board.task_statuses.len()].id),
                        position: Position::Bottom,
                        owner: Some(*owner),
                        priority: Priority::ALL[n % Priority::ALL.len()],
                        labels: Vec::new(),
                        pull_requests: Vec::new(),
                        links: Vec::new(),
                        fields: board_core::ItemFields::new(),
                        parent: None,
                        key: None,
                        dependencies: Vec::new(),
                    },
                    None,
                )
                .await?
                .value
                .item;
            if *owner == owners[1] {
                rare_b.push(card.id);
            }
        }
    }

    // Each statement text runs once in this test, so a statement's step
    // count is the count of that one run.
    let steps = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&steps);
    test_support::on_every_reader(&store, move |connection| {
        let counter = Arc::clone(&counter);
        connection
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_PROFILE,
                Some(move |event: TraceEvent<'_>| {
                    if let TraceEvent::Profile(statement, _) = event {
                        let sql = statement.sql();
                        if sql.contains("items_owner") && !sql.starts_with("SELECT count(*)") {
                            let step = statement.get_status(StatementStatus::VmStep);
                            counter.fetch_add(u64::try_from(step).unwrap_or(0), Ordering::Relaxed);
                        }
                    }
                }),
            )
            .map_err(|e| StoreError::Internal(e.to_string()))
    })
    .await?;

    let rare = board_core::filter::resolve(
        &board_core::filter::parse("owner:@rare-a,@rare-b,@rare-c")?,
        &catalog,
    )?;
    let both = board_core::filter::resolve(
        &board_core::filter::parse("owner:@rare-a,@rare-b,@rare-c owner:@rare-b,@common")?,
        &catalog,
    )?;
    for (order, boards) in [
        (QueryOrder::Updated(Direction::Desc), Vec::new()),
        (QueryOrder::Unified, Vec::new()),
        (QueryOrder::Rank, vec![board.board.id]),
    ] {
        let mut work = Vec::new();
        for (with_common, filter) in [(false, &rare), (true, &both)] {
            let query = board_store::FilterQuery {
                boards: boards.clone(),
                kind: ItemKind::Task,
                filter: filter.clone(),
                order,
                now: Timestamp(1_000),
            };
            let before = steps.load(Ordering::Relaxed);
            let page = store
                .query_items(
                    query,
                    PageRequest {
                        limit: 50,
                        after: None,
                    },
                )
                .await?;
            work.push(steps.load(Ordering::Relaxed) - before);
            if with_common {
                let mut ids: Vec<_> = page.items.iter().map(|card| card.id).collect();
                ids.sort_unstable();
                let mut expected = rare_b.clone();
                expected.sort_unstable();
                assert_eq!(ids, expected, "{order}: the tasks of @rare-b");
            } else {
                assert_eq!(page.items.len(), 4, "{order}: the rare list");
            }
        }
        let [alone, with_common] = work[..] else {
            return Err("two pages".into());
        };
        assert!(alone > 0, "{order}: the page reads the small set");
        assert!(
            with_common <= alone.saturating_mul(2),
            "{order}: {with_common} steps with the common owner, {alone} for the rare list alone"
        );
    }
    test_support::on_every_reader(&store, |connection| {
        connection
            .trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
            .map_err(|e| StoreError::Internal(e.to_string()))
    })
    .await?;
    Ok(())
}

/// Review runs 1 and 2 of #140: a label candidate binds its label ids two
/// times in the small-set read, so a wide label filter must skip the small
/// set and use the present path, not fail on the bound-value limit.
#[test]
fn a_wide_label_filter_skips_the_small_set() {
    use board_core::filter::{
        FilterField, FilterOp, PredicateClass, QueryOrder, ResolvedCondition, ResolvedFilter,
        ResolvedTerm, ResolvedValues,
    };
    let labels = |count: usize| board_store::FilterQuery {
        boards: Vec::new(),
        kind: ItemKind::Task,
        filter: ResolvedFilter {
            all: vec![ResolvedTerm::Condition(ResolvedCondition {
                field: FilterField::Label,
                key: None,
                op: FilterOp::IncludesAny,
                values: ResolvedValues::Labels(vec![
                    (0..count).map(|_| board_core::LabelId::new()).collect(),
                ]),
                class: PredicateClass::Card,
            })],
        },
        order: QueryOrder::Unified,
        now: Timestamp(0),
    };
    for (count, fits) in [(100, true), (3_000, true), (5_000, false), (10_000, false)] {
        assert_eq!(
            board_store_sqlite::test_support::small_set_candidates_fit(&labels(count)),
            [fits],
            "{count} label ids"
        );
    }
}

/// The cap of the small-set path, with a small cap (`CAP`)
/// and a rare owner on two boards:
///
/// - With `CAP` tasks of the owner, each page reads the small set
///   ([`Step::SmallSet`]). With `CAP + 1` tasks, the probe counts past the
///   cap and the page uses the walk or the keyed range. The steps that the
///   probe sees show the path.
/// - In both cases, each order reads pages of 1, 2, 3 and 50. Each read
///   gives the same pages and tokens as the same filter in an OR group. The
///   OR group never reads a small set. The pages list each task of the
///   owner one time: they skip and repeat no row at a page boundary.
/// - A token of one path continues in the other. The cap changes at each
///   page, so the pages change between the small set and the walk.
#[tokio::test(flavor = "multi_thread")]
async fn query_small_set_cap_boundary_gives_the_same_pages() -> TestResult {
    use board_core::filter::{Catalog, Direction, QueryOrder, ResolvedFilter, ResolvedTerm};
    use board_store_sqlite::test_support::{self, Step};
    use std::collections::HashSet;
    const CAP: usize = 6;

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("small-set.db"))?;
    let actor = test_actor(&store).await?;
    let owner = actor.id().ok_or("an agent actor")?;
    let ctx = |now: i64| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    // Created out of slug order, so creation order is not the board order.
    let mut boards = Vec::new();
    for slug in ["small-set-b", "small-set-a"] {
        boards.push(
            store
                .create_board(&ctx(10), board_input(slug)?)
                .await?
                .value,
        );
    }
    let titles = ["Beta", "beta", "alpha", "Gamma"];
    let create = async |board: &board_store::BoardWithStatuses,
                        n: usize,
                        owned: bool|
           -> Result<(), Box<dyn std::error::Error>> {
        let now = 20 + i64::try_from(n / 2)?;
        store
            .create_item(
                &ctx(now),
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    estimate: None,
                    due: None,
                    creator_level: None,
                    board: board.board.id,
                    kind: ItemKind::Task,
                    project: None,
                    subscribers: Vec::new(),
                    create_missing: false,
                    title: ItemTitle::parse(&format!("{} {n}", titles[n % titles.len()]))?,
                    description: Description::empty(),
                    status: Some(board.task_statuses[n % board.task_statuses.len()].id),
                    position: Position::Bottom,
                    owner: owned.then_some(owner),
                    priority: Priority::ALL[n % Priority::ALL.len()],
                    labels: Vec::new(),
                    pull_requests: Vec::new(),
                    links: Vec::new(),
                    fields: board_core::ItemFields::new(),
                    parent: None,
                    key: None,
                    dependencies: Vec::new(),
                },
                None,
            )
            .await?;
        Ok(())
    };
    // 40 tasks. The owner has every seventh task: `CAP` tasks.
    for n in 0..40 {
        create(&boards[n % 2], n, n % 7 == 3).await?;
    }

    let filter = board_core::filter::resolve(
        &board_core::filter::parse("owner:@me")?,
        &Catalog::new(Some(owner), Timestamp(1_000)),
    )?;
    let twin = ResolvedFilter {
        all: filter
            .all
            .iter()
            .map(|term| match term {
                ResolvedTerm::Condition(condition) => ResolvedTerm::Any {
                    any: vec![condition.clone(), condition.clone()],
                },
                other @ ResolvedTerm::Any { .. } => other.clone(),
            })
            .collect(),
    };
    let mut scopes = vec![(QueryOrder::Unified, Vec::new())];
    for d in [Direction::Asc, Direction::Desc] {
        for order in [
            QueryOrder::Priority(d),
            QueryOrder::Created(d),
            QueryOrder::Updated(d),
            QueryOrder::StatusChanged(d),
            QueryOrder::Title(d),
            QueryOrder::Completed(d),
        ] {
            scopes.push((order, Vec::new()));
        }
    }
    for board in &boards {
        scopes.push((QueryOrder::Rank, vec![board.board.id]));
    }

    let seen = Seen::default();
    let record = Arc::clone(&seen);
    test_support::set_query_probe(
        &store,
        Some(Arc::new(move |step, _| {
            if let Ok(mut steps) = record.lock() {
                steps.push(step);
            }
        })),
    );
    let steps = |seen: &Seen| -> Result<Vec<Step>, Box<dyn std::error::Error>> {
        let mut steps = seen.lock().map_err(|e| e.to_string())?;
        Ok(std::mem::take(&mut *steps))
    };
    let usual = [
        Step::Segment,
        Step::Keyed,
        Step::CompletedDone,
        Step::CompletedOpen,
    ];
    for matches in [CAP, CAP + 1] {
        if matches > CAP {
            // One more task of the owner: `CAP + 1`.
            create(&boards[0], 40, true).await?;
        }
        for (order, scope) in &scopes {
            let query = board_store::FilterQuery {
                boards: scope.clone(),
                kind: ItemKind::Task,
                filter: filter.clone(),
                order: *order,
                now: Timestamp(1_000),
            };
            let walk = board_store::FilterQuery {
                filter: twin.clone(),
                ..query.clone()
            };
            let name = format!("{matches} matches, {order} {scope:?}");
            for limit in [1, 2, 3, 50] {
                steps(&seen)?;
                let expected = small_set_pages(&store, &walk, limit, &[CAP]).await?;
                let walked = steps(&seen)?;
                assert!(
                    !walked.contains(&Step::SmallSetProbe),
                    "{name}: an OR group never probes: {walked:?}"
                );
                let ids: Vec<_> = expected.iter().flat_map(|(ids, _)| ids.clone()).collect();
                let unique: HashSet<_> = ids.iter().collect();
                assert_eq!(unique.len(), ids.len(), "{name}: no repeated row");
                if scope.is_empty() {
                    assert_eq!(ids.len(), matches, "{name}: no skipped row");
                }

                let got = small_set_pages(&store, &query, limit, &[CAP]).await?;
                let read = steps(&seen)?;
                assert_eq!(got, expected, "{name}: pages and tokens of {limit}");
                if matches <= CAP {
                    assert!(read.contains(&Step::SmallSet), "{name}: {read:?}");
                    assert!(
                        !read.iter().any(|step| usual.contains(step)),
                        "{name}: only the small set: {read:?}"
                    );
                } else {
                    assert!(read.contains(&Step::SmallSetProbe), "{name}: {read:?}");
                    assert!(!read.contains(&Step::SmallSet), "{name}: {read:?}");
                }

                // A token of one path continues in the other.
                let small = if matches <= CAP { CAP } else { CAP + 1 };
                for caps in [[small, 0], [0, small]] {
                    let mixed = small_set_pages(&store, &query, limit, &caps).await?;
                    let read = steps(&seen)?;
                    let mixed: Vec<_> = mixed.into_iter().flat_map(|(ids, _)| ids).collect();
                    assert_eq!(mixed, ids, "{name}: caps {caps:?}, pages of {limit}");
                    if expected.len() > 1 {
                        assert!(
                            read.contains(&Step::SmallSet)
                                && read.iter().any(|step| usual.contains(step)),
                            "{name}: both paths: {read:?}"
                        );
                    }
                }
            }
        }
    }
    test_support::set_query_probe(&store, None);
    Ok(())
}

/// A grouped read or a facet count, for the budget test.
enum GroupedCall {
    Groups(board_store::GroupQuery),
    Facets(board_store::FilterQuery, board_core::filter::Grouping),
}

impl GroupedCall {
    /// Runs the call. The result is only `Ok` or the store's error.
    async fn run(&self, store: &SqliteStore) -> Result<(), StoreError> {
        let page = PageRequest {
            limit: 5,
            after: None,
        };
        match self {
            Self::Groups(request) => store.query_groups(request.clone(), page).await.map(drop),
            Self::Facets(query, property) => store
                .facet_counts(query.clone(), property.clone())
                .await
                .map(drop),
        }
    }
}

/// Grouped reads and facet counts have the guarantees of a `query_items`
/// page:
///
/// - A probe waits at one check, so the deadline passes there. The read
///   stops at that check, with nothing after it, as `QueryBudget`. The
///   checks:
///   - the count of the groups, and the count of the pairs of a
///     sub-grouping
///   - the first page of the first group, and of the second group
///   - each of the three facet count statements
///   - the end of the work
/// - The catalog read of `query_groups_in_scope` and
///   `facet_counts_in_scope` is inside the budget.
/// - A grouped read and a facet count take a query permit. When two pages
///   hold both permits, they wait and stop at the deadline. A read without
///   a budget still gets a connection.
#[tokio::test(flavor = "multi_thread")]
async fn grouped_reads_stop_at_each_check_and_take_a_query_permit() -> TestResult {
    use board_core::filter::{Direction, Grouping, QueryOrder, ResolvedFilter};
    use board_store_sqlite::test_support::{self, Step};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    const BUDGET: Duration = Duration::from_millis(300);
    const PAUSE: Duration = Duration::from_millis(400);

    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("grouped-budget.db"))?);
    // Two non-empty statuses: the first status and the done status.
    let board = budget_fixture(&store, "grouped-budget", 40).await?;
    let query = board_store::FilterQuery {
        boards: vec![board],
        kind: ItemKind::Task,
        filter: ResolvedFilter::default(),
        order: QueryOrder::Updated(Direction::Desc),
        now: Timestamp(1_000),
    };
    let groups = |group_by, sub_group_by| {
        GroupedCall::Groups(board_store::GroupQuery {
            query: query.clone(),
            group_by,
            sub_group_by,
        })
    };
    let by_status = groups(Grouping::Status, None);
    let facets = GroupedCall::Facets(query.clone(), Grouping::Status);
    test_support::set_query_budget(&store, BUDGET);

    let cases = [
        ("the count of the groups", &by_status, Step::GroupCount, 1),
        (
            "the count of the pairs",
            &groups(Grouping::StatusCategory, Some(Grouping::Priority)),
            Step::GroupCount,
            2,
        ),
        ("the first group's page", &by_status, Step::GroupPage, 1),
        ("the second group's page", &by_status, Step::GroupPage, 2),
        ("the end of a grouped read", &by_status, Step::End, 1),
        ("the facet values", &facets, Step::FacetCount, 1),
        ("the total of the filter", &facets, Step::FacetCount, 2),
        ("the total of the scope", &facets, Step::FacetCount, 3),
        ("the end of the facet counts", &facets, Step::End, 1),
    ];
    for (name, call, target, nth) in cases {
        let (seen, probe) = watch(target, nth, PAUSE);
        test_support::set_query_probe(&store, Some(probe));
        let result = call.run(&store).await;
        test_support::set_query_probe(&store, None);
        match result {
            Err(StoreError::QueryBudget(message)) => {
                assert!(message.contains("time budget"), "{name}: {message}");
            }
            other => panic!("{name}: expected a budget stop, got {other:?}"),
        }
        let seen = seen.lock().map_err(|e| e.to_string())?.clone();
        assert_eq!(
            seen.iter().filter(|&&step| step == target).count(),
            nth,
            "{name}: {seen:?}"
        );
        assert_eq!(seen.last(), Some(&target), "{name}: stops there: {seen:?}");
    }

    // The catalog read of each scoped read is inside the budget.
    let every_board = board_store::CatalogQuery {
        boards: None,
        member: None,
        statuses: false,
        labels: false,
        item_names: std::collections::BTreeSet::new(),
    };
    let (seen, probe) = watch(Step::Catalog, 1, PAUSE);
    test_support::set_query_probe(&store, Some(probe));
    let request = board_store::GroupQuery {
        query: query.clone(),
        group_by: Grouping::Status,
        sub_group_by: None,
    };
    let grouped = store
        .query_groups_in_scope(
            every_board.clone(),
            Box::new(move |_| Ok(request)),
            PageRequest {
                limit: 5,
                after: None,
            },
        )
        .await;
    test_support::set_query_probe(&store, None);
    assert!(
        matches!(
            grouped,
            Err(board_store::ScopedQueryError::Store(
                StoreError::QueryBudget(_)
            ))
        ),
        "{grouped:?}"
    );
    assert_eq!(*seen.lock().map_err(|e| e.to_string())?, [Step::Catalog]);
    let (seen, probe) = watch(Step::Catalog, 1, PAUSE);
    test_support::set_query_probe(&store, Some(probe));
    let request = board_store::FacetQuery {
        query: query.clone(),
        property: Grouping::Status,
    };
    let counted = store
        .facet_counts_in_scope(every_board, Box::new(move |_| Ok(request)))
        .await;
    test_support::set_query_probe(&store, None);
    assert!(
        matches!(
            counted,
            Err(board_store::ScopedQueryError::Store(
                StoreError::QueryBudget(_)
            ))
        ),
        "{counted:?}"
    );
    assert_eq!(*seen.lock().map_err(|e| e.to_string())?, [Step::Catalog]);

    // Two `query_items` pages hold both query permits, in a probe at their
    // keyed statement.
    test_support::set_query_budget(&store, Duration::from_secs(30));
    let shared = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let gate = Gate(Arc::clone(&shared));
    let inside = Arc::new(AtomicUsize::new(0));
    let now_inside = Arc::clone(&inside);
    test_support::set_query_probe(
        &store,
        Some(Arc::new(move |step, _| {
            if step == Step::Keyed {
                now_inside.fetch_add(1, Ordering::SeqCst);
                Gate::wait(&shared);
                now_inside.fetch_sub(1, Ordering::SeqCst);
            }
        })),
    );
    let mut pages = Vec::new();
    for _ in 0..2 {
        let (store, query) = (Arc::clone(&store), query.clone());
        pages.push(tokio::spawn(async move {
            store
                .query_items(
                    query,
                    PageRequest {
                        limit: 5,
                        after: None,
                    },
                )
                .await
        }));
    }
    let started = std::time::Instant::now();
    while inside.load(Ordering::SeqCst) < 2 && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        inside.load(Ordering::SeqCst),
        2,
        "two pages hold the permits"
    );
    // Two connections are free, but a grouped read and a facet count wait
    // for a query permit and stop at the deadline. They never ran, so the
    // stop is `QueryBusy` (PR F).
    test_support::set_query_budget(&store, Duration::from_millis(200));
    for (name, call) in [
        ("a grouped read", &by_status),
        ("the facet counts", &facets),
    ] {
        let stopped = tokio::time::timeout(Duration::from_secs(5), call.run(&store))
            .await
            .map_err(|_| format!("{name}: the wait did not count against the budget"))?;
        assert!(
            matches!(stopped, Err(StoreError::QueryBusy(_))),
            "{name}: {stopped:?}"
        );
    }
    // `get_board_view`, `list_items`, `find_items`, and `list_comments` all
    // take a query permit under the page budget.
    let first_item = store
        .resolve_item(&board_core::ItemRef::Number(
            board_core::BoardRef::Id(board),
            1,
        ))
        .await?;
    let busy_view = tokio::time::timeout(
        Duration::from_secs(5),
        store.get_board_view(board, ItemKind::Task, 50, None),
    )
    .await
    .map_err(|_| "get_board_view wait did not count against the budget")?;
    assert!(
        matches!(busy_view, Err(StoreError::QueryBusy(_))),
        "get_board_view: {busy_view:?}"
    );
    let item_query: board_core::input::ItemQuery =
        serde_json::from_value(serde_json::json!({ "board": board, "kind": "task" }))?;
    let busy_list = tokio::time::timeout(
        Duration::from_secs(5),
        store.list_items(item_query, PageRequest::first()),
    )
    .await
    .map_err(|_| "list_items wait did not count against the budget")?;
    assert!(
        matches!(busy_list, Err(StoreError::QueryBusy(_))),
        "list_items: {busy_list:?}"
    );
    let busy_find = tokio::time::timeout(
        Duration::from_secs(5),
        store.find_items(
            board_store::FindItemsQuery::from_search(board_store::ItemSearch::default()),
            PageRequest::first(),
        ),
    )
    .await
    .map_err(|_| "find_items wait did not count against the budget")?;
    assert!(
        matches!(busy_find, Err(StoreError::QueryBusy(_))),
        "find_items: {busy_find:?}"
    );
    let busy_comments = tokio::time::timeout(
        Duration::from_secs(5),
        store.list_comments(first_item, PageRequest::first()),
    )
    .await
    .map_err(|_| "list_comments wait did not count against the budget")?;
    assert!(
        matches!(busy_comments, Err(StoreError::QueryBusy(_))),
        "list_comments: {busy_comments:?}"
    );
    // An unbudgeted point read still finishes without waiting for query permits.
    let found_board = tokio::time::timeout(Duration::from_secs(2), store.get_board(board))
        .await
        .map_err(|_| "a read without a budget waited for the budgeted pages")??;
    assert_eq!(found_board.value.board.id, board);
    drop(gate);
    for handle in pages {
        assert_eq!(handle.await??.items.len(), 5);
    }
    test_support::set_query_probe(&store, None);

    // Deterministic execution-deadline expiry (`QueryBudget`) for all four
    // budgeted list/view reads when a free permit is acquired and the query
    // runs past its deadline.
    test_support::set_query_budget(&store, Duration::from_millis(50));
    let (_, end_probe) = watch(Step::End, 1, PAUSE);
    test_support::set_query_probe(&store, Some(end_probe));
    let item_query2: board_core::input::ItemQuery =
        serde_json::from_value(serde_json::json!({ "board": board, "kind": "task" }))?;
    let budget_view = store.get_board_view(board, ItemKind::Task, 50, None).await;
    assert!(
        matches!(budget_view, Err(StoreError::QueryBudget(_))),
        "get_board_view execution deadline: {budget_view:?}"
    );
    let (_, end_probe) = watch(Step::End, 1, PAUSE);
    test_support::set_query_probe(&store, Some(end_probe));
    let budget_list = store.list_items(item_query2, PageRequest::first()).await;
    assert!(
        matches!(budget_list, Err(StoreError::QueryBudget(_))),
        "list_items execution deadline: {budget_list:?}"
    );
    let (_, end_probe) = watch(Step::End, 1, PAUSE);
    test_support::set_query_probe(&store, Some(end_probe));
    let budget_find = store
        .find_items(
            board_store::FindItemsQuery::from_search(board_store::ItemSearch {
                category: Some(board_core::StatusCategory::Backlog),
                ..board_store::ItemSearch::default()
            }),
            PageRequest::first(),
        )
        .await;
    assert!(
        matches!(budget_find, Err(StoreError::QueryBudget(_))),
        "find_items execution deadline: {budget_find:?}"
    );
    let (_, end_probe) = watch(Step::End, 1, PAUSE);
    test_support::set_query_probe(&store, Some(end_probe));
    let budget_comments = store.list_comments(first_item, PageRequest::first()).await;
    assert!(
        matches!(budget_comments, Err(StoreError::QueryBudget(_))),
        "list_comments execution deadline: {budget_comments:?}"
    );
    test_support::set_query_probe(&store, None);

    // With the production budget, the same reads run to their end.
    test_support::set_query_budget(
        &store,
        Duration::from_millis(board_core::limits::QUERY_PAGE_BUDGET_MS),
    );
    by_status.run(&store).await?;
    facets.run(&store).await?;
    Ok(())
}

/// Opens a gate when it drops, also when the test fails, so no page stays
/// blocked in a probe.
struct Gate(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Gate {
    fn wait(gate: &(std::sync::Mutex<bool>, std::sync::Condvar)) {
        let (open, changed) = gate;
        if let Ok(mut open) = open.lock() {
            while !*open {
                match changed.wait(open) {
                    Ok(next) => open = next,
                    Err(_) => return,
                }
            }
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let (open, changed) = &*self.0;
        if let Ok(mut open) = open.lock() {
            *open = true;
        }
        changed.notify_all();
    }
}

/// Budgeted pages hold at most two of the four read connections.
/// Four pages wait in a probe: two hold connections, two
/// wait for a query permit. A read without a budget still gets a connection
/// at once. A fifth page with a short budget stops in its wait, because the
/// wait counts against the budget. Then the gate opens and the four pages
/// end normally.
/// A query permit that comes free at the same time as the deadline passes:
/// both are ready before the waiting page resumes. `timeout_at` polls the
/// acquisition first, so the page gets the permit after its deadline. It
/// must give the permit back and stop as `QueryBusy`: it never ran.
#[tokio::test(flavor = "current_thread")]
async fn a_query_permit_acquired_after_the_deadline_is_query_busy() -> TestResult {
    use board_core::filter::{Direction, QueryOrder, ResolvedFilter};
    use board_store_sqlite::test_support;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("late-permit.db"))?);
    budget_fixture(&store, "late-permit", 3).await?;
    let query = board_store::FilterQuery {
        boards: Vec::new(),
        kind: ItemKind::Task,
        filter: ResolvedFilter::default(),
        order: QueryOrder::Updated(Direction::Desc),
        now: Timestamp(1_000),
    };
    let page = PageRequest {
        limit: 5,
        after: None,
    };
    test_support::set_query_budget(&store, Duration::from_millis(50));
    let held = test_support::hold_query_permits(&store).await?;
    let waiting = {
        let (store, query, page) = (Arc::clone(&store), query.clone(), page.clone());
        tokio::spawn(async move { store.query_items(query, page).await })
    };
    // Let the page start to wait for a query permit.
    tokio::task::yield_now().await;
    // Block this only thread past the deadline, then free the permits, so
    // the timeout and the acquisition are both ready when the page resumes.
    std::thread::sleep(Duration::from_millis(120));
    drop(held);
    let late = waiting.await?;
    assert!(
        matches!(late, Err(StoreError::QueryBusy(_))),
        "a permit acquired after the deadline: {late:?}"
    );
    // The late page gave its permit back: a new page gets one at once.
    test_support::set_query_budget(&store, Duration::from_secs(30));
    store.query_items(query, page).await?;
    Ok(())
}

/// MCP Events polls (ADR 0002): a budgeted replay takes a query permit
/// within the query budget, so it is `QueryBusy` while the permits are
/// held; a plain replay (the hub, the CLI) is not limited by them.
#[tokio::test(flavor = "multi_thread")]
async fn a_budgeted_replay_waits_for_a_query_permit_within_its_budget() -> TestResult {
    use board_store_sqlite::test_support;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("budgeted-replay.db"))?);
    budget_fixture(&store, "budgeted-replay", 3).await?;
    let start = board_core::Cursor::start(store.store_id());
    let filter = EventFilter::default();
    test_support::set_query_budget(&store, Duration::from_millis(50));
    let held = test_support::hold_query_permits(&store).await?;
    let busy = store.events_after_budgeted(&start, &filter, 10).await;
    assert!(
        matches!(busy, Err(StoreError::QueryBusy(_))),
        "a budgeted replay without a query permit: {busy:?}"
    );
    assert_ne!(store.events_after(&start, &filter, 10).await?.len(), 0);
    drop(held);
    test_support::set_query_budget(&store, Duration::from_secs(30));
    assert_eq!(
        store.events_after_budgeted(&start, &filter, 10).await?,
        store.events_after(&start, &filter, 10).await?
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn hosted_event_reads_require_a_budget_without_client_opt_in() -> TestResult {
    use board_store_sqlite::test_support;
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("hosted-replay.db"))?;
    let board = budget_fixture(&store, "hosted-replay", 3).await?;
    let member = board_core::AgentId::new();
    let start = board_core::Cursor::start(store.store_id());
    let filter = EventFilter {
        member: Some(member),
        ..EventFilter::default()
    };
    test_support::set_query_budget(&store, Duration::from_millis(50));
    let held = test_support::hold_query_permits(&store).await?;
    assert!(matches!(
        store.events_after(&start, &filter, 10).await,
        Err(StoreError::QueryBusy(_))
    ));
    assert!(matches!(
        store
            .item_history_for_member(
                board_core::ItemId::Task(board_core::TaskId::new()),
                None,
                PageRequest::first(),
                true,
                member
            )
            .await,
        Err(StoreError::QueryBusy(_))
    ));
    assert!(matches!(
        store
            .activity_for_member(
                board_core::ActivityQuery {
                    scope: board_core::ActivityScope::Board(board),
                    kinds: Vec::new(),
                    since: None,
                    filters: board_core::ActivityFilters::default(),
                },
                PageRequest::first(),
                member
            )
            .await,
        Err(StoreError::QueryBusy(_))
    ));
    drop(held);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn budgeted_pages_leave_read_connections_for_other_reads() -> TestResult {
    use board_core::filter::{Direction, QueryOrder, ResolvedFilter};
    use board_store_sqlite::test_support::{self, Step};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("query-permits.db"))?);
    let board = budget_fixture(&store, "query-permits", 12).await?;
    test_support::set_query_budget(&store, Duration::from_secs(30));
    let shared = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let gate = Gate(Arc::clone(&shared));
    let (inside, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (now_inside, high) = (Arc::clone(&inside), Arc::clone(&most));
    test_support::set_query_probe(
        &store,
        Some(Arc::new(move |step, _| {
            if step == Step::Keyed {
                let count = now_inside.fetch_add(1, Ordering::SeqCst) + 1;
                high.fetch_max(count, Ordering::SeqCst);
                Gate::wait(&shared);
                now_inside.fetch_sub(1, Ordering::SeqCst);
            }
        })),
    );
    let query = board_store::FilterQuery {
        boards: Vec::new(),
        kind: ItemKind::Task,
        filter: ResolvedFilter::default(),
        order: QueryOrder::Updated(Direction::Desc),
        now: Timestamp(1_000),
    };
    let page = PageRequest {
        limit: 5,
        after: None,
    };
    let mut pages = Vec::new();
    for _ in 0..4 {
        let (store, query, page) = (Arc::clone(&store), query.clone(), page.clone());
        pages.push(tokio::spawn(
            async move { store.query_items(query, page).await },
        ));
    }
    let started = std::time::Instant::now();
    while inside.load(Ordering::SeqCst) < 2 && started.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // A read without a budget does not wait for the pages.
    let found_board = tokio::time::timeout(Duration::from_secs(2), store.get_board(board))
        .await
        .map_err(|_| "a read without a budget waited for the budgeted pages")??;
    assert_eq!(found_board.value.board.id, board);
    assert_eq!(
        inside.load(Ordering::SeqCst),
        2,
        "two pages hold connections"
    );

    // A page that cannot get a query permit stops at its deadline.
    test_support::set_query_budget(&store, Duration::from_millis(200));
    let waited = std::time::Instant::now();
    let stopped = tokio::time::timeout(
        Duration::from_secs(5),
        store.query_items(query.clone(), page.clone()),
    )
    .await
    .map_err(|_| "the wait for a query permit did not count against the budget")?;
    // The page never ran: it is busy, not over its budget.
    match stopped {
        Err(StoreError::QueryBusy(message)) => {
            assert!(message.contains("send the same request again"), "{message}");
        }
        other => panic!("a stop in the wait for a query permit: {other:?}"),
    }
    assert!(waited.elapsed() < Duration::from_secs(2));

    drop(gate);
    for handle in pages {
        assert_eq!(handle.await??.items.len(), 5);
    }
    assert_eq!(
        most.load(Ordering::SeqCst),
        2,
        "at most two pages at one time"
    );
    test_support::set_query_probe(&store, None);

    // A page with a query permit that cannot get a read connection stops
    // in that wait, also as busy. Every connection is in use for 800 ms.
    let (held, holding) = std::sync::mpsc::channel();
    let holder = {
        let store = Arc::clone(&store);
        tokio::spawn(async move {
            test_support::on_every_reader(&store, move |_| {
                let _ = held.send(());
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            })
            .await
        })
    };
    tokio::task::spawn_blocking(move || holding.recv()).await??;
    let stopped = store.query_items(query.clone(), page.clone()).await;
    assert!(
        matches!(stopped, Err(StoreError::QueryBusy(_))),
        "a stop in the wait for a read connection: {stopped:?}"
    );
    holder.await??;
    Ok(())
}

/// A lock wait that starts late in a page ends at the page's deadline, not
/// one budget after the page began (PR F):
///
/// - In WAL mode, no connection can block a reader of the main database
///   while the pool holds its shared locks. So the test attaches a second
///   database in rollback mode to every pooled reader, and a blocker holds
///   an exclusive lock on it. The wait is a real `SQLITE_BUSY` wait.
/// - A probe on the page's connection waits most of the budget, then reads
///   the attached table. That read waits for the lock through the page's
///   busy handler, and it must stop at the deadline.
/// - After the page, every reader has the usual busy timeout of 5 s again.
#[tokio::test(flavor = "multi_thread")]
async fn query_budget_ends_a_late_lock_wait_at_the_deadline() -> TestResult {
    use board_core::filter::{Direction, QueryOrder, ResolvedFilter};
    use board_store_sqlite::test_support::{self, Step};
    use std::time::{Duration, Instant};
    const BUDGET: Duration = Duration::from_millis(1_000);
    const LATE: Duration = Duration::from_millis(700);
    const EARLY: Duration = Duration::from_millis(950);

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("lock-wait.db"))?;
    budget_fixture(&store, "lock-wait", 8).await?;
    let lockbox = dir.path().join("lockbox.db");
    let mut blocker = Connection::open(&lockbox)?;
    blocker.execute_batch(
        "PRAGMA journal_mode=DELETE; CREATE TABLE held(x); INSERT INTO held VALUES(1);",
    )?;
    let attach = lockbox.to_string_lossy().into_owned();
    test_support::on_every_reader(&store, move |connection| {
        connection
            .execute("ATTACH DATABASE ?1 AS lockbox", [&attach])
            .map(drop)
            .map_err(|e| StoreError::Internal(e.to_string()))
    })
    .await?;
    let held = blocker.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)?;
    held.execute("INSERT INTO held VALUES(2)", [])?;

    let waits = Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = Arc::clone(&waits);
    test_support::set_query_probe(
        &store,
        Some(Arc::new(move |step, connection: &Connection| {
            if step != Step::Keyed {
                return;
            }
            std::thread::sleep(LATE);
            let read = connection.query_row("SELECT count(*) FROM lockbox.held", [], |row| {
                row.get::<_, i64>(0)
            });
            let code = read
                .as_ref()
                .err()
                .and_then(rusqlite::Error::sqlite_error_code);
            if let Ok(mut waits) = record.lock() {
                waits.push((Instant::now(), code));
            }
        })),
    );
    test_support::set_query_budget(&store, BUDGET);
    let started = Instant::now();
    let stopped = store
        .query_items(
            board_store::FilterQuery {
                boards: Vec::new(),
                kind: ItemKind::Task,
                filter: ResolvedFilter::default(),
                order: QueryOrder::Updated(Direction::Desc),
                now: Timestamp(1_000),
            },
            PageRequest {
                limit: 5,
                after: None,
            },
        )
        .await;
    test_support::set_query_probe(&store, None);
    held.rollback()?;
    assert!(
        matches!(stopped, Err(StoreError::QueryBudget(_))),
        "{stopped:?}"
    );
    let waits = waits.lock().map_err(|e| e.to_string())?.clone();
    let [(ended, code)] = waits.as_slice() else {
        panic!("one keyed check: {waits:?}");
    };
    assert_eq!(*code, Some(rusqlite::ErrorCode::DatabaseBusy));
    let waited = ended.duration_since(started);
    assert!(
        waited >= EARLY,
        "the lock wait lasts until the deadline: {waited:?}"
    );
    assert!(
        waited < BUDGET + Duration::from_millis(250),
        "the lock wait stops at the deadline, not one budget after the page began: {waited:?}"
    );

    let readers = test_support::on_every_reader(&store, |connection| {
        connection
            .execute("DETACH DATABASE lockbox", [])
            .map_err(|e| StoreError::Internal(e.to_string()))?;
        connection
            .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, i64>(0))
            .map_err(|e| StoreError::Internal(e.to_string()))
    })
    .await?;
    assert_eq!(readers, vec![5_000; 5]);
    Ok(())
}

/// The catalog read and the page's scope check read no board record
/// (`boards.data`), only the columns that they need. An
/// authorizer on every pooled reader records each column that a statement
/// reads. The statement cache is empty first, so each statement is prepared
/// again and the authorizer sees it.
#[tokio::test(flavor = "multi_thread")]
async fn query_items_scope_reads_no_board_record() -> TestResult {
    use board_core::filter::{Direction, QueryOrder, ResolvedFilter};
    use board_store_sqlite::test_support;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("light-reads.db"))?;
    let board = budget_fixture(&store, "light-reads", 4).await?;
    let reads = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let record = Arc::clone(&reads);
    test_support::on_every_reader(&store, move |connection| {
        connection.flush_prepared_statement_cache();
        let record = Arc::clone(&record);
        connection
            .authorizer(Some(move |context: AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name,
                    column_name,
                } = context.action
                    && let Ok(mut reads) = record.lock()
                {
                    reads.push((table_name.to_owned(), column_name.to_owned()));
                }
                Authorization::Allow
            }))
            .map_err(|e| StoreError::Internal(e.to_string()))
    })
    .await?;

    let scoped = |boards: Option<Vec<board_core::BoardRef>>| board_store::CatalogQuery {
        boards,
        member: None,
        statuses: true,
        labels: true,
        item_names: std::collections::BTreeSet::new(),
    };
    let resolve = || -> board_store::ScopeResolver {
        Box::new(|scope| {
            Ok(board_store::FilterQuery {
                boards: scope.boards.iter().map(|board| board.id).collect(),
                kind: ItemKind::Task,
                filter: ResolvedFilter::default(),
                order: QueryOrder::Updated(Direction::Desc),
                now: Timestamp(1_000),
            })
        })
    };
    let first = PageRequest {
        limit: 5,
        after: None,
    };
    for boards in [
        None,
        Some(vec![board_core::BoardRef::Id(board)]),
        Some(vec![board_core::BoardRef::Slug(BoardSlug::parse(
            "light-reads",
        )?)]),
    ] {
        let page = store
            .query_items_in_scope(scoped(boards), resolve(), first.clone())
            .await
            .map_err(|e| format!("{e:?}"))?;
        assert_eq!(page.items.len(), 4);
    }
    let page = store
        .query_items(
            board_store::FilterQuery {
                boards: vec![board],
                kind: ItemKind::Task,
                filter: ResolvedFilter::default(),
                order: QueryOrder::Updated(Direction::Desc),
                now: Timestamp(1_000),
            },
            first,
        )
        .await?;
    assert_eq!(page.items.len(), 4);
    test_support::on_every_reader(&store, |connection| {
        connection
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .map_err(|e| StoreError::Internal(e.to_string()))
    })
    .await?;

    let reads = reads.lock().map_err(|e| e.to_string())?.clone();
    let board_columns: std::collections::BTreeSet<&str> = reads
        .iter()
        .filter(|(table, _)| table == "boards")
        .map(|(_, column)| column.as_str())
        .collect();
    assert!(
        board_columns.contains("slug"),
        "the authorizer saw the catalog read: {board_columns:?}"
    );
    assert!(
        !board_columns.contains("data"),
        "a scope read decoded a board record: {board_columns:?}"
    );
    Ok(())
}

/// Version 31 to the comment-thread schema keeps comments, identity and cursors.
#[tokio::test(flavor = "multi_thread")]
async fn v31_upgrade_adds_comment_thread_fields_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v31-comment-threads.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v31-comment-threads")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("old comment stays a root")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("kept from schema 31")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let cursor = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    downgrade_open_child_count(&connection)?;
    let has_thread_fields: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('comments') WHERE name='reply_to')",
        [],
        |row| row.get(0),
    )?;
    if has_thread_fields {
        connection.execute_batch(
            "DROP TABLE IF EXISTS comment_thread_participants; DROP INDEX comments_thread_replies;
             DROP INDEX comments_resolved_by_comment;
             ALTER TABLE comments DROP COLUMN resolved_by_comment;
             ALTER TABLE comments DROP COLUMN resolved_by;
             ALTER TABLE comments DROP COLUMN resolved_at;
             ALTER TABLE comments DROP COLUMN reply_to;",
        )?;
    }
    connection.pragma_update(None, "user_version", 31)?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, cursor);
    upgraded.check_cursor(&cursor).await?;
    let comments = upgraded
        .list_comments(item.id, PageRequest::first())
        .await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].id, comment.id);
    assert_eq!(comments.items[0].body.as_str(), "kept from schema 31");
    assert_eq!(comments.items[0].reply_to, None);
    assert_eq!(comments.items[0].resolved_at, None);
    assert_eq!(comments.items[0].resolved_by, None);
    assert_eq!(comments.items[0].resolved_by_comment, None);
    let connection = Connection::open(&path)?;
    for column in [
        "reply_to",
        "resolved_at",
        "resolved_by",
        "resolved_by_comment",
    ] {
        assert!(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('comments') WHERE name=?)",
            [column],
            |row| row.get::<_, bool>(0)
        )?);
    }
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        board_store_sqlite::SCHEMA_VERSION
    );
    for index in ["comments_thread_replies", "comments_resolved_by_comment"] {
        assert!(
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=?)",
                [index],
                |row| row.get::<_, bool>(0)
            )?,
            "missing index {index}"
        );
    }
    upgraded.close().await?;
    Ok(())
}

/// Schema 34 thread data backfills a unique participant set.
#[tokio::test(flavor = "multi_thread")]
async fn v34_upgrade_backfills_thread_participants_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v34-participants.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v34-participants")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                project: None,
                subscribers: Vec::new(),
                create_missing: false,
                title: ItemTitle::parse("old comment stays a root")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                parent: None,
                key: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let mentioned = fixture_actor(&store, "participant-mentioned", 96, 9).await?;
    let replier = fixture_actor(&store, "participant-replier", 97, 9).await?;
    let reply_ctx = WriteCtx {
        actor: replier.clone(),
        now: Timestamp(11),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.join_board(&reply_ctx, board.id).await?;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("root @participant-mentioned")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let reply = store
        .add_comment(
            &reply_ctx,
            item.id,
            CommentBody::parse("reply @participant-mentioned")?,
            CommentKind::Comment,
            Some(comment.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let resolve_ctx = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("legacy-thread-resolve")?,
            method: "resolve_thread".into(),
            fingerprint: board_core::Fingerprint::from_bytes([98; 32]),
        }),
        ..reply_ctx.clone()
    };
    let resolved = store
        .resolve_thread(&resolve_ctx, comment.id, Some(reply.id))
        .await?;
    let recipient = mentioned.id().ok_or("mentioned actor")?;
    let inbox_cursor = store.inbox_head(recipient).await?;
    let cursor = store.head().await?;
    let before = store.list_comments(item.id, PageRequest::first()).await?;
    store.close().await?;
    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    // A true v34 also has no `0037` indexes.
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    connection.execute_batch("DROP TABLE IF EXISTS comment_thread_participants; UPDATE idempotency SET result=json_remove(result,'$.changed') WHERE method='resolve_thread'; PRAGMA user_version=34;")?;
    drop(connection);
    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, cursor);
    upgraded.check_cursor(&cursor).await?;
    assert_eq!(upgraded.inbox_head(recipient).await?, inbox_cursor);
    assert_eq!(
        upgraded.inbox_after(recipient, &inbox_cursor, 10).await?,
        Vec::new()
    );
    let legacy_replay = upgraded
        .resolve_thread(&resolve_ctx, comment.id, Some(reply.id))
        .await?;
    assert!(legacy_replay.replayed);
    assert_eq!(legacy_replay.value.root, resolved.value.root);
    assert_eq!(legacy_replay.value.changed, None);
    assert_eq!(legacy_replay.events, Vec::new());
    assert_eq!(
        upgraded
            .list_comments(item.id, PageRequest::first())
            .await?,
        before
    );
    let connection = Connection::open(&path)?;
    let mut stmt = connection.prepare(
        "SELECT agent_id FROM comment_thread_participants WHERE root_id=? ORDER BY agent_id",
    )?;
    let participants = stmt
        .query_map([comment.id.to_string()], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut expected = vec![
        actor.id().ok_or("actor")?.to_string(),
        replier.id().ok_or("replier")?.to_string(),
        mentioned.id().ok_or("mentioned")?.to_string(),
    ];
    expected.sort();
    assert_eq!(participants, expected);
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    upgraded
        .delete_item(&reply_ctx, item.id, false, false, Precondition::default())
        .await?;
    assert_eq!(
        connection.query_row(
            "SELECT count(*) FROM comment_thread_participants",
            [],
            |r| r.get::<_, u32>(0)
        )?,
        0
    );
    assert_eq!(
        connection.query_row("SELECT count(*) FROM comments", [], |r| r.get::<_, u32>(0))?,
        0
    );
    assert!(!connection.prepare("PRAGMA foreign_key_check")?.exists([])?);
    upgraded.close().await?;
    Ok(())
}

/// Version 36 to 37 adds the grouping and one-board priority indexes and keeps the data, the store
/// id and the cursor. Then a grouped read and the facet counts read the old
/// rows.
#[tokio::test(flavor = "multi_thread")]
async fn v36_upgrade_adds_query_groups_index_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v36-query-groups.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let board = store
        .create_board(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_input("v32-groups")?,
        )
        .await?
        .value
        .board;
    let mut created = Vec::new();
    for (n, priority) in [Priority::Low, Priority::Urgent, Priority::Medium]
        .into_iter()
        .enumerate()
    {
        let now = 20 + i64::try_from(n)?;
        let item = store
            .create_item(
                &WriteCtx {
                    actor: actor.clone(),
                    now: Timestamp(now),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    estimate: None,
                    due: None,
                    creator_level: None,
                    board: board.id,
                    kind: ItemKind::Task,
                    project: None,
                    subscribers: Vec::new(),
                    create_missing: false,
                    title: ItemTitle::parse(&format!("query fixture {n}"))?,
                    description: Description::empty(),
                    status: None,
                    position: Position::Bottom,
                    owner: None,
                    priority,
                    labels: Vec::new(),
                    pull_requests: Vec::new(),
                    links: Vec::new(),
                    fields: board_core::ItemFields::new(),
                    parent: None,
                    key: None,
                    dependencies: Vec::new(),
                },
                None,
            )
            .await?
            .value
            .item;
        created.push(item);
    }
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    connection.execute_batch("PRAGMA user_version=36;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    for item in &created {
        assert_eq!(upgraded.get_item(item.id).await?.value.card, *item);
    }
    upgraded.check_cursor(&head).await?;
    // The grouped read and the facet counts read the old rows too.
    let grouped = upgraded
        .query_groups(
            board_store::GroupQuery {
                query: board_store::FilterQuery {
                    boards: vec![board.id],
                    kind: ItemKind::Task,
                    filter: board_core::filter::ResolvedFilter::default(),
                    order: board_core::filter::QueryOrder::Created(
                        board_core::filter::Direction::Asc,
                    ),
                    now: Timestamp(100),
                },
                group_by: board_core::filter::Grouping::Priority,
                sub_group_by: None,
            },
            PageRequest {
                limit: 2,
                after: None,
            },
        )
        .await?;
    assert_eq!(
        grouped
            .groups
            .iter()
            .map(|group| (group.key.as_str(), group.total))
            .collect::<Vec<_>>(),
        [("urgent", 1), ("medium", 1), ("low", 1)]
    );
    assert_eq!(grouped.cursor, head);
    let facets = upgraded
        .facet_counts(
            board_store::FilterQuery {
                boards: vec![board.id],
                kind: ItemKind::Task,
                filter: board_core::filter::ResolvedFilter::default(),
                order: board_core::filter::QueryOrder::Unified,
                now: Timestamp(100),
            },
            board_core::filter::Grouping::Owner,
        )
        .await?;
    assert_eq!(
        (facets.values.len(), facets.total, facets.hidden_by_filters),
        (1, 3, 0)
    );
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for index in QUERY_GROUPS_INDEXES {
        assert_eq!(
            connection.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?",
                [index],
                |row| row.get::<_, u32>(0)
            )?,
            1,
            "{index}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_first_duplicate_mark_rolls_back_lazy_status_seed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("failed-first-mark.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("failed-mark")?,
                name: "failed mark".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = |title: &str| NewItem {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: None,
        due: None,
        creator_level: None,
        board: board.id,
        kind: ItemKind::Task,
        project: None,
        subscribers: Vec::new(),
        create_missing: false,
        title: ItemTitle::parse(title).expect("test title is valid"),
        description: Description::empty(),
        status: None,
        position: Position::Bottom,
        owner: None,
        priority: Priority::None,
        labels: Vec::new(),
        pull_requests: Vec::new(),
        links: Vec::new(),
        fields: board_core::ItemFields::new(),
        parent: None,
        key: None,
        dependencies: Vec::new(),
    };
    let duplicate = store
        .create_item(&ctx, item("duplicate"), None)
        .await?
        .value
        .item;
    let canonical = store
        .create_item(&ctx, item("canonical"), None)
        .await?
        .value
        .item;
    let before = store.head().await?;
    store.close().await?;

    // Force a late write failure, after the first mark has inserted the
    // lazily seeded status and its event in the same transaction.
    let connection = Connection::open(&path)?;
    connection.execute_batch(&format!(
        "CREATE TRIGGER fail_duplicate_mark BEFORE UPDATE ON items
         WHEN NEW.id='{}' BEGIN SELECT RAISE(ABORT,'injected mark failure'); END;",
        duplicate.id
    ))?;
    drop(connection);

    let store = SqliteStore::open(&path)?;
    assert!(matches!(
        store
            .mark_duplicate(
                &ctx,
                duplicate.id,
                canonical.id,
                MarkDuplicate {
                    repoint_deps: false,
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await,
        Err(StoreError::Internal(_))
    ));
    assert_eq!(store.head().await?, before);
    assert!(
        store
            .list_statuses(board.id, ItemKind::Task)
            .await?
            .value
            .iter()
            .all(|status| status.role.is_none())
    );
    let detail = store.get_item(duplicate.id).await?.value;
    assert!(detail.card.duplicate_of.is_none());
    assert_eq!(detail.card.status_id, duplicate.status_id);
    store.close().await?;
    Ok(())
}

#[test]
fn migrates_empty_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("empty.db");
    std::fs::File::create(&path)?;
    let store = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert!(!dir.path().join("empty.db.pre-3.bak").exists());
    drop(store);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v14_upgrade_adds_waiting_fields_and_keeps_history() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("v14-waiting.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp(77),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("v13-waiting")?,
                name: "V13 waiting upgrade".into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Retained through waiting migration")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
                fields: board_core::ItemFields::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let store_id = store.store_id();
    let head = store.head().await?;
    let history = store
        .item_history(item.id, board_core::PageRequest::first())
        .await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&connection)?;
    connection.execute_batch(V16_DOWNGRADE)?;
    connection.execute_batch(V15_DOWNGRADE)?;
    connection.execute_batch("PRAGMA user_version=14;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    let detail = upgraded.get_item(item.id).await?.value;
    assert_eq!(detail.card.title, item.title);
    assert_eq!(detail.card.waiting_on, None);
    assert_eq!(detail.card.waiting_by, None);
    assert_eq!(detail.card.waiting_question, None);
    assert_eq!(detail.card.waiting_since, None);
    assert_eq!(
        upgraded
            .item_history(item.id, board_core::PageRequest::first())
            .await?,
        history
    );
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let backup = Connection::open(directory.path().join("v14-waiting.db.pre-15.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        14
    );
    assert_eq!(
        backup.query_row(
            "SELECT count(*) FROM pragma_table_info('items') WHERE name LIKE 'waiting_%'",
            [],
            |row| row.get::<_, u32>(0),
        )?,
        0
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v15_upgrade_adds_delegate_columns_and_keeps_agents() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("v15-delegates.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let agent_id = actor.id().ok_or("test agent has no id")?;
    let store_id = store.store_id();
    let head = store.head().await?;
    let before = store
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&connection)?;
    connection.execute_batch(V16_DOWNGRADE)?;
    connection.execute_batch("PRAGMA user_version=15;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    let after = upgraded
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?;
    assert_eq!(
        after, before,
        "an agent keeps every field and has no parent or expiry"
    );
    assert_eq!(after.parent, None);
    assert_eq!(after.expires_at, None);
    assert_eq!(upgraded.next_agent_expiry().await?, None);
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for (table, column) in [
        ("agents", "parent"),
        ("agents", "expires_at"),
        ("events", "actor_parent"),
        ("delivery_channels", "pending_session"),
        ("delivery_channels", "repoint_refused"),
    ] {
        let sql = format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name=?");
        let count: u32 = connection.query_row(&sql, [column], |row| row.get(0))?;
        assert_eq!(count, 1, "migration 0016 omitted {table}.{column}");
    }
    for index in ["agents_parent_name", "agents_expiry_due"] {
        let count: u32 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?",
            [index],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1, "migration 0016 omitted index {index}");
    }
    let backup = Connection::open(directory.path().join("v15-delegates.db.pre-16.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        15
    );
    assert_eq!(
        backup.query_row(
            "SELECT count(*) FROM pragma_table_info('agents') WHERE name IN ('parent','expires_at')",
            [],
            |row| row.get::<_, u32>(0),
        )?,
        0
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v10_owner_activity_migration_backfills_claimed_and_unclaimed_owners() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v10-owner-activity.db");
    let store = SqliteStore::open(&path)?;
    let original_store_id = store.store_id();
    let actor = test_actor(&store).await?;
    let owner_id = actor
        .id()
        .ok_or_else(|| std::io::Error::other("test owner has no id"))?;
    let ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx(1),
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("owner-activity-upgrade")?,
                name: "Owner activity upgrade".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let new_item = |title: &str| -> Result<NewItem, Box<dyn std::error::Error>> {
        Ok(NewItem {
            appearance: board_core::appearance::ProjectAppearance::default(),
            estimate: None,
            due: None,
            creator_level: None,
            board: board.id,
            kind: ItemKind::Task,
            project: None,
            subscribers: Vec::new(),
            create_missing: false,
            title: ItemTitle::parse(title)?,
            description: Description::empty(),
            status: None,
            position: Position::Bottom,
            owner: None,
            priority: Priority::None,
            labels: Vec::new(),
            pull_requests: Vec::new(),
            links: Vec::new(),
            fields: board_core::ItemFields::new(),
            parent: None,
            key: None,
            dependencies: Vec::new(),
        })
    };
    let claimed = store
        .create_item(&ctx(2), new_item("Claimed owner")?, None)
        .await?
        .value
        .item;
    store
        .claim_item(
            &ctx(3),
            claimed.id,
            ClaimItem {
                owner: owner_id,
                to_status: None,
                message: None,
                steal: false,
                reopen: false,
            },
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &ctx(4),
            claimed.id,
            ItemPatch {
                title: Some(ItemTitle::parse("Claimed owner updated")?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    let never_claimed = store
        .create_item(&ctx(5), new_item("Never claimed owner")?, None)
        .await?
        .value
        .item;
    store
        .set_owner(
            &ctx(6),
            never_claimed.id,
            SetOwner {
                owner: Some(owner_id),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?;
    let unowned = store
        .create_item(&ctx(7), new_item("Unowned")?, None)
        .await?
        .value
        .item;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&connection)?;
    connection.execute_batch(V16_DOWNGRADE)?;
    connection.execute_batch(V15_DOWNGRADE)?;
    connection.execute_batch(V13_DOWNGRADE)?;
    connection.execute_batch(V12_DOWNGRADE)?;
    downgrade_v11_activity(&connection)?;
    connection.execute_batch("PRAGMA user_version=10;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), original_store_id);
    let claimed_after = upgraded.get_item(claimed.id).await?.value.card;
    let never_claimed_after = upgraded.get_item(never_claimed.id).await?.value.card;
    let unowned_after = upgraded.get_item(unowned.id).await?.value.card;
    assert_eq!(claimed_after.claimed_at, Some(Timestamp(3)));
    assert_eq!(claimed_after.updated_at, Timestamp(4));
    assert_eq!(claimed_after.owner_active_at, Some(Timestamp(4)));
    assert_eq!(never_claimed_after.claimed_at, None);
    assert_eq!(never_claimed_after.updated_at, Timestamp(6));
    assert_eq!(never_claimed_after.owner_active_at, Some(Timestamp(6)));
    assert_eq!(unowned_after.owner, None);
    assert_eq!(unowned_after.owner_active_at, None);

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for (id, expected) in [
        (claimed.id, Some(4_i64)),
        (never_claimed.id, Some(6)),
        (unowned.id, None),
    ] {
        let values: (Option<i64>, Option<i64>, Option<i64>) = connection.query_row(
            "SELECT owner_active_at,json_extract(card,'$.owner_active_at'),json_extract(data,'$.owner_active_at') FROM items WHERE id=?",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(values, (expected, expected, expected));
    }
    let backup = Connection::open(dir.path().join("v10-owner-activity.db.pre-11.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        10
    );
    upgraded.close().await?;
    Ok(())
}

/// A backup (and a partial one) left by an earlier, failed migration attempt
/// must not block the next open: the retry replaces them.
#[test]
fn migration_retry_replaces_a_stale_backup() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retry.db");
    let source = Connection::open(&path)?;
    source.execute_batch(
        "CREATE TABLE older(value TEXT); INSERT INTO older VALUES('v'); PRAGMA user_version=0;",
    )?;
    drop(source);
    std::fs::write(dir.path().join("retry.db.pre-3.bak"), b"stale")?;
    std::fs::write(dir.path().join("retry.db.pre-3.bak.partial"), b"stale")?;
    let store = SqliteStore::open(&path)?;
    let backup = Connection::open(dir.path().join("retry.db.pre-3.bak"))?;
    assert_eq!(
        backup.query_row("SELECT value FROM older", [], |r| r.get::<_, String>(0))?,
        "v"
    );
    assert!(!dir.path().join("retry.db.pre-3.bak.partial").exists());
    drop(store);
    Ok(())
}

#[test]
fn migration_backup_includes_wal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("wal.db");
    let source = Connection::open(&path)?;
    source.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE older(value TEXT); INSERT INTO older VALUES('committed in WAL'); PRAGMA user_version=0;")?;
    assert!(dir.path().join("wal.db-wal").exists());
    let store = SqliteStore::open(&path)?;
    let backup = Connection::open(dir.path().join("wal.db.pre-3.bak"))?;
    assert_eq!(
        backup.query_row("SELECT value FROM older", [], |r| r.get::<_, String>(0))?,
        "committed in WAL"
    );
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        0
    );
    assert_eq!(
        source.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    drop(store);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_jobs_do_not_abort_other_jobs_or_leave_sequence_gaps() -> TestResult {
    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("batch.db"))?);
    let connection = Connection::open(dir.path().join("batch.db"))?;
    connection.execute_batch("CREATE TRIGGER reject_status BEFORE INSERT ON statuses WHEN NEW.name='reject' BEGIN SELECT RAISE(ABORT,'test failure after board event'); END;")?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut jobs = vec![];
    for i in 0..32 {
        let store = Arc::clone(&store);
        let ctx = ctx.clone();
        jobs.push(tokio::spawn(async move {
            store
                .create_board(
                    &ctx,
                    NewBoard {
                        instructions: board_core::Instructions::empty(),
                        project_statuses: None,
                        slug: BoardSlug::parse(&format!("board-{i}")).map_err(|e| e.to_string())?,
                        name: format!("{i}"),
                        description: String::new(),
                        icon: None,
                        color: None,
                        task_statuses: if i % 2 == 0 {
                            Some(vec![NewStatus {
                                name: StatusName::parse("reject").map_err(|e| e.to_string())?,
                                category: StatusCategory::Backlog,
                                color: None,
                            }])
                        } else {
                            None
                        },
                    },
                )
                .await
                .map_err(|e| e.to_string())
        }));
    }
    let mut successes = 0;
    for job in jobs {
        if job.await?.is_ok() {
            successes += 1;
        }
    }
    assert_eq!(successes, 16);
    assert_eq!(
        store
            .list_boards(board_core::PageRequest::first(), None)
            .await?
            .items
            .len(),
        16
    );
    let events = store
        .events_after(
            &board_core::Cursor::start(store.store_id()),
            &board_store::EventFilter {
                boards: vec![],
                item: None,
                member: None,
            },
            500,
        )
        .await?;
    assert_eq!(events.len(), 1 + 16 * 13);
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event.seq.0, u64::try_from(i)? + 1);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn retention_uses_write_time_and_prunes_at_most_hourly() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("retention.db");
    let store = SqliteStore::open(&path)?;
    let mut ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(0),
        idempotency: Some(board_store::Idempotency {
            key: board_core::IdempotencyKey::parse("create")?,
            method: "create_board".into(),
            fingerprint: board_core::Fingerprint::from_bytes([1; 32]),
        }),
        surface: None,
        client_session: None,
    };
    let result = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("retention")?,
                name: "Retention".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?;
    let conn = Connection::open(&path)?;
    let count = || {
        conn.query_row("SELECT COUNT(*) FROM idempotency", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert_eq!(count()?, 1);
    // First advance establishes an hourly pruning boundary while the record
    // is still within its seven-day retention period.
    ctx.now = Timestamp(604_799_999);
    ctx.idempotency = None;
    store
        .update_board(
            &ctx,
            result.value.board.id,
            board_core::input::BoardPatch::default(),
        )
        .await?;
    assert_eq!(count()?, 1);
    ctx.now = Timestamp(604_800_001);
    store
        .update_board(
            &ctx,
            result.value.board.id,
            board_core::input::BoardPatch::default(),
        )
        .await?;
    assert_eq!(count()?, 1);
    ctx.now = Timestamp(608_400_000);
    store
        .update_board(
            &ctx,
            result.value.board.id,
            board_core::input::BoardPatch::default(),
        )
        .await?;
    assert_eq!(count()?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_failure_publishes_nothing_and_writer_recovers() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("commit.db");
    let store = SqliteStore::open(&path)?;
    let connection = Connection::open(&path)?;
    connection.execute_batch("CREATE TABLE deferred_failure(board_id TEXT REFERENCES boards(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER poison_commit AFTER INSERT ON statuses WHEN NEW.name='poison' BEGIN INSERT INTO deferred_failure VALUES('missing'); END;")?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let baseline = store.head().await?;
    let mut feed = store.feed();
    let bad = NewBoard {
        instructions: board_core::Instructions::empty(),
        project_statuses: None,
        slug: BoardSlug::parse("bad")?,
        name: "Bad".into(),
        description: String::new(),
        icon: None,
        color: None,
        task_statuses: Some(vec![NewStatus {
            name: StatusName::parse("poison")?,
            category: StatusCategory::Backlog,
            color: None,
        }]),
    };
    assert!(matches!(
        store.create_board(&ctx, bad).await,
        Err(board_store::StoreError::Unavailable(_))
    ));
    assert_eq!(store.head().await?, baseline);
    assert_eq!(
        store
            .list_boards(board_core::PageRequest::first(), None)
            .await?
            .items
            .len(),
        0
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), feed.recv())
            .await
            .is_err()
    );
    let good = store
        .create_board(
            &ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("good")?,
                name: "Good".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?;
    assert_eq!(good.events[0].seq.0, baseline.seq.0 + 1);
    assert_eq!(feed.recv().await?, good.events[0]);
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn close_drains_accepted_commands_after_caller_cancellation() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("drain.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut command = store.create_board(
        &ctx,
        NewBoard {
            instructions: board_core::Instructions::empty(),
            project_statuses: None,
            slug: BoardSlug::parse("accepted")?,
            name: "Accepted".into(),
            description: String::new(),
            icon: None,
            color: None,
            task_statuses: None,
        },
    );
    // The empty bounded queue accepts this job on the first poll. Discarding
    // the reply future must not discard a command already accepted by it.
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    if let std::task::Poll::Ready(result) =
        std::future::Future::poll(command.as_mut(), &mut context)
    {
        result?;
    }
    drop(command);
    store.close().await?;
    let reopened = SqliteStore::open(&path)?;
    let board = reopened
        .resolve_board(&board_core::BoardRef::Slug(BoardSlug::parse("accepted")?))
        .await?;
    assert_eq!(
        reopened.get_board(board).await?.value.board.name,
        "Accepted"
    );
    assert_eq!(reopened.head().await?.seq.0, 14);
    reopened.close().await?;
    Ok(())
}

pub(crate) async fn test_actor(
    store: &SqliteStore,
) -> Result<ActorRef, Box<dyn std::error::Error>> {
    let ctx = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(0),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let agent = store
        .register_agent(
            &ctx,
            NewAgent {
                name: AgentName::parse("backend-test")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([11; 32]),
        )
        .await?
        .value;
    Ok(ActorRef::Agent {
        agent: AgentRef {
            id: agent.id,
            name: agent.name,
            presence: None,
        },
        token_digest: TokenDigest::new([11; 32]),
    })
}

async fn fixture_actor(
    store: &SqliteStore,
    name: &str,
    digest: u8,
    now: i64,
) -> Result<ActorRef, Box<dyn std::error::Error>> {
    let token_digest = TokenDigest::new([digest; 32]);
    let agent = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(now),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse(name)?,
                kind: AgentKind::Agent,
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
    Ok(ActorRef::Agent {
        agent: AgentRef::from(&agent),
        token_digest,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn v11_board_roles_upgrade_backfills_creator_and_longest_standing_admin() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("roles-upgrade.db");
    let store = SqliteStore::open(&path)?;
    let active_creator = fixture_actor(&store, "active-creator", 31, 20).await?;
    let disabled_creator = fixture_actor(&store, "disabled-creator", 32, 21).await?;
    let empty_creator = fixture_actor(&store, "empty-creator", 33, 22).await?;
    let first = fixture_actor(&store, "oldest-a", 34, 23).await?;
    let second = fixture_actor(&store, "oldest-b", 35, 24).await?;
    let member_id = |actor: &ActorRef| actor.id().ok_or("expected agent actor");
    let board = |slug: &str| -> Result<NewBoard, board_core::CoreError> {
        Ok(NewBoard {
            slug: BoardSlug::parse(slug)?,
            name: slug.to_owned(),
            description: String::new(),
            instructions: board_core::Instructions::empty(),
            icon: None,
            color: None,
            task_statuses: None,
            project_statuses: None,
        })
    };
    let create = |actor: &ActorRef, now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let active_board = store
        .create_board(&create(&active_creator, 30), board("active-creator")?)
        .await?
        .value
        .board;
    store
        .join_board(&create(&first, 1), active_board.id)
        .await?;
    let disabled_board = store
        .create_board(&create(&disabled_creator, 31), board("disabled-creator")?)
        .await?
        .value
        .board;
    store
        .join_board(&create(&first, 7), disabled_board.id)
        .await?;
    store
        .join_board(&create(&second, 7), disabled_board.id)
        .await?;
    let empty_board = store
        .create_board(&create(&empty_creator, 32), board("empty-members")?)
        .await?
        .value
        .board;
    store.close().await?;

    // Back to the previous schema version, 11: only 0012 is undone.
    let conn = Connection::open(&path)?;
    conn.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&conn)?;
    conn.execute_batch(V16_DOWNGRADE)?;
    conn.execute_batch(V15_DOWNGRADE)?;
    conn.execute_batch(V13_DOWNGRADE)?;
    conn.execute_batch(V12_DOWNGRADE)?;
    conn.execute_batch("PRAGMA user_version=11;")?;
    conn.execute(
        "UPDATE agents SET state='disabled',data=json_set(data,'$.state','disabled') WHERE id=?",
        [member_id(&disabled_creator)?.to_string()],
    )?;
    conn.execute(
        "DELETE FROM board_members WHERE board_id=?",
        [empty_board.id.to_string()],
    )?;
    drop(conn);

    let upgraded = SqliteStore::open(&path)?;
    let active_members = upgraded
        .list_members(active_board.id, board_core::PageRequest::first())
        .await?
        .items;
    assert_eq!(active_members.len(), 2);
    assert_eq!(
        active_members
            .iter()
            .find(|member| member.agent.id == member_id(&active_creator).expect("agent id"))
            .map(|member| member.role),
        Some(board_core::BoardRole::Admin)
    );
    assert_eq!(
        upgraded
            .get_board(active_board.id)
            .await?
            .value
            .board
            .move_policy,
        board_core::MovePolicy::Any
    );

    let expected = [member_id(&first)?, member_id(&second)?]
        .into_iter()
        .min_by_key(ToString::to_string)
        .ok_or("expected active members")?;
    let disabled_members = upgraded
        .list_members(disabled_board.id, board_core::PageRequest::first())
        .await?
        .items;
    assert_eq!(disabled_members.len(), 3);
    assert_eq!(
        disabled_members
            .iter()
            .find(|member| member.role == board_core::BoardRole::Admin)
            .map(|member| member.agent.id),
        Some(expected)
    );
    assert_eq!(
        upgraded
            .list_members(empty_board.id, board_core::PageRequest::first())
            .await?
            .items
            .len(),
        0
    );
    upgraded.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v17_presence_upgrade_indexes_last_seen_and_preserves_activity() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("presence-upgrade.db");
    let store = SqliteStore::open(&path)?;
    let actor = fixture_actor(&store, "presence-upgrade", 90, 1).await?;
    let agent_id = actor.id().ok_or("expected registered agent")?;
    store.touch_agent(agent_id, Timestamp(90_000)).await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    connection.execute_batch("PRAGMA user_version=17;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    let agent = upgraded
        .get_agent(&board_core::AgentLookup::Id(agent_id))
        .await?;
    assert_eq!(agent.last_seen_at, Some(Timestamp(90_000)));
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let index_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_index_list('agents') WHERE name='agents_last_seen')",
        [],
        |row| row.get(0),
    )?;
    assert!(index_exists);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn status_transitions_record_display_changes_on_primary_events() -> TestResult {
    fn new_item(
        board: board_core::BoardId,
        kind: board_core::ItemKind,
        title: &str,
        status: Option<board_core::StatusId>,
        project: Option<board_core::ProjectId>,
    ) -> Result<board_core::input::NewItem, board_core::CoreError> {
        Ok(board_core::input::NewItem {
            appearance: board_core::appearance::ProjectAppearance::default(),
            estimate: None,
            due: None,
            creator_level: None,
            board,
            kind,
            title: board_core::ItemTitle::parse(title)?,
            description: board_core::Description::empty(),
            status,
            position: board_core::input::Position::Bottom,
            owner: None,
            subscribers: Vec::new(),
            priority: board_core::Priority::None,
            labels: Vec::new(),
            pull_requests: Vec::new(),
            create_missing: false,
            links: Vec::new(),
            fields: board_core::ItemFields::new(),
            key: None,
            project,
            parent: None,
            dependencies: Vec::new(),
        })
    }

    fn status_change_event(
        events: &[Arc<board_core::Event>],
        from: &board_core::Status,
        to: &board_core::Status,
    ) -> Option<usize> {
        assert!(
            events.iter().all(|event| !matches!(
                &event.body,
                board_core::EventBody::ItemUpdated { fields, .. }
                    if fields.iter().any(|field| field == "status")
            )),
            "status transitions must not emit companion edits"
        );
        events.iter().position(|event| {
            matches!(
                &event.body,
                board_core::EventBody::ItemMoved { changes: Some(changes), item, .. }
                    | board_core::EventBody::ItemClaimed { changes: Some(changes), item, .. }
                    | board_core::EventBody::ItemReleased { changes: Some(changes), item, .. }
                    if item.version > 0
                    && matches!(changes.as_slice(), [board_core::ItemChange::Status { from: old, to: new }]
                        if old.id == from.id
                            && old.name == from.name
                            && old.category == from.category
                            && new.id == to.id
                            && new.name == to.name
                            && new.category == to.category)
            )
        })
    }

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("status-history.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx(1),
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("status-history")?,
                name: "Status history".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value;
    let status_by_category = |category| {
        board
            .task_statuses
            .iter()
            .find(|status| status.category == category)
            .cloned()
    };
    let backlog = status_by_category(StatusCategory::Backlog).ok_or("missing backlog status")?;
    let active = status_by_category(StatusCategory::Active).ok_or("missing active status")?;
    let done = status_by_category(StatusCategory::Done).ok_or("missing done status")?;
    let project = store
        .create_item(
            &ctx(2),
            new_item(
                board.board.id,
                board_core::ItemKind::Project,
                "History project",
                None,
                None,
            )?,
            None,
        )
        .await?
        .value
        .item
        .id;
    let project = match project {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project".into()),
    };
    let moved = store
        .create_item(
            &ctx(3),
            new_item(
                board.board.id,
                board_core::ItemKind::Task,
                "Moved",
                Some(backlog.id),
                Some(project),
            )?,
            None,
        )
        .await?
        .value
        .item;
    let moved_result = store
        .move_item(
            &ctx(4),
            moved.id,
            board_core::input::MoveTo {
                status: done.id,
                position: board_core::input::Position::Bottom,
            },
            None,
            board_core::input::Precondition::default(),
        )
        .await?;
    let primary_index = moved_result
        .events
        .iter()
        .position(|event| matches!(event.body, board_core::EventBody::ItemMoved { .. }))
        .ok_or("missing item moved event")?;
    let change_index = status_change_event(&moved_result.events, &backlog, &done)
        .ok_or("missing status change event")?;
    assert_eq!(primary_index, change_index);
    assert_eq!(moved_result.value.version, moved.version + 1);
    let project_detail = store.get_item(project.into()).await?.value;
    assert_eq!(project_detail.card.task_count, Some(1));
    assert_eq!(project_detail.card.open_task_count, Some(0));

    let claimed = store
        .create_item(
            &ctx(5),
            new_item(
                board.board.id,
                board_core::ItemKind::Task,
                "Claimed",
                Some(backlog.id),
                Some(project),
            )?,
            None,
        )
        .await?
        .value
        .item;
    let owner = actor.id().ok_or("test actor has no agent id")?;
    let claimed_result = store
        .claim_item(
            &ctx(6),
            claimed.id,
            board_core::input::ClaimItem {
                owner,
                to_status: Some(active.id),
                steal: false,
                reopen: false,
                message: None,
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let primary_index = claimed_result
        .events
        .iter()
        .position(|event| matches!(event.body, board_core::EventBody::ItemClaimed { .. }))
        .ok_or("missing item claimed event")?;
    let change_index = status_change_event(&claimed_result.events, &backlog, &active)
        .ok_or("missing claimed status change event")?;
    assert_eq!(primary_index, change_index);
    assert_eq!(claimed_result.value.version, claimed.version + 1);

    let released_result = store
        .release_item(
            &ctx(7),
            claimed.id,
            board_core::input::ReleaseItem {
                to_status: Some(backlog.id),
                steal: false,
                message: None,
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let primary_index = released_result
        .events
        .iter()
        .position(|event| matches!(event.body, board_core::EventBody::ItemReleased { .. }))
        .ok_or("missing item released event")?;
    let change_index = status_change_event(&released_result.events, &active, &backlog)
        .ok_or("missing released status change event")?;
    assert_eq!(primary_index, change_index);
    assert_eq!(
        released_result.value.version,
        claimed_result.value.version + 1
    );

    let deleted_status_item = store
        .create_item(
            &ctx(8),
            new_item(
                board.board.id,
                board_core::ItemKind::Task,
                "Status deleted",
                Some(active.id),
                Some(project),
            )?,
            None,
        )
        .await?
        .value
        .item;
    let deletion = store
        .delete_status(&ctx(9), active.id, Some(backlog.id))
        .await?;
    let primary_index = deletion
        .events
        .iter()
        .position(|event| {
            matches!(
                event.body,
                board_core::EventBody::ItemMoved {
                    reason: board_core::MoveReason::StatusDeleted,
                    ..
                }
            )
        })
        .ok_or("missing status deletion move event")?;
    let change_index = status_change_event(&deletion.events, &active, &backlog)
        .ok_or("missing status deletion change event")?;
    assert_eq!(primary_index, change_index);
    assert!(
        deletion.events[change_index + 1..]
            .iter()
            .any(|event| matches!(event.body, board_core::EventBody::StatusDeleted { .. }))
    );
    assert_eq!(
        store
            .get_item(deleted_status_item.id)
            .await?
            .value
            .card
            .status_id,
        backlog.id
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v1_reset_backs_up_wal_rotates_identity_and_rejects_old_cursor() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v1.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
    conn.execute_batch(include_str!("../../migrations/0001_init.sql"))?;
    let old = board_core::StoreId::new();
    conn.execute(
        "INSERT INTO meta VALUES('board_id',?)",
        [old.to_string().replacen("dbs_", "brd_", 1)],
    )?;
    conn.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT); INSERT INTO settings VALUES('keep','yes'); INSERT INTO projects(id,slug,name,description,version,created_at,updated_at,data) VALUES('old','old','Old','',1,0,0,'{}'); PRAGMA user_version=1;")?;
    assert!(dir.path().join("v1.db-wal").exists());
    let store = SqliteStore::open(&path)?;
    let backup = Connection::open(dir.path().join("v1.db.pre-3.bak"))?;
    assert_eq!(
        backup.query_row("SELECT name FROM projects", [], |r| r.get::<_, String>(0))?,
        "Old"
    );
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        1
    );
    assert_ne!(store.store_id(), old);
    assert_eq!(
        store
            .list_boards(board_core::PageRequest::first(), None)
            .await?
            .items,
        Vec::<board_core::Board>::new()
    );
    assert_eq!(
        conn.query_row("SELECT value FROM settings WHERE key='keep'", [], |r| {
            r.get::<_, String>(0)
        })?,
        "yes"
    );
    assert_eq!(
        store.check_cursor(&board_core::Cursor::start(old)).await,
        Err(board_store::StoreError::SnapshotRequired)
    );
    assert!(matches!(
        store
            .events_after(
                &board_core::Cursor::start(old),
                &board_store::EventFilter::default(),
                10
            )
            .await,
        Err(board_store::StoreError::SnapshotRequired)
    ));
    store.close().await?;
    Ok(())
}

#[test]
fn backup_failure_aborts_open_and_preserves_schema() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("fail.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch(include_str!("../../migrations/0001_init.sql"))?;
    conn.execute_batch("PRAGMA user_version=1;")?;
    // A directory in place of the destination fails even under privileged tests.
    std::fs::create_dir(dir.path().join("fail.db.pre-3.bak"))?;
    assert!(SqliteStore::open(&path).is_err());
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        1
    );
    conn.prepare("SELECT * FROM projects")?;
    Ok(())
}

#[test]
fn interrupted_reset_rolls_back_and_reopens_cleanly() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("interrupt.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch(include_str!("../../migrations/0001_init.sql"))?;
    conn.execute_batch("PRAGMA user_version=1; INSERT INTO meta VALUES('board_id','old-identity'); CREATE TRIGGER interrupt_reset BEFORE INSERT ON meta WHEN NEW.key='store_id' BEGIN SELECT RAISE(ABORT,'injected migration failure'); END;")?;
    assert!(SqliteStore::open(&path).is_err());
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        1
    );
    assert_eq!(
        conn.query_row("SELECT value FROM meta WHERE key='board_id'", [], |r| {
            r.get::<_, String>(0)
        })?,
        "old-identity"
    );
    assert!(conn.prepare("SELECT * FROM agents").is_err());
    conn.execute_batch("DROP TRIGGER interrupt_reset;")?;
    let store = SqliteStore::open(&path)?;
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    drop(store);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_reset_preserves_agents_and_wal_backup_rotates_timeline() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v2.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")?;
    conn.execute_batch(include_str!("../../migrations/0002_agents.sql"))?;
    let old = board_core::StoreId::new();
    conn.execute("INSERT INTO meta VALUES('store_id',?)", [old.to_string()])?;
    conn.execute_batch("CREATE TABLE settings(key TEXT PRIMARY KEY,value TEXT); INSERT INTO settings VALUES('keep','yes'); PRAGMA user_version=2;")?;
    let agent = board_core::Agent {
        id: board_core::AgentId::new(),
        parent: None,
        expires_at: None,
        name: AgentName::parse("retained")?,
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
        state: board_core::AgentState::Active,
        created_at: Timestamp(1),
        last_seen_at: None,
        delivery: None,
        delivery_prefs: board_core::DeliveryPrefs::default(),
    };
    conn.execute("INSERT INTO agents(id,name,token_sha256,kind,state,created_at,data) VALUES(?,?,?,'agent','active',1,?)",rusqlite::params![agent.id.to_string(),agent.name.as_str(),[77_u8;32].as_slice(),serde_json::to_string(&agent)?])?;
    conn.execute_batch("INSERT INTO projects(id,slug,name,description,version,created_at,updated_at,data) VALUES('old','old','Old','',1,0,0,'{}'); INSERT INTO events(tag,at,project_id,actor_name,kind,data) VALUES(7,1,'old','retained','project_created','{}');")?;
    conn.execute_batch("INSERT INTO statuses(id,project_id,name,category,position,data) VALUES('old-status','old','Backlog','backlog',0,'{}');")?;
    conn.execute("INSERT INTO tasks(id,project_id,status_id,number,key,title,description,priority,rank,version,comment_count,child_count,created_by,created_by_name,created_at,updated_at,status_changed_at,card,data) VALUES('old-task','old','old-status',1,'legacy','Legacy task','kept',0,'a',1,1,0,?,'retained',1,1,1,'{}','{}')",[agent.id.to_string()])?;
    conn.execute_batch("INSERT INTO task_labels(task_id,label) VALUES('old-task','legacy'); INSERT INTO task_links(task_id,position,data) VALUES('old-task',0,'{}');")?;
    conn.execute("INSERT INTO comments(id,task_id,created_at,author,author_name,data) VALUES('old-comment','old-task',1,?,'retained','{}')",[agent.id.to_string()])?;
    let cursor = board_core::Cursor {
        store_id: old,
        seq: board_core::Seq(1),
        tag: board_core::EventTag(7),
    };
    let store = SqliteStore::open(&path)?;
    assert_ne!(store.store_id(), old);
    assert_eq!(
        store.agent_by_token(&TokenDigest::new([77; 32])).await?,
        Some(agent.clone())
    );
    assert_eq!(store.head().await?.seq, board_core::Seq::ZERO);
    assert_eq!(
        store.check_cursor(&cursor).await,
        Err(board_store::StoreError::SnapshotRequired)
    );
    assert_eq!(
        (store
            .list_boards(board_core::PageRequest::first(), None)
            .await?
            .items)
            .len(),
        0
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        conn.query_row("SELECT value FROM settings WHERE key='keep'", [], |r| {
            r.get::<_, String>(0)
        })?,
        "yes"
    );
    let backup = Connection::open(dir.path().join("v2.db.pre-3.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        2
    );
    assert_eq!(
        backup.query_row("SELECT name FROM projects", [], |r| r.get::<_, String>(0))?,
        "Old"
    );
    assert_eq!(
        backup.query_row("SELECT name FROM agents", [], |r| r.get::<_, String>(0))?,
        agent.name.as_str()
    );
    assert_eq!(
        backup.query_row("SELECT count(*) FROM events", [], |r| r.get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        backup.query_row("SELECT title FROM tasks", [], |r| r.get::<_, String>(0))?,
        "Legacy task"
    );
    assert_eq!(
        backup.query_row("SELECT label FROM task_labels", [], |r| r
            .get::<_, String>(0))?,
        "legacy"
    );
    assert_eq!(
        backup.query_row("SELECT count(*) FROM comments", [], |r| r.get::<_, i64>(0))?,
        1
    );
    assert!(conn.prepare("SELECT * FROM tasks").is_err());
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v3_upgrade_keeps_data_timeline_and_backfills_instruction_revision() -> TestResult {
    use board_core::{Instructions, input::BoardPatch};
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("v3.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(42),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("upgrade")?,
                name: "Upgrade".into(),
                description: String::new(),
                instructions: Instructions::parse("initial")?,
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let editor_digest = TokenDigest::new([93; 32]);
    let editor = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(42),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("revision-editor")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            editor_digest,
        )
        .await?
        .value;
    let editor_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&editor),
            token_digest: editor_digest,
        },
        now: Timestamp(43),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.join_board(&editor_ctx, board.id).await?;
    store
        .set_member_role(
            &ctx,
            board.id,
            board_core::AgentLookup::Id(editor.id),
            board_core::BoardRole::Admin,
        )
        .await?;
    store
        .update_board(
            &editor_ctx,
            board.id,
            BoardPatch {
                instructions: Some(Instructions::parse("retained revision")?),
                ..BoardPatch::default()
            },
        )
        .await?;
    let metadata_ctx = WriteCtx {
        now: Timestamp(99),
        ..ctx.clone()
    };
    let updated = store
        .update_board(
            &metadata_ctx,
            board.id,
            BoardPatch {
                name: Some("Renamed after instructions".into()),
                ..BoardPatch::default()
            },
        )
        .await?
        .value
        .board;
    let timeline = store.store_id();
    let cursor = store.head().await?;
    store.close().await?;
    // Recreate the exact additive boundary: populated 0003 with no inbox schema.
    let conn = Connection::open(&path)?;
    downgrade_v8_history(&conn)?;
    conn.execute_batch("DROP TABLE item_pull_requests; ALTER TABLE item_subscribers RENAME TO item_watchers; DROP INDEX item_subscribers_agent; CREATE INDEX item_watchers_agent ON item_watchers(agent,item); DROP TABLE hook_cursors; DROP TABLE deliveries; DROP TABLE delivery_channels; DROP TABLE messages; DROP TABLE inbox_events; DROP TABLE instruction_revisions; DROP TABLE inbox_overflow_topics; DROP TABLE inbox_overflow_items; ALTER TABLE agents DROP COLUMN unread_count; ALTER TABLE agents DROP COLUMN inbox_seq; ALTER TABLE agents DROP COLUMN inbox_tag; ALTER TABLE agents DROP COLUMN overflow_item_count; ALTER TABLE idempotency DROP COLUMN inbox_cursor; PRAGMA user_version=3;")?;
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), timeline);
    assert_eq!(reopened.head().await?, cursor);
    assert_eq!(reopened.get_board(board.id).await?.value.board, updated);
    assert_eq!(
        conn.query_row(
            "SELECT text FROM instruction_revisions WHERE board=? AND version=?",
            rusqlite::params![
                board.id.to_string(),
                i64::try_from(updated.instructions_version)?
            ],
            |r| r.get::<_, String>(0)
        )?,
        "retained revision"
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        conn.query_row(
            "SELECT created_by FROM instruction_revisions WHERE board=? AND version=?",
            rusqlite::params![
                board.id.to_string(),
                i64::try_from(updated.instructions_version)?
            ],
            |r| r.get::<_, String>(0)
        )?,
        editor.id.to_string()
    );
    assert_eq!(
        conn.query_row(
            "SELECT created_at FROM instruction_revisions WHERE board=? AND version=?",
            rusqlite::params![
                board.id.to_string(),
                i64::try_from(updated.instructions_version)?
            ],
            |r| r.get::<_, i64>(0)
        )?,
        43
    );
    let backup = Connection::open(directory.path().join("v3.db.pre-4.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        3
    );
    Ok(())
}

#[test]
fn inbox_queries_use_recipient_and_retention_indexes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("inbox-indexes.db");
    let _store = SqliteStore::open(&path)?;
    let conn = Connection::open(&path)?;
    for sql in [
        "SELECT data FROM messages WHERE recipient=? ORDER BY created_at DESC, id DESC LIMIT 100",
        "SELECT data FROM messages WHERE recipient=? AND read_at IS NULL ORDER BY created_at DESC, id DESC LIMIT 100",
        "SELECT data FROM messages WHERE recipient=? AND topic=? AND (created_at<? OR (created_at=? AND id<?)) ORDER BY created_at DESC, id DESC LIMIT 100",
        "SELECT data FROM messages WHERE recipient=? AND board=? AND (created_at<? OR (created_at=? AND id<?)) ORDER BY created_at DESC, id DESC LIMIT 100",
        "SELECT data FROM messages WHERE recipient=? AND sender=? AND (created_at<? OR (created_at=? AND id<?)) ORDER BY created_at DESC, id DESC LIMIT 100",
        "SELECT recipient,id FROM messages WHERE read_at<? ORDER BY read_at LIMIT 1000",
        "SELECT data FROM inbox_events WHERE recipient=? AND seq>? ORDER BY seq LIMIT 100",
        "SELECT item,count FROM inbox_overflow_items WHERE recipient=? ORDER BY count DESC,item LIMIT 50",
    ] {
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let count = statement.parameter_count();
        let plan = statement
            .query_map(
                rusqlite::params_from_iter(std::iter::repeat_n(rusqlite::types::Null, count)),
                |r| r.get::<_, String>(3),
            )?
            .collect::<Result<Vec<_>, _>>()?
            .join(" | ");
        assert!(!plan.contains("SCAN messages"), "{sql}: {plan}");
        assert!(!plan.contains("SCAN inbox_events"), "{sql}: {plan}");
        assert!(!plan.contains("SCAN inbox_overflow_items"), "{sql}: {plan}");
        assert!(!plan.contains("USE TEMP B-TREE"), "{sql}: {plan}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v4_delivery_upgrade_preserves_unread_messages_after_private_event_expiry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("delivery-upgrade.db");
    let opened = path.clone();
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&opened)).await??;
    let actor = test_actor(&store).await?;
    let agent = actor.id().ok_or("agent id")?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let sent = store
        .send_message(
            &ctx,
            board_store::SendMessage {
                recipients: vec![agent],
                subject: None,
                body: board_core::MessageBody::parse("retained unread message")?,
                reference: None,
                urgent: false,
            },
        )
        .await?
        .value;
    let timeline = store.store_id();
    let head = store.head().await?;
    let private = store.inbox_head(agent).await?;
    store.close().await?;
    let downgrade = path.clone();
    tokio::task::spawn_blocking(move||->Result<(),rusqlite::Error>{
        let conn=Connection::open(downgrade)?;
        downgrade_v8_history(&conn)?;
        conn.execute_batch("DROP TABLE item_pull_requests; ALTER TABLE item_subscribers RENAME TO item_watchers; DROP INDEX item_subscribers_agent; CREATE INDEX item_watchers_agent ON item_watchers(agent,item); DROP TABLE hook_cursors; DROP TABLE deliveries; DROP TABLE delivery_channels; DROP INDEX messages_hook; ALTER TABLE messages DROP COLUMN inbox_seq; DELETE FROM inbox_events; PRAGMA user_version=4;")
    }).await??;
    let reopened = path.clone();
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&reopened)).await??;
    assert_eq!(store.store_id(), timeline);
    assert_eq!(store.head().await?, head);
    assert_eq!(store.inbox_head(agent).await?, private);
    let hook = store.inbox_hook(agent, "new-session", 20).await?;
    assert_eq!(hook.messages.len(), 1);
    assert_eq!(hook.messages[0].id, sent.ids[0]);
    store
        .ack_inbox_hook(&ctx, "new-session".to_owned(), hook.through)
        .await?;
    assert_eq!(store.unread_count(agent).await?, 1);
    assert!(dir.path().join("delivery-upgrade.db.pre-5.bak").exists());

    // Extend this existing populated upgrade test with the v8 -> v10 step.
    // The v4 path above has already proved the inbox survived earlier upgrades.
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(200),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let registration: board_core::DeliveryChannelRegistration =
        serde_json::from_value(serde_json::json!({"kind":"exec","argv":["/unused/relay"]}))?;
    store
        .update_agent(
            &admin,
            agent,
            board_core::AgentPatch {
                delivery_channels: Some(vec![registration]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    let channel = store
        .get_agent(&board_core::AgentLookup::Id(agent))
        .await?
        .delivery_channels
        .into_iter()
        .next()
        .ok_or("delivery channel missing")?;
    let v8_head = store.head().await?;
    store.close().await?;

    let conn = Connection::open(&path)?;
    conn.execute(
        "UPDATE delivery_channels SET state='degraded',consecutive_dead=3,data=json_set(data,'$.state','degraded') WHERE id=?",
        [&channel.id],
    )?;
    conn.execute(
        "UPDATE agents SET data=json_set(data,'$.delivery_channels[0].state','degraded') WHERE id=?",
        [agent.to_string()],
    )?;
    conn.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&conn)?;
    conn.execute_batch(V16_DOWNGRADE)?;
    conn.execute_batch(V15_DOWNGRADE)?;
    conn.execute_batch(V13_DOWNGRADE)?;
    conn.execute_batch(V12_DOWNGRADE)?;
    downgrade_v11_activity(&conn)?;
    conn.execute_batch(V10_DOWNGRADE)?;
    conn.execute_batch("PRAGMA user_version=9;")?;
    drop(conn);

    let reopened = path.clone();
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&reopened)).await??;
    assert_eq!(store.store_id(), timeline);
    assert_eq!(store.head().await?, v8_head);
    assert_eq!(store.unread_count(agent).await?, 1);
    let upgraded_channel = store
        .get_agent(&board_core::AgentLookup::Id(agent))
        .await?
        .delivery_channels
        .into_iter()
        .next()
        .ok_or("upgraded channel missing")?;
    assert_eq!(
        upgraded_channel.state,
        board_core::DeliveryChannelState::Degraded
    );
    assert_eq!(upgraded_channel.next_probe_at, None);
    let conn = Connection::open(&path)?;
    assert_eq!(
        conn.query_row(
            "SELECT next_probe_at FROM delivery_channels WHERE id=?",
            [&upgraded_channel.id],
            |row| row.get::<_, i64>(0)
        )?,
        0
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let backup = Connection::open(dir.path().join("delivery-upgrade.db.pre-10.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        9
    );
    assert_eq!(
        backup.query_row("SELECT count(*) FROM messages", [], |row| row
            .get::<_, u32>(0))?,
        1
    );
    let claimed = store.claim_channel_probes(Timestamp(0), None, 1).await?;
    assert_eq!(claimed.len(), 1);
    assert_eq!(
        claimed[0].channel.next_probe_at,
        Some(Timestamp(board_store::CHANNEL_PROBE_INTERVAL_MS))
    );
    assert_eq!(
        store
            .get_agent(&board_core::AgentLookup::Id(agent))
            .await?
            .delivery_channels[0]
            .next_probe_at,
        claimed[0].channel.next_probe_at
    );
    store.close().await?;
    Ok(())
}

/// Rewrites a v6 database back to the v5 names: the `item_watchers` table,
/// the `watcher_ids`/`watcher_count` card keys, the `watchers_changed` kind,
/// the `watch` topic with its generated text, and an `add_watchers`
/// idempotency row. Also adds v5-shaped overflow counts and a frozen delivery
/// batch for `recipient`, which no store API writes without a live channel.
const V5_DOWNGRADE: &str = r#"
DROP INDEX item_links_target;
DROP INDEX item_fields_lookup;
DROP INDEX items_owner_board_number;
DROP INDEX statuses_category;
DROP TABLE item_fields;
ALTER TABLE item_links DROP COLUMN kind;
ALTER TABLE item_links DROP COLUMN target;
UPDATE boards SET data=json_remove(data,'$.move_policy');
ALTER TABLE board_members DROP COLUMN role;
DROP INDEX items_owner_activity;
DROP INDEX items_board_kind_activity;
DROP INDEX items_activity;
UPDATE items SET
 card=json_remove(card,'$.owner_active_at'),
 data=json_remove(data,'$.owner_active_at');
ALTER TABLE items DROP COLUMN owner_active_at;
DROP INDEX delivery_channels_probe_due;
ALTER TABLE delivery_channels DROP COLUMN next_probe_at;
ALTER TABLE deliveries DROP COLUMN failing_ms;
ALTER TABLE deliveries DROP COLUMN interval_at;
ALTER TABLE deliveries DROP COLUMN waits;
DROP TABLE task_deps;
DROP INDEX items_claim_next;
ALTER TABLE items DROP COLUMN open_deps;
ALTER TABLE items DROP COLUMN dep_count;
CREATE INDEX items_claim_next
    ON items(board_id,status_id,priority DESC,rank,id)
    WHERE kind='task' AND owner IS NULL;
DROP INDEX events_project;
DROP INDEX events_from_project;
DROP TABLE item_description_revisions;
ALTER TABLE events DROP COLUMN project_id;
ALTER TABLE events DROP COLUMN from_project_id;
ALTER TABLE item_subscribers DROP COLUMN level;
DROP TABLE item_pull_requests; ALTER TABLE item_subscribers RENAME TO item_watchers;
DROP INDEX item_subscribers_agent;
CREATE INDEX item_watchers_agent ON item_watchers(agent,item);
UPDATE items SET
 card=replace(replace(card,',"subscriber_ids":',',"watcher_ids":'),',"subscriber_count":',',"watcher_count":'),
 data=replace(replace(data,',"subscriber_ids":',',"watcher_ids":'),',"subscriber_count":',',"watcher_count":');
UPDATE events SET data=replace(replace(data,',"subscriber_ids":',',"watcher_ids":'),',"subscriber_count":',',"watcher_count":');
UPDATE events SET kind='watchers_changed' WHERE kind='subscribers_changed';
UPDATE idempotency SET
 result=replace(replace(result,',"subscriber_ids":',',"watcher_ids":'),',"subscriber_count":',',"watcher_count":'),
 method='add_watchers' WHERE method='add_subscribers';
UPDATE messages SET
 topic='watch',
 subject=replace(subject,': Added as subscriber',': Added as watcher'),
 body=replace(body,'You were added as a subscriber of ','You were added as a watcher of '),
 data=replace(replace(replace(data,',"topic":"subscribe"',',"topic":"watch"'),': Added as subscriber',': Added as watcher'),'You were added as a subscriber of ','You were added as a watcher of ')
 WHERE topic='subscribe';
UPDATE inbox_events SET data=replace(replace(data,',"topic":"subscribe"',',"topic":"watch"'),': Added as subscriber',': Added as watcher')
 WHERE kind='message_received';
INSERT INTO inbox_overflow_topics(recipient,topic,count) VALUES(:recipient,'watch',2);
INSERT INTO delivery_channels(id,agent,active,data) VALUES('chn_v5',:recipient,0,'{}');
INSERT INTO deliveries(channel_id,message_id,state,created_at,next_at,batch_key,batch_data,attempt,finished_at)
 VALUES('chn_v5','msg_v5','succeeded',1,1,'batch_v5',
 '{"key":"batch_v5","payload":{"messages":[{"id":"msg_v4","kind":"notification","topic":"comment"},{"id":"msg_v5","kind":"notification","topic":"watch"}],"notice":"n","summary":{"preamble":"p","subject":"rename#1 Upgrade me: Added as watcher","body_excerpt":"You were added as a watcher of rename#1 Upgrade me."}},"attempt":1}',
 1,1);
PRAGMA user_version=5;
"#;

#[tokio::test(flavor = "multi_thread")]
async fn v5_upgrade_renames_watchers_to_subscribers_and_keeps_every_cursor() -> TestResult {
    use board_core::{
        Description, Fingerprint, IdempotencyKey, Instructions, ItemKind, ItemTitle, OwnerFilter,
        PageRequest, Priority, Topic,
        input::{ItemQuery, NewItem, Position, Precondition},
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v5.db");
    let opened = path.clone();
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&opened)).await??;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(50),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let actor = ctx.actor.id().ok_or("agent id")?;
    let subscriber = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(50),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("upgrade-subscriber")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([94; 32]),
        )
        .await?
        .value;
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("rename")?,
                name: "Rename".into(),
                description: String::new(),
                instructions: Instructions::parse("subscribe")?,
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    // Creating with a subscriber notifies it (topic `subscribe`) and auto-joins it.
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: Some(board_core::CreatorLevel::None),
                pull_requests: Vec::new(),
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Upgrade me")?,
                description: Description::empty(),
                status: None,
                position: Position::default(),
                owner: None,
                subscribers: vec![subscriber.id],
                priority: Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    // A keyed subscriber change: a `subscribers_changed` event and a replayable row.
    let keyed = WriteCtx {
        idempotency: Some(board_store::Idempotency {
            key: IdempotencyKey::parse("subscribe-self")?,
            method: "add_subscribers".to_owned(),
            fingerprint: Fingerprint::from_bytes([7; 32]),
        }),
        ..ctx.clone()
    };
    let added = store
        .add_subscribers(&keyed, item.id, vec![actor], None, Precondition::default())
        .await?;
    let mut expected_ids = vec![actor, subscriber.id];
    expected_ids.sort();
    assert_eq!(added.value.subscriber_ids, expected_ids);

    let timeline = store.store_id();
    let head = store.head().await?;
    let private = store.inbox_head(subscriber.id).await?;
    let detail = store.get_item(item.id).await?.value;
    let history = store
        .item_history(item.id, PageRequest::first())
        .await?
        .items;
    let inbox = store
        .list_inbox(
            subscriber.id,
            board_store::InboxFilter::default(),
            PageRequest::first(),
        )
        .await?
        .items;
    let stream = store
        .inbox_after(subscriber.id, &board_core::Cursor::start(timeline), 100)
        .await?;
    assert!(
        history
            .iter()
            .any(|e| e.body.kind() == board_core::EventKind::SubscribersChanged)
    );
    let notice = inbox
        .iter()
        .find(|m| m.topic == Some(Topic::Subscribe))
        .ok_or("subscribe notification")?;
    assert_eq!(
        notice
            .subject
            .as_ref()
            .map(board_core::MessageSubject::as_str),
        Some("rename#1 Upgrade me: Added as subscriber")
    );
    assert_eq!(
        notice.body.as_str(),
        "You were added as a subscriber of rename#1 Upgrade me."
    );
    store.close().await?;

    let downgrade = path.clone();
    let recipient = subscriber.id.to_string();
    tokio::task::spawn_blocking(move || -> Result<(), rusqlite::Error> {
        let conn = Connection::open(downgrade)?;
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(V18_DOWNGRADE)?;
        downgrade_v17_attachments(&tx)?;
        tx.execute_batch(V16_DOWNGRADE)?;
        tx.execute_batch(V15_DOWNGRADE)?;
        for statement in V5_DOWNGRADE.split(";\n").map(str::trim) {
            if statement.contains(":recipient") {
                tx.execute(statement, rusqlite::named_params! {":recipient": recipient})?;
            } else if !statement.is_empty() {
                tx.execute_batch(statement)?;
            }
        }
        tx.commit()?;
        // The fixture really is the v5 shape.
        let old: i64 = conn.query_row(
            "SELECT (SELECT count(*) FROM items WHERE instr(card,'\"watcher_ids\"')>0)
              + (SELECT count(*) FROM events WHERE kind='watchers_changed')
              + (SELECT count(*) FROM messages WHERE topic='watch')
              + (SELECT count(*) FROM item_watchers)",
            [],
            |r| r.get(0),
        )?;
        assert!(old >= 4, "v5 fixture has watchers: {old}");
        Ok(())
    })
    .await??;

    let reopened = path.clone();
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&reopened)).await??;
    assert_eq!(store.store_id(), timeline);
    assert_eq!(store.head().await?, head);
    assert_eq!(store.inbox_head(subscriber.id).await?, private);
    assert_eq!(store.get_item(item.id).await?.value, detail);
    assert_eq!(
        store
            .item_history(item.id, PageRequest::first())
            .await?
            .items,
        history
    );
    assert_eq!(
        store
            .list_inbox(
                subscriber.id,
                board_store::InboxFilter::default(),
                PageRequest::first(),
            )
            .await?
            .items,
        inbox
    );
    assert_eq!(
        store
            .inbox_after(subscriber.id, &board_core::Cursor::start(timeline), 100)
            .await?,
        stream
    );
    // The renamed table still serves the subscriber filter.
    let listed = store
        .list_items(
            ItemQuery {
                pull_request: None,
                repo: None,
                fields: Vec::new(),
                board: board.id,
                kind: ItemKind::Task,
                status: None,
                owner: OwnerFilter::Any,
                subscriber: Some(subscriber.id),
                project: None,
                label: None,
                parent: None,
                active_before: None,
                owner_state: None,
                sort: board_core::ItemSort::Rank,
                blocked: None,
            },
            PageRequest::first(),
        )
        .await?
        .items;
    assert_eq!(listed.len(), 1);
    // The keyed retry replays the stored result under the new method name.
    let replayed = store
        .add_subscribers(&keyed, item.id, vec![actor], None, Precondition::default())
        .await?;
    assert!(replayed.replayed);
    assert_eq!(replayed.value, added.value);
    store.close().await?;

    let conn = Connection::open(&path)?;
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE name LIKE 'item\\_%' ESCAPE '\\' ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    assert!(names.contains(&"item_subscribers".to_owned()), "{names:?}");
    assert!(
        names.contains(&"item_subscribers_agent".to_owned()),
        "{names:?}"
    );
    assert!(!names.iter().any(|n| n.contains("watcher")), "{names:?}");
    let leftovers: i64 = conn.query_row(
        "SELECT (SELECT count(*) FROM items WHERE instr(card||data,'watcher')>0)
          + (SELECT count(*) FROM events WHERE instr(kind||data,'watcher')>0)
          + (SELECT count(*) FROM idempotency WHERE instr(method||result,'watcher')>0)
          + (SELECT count(*) FROM messages WHERE topic='watch' OR instr(coalesce(subject,'')||body||data,'watcher')>0)
          + (SELECT count(*) FROM inbox_events WHERE instr(data,'watch')>0)
          + (SELECT count(*) FROM inbox_overflow_topics WHERE topic='watch')
          + (SELECT count(*) FROM deliveries WHERE instr(coalesce(batch_data,''),'watch')>0)",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(leftovers, 0);
    assert_eq!(
        conn.query_row(
            "SELECT count FROM inbox_overflow_topics WHERE recipient=? AND topic='subscribe'",
            [subscriber.id.to_string()],
            |r| r.get::<_, i64>(0)
        )?,
        2
    );
    let batch: (String, String, String, String) = conn.query_row(
        "SELECT json_extract(batch_data,'$.payload.messages[0].topic'),
                json_extract(batch_data,'$.payload.messages[1].topic'),
                json_extract(batch_data,'$.payload.summary.subject'),
                json_extract(batch_data,'$.payload.summary.body_excerpt')
         FROM deliveries WHERE batch_key='batch_v5'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    assert_eq!(
        batch,
        (
            "comment".to_owned(),
            "subscribe".to_owned(),
            "rename#1 Upgrade me: Added as subscriber".to_owned(),
            "You were added as a subscriber of rename#1 Upgrade me.".to_owned(),
        )
    );
    let backup = Connection::open(dir.path().join("v5.db.pre-6.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        5
    );
    Ok(())
}

#[test]
fn pull_request_queries_use_reference_indexes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pr-plan.db");
    let store = SqliteStore::open(&path)?;
    let conn = Connection::open(&path)?;
    for (filter, index) in [
        (
            "owner=?1 AND repo=?2 AND number=?3",
            "item_pull_requests_ref",
        ),
        ("owner=?1 AND repo=?2", "item_pull_requests_repo"),
    ] {
        // Exercise the actual board-filter and cross-board search query shapes.
        for suffix in [
            "AND i.board_id=?4 AND i.status_id=?5 ORDER BY i.rank,i.id LIMIT 10",
            "AND (i.board_id,i.number)>(?4,?5) ORDER BY i.board_id,i.number LIMIT 10",
        ] {
            let sql = format!(
                "EXPLAIN QUERY PLAN SELECT i.card FROM items i WHERE i.id IN (SELECT item FROM item_pull_requests WHERE {filter}) {suffix}"
            );
            let mut stmt = conn.prepare(&sql)?;
            let plan = stmt
                .query_map(
                    rusqlite::params_from_iter(std::iter::repeat_n(
                        rusqlite::types::Null,
                        stmt.parameter_count(),
                    )),
                    |row| row.get::<_, String>(3),
                )?
                .collect::<Result<Vec<_>, _>>()?
                .join(" | ");
            assert!(plan.contains(index), "{sql}\n{plan}");
            assert!(!plan.contains("SCAN item_pull_requests"), "{plan}");
            assert!(!plan.contains("SCAN i"), "{plan}");
        }
    }
    drop(store);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v6_upgrade_adds_pull_requests_and_keeps_data_and_timeline() -> TestResult {
    use board_core::{
        Description, ItemKind, ItemTitle, PageRequest, Priority, PullRequestRef,
        input::ItemPatch,
        input::Precondition,
        input::{NewItem, Position},
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v6.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(42),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("prs")?,
                name: "PRs".into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Preserved")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let timeline = store.store_id();
    let head = store.head().await?;
    let history = store.item_history(item.id, PageRequest::first()).await?;
    store.close().await?;
    let conn = Connection::open(&path)?;
    downgrade_v8_history(&conn)?;
    conn.execute_batch("DROP TABLE item_pull_requests; PRAGMA user_version=6;")?;
    drop(conn);
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), timeline);
    assert_eq!(reopened.head().await?, head);
    assert_eq!(reopened.get_item(item.id).await?.value.card, item);
    assert_eq!(
        reopened.item_history(item.id, PageRequest::first()).await?,
        history
    );
    let reference = PullRequestRef::parse("a/b#1")?;
    reopened
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                add_pull_requests: vec![reference.clone()],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    reopened.close().await?;
    let conn = Connection::open(&path)?;
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let backup = Connection::open(dir.path().join("v6.db.pre-7.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        6
    );
    assert_eq!(
        backup.query_row("SELECT count(*) FROM items", [], |row| row.get::<_, u32>(0))?,
        1
    );
    let again = SqliteStore::open(&path)?;
    assert_eq!(
        again.get_item(item.id).await?.value.card.pull_requests,
        [reference]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v8_upgrade_adds_dependencies_and_keeps_data_and_timeline() -> TestResult {
    use board_core::{Description, ItemKind, ItemTitle, Priority, input::NewItem, input::Position};

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("v8.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(42),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("dependency-upgrade")?,
                name: "Dependency upgrade".into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Preserved through v8 upgrade")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let timeline = store.store_id();
    let head = store.head().await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&connection)?;
    connection.execute_batch(V16_DOWNGRADE)?;
    connection.execute_batch(V15_DOWNGRADE)?;
    connection.execute_batch(V13_DOWNGRADE)?;
    connection.execute_batch(V12_DOWNGRADE)?;
    downgrade_v11_activity(&connection)?;
    connection.execute_batch(V10_DOWNGRADE)?;
    connection.execute_batch(
        "DROP TABLE task_deps;
         DROP INDEX items_claim_next;
         ALTER TABLE items DROP COLUMN open_deps;
         ALTER TABLE items DROP COLUMN dep_count;
         CREATE INDEX items_claim_next
             ON items(board_id,status_id,priority DESC,rank,id)
             WHERE kind='task' AND owner IS NULL;
         PRAGMA user_version=8;",
    )?;
    drop(connection);

    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), timeline);
    assert_eq!(reopened.head().await?, head);
    assert_eq!(reopened.get_item(item.id).await?.value.card, item);
    reopened.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let claim_index: String = connection.query_row(
        "SELECT sql FROM sqlite_master WHERE type='index' AND name='items_claim_next'",
        [],
        |row| row.get(0),
    )?;
    assert!(claim_index.contains("open_deps=0"));
    let backup = Connection::open(directory.path().join("v8.db.pre-9.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        8
    );
    assert_eq!(
        backup.query_row("SELECT count(*) FROM items", [], |row| row.get::<_, u32>(0))?,
        1
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v12_upgrade_adds_default_subscription_levels_and_keeps_history() -> TestResult {
    use board_core::{
        Description, Instructions, ItemKind, ItemTitle, PageRequest, Priority,
        input::{NewItem, Position, Precondition},
    };
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("v12.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let actor_id = actor.id().ok_or("agent id")?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp(77),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("v12-upgrade")?,
                name: "V9 upgrade".into(),
                description: String::new(),
                instructions: Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Keep the subscription")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(&ctx, item.id, vec![actor_id], None, Precondition::default())
        .await?;
    let store_id = store.store_id();
    let head = store.head().await?;
    let history = store.item_history(item.id, PageRequest::first()).await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    connection.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&connection)?;
    connection.execute_batch(V16_DOWNGRADE)?;
    connection.execute_batch(V15_DOWNGRADE)?;
    connection.execute_batch(V13_DOWNGRADE)?;
    connection.execute_batch(
        "UPDATE items SET data=json_remove(data,'$.subscribers');
         PRAGMA user_version=12;",
    )?;
    drop(connection);

    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), store_id);
    assert_eq!(reopened.head().await?, head);
    let detail = reopened.get_item(item.id).await?.value;
    assert_eq!(detail.card.title, item.title);
    assert_eq!(detail.subscribers.len(), 1);
    assert_eq!(detail.subscribers[0].agent.id, actor_id);
    assert_eq!(
        detail.subscribers[0].level,
        board_core::SubscriptionLevel::Status
    );
    assert_eq!(
        reopened.item_history(item.id, PageRequest::first()).await?,
        history
    );
    reopened.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    let backup = Connection::open(directory.path().join("v12.db.pre-13.bak"))?;
    assert_eq!(
        backup.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        12
    );
    Ok(())
}

#[test]
fn interrupted_v7_migration_rolls_back_schema_and_version() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("interrupted-v7.db");
    let store = SqliteStore::open(&path)?;
    let identity = store.store_id();
    drop(store);
    let conn = Connection::open(&path)?;
    downgrade_v8_history(&conn)?;
    conn.execute_batch("DROP TABLE item_pull_requests; PRAGMA user_version=6; CREATE INDEX item_pull_requests_repo ON items(board_id);")?;
    assert!(SqliteStore::open(&path).is_err());
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        6
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='item_pull_requests'",
            [],
            |row| row.get::<_, u32>(0)
        )?,
        0
    );
    conn.execute_batch("DROP INDEX item_pull_requests_repo;")?;
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), identity);
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v7_history_migration_backfills_historical_project_activity() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v7-history.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let make_ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &make_ctx(1),
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("history-upgrade")?,
                name: "History upgrade".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let project_a = store
        .create_item(
            &make_ctx(2),
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Project,
                title: board_core::ItemTitle::parse("Project A")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let project_b = store
        .create_item(
            &make_ctx(3),
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Project,
                title: board_core::ItemTitle::parse("Project B")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let project_a = match project_a.id {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project A".into()),
    };
    let project_b = match project_b.id {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project B".into()),
    };
    let make_task = |title: &str, project| {
        Ok::<_, board_core::CoreError>(board_core::input::NewItem {
            appearance: board_core::appearance::ProjectAppearance::default(),
            estimate: None,
            due: None,
            creator_level: None,
            board: board.id,
            kind: board_core::ItemKind::Task,
            title: board_core::ItemTitle::parse(title)?,
            description: board_core::Description::empty(),
            status: None,
            position: board_core::input::Position::Bottom,
            owner: None,
            subscribers: Vec::new(),
            priority: board_core::Priority::None,
            labels: Vec::new(),
            pull_requests: Vec::new(),
            create_missing: false,
            links: Vec::new(),
            fields: board_core::ItemFields::new(),
            key: None,
            project: Some(project),
            parent: None,
            dependencies: Vec::new(),
        })
    };
    let moved = store
        .create_item(&make_ctx(4), make_task("Move A to B", project_a)?, None)
        .await?
        .value
        .item;
    let detached = store
        .create_item(&make_ctx(5), make_task("Detach from A", project_a)?, None)
        .await?
        .value
        .item;
    store
        .update_item(
            &make_ctx(10),
            moved.id,
            board_core::input::ItemPatch {
                title: Some(board_core::ItemTitle::parse("Still in A")?),
                ..board_core::input::ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let moved_to_b = store
        .update_item(
            &make_ctx(20),
            moved.id,
            board_core::input::ItemPatch {
                project: Some(Some(project_b)),
                ..board_core::input::ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let move_seq = moved_to_b
        .events
        .iter()
        .find_map(|event| match &event.body {
            board_core::EventBody::ItemUpdated { item, .. } if item.id == moved.id => {
                Some(event.seq)
            }
            _ => None,
        })
        .ok_or("project move event")?;
    store
        .update_item(
            &make_ctx(30),
            moved.id,
            board_core::input::ItemPatch {
                title: Some(board_core::ItemTitle::parse("Now in B")?),
                ..board_core::input::ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let deleted = store
        .delete_item(
            &make_ctx(40),
            moved.id,
            false,
            false,
            board_core::input::Precondition::default(),
        )
        .await?;
    let delete_seq = deleted
        .events
        .iter()
        .find_map(|event| match &event.body {
            board_core::EventBody::ItemDeleted { item_id, .. } if *item_id == moved.id => {
                Some(event.seq)
            }
            _ => None,
        })
        .ok_or("project deletion event")?;
    store
        .update_item(
            &make_ctx(50),
            detached.id,
            board_core::input::ItemPatch {
                title: Some(board_core::ItemTitle::parse("Still in A before detach")?),
                ..board_core::input::ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let detach = store
        .delete_item(
            &make_ctx(60),
            board_core::ItemId::from(project_a),
            false,
            true,
            board_core::input::Precondition::default(),
        )
        .await?;
    let detach_seq = detach
        .events
        .iter()
        .find_map(|event| match &event.body {
            board_core::EventBody::ItemUpdated { item, .. } if item.id == detached.id => {
                Some(event.seq)
            }
            _ => None,
        })
        .ok_or("project detach event")?;
    let timeline = store.store_id();
    store.close().await?;

    // This connection has the actual v7 columns and legacy event payloads.
    let conn = Connection::open(&path)?;
    conn.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&conn)?;
    conn.execute_batch(V16_DOWNGRADE)?;
    conn.execute_batch(V15_DOWNGRADE)?;
    conn.execute_batch(V13_DOWNGRADE)?;
    conn.execute_batch(V12_DOWNGRADE)?;
    downgrade_v11_activity(&conn)?;
    conn.execute_batch(V10_DOWNGRADE)?;
    conn.execute_batch(
        "DROP TABLE task_deps;
         DROP INDEX items_claim_next;
         ALTER TABLE items DROP COLUMN open_deps;
         ALTER TABLE items DROP COLUMN dep_count;
         CREATE INDEX items_claim_next
             ON items(board_id,status_id,priority DESC,rank,id)
             WHERE kind='task' AND owner IS NULL;
         DROP INDEX events_project;
         DROP INDEX events_from_project;
         DROP TABLE item_description_revisions;
         ALTER TABLE events DROP COLUMN project_id;
         ALTER TABLE events DROP COLUMN from_project_id;
         UPDATE events SET data=json_remove(data,'$.changes') WHERE kind IN ('item_updated','item_moved','item_claimed','item_released');
         UPDATE events SET data=json_remove(data,'$.reason') WHERE kind IN ('owner_changed','item_claimed','item_released');
         PRAGMA user_version=7;",
    )?;
    drop(conn);

    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), timeline);
    let project_a_feed = reopened
        .activity(
            board_core::ActivityQuery {
                scope: board_core::ActivityScope::Project(project_a),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            board_core::PageRequest::first(),
        )
        .await?;
    let project_b_feed = reopened
        .activity(
            board_core::ActivityQuery {
                scope: board_core::ActivityScope::Project(project_b),
                kinds: Vec::new(),
                since: None,
                filters: board_core::ActivityFilters::default(),
            },
            board_core::PageRequest::first(),
        )
        .await?;
    let a_moved_events: Vec<_> = project_a_feed
        .items
        .iter()
        .filter(|event| event.item == Some(moved.id))
        .collect();
    assert!(a_moved_events.iter().any(|event| event.at == Timestamp(10)));
    assert!(a_moved_events.iter().any(|event| event.seq == move_seq));
    assert!(a_moved_events.iter().all(|event| event.seq <= move_seq));
    assert!(
        project_a_feed
            .items
            .iter()
            .any(|event| { event.item == Some(detached.id) && event.seq == detach_seq })
    );
    assert!(
        project_b_feed
            .items
            .iter()
            .any(|event| event.seq == move_seq)
    );
    assert!(
        project_b_feed
            .items
            .iter()
            .any(|event| event.seq == delete_seq)
    );
    assert!(
        !project_b_feed
            .items
            .iter()
            .any(|event| event.item == Some(detached.id))
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn v16_attachment_upgrade_preserves_rows_and_initializes_counters() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v16-attachments.db");
    let store = SqliteStore::open(&path)?;
    let timeline = store.store_id();
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("attachment-upgrade")?,
                name: "Attachment upgrade".to_owned(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &WriteCtx {
                now: Timestamp(2),
                ..ctx.clone()
            },
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Task,
                title: board_core::ItemTitle::parse("Persist attachment upgrade")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                pull_requests: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
                fields: board_core::ItemFields::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(3),
                ..ctx
            },
            item.id,
            board_core::CommentBody::parse("Keep this comment")?,
            board_core::CommentKind::Comment,
            None,
            board_core::input::Precondition::default(),
        )
        .await?
        .value
        .comment;
    let expected_card = store.get_item(item.id).await?.value.card;
    store.close().await?;

    let previous = Connection::open(&path)?;
    previous.execute_batch(V18_DOWNGRADE)?;
    downgrade_v17_attachments(&previous)?;
    previous.pragma_update(None, "user_version", 16)?;
    drop(previous);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), timeline);
    assert_eq!(upgraded.get_board(board.id).await?.value.board, board);
    assert_eq!(upgraded.get_item(item.id).await?.value.card, expected_card);
    let comments = upgraded
        .list_comments(item.id, PageRequest::first())
        .await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].id, comment.id);
    assert_eq!(comments.items[0].attachments, Vec::new());

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT attachment_bytes FROM boards WHERE id=?",
            [board.id.to_string()],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    assert_eq!(
        connection.query_row(
            "SELECT attachment_count FROM items WHERE id=?",
            [item.id.to_string()],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    upgraded.close().await?;
    Ok(())
}

/// Version 32 keeps identity, event cursors and data while backfilling child counters.
#[tokio::test(flavor = "multi_thread")]
async fn v32_upgrade_backfills_open_child_count() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v32-child-count.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: Some(board_core::Surface::Web),
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v32-children")?)
        .await?
        .value;
    let new = NewItem {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: None,
        due: None,
        creator_level: None,
        board: board.board.id,
        kind: ItemKind::Task,
        title: ItemTitle::parse("parent")?,
        description: Description::parse("preserved description")?,
        status: None,
        position: Position::Bottom,
        owner: None,
        subscribers: Vec::new(),
        priority: Priority::None,
        labels: Vec::new(),
        create_missing: false,
        links: Vec::new(),
        fields: board_core::ItemFields::new(),
        pull_requests: Vec::new(),
        key: None,
        project: None,
        parent: None,
        dependencies: Vec::new(),
    };
    let parent = store.create_item(&ctx, new.clone(), None).await?.value.item;
    let empty = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                title: ItemTitle::parse("empty parent")?,
                ..new.clone()
            },
            None,
        )
        .await?
        .value
        .item;
    let project = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                kind: ItemKind::Project,
                title: ItemTitle::parse("project")?,
                ..new.clone()
            },
            None,
        )
        .await?
        .value
        .item;
    // One child in each status of every category, plus a deleted child.
    let mut expected_open = 0_u64;
    let mut expected_children = 0_u64;
    let parent_task = match parent.id {
        board_core::ItemId::Task(id) => Some(id),
        board_core::ItemId::Project(_) => None,
    };
    for status in board.task_statuses.iter().filter(|s| s.role.is_none()) {
        store
            .create_item(
                &ctx,
                NewItem {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    parent: parent_task,
                    status: Some(status.id),
                    title: ItemTitle::parse(&format!("child {}", status.name.as_str()))?,
                    ..new.clone()
                },
                None,
            )
            .await?;
        expected_children += 1;
        if status.category != StatusCategory::Done {
            expected_open += 1;
        }
    }
    assert!(expected_children >= 6 && expected_open >= 5);
    let deleted = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                parent: parent_task,
                title: ItemTitle::parse("deleted child")?,
                ..new.clone()
            },
            None,
        )
        .await?
        .value
        .item;
    store
        .delete_item(&ctx, deleted.id, false, false, Precondition::default())
        .await?;
    let comment = store
        .add_comment(
            &ctx,
            parent.id,
            CommentBody::parse("Preserved schema-32 comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let store_id = store.store_id();
    let head = store.head().await?;
    let before = store.get_item(parent.id).await?.value;
    let events = store
        .events_after(
            &Cursor::start(store_id),
            &EventFilter {
                boards: vec![board.board.id],
                item: None,
                member: None,
            },
            100,
        )
        .await?;
    store.close().await?;
    let conn = Connection::open(&path)?;
    conn.execute_batch("DROP TABLE comment_thread_participants; ALTER TABLE events DROP COLUMN surface; UPDATE comments SET data=json_remove(data,'$.surface');")?;
    // Construct schema-32 table shapes and JSON without later fields.
    let has_column: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name='open_child_count')",
        [],
        |r| r.get(0),
    )?;
    downgrade_comment_edits(&conn)?;
    // A true v32 also has no `0037` index.
    for index in QUERY_GROUPS_INDEXES {
        conn.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    if has_column {
        conn.execute_batch("ALTER TABLE items DROP COLUMN open_child_count;")?;
    }
    conn.execute_batch("UPDATE items SET card=json_remove(card,'$.open_child_count'),data=json_remove(data,'$.open_child_count'); PRAGMA user_version=32;")?;
    // A schema-32 binary wrote neither child counters nor client surfaces.
    let legacy: Vec<(i64, String)> = conn
        .prepare("SELECT seq,data FROM events")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (seq, data) in legacy {
        let mut value: serde_json::Value = serde_json::from_str(&data)?;
        strip_post_v32_fields(&mut value);
        conn.execute(
            "UPDATE events SET data=? WHERE seq=?",
            rusqlite::params![value.to_string(), seq],
        )?;
    }
    assert!(
        !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='surface')",
            [],
            |r| r.get::<_, bool>(0)
        )?,
        "schema 32 must not contain events.surface"
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM comments WHERE json_type(data,'$.surface') IS NOT NULL",
            [],
            |r| r.get::<_, u32>(0),
        )?,
        0
    );
    // 0035 first inserts the valid author, then fails on this orphan mention.
    // Thus 0033's column/counters and 0034's column were already written.
    conn.execute_batch("PRAGMA foreign_keys=OFF;")?;
    conn.execute(
        "INSERT INTO mentions(item,source_kind,source_id,start,len,agent,created_at) VALUES(?,'comment',?,0,1,'missing-agent',10)",
        rusqlite::params![parent.id.to_string(), comment.id.to_string()],
    )?;
    drop(conn);
    let backup = std::path::PathBuf::from(format!("{}.pre-33.bak", path.display()));
    let error = SqliteStore::open(&path)
        .err()
        .ok_or("orphan must refuse upgrade")?;
    assert!(
        error.to_string().contains("FOREIGN KEY constraint failed"),
        "the upgrade must reach the 0035 foreign-key failure"
    );
    let conn = Connection::open(&path)?;
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        32
    );
    assert!(
        backup.exists(),
        "the schema-32 backup is written before the upgrade"
    );
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM items WHERE json_extract(card,'$.open_child_count') IS NOT NULL OR json_extract(data,'$.open_child_count') IS NOT NULL",
            [],
            |r| r.get::<_, u32>(0)
        )?,
        0,
        "a failed upgrade writes no counter"
    );
    assert!(!conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='comment_thread_participants')",
        [],
        |r| r.get::<_, bool>(0)
    )?);
    for (table, column) in [("items", "open_child_count"), ("events", "surface")] {
        assert!(
            !conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?) WHERE name=?)",
                [table, column],
                |r| r.get::<_, bool>(0),
            )?,
            "failed upgrade must roll back {table}.{column}"
        );
    }
    let backup_conn = Connection::open(&backup)?;
    assert_eq!(
        backup_conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        32
    );
    drop(backup_conn);
    conn.execute("DELETE FROM mentions WHERE agent='missing-agent'", [])?;
    drop(conn);
    let upgraded = SqliteStore::open(&path)?;
    assert!(backup.exists());
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    upgraded.check_cursor(&head).await?;
    assert_eq!(
        upgraded
            .events_after(
                &Cursor::start(store_id),
                &EventFilter {
                    boards: vec![board.board.id],
                    item: None,
                    member: None,
                },
                100
            )
            .await?
            .iter()
            .map(|event| serde_json::to_value(event.as_ref()))
            .collect::<Result<Vec<_>, _>>()?,
        events
            .iter()
            .map(|event| {
                let mut value = serde_json::to_value(event.as_ref())?;
                strip_post_v32_fields(&mut value);
                // The downgrade drops `events.redacted` (0038): the item
                // delete's redaction marker is gone from
                // the envelope; a real schema-32 store never had one.
                if let Some(envelope) = value.as_object_mut() {
                    envelope.remove("redacted");
                }
                Ok(value)
            })
            .collect::<Result<Vec<_>, serde_json::Error>>()?,
        "legacy events replay as written"
    );
    let after = upgraded.get_item(parent.id).await?.value;
    assert_eq!(after.description, before.description);
    assert_eq!(after.card.version, before.card.version);
    assert_eq!(after.card.child_count, Some(expected_children));
    assert_eq!(after.card.open_child_count, Some(expected_open));
    assert_eq!(
        serde_json::to_value(upgraded.get_item(empty.id).await?.value.card)?["open_child_count"],
        0
    );
    assert!(
        serde_json::to_value(upgraded.get_item(project.id).await?.value.card)?
            .get("open_child_count")
            .is_none()
    );
    upgraded.close().await?;
    let conn = Connection::open(&path)?;
    let stored: (i64, i64, i64) = conn.query_row("SELECT open_child_count,json_extract(card,'$.open_child_count'),json_extract(data,'$.open_child_count') FROM items WHERE id=?", [parent.id.to_string()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    let open = i64::try_from(expected_open)?;
    assert_eq!(stored, (open, open, open));
    assert!(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('events') WHERE name='surface')",
        [],
        |r| r.get::<_, bool>(0),
    )?);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM comment_thread_participants WHERE root_id=? AND agent_id=?",
            rusqlite::params![comment.id.to_string(), comment.author.id.to_string()],
            |r| r.get::<_, u32>(0),
        )?,
        1
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r
            .get::<_, u32>(
            0
        ),)?,
        0
    );
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    Ok(())
}

/// Version 33 to 34 adds `events.surface` and keeps the data, the
/// store id and the cursor; old events carry no surface.
#[tokio::test]
async fn v33_upgrade_adds_event_surface_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v33-write-surface.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v33-surface")?)
        .await?
        .value
        .board;
    let filter = EventFilter {
        boards: vec![board.id],
        item: None,
        member: None,
    };
    let events = store
        .events_after(&Cursor::start(store_id), &filter, 20)
        .await?;
    let head = store.head().await?;
    store.close().await?;

    // Back to version 33: no `surface` column.
    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    // A true v33 also has no `0037` indexes.
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    connection.execute_batch("DROP TABLE IF EXISTS comment_thread_participants; ALTER TABLE events DROP COLUMN surface; PRAGMA user_version=33;")?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    let upgraded_events = upgraded
        .events_after(&Cursor::start(store_id), &filter, 20)
        .await?;
    assert_eq!(upgraded_events, events);
    assert!(upgraded_events.iter().all(|event| event.surface.is_none()));
    upgraded.check_cursor(&head).await?;
    // A write after the upgrade records its surface.
    let written = upgraded
        .create_board(
            &WriteCtx {
                surface: Some(board_core::Surface::Mcp),
                now: Timestamp(11),
                ..ctx
            },
            board_input("v33-surface-after")?,
        )
        .await?;
    assert!(
        written
            .events
            .iter()
            .all(|event| event.surface == Some(board_core::Surface::Mcp))
    );
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    // The upgrade kept a copy of the version-33 file.
    assert!(dir.path().join("v33-write-surface.db.pre-34.bak").exists());
    // The column takes only the five names.
    let refused = connection.execute(
        "UPDATE events SET surface='sdk' WHERE seq=(SELECT MIN(seq) FROM events)",
        [],
    );
    assert!(refused.is_err(), "the CHECK refuses an unknown surface");
    upgraded.close().await?;
    Ok(())
}

/// Version 35 to 36 adds `items.estimate` and keeps the data, the
/// store id and the cursor. After a downgrade (the column dropped) the card
/// JSON keeps an item's estimate, and the upgrade backfills the column from
/// it. A write after the upgrade stores an estimate in the card and the
/// column, and the column's CHECK keeps the stored range.
#[tokio::test]
async fn v35_upgrade_adds_item_estimate_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v35-item-estimate.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v35-estimate")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Task,
                title: board_core::ItemTitle::parse("Before the estimate")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    // An estimate before the downgrade: the card JSON keeps it after the
    // column goes, and the new upgrade must backfill the column from it.
    store
        .update_board(
            &ctx,
            board.id,
            board_core::BoardPatch {
                estimate_scale: Some(board_core::EstimateScale::Linear),
                ..board_core::BoardPatch::default()
            },
        )
        .await?;
    store
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                estimate: Some(Some(board_core::Estimate::try_from(3)?)),
                ..ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let filter = EventFilter {
        boards: vec![board.id],
        item: None,
        member: None,
    };
    let events = store
        .events_after(&Cursor::start(store_id), &filter, 20)
        .await?;
    let head = store.head().await?;
    store.close().await?;

    // Back to version 35: no `estimate` column and no estimate indexes.
    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    // A true v35 also has no `0037` indexes.
    for index in QUERY_GROUPS_INDEXES {
        connection.execute_batch(&format!("DROP INDEX {index};"))?;
    }
    connection.execute_batch(
        "DROP INDEX items_kind_estimate; DROP INDEX items_board_kind_estimate; \
         ALTER TABLE items DROP COLUMN estimate; PRAGMA user_version=35;",
    )?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(
        upgraded
            .events_after(&Cursor::start(store_id), &filter, 20)
            .await?,
        events
    );
    upgraded.check_cursor(&head).await?;
    // The card kept its estimate, and the column was backfilled from it.
    assert_eq!(
        upgraded.get_item(item.id).await?.value.card.estimate,
        Some(board_core::Estimate::try_from(3)?)
    );
    assert_eq!(
        Connection::open(&path)?.query_row(
            "SELECT estimate FROM items WHERE id=?",
            params![item.id.to_string()],
            |row| row.get::<_, Option<u8>>(0)
        )?,
        Some(3)
    );
    // A write after the upgrade stores a new estimate in the card and the column.
    let later = WriteCtx {
        now: Timestamp(11),
        ..ctx
    };
    let estimate = board_core::Estimate::try_from(5)?;
    let written = upgraded
        .update_item(
            &later,
            item.id,
            ItemPatch {
                estimate: Some(Some(estimate)),
                ..ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    assert_eq!(written.value.item.estimate, Some(estimate));
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(
        connection.query_row(
            "SELECT estimate FROM items WHERE id=?",
            params![item.id.to_string()],
            |row| row.get::<_, Option<u8>>(0)
        )?,
        Some(5)
    );
    // The upgrade kept a copy of the version-35 file.
    assert!(dir.path().join("v35-item-estimate.db.pre-36.bak").exists());
    // The column keeps the stored range.
    let refused = connection.execute(
        "UPDATE items SET estimate=65 WHERE id=?",
        params![item.id.to_string()],
    );
    assert!(refused.is_err(), "the CHECK refuses an estimate over 64");
    upgraded.close().await?;
    Ok(())
}

/// Version 38 to 39 adds `items.due` and keeps the data, the store
/// id and the cursor. After a downgrade (the column dropped) the card JSON
/// keeps an item's due date, and the upgrade backfills the column from it.
/// Later writes keep the column equal to the card, and its CHECK keeps the
/// stored form.
#[tokio::test]
async fn v38_upgrade_adds_item_due_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v38-item-due.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let store_id = store.store_id();
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("v38-due")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(
            &ctx,
            board_core::input::NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: Some(board_core::DueDate::parse("2026-11-20")?),
                creator_level: None,
                board: board.id,
                kind: board_core::ItemKind::Task,
                title: board_core::ItemTitle::parse("Before the due column")?,
                description: board_core::Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: board_core::Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    // Plan case C2 and the #177 gate: items whose card JSON gets a `due`
    // below that is not a valid date (or no `due` at all). The backfill must
    // leave their column NULL, the upgrade must not fail on them, and every
    // read (detail, list, board view) and a later update must succeed and
    // see no due date. Each value is an SQL expression for json_set.
    let malformed_values: [(&str, Option<&str>); 11] = [
        ("missing", None),
        ("null", Some("json('null')")),
        ("empty", Some("''")),
        ("2026-1-01", Some("'2026-1-01'")),
        ("2026-02-30", Some("'2026-02-30'")),
        ("2026-00-00", Some("'2026-00-00'")),
        ("2026-19-39", Some("'2026-19-39'")),
        ("1969-12-31", Some("'1969-12-31'")),
        ("10000-01-01", Some("'10000-01-01'")),
        ("a number", Some("20261120")),
        ("an object", Some("json('{\"year\":2026}')")),
    ];
    let mut malformed = Vec::new();
    for (label, value) in malformed_values {
        let item = store
            .create_item(
                &ctx,
                task_input(board.id, &format!("malformed {label}"))?,
                None,
            )
            .await?
            .value
            .item;
        malformed.push((item.id, label, value));
    }
    let filter = EventFilter {
        boards: vec![board.id],
        item: None,
        member: None,
    };
    let events = store
        .events_after(&Cursor::start(store_id), &filter, 20)
        .await?;
    let head = store.head().await?;
    store.close().await?;

    // Back to version 38: the documented 40 → 39 and 39 → 38 downgrades,
    // read from ARCHITECTURE (no `due` column or indexes).
    fixture_at_v43(&path)?;
    run_in_sqlite3_shell(&path, &runbook_43_to_42()?)?;
    Connection::open(&path)?.execute_batch(&runbook_42_to_41()?)?;
    Connection::open(&path)?.execute_batch(&runbook_41_to_40()?)?;
    Connection::open(&path)?.execute_batch(&runbook_40_to_39()?)?;
    Connection::open(&path)?.execute_batch(&runbook_39_to_38()?)?;
    assert_eq!(
        Connection::open(&path)?
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        38
    );
    for (id, _, value) in &malformed {
        if let Some(value) = value {
            Connection::open(&path)?.execute(
                // Both JSON projections: `card` (lists, views) and `data`
                // (detail reads and updates).
                &format!(
                    "UPDATE items SET card=json_set(card,'$.due',{value}), \
                     data=json_set(data,'$.due',{value}) WHERE id=?"
                ),
                params![id.to_string()],
            )?;
        }
    }

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(
        upgraded
            .events_after(&Cursor::start(store_id), &filter, 20)
            .await?,
        events
    );
    upgraded.check_cursor(&head).await?;
    let column = |path: &std::path::Path| -> Result<Option<String>, Box<dyn std::error::Error>> {
        Ok(Connection::open(path)?.query_row(
            "SELECT due FROM items WHERE id=?",
            params![item.id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )?)
    };
    // The card kept its due date, and the column was backfilled from it.
    assert_eq!(
        upgraded.get_item(item.id).await?.value.card.due,
        Some(board_core::DueDate::parse("2026-11-20")?)
    );
    assert_eq!(column(&path)?.as_deref(), Some("2026-11-20"));
    // The malformed card values stay out of the column.
    for (id, label, _) in &malformed {
        let stored: Option<String> = Connection::open(&path)?.query_row(
            "SELECT due FROM items WHERE id=?",
            params![id.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(stored, None, "the backfill skips the card due {label}");
        // A detail read succeeds and sees no due date.
        assert_eq!(
            upgraded.get_item(*id).await?.value.card.due,
            None,
            "detail read of {label}"
        );
    }
    // A list page and a board view hold every card, with no due date on the
    // malformed ones.
    let listed = upgraded
        .list_items(
            board_core::input::ItemQuery {
                pull_request: None,
                repo: None,
                fields: Vec::new(),
                board: board.id,
                kind: ItemKind::Task,
                status: None,
                owner: board_core::OwnerFilter::Any,
                subscriber: None,
                project: None,
                label: None,
                parent: None,
                active_before: None,
                owner_state: None,
                sort: board_core::ItemSort::Rank,
                blocked: None,
            },
            PageRequest::first(),
        )
        .await?
        .items;
    let view = upgraded
        .get_board_view(board.id, ItemKind::Task, 50, None)
        .await?;
    let in_view: Vec<_> = view
        .columns
        .iter()
        .flat_map(|column| column.items.iter())
        .collect();
    for (id, label, _) in &malformed {
        let card = listed.iter().find(|card| card.id == *id);
        assert_eq!(
            card.map(|card| card.due),
            Some(None),
            "list read of {label}"
        );
        let card = in_view.iter().find(|card| card.id == *id);
        assert_eq!(
            card.map(|card| card.due),
            Some(None),
            "board view of {label}"
        );
    }
    // An update of a malformed card succeeds, and its card and column agree
    // afterwards (no due date in either).
    let (bad, _, _) = malformed[4];
    upgraded
        .update_item(
            &ctx,
            bad,
            ItemPatch {
                title: Some(ItemTitle::parse("renamed after the upgrade")?),
                ..ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let stored =
        |id: board_core::ItemId| -> Result<[Option<String>; 3], Box<dyn std::error::Error>> {
            Ok(Connection::open(&path)?.query_row(
            "SELECT json_extract(card,'$.due'), json_extract(data,'$.due'), due FROM items WHERE id=?",
            params![id.to_string()],
            |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]),
        )?)
        };
    assert_eq!(
        stored(bad)?,
        [None, None, None],
        "the next write leaves card, data and column consistent"
    );
    // An unrelated update keeps a valid due date in all three places.
    upgraded
        .update_item(
            &ctx,
            item.id,
            ItemPatch {
                title: Some(ItemTitle::parse("renamed, still dated")?),
                ..ItemPatch::default()
            },
            board_core::input::Precondition::default(),
        )
        .await?;
    let kept = Some("2026-11-20".to_owned());
    assert_eq!(stored(item.id)?, [kept.clone(), kept.clone(), kept]);
    // Later writes keep the column equal to the card: a set, then a clear.
    for (now, due) in [(11, Some("2027-03-01")), (12, None)] {
        let due = due.map(board_core::DueDate::parse).transpose()?;
        let written = upgraded
            .update_item(
                &WriteCtx {
                    now: Timestamp(now),
                    ..ctx.clone()
                },
                item.id,
                ItemPatch {
                    due: Some(due),
                    ..ItemPatch::default()
                },
                board_core::input::Precondition::default(),
            )
            .await?;
        assert_eq!(written.value.item.due, due);
        assert_eq!(column(&path)?, due.map(|due| due.to_string()));
    }
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    // The upgrade kept a copy of the version-38 file.
    assert!(dir.path().join("v38-item-due.db.pre-39.bak").exists());
    // The column keeps the stored form.
    for bad in [
        "2026-1-01",
        "tomorrow",
        "2026-11-20T10:00",
        "2026-02-30",
        "2026-00-10",
        "1969-12-31",
    ] {
        let refused = connection.execute(
            "UPDATE items SET due=? WHERE id=?",
            params![bad, item.id.to_string()],
        );
        assert!(refused.is_err(), "the CHECK refuses {bad}");
    }
    upgraded.close().await?;
    Ok(())
}

/// `items.estimate` mirrors the card's `estimate` (the later
/// `estimate` filter and order read the column, every reader the card): a
/// set, a clear, a scale change (which changes no item) and both board-move
/// outcomes (kept on a scale that has the value, cleared on one that is off)
/// leave the two equal.
#[tokio::test]
async fn estimate_column_follows_the_card_through_every_write() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("estimate-column.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let scale = |board, scale| {
        (
            board,
            board_core::BoardPatch {
                estimate_scale: Some(scale),
                ..board_core::BoardPatch::default()
            },
        )
    };
    let source = store
        .create_board(&ctx, board_input("estimate-src")?)
        .await?
        .value
        .board;
    let agrees = store
        .create_board(&ctx, board_input("estimate-fib")?)
        .await?
        .value
        .board;
    let off = store
        .create_board(&ctx, board_input("estimate-off")?)
        .await?
        .value
        .board;
    for (board, value) in [
        (source.id, board_core::EstimateScale::Linear),
        (agrees.id, board_core::EstimateScale::Fibonacci),
    ] {
        let (id, patch) = scale(board, value);
        store.update_board(&ctx, id, patch).await?;
    }
    let new_item = |title: &str| -> Result<board_core::input::NewItem, Box<dyn std::error::Error>> {
        Ok(board_core::input::NewItem {
            appearance: board_core::appearance::ProjectAppearance::default(),
            estimate: Some(board_core::Estimate::try_from(3)?),
            due: None,
            creator_level: None,
            board: source.id,
            kind: board_core::ItemKind::Task,
            title: board_core::ItemTitle::parse(title)?,
            description: board_core::Description::empty(),
            status: None,
            position: board_core::input::Position::Bottom,
            owner: None,
            subscribers: Vec::new(),
            priority: board_core::Priority::None,
            labels: Vec::new(),
            create_missing: false,
            links: Vec::new(),
            fields: board_core::ItemFields::new(),
            pull_requests: Vec::new(),
            key: None,
            project: None,
            parent: None,
            dependencies: Vec::new(),
        })
    };
    // The column and the card, read straight from the file.
    let both =
        |id: board_core::ItemId| -> Result<(Option<u8>, Option<u8>), Box<dyn std::error::Error>> {
            Ok(Connection::open(&path)?.query_row(
                "SELECT estimate, json_extract(card,'$.estimate') FROM items WHERE id=?",
                params![id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        };
    let set = |estimate: Option<u8>| -> Result<ItemPatch, Box<dyn std::error::Error>> {
        Ok(ItemPatch {
            estimate: Some(estimate.map(board_core::Estimate::try_from).transpose()?),
            ..ItemPatch::default()
        })
    };

    // Create, then a set and a clear.
    let kept = store
        .create_item(&ctx, new_item("kept")?, None)
        .await?
        .value
        .item;
    assert_eq!(both(kept.id)?, (Some(3), Some(3)), "after the create");
    store
        .update_item(&ctx, kept.id, set(Some(5))?, Precondition::default())
        .await?;
    assert_eq!(both(kept.id)?, (Some(5), Some(5)), "after a set");
    store
        .update_item(&ctx, kept.id, set(None)?, Precondition::default())
        .await?;
    assert_eq!(both(kept.id)?, (None, None), "after a clear");
    store
        .update_item(&ctx, kept.id, set(Some(3))?, Precondition::default())
        .await?;

    // A scale change keeps the value in both (3 is off the exponential scale).
    let (id, patch) = scale(source.id, board_core::EstimateScale::Exponential);
    store.update_board(&ctx, id, patch).await?;
    assert_eq!(both(kept.id)?, (Some(3), Some(3)), "after a scale change");
    let (id, patch) = scale(source.id, board_core::EstimateScale::Linear);
    store.update_board(&ctx, id, patch).await?;

    // A move to a scale that has the value keeps it in both.
    store
        .move_item_board(
            &ctx,
            kept.id,
            agrees.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    assert_eq!(
        both(kept.id)?,
        (Some(3), Some(3)),
        "after a move that keeps it"
    );

    // A move to a board with estimates off clears it in both.
    let cleared = store
        .create_item(&ctx, new_item("cleared")?, None)
        .await?
        .value
        .item;
    store
        .move_item_board(
            &ctx,
            cleared.id,
            off.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    assert_eq!(
        both(cleared.id)?,
        (None, None),
        "after a move that clears it"
    );
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn legacy_attachment_blob_key_survives_store_operations() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: named_actor(&store, "legacy-uploader", 12).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("legacy")?)
        .await?
        .value;
    let task = task_input(board.board.id, "Legacy attachment")?;
    let item = store.create_item(&ctx, task, None).await?.value.item.id;
    let keyed = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("legacy-upload")?,
            method: "attachment.add".into(),
            fingerprint: board_core::Fingerprint::from_bytes([1; 32]),
        }),
        ..ctx.clone()
    };
    let mut input = board_store::NewAttachment {
        item,
        comment: None,
        blob: fixture_blob_digest("legacy-file", 4)?,
        name: board_core::AttachmentName::sanitize("file.bin"),
        content_type: board_core::ContentType::parse("application/octet-stream")?,
        quota_bytes: u64::MAX,
        total_quota_bytes: u64::MAX,
        if_owner: None,
        if_board: None,
    };
    let written = store.add_attachment(&keyed, input.clone()).await?;
    let attachment = written.value;
    store.close().await?;

    let legacy = "legacy-key".to_owned();
    assert_eq!(Connection::open(&path)?.execute(
        "INSERT OR REPLACE INTO attachments
         (id,board_id,item_id,comment_id,blob_key,name,size,content_type,sha256,uploader,uploader_name,created_at)
         SELECT id,board_id,item_id,comment_id,?1,name,size,content_type,sha256,uploader,uploader_name,created_at
         FROM attachments WHERE id=?2",
        params![legacy, attachment.id.to_string()],
    )?, 1);
    let store = SqliteStore::open(&path)?;
    assert_eq!(store.get_attachment(attachment.id).await?.value, attachment);
    let listed = store
        .list_attachments(item, None, PageRequest::first())
        .await?;
    assert_eq!(listed.items.as_slice(), std::slice::from_ref(&attachment));
    assert_eq!(
        store.attachment_blob(attachment.id).await?.value,
        (attachment.clone(), legacy.clone())
    );
    let keys = std::slice::from_ref(&legacy);
    assert_eq!(
        store.attachment_keys_referenced(keys).await?,
        [legacy.clone()].into()
    );

    input.blob.key = legacy.clone();
    let replay = store.add_attachment(&keyed, input).await?;
    assert!(replay.replayed);
    assert_eq!(replay.cursor, written.cursor);
    assert_eq!(replay.value, attachment);

    let deleted = store.delete_attachment(&ctx, attachment.id, None).await?;
    assert_eq!(deleted.value, attachment);
    assert_eq!(
        store.attachment_keys_referenced(keys).await?,
        std::collections::BTreeSet::new()
    );
    store.record_blob_erasure(legacy.clone()).await?;
    assert_eq!(store.pending_blob_erasures().await?, vec![legacy.clone()]);
    store
        .finish_blob_erasures(vec![board_store::BlobErasure::Erased(legacy)])
        .await?;
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    store.close().await?;
    Ok(())
}

async fn named_actor(
    store: &SqliteStore,
    name: &str,
    digest: u8,
) -> Result<ActorRef, Box<dyn std::error::Error>> {
    let agent = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(0),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse(name)?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([digest; 32]),
        )
        .await?
        .value;
    Ok(ActorRef::Agent {
        agent: AgentRef {
            id: agent.id,
            name: agent.name,
            presence: None,
        },
        token_digest: TokenDigest::new([digest; 32]),
    })
}

pub(crate) fn task_input(
    board: board_core::BoardId,
    title: &str,
) -> Result<NewItem, Box<dyn std::error::Error>> {
    Ok(NewItem {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: None,
        due: None,
        creator_level: Some(board_core::CreatorLevel::None),
        board,
        kind: ItemKind::Task,
        project: None,
        subscribers: Vec::new(),
        create_missing: false,
        title: ItemTitle::parse(title)?,
        description: Description::empty(),
        status: None,
        position: Position::Bottom,
        owner: None,
        priority: Priority::None,
        labels: Vec::new(),
        pull_requests: Vec::new(),
        links: Vec::new(),
        fields: board_core::ItemFields::new(),
        parent: None,
        key: None,
        dependencies: Vec::new(),
    })
}

/// Version 37 (with thread participants, estimates and the grouping
/// indexes) to the comment-edit schema (0038) keeps comments, thread
/// participants, identity and cursors; old comments have revision 0, no revisions and no reactions.
#[tokio::test(flavor = "multi_thread")]
async fn v37_upgrade_adds_comment_edits_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v37-comment-edits.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let store_id = store.store_id();
    let board = store
        .create_board(&ctx, board_input("v37-comment-edits")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "old comments stay")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("kept from schema 37")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let other = WriteCtx {
        actor: named_actor(&store, "v37-replier", 23).await?,
        ..ctx.clone()
    };
    store.join_board(&other, board.id).await?;
    let reply = store
        .add_comment(
            &other,
            item.id,
            CommentBody::parse("a reply from schema 37")?,
            CommentKind::Comment,
            Some(comment.id),
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    store
        .resolve_thread(&ctx, comment.id, Some(reply.id))
        .await?;
    let head = store.head().await?;
    store.close().await?;
    let participants = |path: &std::path::Path| -> Result<Vec<String>, rusqlite::Error> {
        let connection = Connection::open(path)?;
        let mut statement = connection.prepare(
            "SELECT agent_id FROM comment_thread_participants WHERE root_id=? ORDER BY agent_id",
        )?;
        statement
            .query_map([comment.id.to_string()], |row| row.get::<_, String>(0))?
            .collect()
    };
    let participants_before = participants(&path)?;
    assert_eq!(participants_before.len(), 2);

    let connection = Connection::open(&path)?;
    downgrade_comment_edits(&connection)?;
    connection.pragma_update(None, "user_version", 37)?;
    drop(connection);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    upgraded.check_cursor(&head).await?;
    let comments = upgraded
        .list_comments(item.id, PageRequest::first())
        .await?
        .items;
    assert_eq!(comments.len(), 2);
    assert_eq!(participants(&path)?, participants_before);
    assert_eq!(comments[0].id, comment.id);
    assert_eq!(comments[0].body.as_str(), "kept from schema 37");
    assert_eq!(comments[0].revision, 0);
    assert_eq!(comments[0].edited_at, None);
    assert!(!comments[0].is_deleted());
    assert_eq!(comments[0].reactions, Vec::new());
    assert_eq!(
        upgraded.list_comment_revisions(comment.id).await?.value,
        Vec::new()
    );
    // The upgraded store edits the old comment.
    let edited = upgraded
        .edit_comment(
            &WriteCtx {
                now: Timestamp(11),
                ..ctx
            },
            comment.id,
            CommentBody::parse("edited after the upgrade")?,
            Some(0),
        )
        .await?;
    assert_eq!(edited.value.comment.revision, 1);
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    for table in [
        "comment_revisions",
        "comment_reactions",
        "comment_reaction_notices",
    ] {
        assert!(
            connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
                [table],
                |row| row.get::<_, bool>(0)
            )?,
            "missing table {table}"
        );
    }
    assert!(dir.path().join("v37-comment-edits.db.pre-38.bak").exists());
    drop(connection);
    upgraded.close().await?;

    // A hard row delete of the reply that resolved the thread (only the
    // item and board cascades do one) clears the reference, as ON DELETE
    // SET NULL would, in the column and in the stored JSON.
    let connection = Connection::open(&path)?;
    connection.execute_batch("PRAGMA foreign_keys=ON;")?;
    connection.execute("DELETE FROM comments WHERE id=?", [reply.id.to_string()])?;
    let (column, data): (Option<String>, String) = connection.query_row(
        "SELECT resolved_by_comment,data FROM comments WHERE id=?",
        [comment.id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(column, None);
    assert!(!data.contains("resolved_by_comment"));
    assert!(data.contains("resolved_at"));
    Ok(())
}

fn seed_attachment_copies(path: &std::path::Path, file: &str) -> TestResult {
    let db = Connection::open(path)?;
    let full = format!("private-folder/{file}");
    assert_eq!(
        db.execute(
            "UPDATE events SET data=json_set(data,'$.attachment.name',?1,'$.attachment.path',?2) \
         WHERE kind='attachment_added' AND json_extract(data,'$.attachment.id')=\
         (SELECT json_extract(result,'$.id') FROM idempotency WHERE key='secret-upload')",
            [file, &full],
        )?,
        1
    );
    assert_eq!(
        db.execute(
            "UPDATE idempotency SET result=json_set(result,'$.name',?1,'$.path',?2) \
         WHERE key='secret-upload'",
            [file, &full],
        )?,
        1
    );
    Ok(())
}

fn assert_attachment_copies_redacted(path: &std::path::Path) -> TestResult {
    let db = Connection::open(path)?;
    let (event, ledger): (String, String) = db.query_row(
        "SELECT json_extract(data,'$.attachment'),result FROM events JOIN idempotency \
         ON json_extract(data,'$.attachment.id')=json_extract(result,'$.id') \
         WHERE kind='attachment_added' AND key='secret-upload'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let copies = [
        serde_json::from_str::<serde_json::Value>(&event)?,
        serde_json::from_str(&ledger)?,
    ];
    assert_eq!(
        copies.each_ref().map(|value| value.get("path").is_some()),
        [false, false],
        "delete must remove path from both event and upload ledger"
    );
    for copy in copies {
        assert_eq!(copy["name"], "deleted-attachment");
        let decoded: board_core::Attachment = serde_json::from_value(copy)?;
        let mut placeholder = decoded.clone();
        placeholder.redact_file_metadata();
        assert_eq!(decoded, placeholder);
    }
    Ok(())
}

/// Security boundary: after a delete, a token-shaped secret that
/// was edited, mentioned, reacted to, notified and written with a key is in
/// no table of the database file, and in no byte of the file.
#[tokio::test(flavor = "multi_thread")]
async fn deleted_comment_text_is_in_no_table_or_file_byte() -> TestResult {
    const SECRET: &str = "ghp_LVP08SecretTokenValue0123456789";
    const ANSWER: &str = "LVP08FreeformAnswerMarker0123456789";
    // Secret-shaped unknown handles: a keyed result reports them in
    // `unresolved_mentions`, next to the comment.
    // (Agent names are lowercase, so the stored names are too.)
    const HANDLE: &str = "sk-live-lvp08addhandle0123456789";
    const EDIT_HANDLE: &str = "sk-live-lvp08edithandle0123456789";
    const PURGED_HANDLE: &str = "sk-live-lvp08purgedhandle0123456789";
    const CURRENT_HANDLE: &str = "sk-live-lvp08currenthandle0123456789";
    // A secret-shaped attachment name: events, keyed upload results and the
    // removal event can copy it.
    const FILE_NAME: &str = "sk-live-lvp08filename0123456789.txt";
    // Every removed text that no table and no file byte may hold.
    const MARKERS: [&str; 6] = [
        SECRET,
        ANSWER,
        HANDLE,
        EDIT_HANDLE,
        PURGED_HANDLE,
        FILE_NAME,
    ];
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("comment-delete.db");
    let store = SqliteStore::open(&path)?;
    let author = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let watcher = WriteCtx {
        actor: named_actor(&store, "delete-watcher", 21).await?,
        ..author.clone()
    };
    let mentioned = WriteCtx {
        actor: named_actor(&store, "delete-mentioned", 22).await?,
        ..author.clone()
    };
    let board = store
        .create_board(&author, board_input("comment-delete")?)
        .await?
        .value
        .board;
    store.join_board(&watcher, board.id).await?;
    store.join_board(&mentioned, board.id).await?;
    let item = store
        .create_item(&author, task_input(board.id, "secret pasted")?, None)
        .await?
        .value
        .item;
    let watcher_id = watcher.actor.id().ok_or("watcher id")?;
    // A summary-mode channel: a claimed batch freezes the newest notice's
    // body excerpt in `deliveries.batch_data`.
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            watcher_id,
            board_core::AgentPatch {
                delivery_channels: Some(vec![serde_json::from_value(serde_json::json!({
                    "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":30,"content":"summary"
                }))?]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    // Claims the watcher's next batch and checks that its frozen excerpt
    // quotes `marker`; the batch is then finished, so its row keeps the copy.
    // `due` is past any batching delay and inside the current retention
    // hour, so the claim's batch does not prune the inbox.
    let freeze = |marker: &'static str, due: Timestamp| {
        let store = &store;
        async move {
            let batch = store
                .claim_delivery(due, &board_store::ChannelExclusion::new())
                .await?
                .ok_or("no delivery batch was claimed")?;
            assert!(
                serde_json::to_string(&batch.payload)?.contains(marker),
                "the frozen excerpt quotes the text"
            );
            store
                .finish_delivery(
                    &batch,
                    board_store::DeliveryOutcome::Delivered,
                    Timestamp(10),
                )
                .await?;
            Ok::<(), Box<dyn std::error::Error>>(())
        }
    };
    store
        .add_subscribers(
            &watcher,
            item.id,
            vec![watcher_id],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let keyed = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("secret-comment")?,
            method: "add_comment".into(),
            fingerprint: board_core::Fingerprint::from_bytes([7; 32]),
        }),
        ..author.clone()
    };
    let comment = store
        .add_comment(
            &keyed,
            item.id,
            CommentBody::parse(&format!("oops {SECRET} @delete-mentioned @{HANDLE}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    freeze(SECRET, Timestamp(1_000_000)).await?;
    // A keyed upload to the comment, before its edit: the edit's snapshot
    // then lists the attachment too.
    let upload_ctx = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("secret-upload")?,
            method: "attachment.add".into(),
            fingerprint: board_core::Fingerprint::from_bytes([12; 32]),
        }),
        ..author.clone()
    };
    let upload = || -> Result<board_store::NewAttachment, Box<dyn std::error::Error>> {
        Ok(board_store::NewAttachment {
            item: item.id,
            comment: Some(comment.id),
            blob: fixture_blob_digest("lvp08-secret-blob", 4)?,
            name: board_core::AttachmentName::sanitize(&format!("private-folder/{FILE_NAME}")),
            content_type: board_core::ContentType::parse("text/plain")?,
            quota_bytes: u64::MAX,
            total_quota_bytes: u64::MAX,
            if_owner: None,
            if_board: None,
        })
    };
    store.add_attachment(&upload_ctx, upload()?).await?;
    seed_attachment_copies(&path, FILE_NAME)?;
    let keyed_edit = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("secret-edit")?,
            method: "edit_comment".into(),
            fingerprint: board_core::Fingerprint::from_bytes([8; 32]),
        }),
        now: Timestamp(11),
        ..author.clone()
    };
    let edited = store
        .edit_comment(
            &keyed_edit,
            comment.id,
            CommentBody::parse(&format!("still {SECRET} @delete-mentioned @{EDIT_HANDLE}"))?,
            None,
        )
        .await?;
    assert!(
        edited
            .value
            .mentions
            .unresolved_mentions
            .iter()
            .any(|mention| mention.name.as_str() == EDIT_HANDLE),
        "the edit result reports the unknown handle"
    );
    store
        .react(
            &watcher,
            board_store::ReactionTarget {
                item: item.id,
                comment: Some(comment.id),
            },
            board_core::ReactionName::Eyes,
        )
        .await?;
    // A keyed inbox read stores the comment notice, body included, as its
    // keyed result.
    let notice = store
        .list_inbox(
            watcher_id,
            board_store::InboxFilter::default(),
            PageRequest::first(),
        )
        .await?
        .items
        .into_iter()
        .find(|message| {
            message
                .reference
                .as_ref()
                .is_some_and(|reference| reference.comment == Some(comment.id))
        })
        .ok_or("comment notice")?;
    store
        .read_messages(
            &WriteCtx {
                idempotency: Some(Idempotency {
                    key: board_core::IdempotencyKey::parse("secret-read")?,
                    method: "read_messages".into(),
                    fingerprint: board_core::Fingerprint::from_bytes([9; 32]),
                }),
                ..watcher.clone()
            },
            vec![notice.id],
        )
        .await?;

    // A structured wait answer with a marker in its freeform text: the asker
    // (the author) gets a wait-clear notice that copies the answers into the
    // inbox and its private log.
    let questions = vec![board_core::WaitQuestion {
        id: "q".to_owned(),
        header: "Q".to_owned(),
        question: "Choose one".to_owned(),
        options: vec![
            board_core::WaitOption {
                label: "A".to_owned(),
                description: None,
            },
            board_core::WaitOption {
                label: "B".to_owned(),
                description: None,
            },
        ],
        multi_select: false,
        recommended: None,
        context: None,
    }];
    let author_id = author.actor.id().ok_or("author id")?;
    let author_cursor = store
        .list_inbox(
            author_id,
            board_store::InboxFilter::default(),
            PageRequest::first(),
        )
        .await?
        .cursor;
    let (questions, rendered) = board_core::render_wait_questions(questions)?;
    let wait = store
        .set_waiting(
            &author,
            item.id,
            board_core::SetWaiting {
                agent: mentioned.actor.id().ok_or("mentioned id")?,
                question: rendered,
                questions: Some(questions),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let answer = store
        .answer_wait(
            &mentioned,
            item.id,
            board_core::AnswerWait {
                wait,
                answers: vec![board_core::WaitAnswer {
                    question_id: "q".to_owned(),
                    selected: vec![0],
                    freeform: Some(ANSWER.to_owned()),
                }],
            },
            Precondition::default(),
        )
        .await?
        .value
        .comment;

    // Retention prunes the read notices before the deletes run: the copies
    // in the inbox log (30 days) and in keyed read results (7 days) outlive
    // their message rows, and the deletes must still find them.
    for reader in [&author, &watcher, &mentioned] {
        store.mark_read(reader, None).await?;
    }
    store
        .set_settings(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(13),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_core::SettingsPatch {
                inbox: board_core::InboxSettingsPatch {
                    read_retention: Some(3600),
                    ..board_core::InboxSettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    let later = 3 * 3_600_000;
    let removed = store
        .delete_comment(
            &WriteCtx {
                now: Timestamp(later),
                ..author.clone()
            },
            comment.id,
        )
        .await?;
    assert_attachment_copies_redacted(&path)?;
    let placeholder = serde_json::json!(&removed.value.removed_attachments[0]);
    assert_eq!(placeholder["name"], "deleted-attachment");
    assert!(placeholder.get("path").is_none());
    store
        .delete_comment(
            &WriteCtx {
                now: Timestamp(later + 1),
                ..mentioned.clone()
            },
            answer.id,
        )
        .await?;
    let replay = store.inbox_after(author_id, &author_cursor, 500).await?;
    assert!(
        replay.iter().any(|event| matches!(
            event.body,
            board_core::InboxEventBody::MessagesRemoved { .. }
        )),
        "retention removed the read notices before the deletes"
    );
    let replay = serde_json::to_string(&replay.iter().map(AsRef::as_ref).collect::<Vec<_>>())?;
    assert!(
        !replay.contains(ANSWER),
        "the inbox replay serves no removed answer"
    );
    // A replay of the add key and of the edit key serves no removed handle.
    let replayed_add = store
        .add_comment(
            &keyed,
            item.id,
            CommentBody::parse(&format!("oops {SECRET} @delete-mentioned @{HANDLE}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let replayed_edit = store
        .edit_comment(
            &keyed_edit,
            comment.id,
            CommentBody::parse(&format!("still {SECRET} @delete-mentioned @{EDIT_HANDLE}"))?,
            None,
        )
        .await?;
    assert!(replayed_add.replayed && replayed_edit.replayed);
    let replayed_upload = store.add_attachment(&upload_ctx, upload()?).await?;
    assert!(replayed_upload.replayed);
    assert_eq!(replayed_upload.value.name.as_str(), "deleted-attachment");
    for replayed in [
        serde_json::to_string(&replayed_add.value)?,
        serde_json::to_string(&replayed_edit.value)?,
    ] {
        for marker in [SECRET, HANDLE, EDIT_HANDLE] {
            assert!(!replayed.contains(marker), "a key replay serves {marker}");
        }
    }

    // A revision purge removes an earlier text's unknown handle from the
    // keyed results too, and keeps the current text's.
    let purge_add = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("purge-add")?,
            method: "add_comment".into(),
            fingerprint: board_core::Fingerprint::from_bytes([10; 32]),
        }),
        now: Timestamp(later + 3),
        ..author.clone()
    };
    let purge_edit = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("purge-edit")?,
            method: "edit_comment".into(),
            fingerprint: board_core::Fingerprint::from_bytes([11; 32]),
        }),
        now: Timestamp(later + 4),
        ..author.clone()
    };
    let first_body = format!("first text @{PURGED_HANDLE}");
    let current_body = format!("current text @{CURRENT_HANDLE}");
    let purged = store
        .add_comment(
            &purge_add,
            item.id,
            CommentBody::parse(&first_body)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    freeze(PURGED_HANDLE, Timestamp(later + 1_000_000)).await?;
    store
        .edit_comment(
            &purge_edit,
            purged.id,
            CommentBody::parse(&current_body)?,
            None,
        )
        .await?;
    store
        .purge_comment_revisions(
            &WriteCtx {
                now: Timestamp(later + 5),
                ..author.clone()
            },
            purged.id,
        )
        .await?;
    let replayed_add = store
        .add_comment(
            &purge_add,
            item.id,
            CommentBody::parse(&first_body)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    let replayed_edit = store
        .edit_comment(
            &purge_edit,
            purged.id,
            CommentBody::parse(&current_body)?,
            None,
        )
        .await?;
    assert!(replayed_add.replayed && replayed_edit.replayed);
    assert!(
        !serde_json::to_string(&replayed_add.value)?.contains(PURGED_HANDLE),
        "a key replay serves the purged handle"
    );
    assert!(
        replayed_edit
            .value
            .mentions
            .unresolved_mentions
            .iter()
            .any(|mention| mention.name.as_str() == CURRENT_HANDLE),
        "the current text's handle stays in its edit result"
    );
    // An edit removes the mention rows of the mentions it drops.
    let kept = store
        .add_comment(
            &WriteCtx {
                now: Timestamp(later + 2),
                ..author.clone()
            },
            item.id,
            CommentBody::parse("for @delete-mentioned")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    store
        .edit_comment(
            &WriteCtx {
                now: Timestamp(later + 2),
                ..author.clone()
            },
            kept.id,
            CommentBody::parse("for nobody")?,
            None,
        )
        .await?;
    store.close().await?;

    let connection = Connection::open(&path)?;
    for id in [comment.id, kept.id] {
        let rows: i64 = connection.query_row(
            "SELECT COUNT(*) FROM mentions WHERE source_kind='comment' AND source_id=?",
            [id.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(rows, 0, "no mention row keeps comment {id}");
    }
    let tables = {
        let mut statement =
            connection.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for (table, marker) in tables
        .iter()
        .flat_map(|table| MARKERS.map(|marker| (table, marker)))
    {
        let mut statement = connection.prepare(&format!("SELECT * FROM \"{table}\""))?;
        let columns = statement.column_count();
        let mut rows = statement.query([])?;
        let mut found = false;
        while let Some(row) = rows.next()? {
            for index in 0..columns {
                if let rusqlite::types::ValueRef::Text(text)
                | rusqlite::types::ValueRef::Blob(text) = row.get_ref(index)?
                {
                    found |= String::from_utf8_lossy(text).contains(marker);
                }
            }
        }
        assert!(!found, "a removed marker is still in table {table}");
    }
    drop(connection);
    for file in std::fs::read_dir(dir.path())? {
        let file = file?.path();
        let bytes = std::fs::read(&file)?;
        for marker in MARKERS {
            assert!(
                !bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "a removed marker is still in {}",
                file.display()
            );
        }
    }
    Ok(())
}

/// Fails when a table of the database at `path`, or a byte of a file in
/// `dir` (board.db, -wal, -shm), holds one of `markers`.
fn assert_no_marker_stored(
    dir: &std::path::Path,
    path: &std::path::Path,
    markers: &[&str],
) -> TestResult {
    assert_no_marker_in_tables(path, markers)?;
    assert_no_marker_in_files(dir, markers)
}

/// Fails when a table of the database at `path` holds one of `markers`.
fn assert_no_marker_in_tables(path: &std::path::Path, markers: &[&str]) -> TestResult {
    let connection = Connection::open(path)?;
    let tables = {
        let mut statement =
            connection.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for table in &tables {
        let mut statement = connection.prepare(&format!("SELECT * FROM \"{table}\""))?;
        let columns = statement.column_count();
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            for index in 0..columns {
                if let rusqlite::types::ValueRef::Text(text)
                | rusqlite::types::ValueRef::Blob(text) = row.get_ref(index)?
                {
                    let text = String::from_utf8_lossy(text);
                    for marker in markers {
                        assert!(
                            !text.contains(marker),
                            "removed text {marker} is still in table {table}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Fails when a byte of a file in `dir` (board.db, -wal, -shm) holds one of
/// `markers`.
fn assert_no_marker_in_files(dir: &std::path::Path, markers: &[&str]) -> TestResult {
    for file in std::fs::read_dir(dir)? {
        let file = file?.path();
        let bytes = std::fs::read(&file)?;
        for marker in markers {
            assert!(
                !bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "removed text {marker} is still in {}",
                file.display()
            );
        }
    }
    Ok(())
}

/// Security boundary: after an item delete, and then after
/// a board delete, the text of the deleted items and of the board (titles,
/// descriptions and their revisions, field keys and values, link titles,
/// wait questions and answers, move messages, comments, attachment names,
/// the board's name, description and instructions) is in no table of the
/// database and in no byte of board.db, -wal or -shm. Keyed results, read
/// notices, the private inbox log and a frozen delivery batch held copies.
/// A blob file that only the deleted item used is left for erasure, owned
/// by the delete; a file that a remaining item uses stays. No migration
/// makes a virtual table (a search index would have to join the redaction).
#[tokio::test(flavor = "multi_thread")]
async fn deleted_item_and_board_text_is_in_no_table_or_file_byte() -> TestResult {
    const OLD_TITLE: &str = "sk-live-112bytesOldTitle0123456789";
    const TITLE: &str = "sk-live-112bytesTitle0123456789";
    const OLD_DESCRIPTION: &str = "sk-live-112bytesOldDescription0123";
    const DESCRIPTION: &str = "sk-live-112bytesDescription0123456789";
    const FIELD_KEY: &str = "fkey112bytes0123456789";
    const FIELD_VALUE: &str = "sk-live-112bytesFieldValue0123456789";
    const LINK_TITLE: &str = "sk-live-112bytesLinkTitle0123456789";
    const QUESTION: &str = "sk-live-112bytesQuestion0123456789";
    const ANSWER: &str = "sk-live-112bytesAnswer0123456789";
    const MESSAGE: &str = "sk-live-112bytesMessage0123456789";
    const COMMENT: &str = "sk-live-112bytesComment0123456789";
    // A secret-shaped unknown handle: the keyed add result reports it.
    const HANDLE: &str = "sk-live-112byteshandle0123456789";
    const FILE_NAME: &str = "sk-live-112bytesFileName0123456789.txt";
    const ITEM_MARKERS: [&str; 13] = [
        OLD_TITLE,
        TITLE,
        OLD_DESCRIPTION,
        DESCRIPTION,
        FIELD_KEY,
        FIELD_VALUE,
        LINK_TITLE,
        QUESTION,
        ANSWER,
        MESSAGE,
        COMMENT,
        HANDLE,
        FILE_NAME,
    ];
    const BOARD_NAME: &str = "sk-live-112bytesBoardName0123456789";
    const BOARD_DESCRIPTION: &str = "sk-live-112bytesBoardDescription0123";
    const INSTRUCTIONS: &str = "sk-live-112bytesInstructions0123456789";
    const OTHER_TITLE: &str = "sk-live-112bytesOtherTitle0123456789";
    const OTHER_COMMENT: &str = "sk-live-112bytesOtherComment0123456789";
    const BOARD_MARKERS: [&str; 5] = [
        BOARD_NAME,
        BOARD_DESCRIPTION,
        INSTRUCTIONS,
        OTHER_TITLE,
        OTHER_COMMENT,
    ];
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("item-delete.db");
    let store = SqliteStore::open(&path)?;
    let author = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let watcher = WriteCtx {
        actor: named_actor(&store, "item-delete-watcher", 21).await?,
        ..author.clone()
    };
    let keyed = |ctx: &WriteCtx, key: &str, method: &str, byte: u8| {
        Ok::<WriteCtx, Box<dyn std::error::Error>>(WriteCtx {
            idempotency: Some(Idempotency {
                key: board_core::IdempotencyKey::parse(key)?,
                method: method.into(),
                fingerprint: board_core::Fingerprint::from_bytes([byte; 32]),
            }),
            ..ctx.clone()
        })
    };
    let board = store
        .create_board(
            &keyed(&author, "secret-board", "create_board", 1)?,
            NewBoard {
                instructions: board_core::Instructions::parse(INSTRUCTIONS)?,
                project_statuses: None,
                slug: BoardSlug::parse("item-delete-bytes")?,
                name: BOARD_NAME.into(),
                description: BOARD_DESCRIPTION.into(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value;
    let status = board.task_statuses.get(1).ok_or("status")?.id;
    let backlog = board.task_statuses.first().ok_or("backlog")?.id;
    let board = board.board;
    let elsewhere = store
        .create_board(&author, board_input("item-delete-elsewhere")?)
        .await?
        .value
        .board;
    store.join_board(&watcher, board.id).await?;
    store.join_board(&watcher, elsewhere.id).await?;
    let watcher_id = watcher.actor.id().ok_or("watcher id")?;
    // A summary-mode channel: a claimed batch freezes the newest notice's
    // subject and body excerpt in `deliveries.batch_data`.
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            watcher_id,
            board_core::AgentPatch {
                delivery_channels: Some(vec![serde_json::from_value(serde_json::json!({
                    "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":30,"content":"summary"
                }))?]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;

    let mut input = task_input(board.id, OLD_TITLE)?;
    input.description = Description::parse(OLD_DESCRIPTION)?;
    input.fields.insert(
        board_core::FieldKey::parse(FIELD_KEY)?,
        board_core::FieldValue::parse(FIELD_VALUE)?,
    );
    input.links = vec![board_core::Link {
        kind: board_core::LinkKind::Url,
        target: board_core::LinkTarget::parse("https://example.invalid/112-bytes")?,
        title: Some(LINK_TITLE.to_owned()),
    }];
    let item = store
        .create_item(
            &keyed(&author, "secret-create", "create_item", 2)?,
            input,
            None,
        )
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &watcher,
            item.id,
            vec![watcher_id],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store
        .update_item(
            &keyed(&author, "secret-update", "update_item", 3)?,
            item.id,
            ItemPatch {
                title: Some(ItemTitle::parse(TITLE)?),
                description: Some(Description::parse(DESCRIPTION)?),
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .move_item(
            &author,
            item.id,
            MoveTo {
                status,
                position: Position::Bottom,
            },
            Some(board_core::StatusMessage::parse(MESSAGE)?),
            Precondition::default(),
        )
        .await?;
    let comment = store
        .add_comment(
            &keyed(&author, "secret-comment", "add_comment", 4)?,
            item.id,
            CommentBody::parse(&format!("{COMMENT} @item-delete-watcher @{HANDLE}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    // The watcher's comment notice is the newest: its frozen batch quotes it.
    let batch = store
        .claim_delivery(Timestamp(1_000_000), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("no delivery batch was claimed")?;
    assert!(serde_json::to_string(&batch.payload)?.contains(TITLE));
    store
        .finish_delivery(
            &batch,
            board_store::DeliveryOutcome::Delivered,
            Timestamp(10),
        )
        .await?;
    let exclusive_key = fixture_blob_digest("item112-exclusive-blob", 4)?.key;
    // Two attachments: an exclusive file, and a file that a remaining item
    // on another board also uses (D5).
    let other = store
        .create_item(&author, task_input(elsewhere.id, "remaining item")?, None)
        .await?
        .value
        .item;
    let attachment = |item: board_core::ItemId,
                      comment: Option<board_core::CommentId>,
                      label: &str|
     -> Result<board_store::NewAttachment, Box<dyn std::error::Error>> {
        Ok(board_store::NewAttachment {
            item,
            comment,
            blob: fixture_blob_digest(label, 4)?,
            name: board_core::AttachmentName::sanitize(&format!("private-folder/{FILE_NAME}")),
            content_type: board_core::ContentType::parse("text/plain")?,
            quota_bytes: u64::MAX,
            total_quota_bytes: u64::MAX,
            if_owner: None,
            if_board: None,
        })
    };
    store
        .add_attachment(
            &keyed(&author, "secret-upload", "attachment.add", 5)?,
            attachment(item.id, Some(comment.id), "item112-exclusive-blob")?,
        )
        .await?;
    seed_attachment_copies(&path, FILE_NAME)?;
    store
        .add_attachment(&author, attachment(item.id, None, "item112-shared-blob")?)
        .await?;
    store
        .add_attachment(
            &author,
            board_store::NewAttachment {
                name: board_core::AttachmentName::sanitize("kept.txt"),
                ..attachment(other.id, None, "item112-shared-blob")?
            },
        )
        .await?;
    // A structured wait: the question and the freeform answer.
    let (questions, rendered) =
        board_core::render_wait_questions(vec![board_core::WaitQuestion {
            id: "q".to_owned(),
            header: "Q".to_owned(),
            question: QUESTION.to_owned(),
            options: vec![
                board_core::WaitOption {
                    label: "A".to_owned(),
                    description: None,
                },
                board_core::WaitOption {
                    label: "B".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            recommended: None,
            context: None,
        }])?;
    let wait = store
        .set_waiting(
            &author,
            item.id,
            board_core::SetWaiting {
                agent: watcher_id,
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
            &watcher,
            item.id,
            board_core::AnswerWait {
                wait,
                answers: vec![board_core::WaitAnswer {
                    question_id: "q".to_owned(),
                    selected: vec![0],
                    freeform: Some(ANSWER.to_owned()),
                }],
            },
            Precondition::default(),
        )
        .await?;
    // A keyed inbox read copies every notice into its stored result.
    let notices = store
        .list_inbox(
            watcher_id,
            board_store::InboxFilter::default(),
            PageRequest::first(),
        )
        .await?
        .items;
    assert!(serde_json::to_string(&notices)?.contains(TITLE));
    store
        .read_messages(
            &keyed(&watcher, "secret-read", "read_messages", 6)?,
            notices.iter().map(|message| message.id).collect(),
        )
        .await?;
    // A task on the other board relates to the item and quotes its title.
    store.relate_items(&author, other.id, item.id).await?;
    // R1-D01: the item depends on a task that is then marked a duplicate:
    // the relation's transfer record copies the item (the repointed
    // dependent).
    let duplicate = store
        .create_item(&author, task_input(board.id, "duplicate dependency")?, None)
        .await?
        .value
        .item;
    let canonical = store
        .create_item(&author, task_input(board.id, "canonical dependency")?, None)
        .await?
        .value
        .item;
    let board_core::ItemId::Task(duplicate_task) = duplicate.id else {
        return Err("task fixture expected".into());
    };
    store
        .update_item(
            &author,
            item.id,
            ItemPatch {
                add_dependencies: vec![duplicate_task],
                ..ItemPatch::default()
            },
            Precondition::default(),
        )
        .await?;
    store
        .mark_duplicate(
            &author,
            duplicate.id,
            canonical.id,
            board_core::input::MarkDuplicate {
                repoint_deps: true,
                message: None,
                precondition: Precondition::default(),
            },
        )
        .await?;

    let deleted = store
        .delete_item(
            &WriteCtx {
                now: Timestamp(20),
                ..author.clone()
            },
            item.id,
            false,
            false,
            Precondition::default(),
        )
        .await?;
    assert_eq!(deleted.value, 1);
    assert_attachment_copies_redacted(&path)?;
    // D5: the exclusive file waits for erasure, owned by this delete; the
    // shared file stays.
    assert_eq!(
        store.pending_blob_erasures().await?,
        vec![exclusive_key.clone()]
    );
    assert_eq!(
        store
            .delete_blob_erasures(board_store::ErasureSource::Item(item.id))
            .await?,
        vec![exclusive_key.clone()]
    );
    // R1-D01: a reopen of the duplicate after the delete clears the
    // relation and writes its transfer record into a new event.
    store
        .move_item(
            &WriteCtx {
                now: Timestamp(21),
                ..author.clone()
            },
            duplicate.id,
            MoveTo {
                status: backlog,
                position: Position::Bottom,
            },
            None,
            Precondition::default(),
        )
        .await?;
    store.close().await?;
    assert_no_marker_stored(dir.path(), &path, &ITEM_MARKERS)?;

    // The record survives a restart (the daemon erases it at its start).
    let store = SqliteStore::open(&path)?;
    assert_eq!(store.pending_blob_erasures().await?, vec![exclusive_key]);
    // D2: a board delete removes the board's text and its items' text.
    let remaining = store
        .create_item(&author, task_input(board.id, OTHER_TITLE)?, None)
        .await?
        .value
        .item;
    store
        .add_comment(
            &author,
            remaining.id,
            CommentBody::parse(OTHER_COMMENT)?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store
        .delete_board(
            &WriteCtx {
                now: Timestamp(30),
                ..author.clone()
            },
            board.id,
        )
        .await?;
    store.close().await?;
    let mut markers = ITEM_MARKERS.to_vec();
    markers.extend(BOARD_MARKERS);
    assert_no_marker_stored(dir.path(), &path, &markers)?;
    // No migration makes a search index (an FTS or other virtual table): one
    // would hold the item text outside the rows that the cascade deletes, so
    // it must join this redaction first.
    let virtual_tables: i64 = Connection::open(&path)?.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' \
         AND upper(sql) LIKE 'CREATE VIRTUAL TABLE%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        virtual_tables, 0,
        "a search index must join the item and board delete redaction (fleet-board#112)"
    );
    Ok(())
}

/// Security boundary (R1-D02): a summary-mode batch froze
/// a member-removed notice whose claim list is clipped at 2,048 bytes inside
/// a long title. After the items are deleted, no table and no file byte
/// holds a part of their titles, and a retry of the batch sends none.
#[tokio::test(flavor = "multi_thread")]
async fn a_clipped_delivery_summary_keeps_no_deleted_title_fragment() -> TestResult {
    const TOKEN: &str = "sk-live-112clip-";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("clip.db");
    let store = SqliteStore::open(&path)?;
    let admin = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let member = WriteCtx {
        actor: named_actor(&store, "clip-member", 31).await?,
        ..admin.clone()
    };
    let member_id = member.actor.id().ok_or("member id")?;
    let board = store
        .create_board(&admin, board_input("clip-notice")?)
        .await?
        .value
        .board;
    store.join_board(&member, board.id).await?;
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                ..admin.clone()
            },
            member_id,
            board_core::AgentPatch {
                delivery_channels: Some(vec![serde_json::from_value(serde_json::json!({
                    "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":30,"content":"summary"
                }))?]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;
    // Ten sub-tasks that the member owns, each with a 290-byte title: the
    // claim list of the removal notice is longer than the excerpt.
    let parent = store
        .create_item(&admin, task_input(board.id, "clip parent")?, None)
        .await?
        .value
        .item;
    let board_core::ItemId::Task(parent_task) = parent.id else {
        return Err("task fixture expected".into());
    };
    for n in 0..10 {
        let mut input = task_input(board.id, &format!("{}{n:02}", TOKEN.repeat(18)))?;
        input.parent = Some(parent_task);
        input.owner = Some(member_id);
        store.create_item(&admin, input, None).await?;
    }
    store
        .remove_member(
            &admin,
            board.id,
            board_core::AgentLookup::Id(member_id),
            false,
        )
        .await?;
    // Claim the batch whose newest notice is the removal notice.
    let batch = loop {
        let batch = store
            .claim_delivery(Timestamp(1_000_000), &board_store::ChannelExclusion::new())
            .await?
            .ok_or("no removal batch was claimed")?;
        if batch
            .payload
            .messages
            .last()
            .is_some_and(|message| message.topic == Some(board_core::Topic::MemberRemoved))
        {
            break batch;
        }
        store
            .finish_delivery(
                &batch,
                board_store::DeliveryOutcome::Delivered,
                Timestamp(1_000_000),
            )
            .await?;
    };
    let excerpt = &batch
        .payload
        .summary
        .as_ref()
        .ok_or("summary")?
        .body_excerpt;
    assert_eq!(excerpt.len(), 2048, "the notice is longer than the excerpt");
    let fragment = excerpt
        .rsplit("\n- ")
        .next()
        .and_then(|line| line.split_once(' '))
        .map_or("", |(_, title)| title);
    assert!(
        fragment.len() >= TOKEN.len() && fragment.len() < 290,
        "the excerpt ends inside a title: {} bytes",
        fragment.len()
    );
    store
        .finish_delivery(
            &batch,
            board_store::DeliveryOutcome::Retry {
                next_at: Timestamp(1_000_100),
            },
            Timestamp(1_000_010),
        )
        .await?;

    store
        .delete_item(&admin, parent.id, true, false, Precondition::default())
        .await?;
    let retry = store
        .claim_delivery(Timestamp(1_000_200), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("the retry was not claimed")?;
    assert_eq!(retry.payload.message_ids, batch.payload.message_ids);
    assert!(
        !serde_json::to_string(&retry.payload)?.contains(TOKEN),
        "the retry sends a part of a deleted title"
    );
    store.close().await?;
    assert_no_marker_stored(dir.path(), &path, &[TOKEN])?;
    Ok(())
}

/// Legacy rows: the claim's stale cleanup leaves an excluded channel's rows as
/// they are. Rows whose messages were read without the read's cancellation
/// come only from older binaries, so raw SQL makes them here.
#[tokio::test(flavor = "multi_thread")]
async fn delivery_claim_cleanup_leaves_excluded_stale_rows() -> TestResult {
    type Row = (String, i64, Option<String>, i64, Option<i64>, Option<i64>);
    fn row(conn: &Connection, channel: &str) -> rusqlite::Result<Row> {
        conn.query_row(
            "SELECT state,next_at,batch_key,attempt,started_at,finished_at FROM deliveries WHERE channel_id=?",
            [channel],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
    }
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("stale.db");
    let store = SqliteStore::open(&path)?;
    let admin = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut channels = Vec::new();
    for (name, digest) in [("stale-excluded", 41), ("stale-admitted", 42)] {
        let id = named_actor(&store, name, digest)
            .await?
            .id()
            .ok_or("agent id")?;
        store
            .update_agent(
                &WriteCtx {
                    actor: ActorRef::LocalAdmin,
                    ..admin.clone()
                },
                id,
                board_core::AgentPatch {
                    delivery_channels: Some(vec![serde_json::from_value(serde_json::json!({
                        "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":30
                    }))?]),
                    ..board_core::AgentPatch::default()
                },
            )
            .await?;
        store
            .send_message(
                &admin,
                board_store::SendMessage {
                    recipients: vec![id],
                    subject: None,
                    body: board_core::MessageBody::parse("stale")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        let agent = store.get_agent(&board_core::AgentLookup::Id(id)).await?;
        channels.push(agent.delivery_channels.first().ok_or("channel")?.id.clone());
    }
    store.close().await?;
    Connection::open(&path)?.execute("UPDATE messages SET read_at=20", [])?;
    let before = row(&Connection::open(&path)?, &channels[0])?;
    assert_eq!(before.0, "pending");

    let store = SqliteStore::open(&path)?;
    let a_only: board_store::ChannelExclusion = [channels[0].clone()].into();
    assert!(
        store
            .claim_delivery(Timestamp(30), &a_only)
            .await?
            .is_none()
    );
    store.close().await?;
    let conn = Connection::open(&path)?;
    assert_eq!(row(&conn, &channels[1])?.0, "cancelled", "B's stale row");
    assert_eq!(row(&conn, &channels[0])?, before, "A's row stays as it is");
    Ok(())
}

/// Race guard: an edit and a delete of one comment that queue into
/// one writer batch never commit together. The delete ends the batch: the
/// writer commits, publishes and returns the edit first, and then runs the
/// delete alone, so nothing that leaves after the delete commit holds the
/// text. An item delete and a board delete do the same with an update that
/// queues with them.
#[tokio::test(flavor = "multi_thread")]
async fn a_comment_delete_never_shares_a_writer_batch_with_an_edit() -> TestResult {
    type Batch = (Vec<serde_json::Value>, Vec<Arc<board_core::Event>>);
    const TEXT: &str = "LVP08BatchedEditText0123456789";
    const ITEM_TEXT: &str = "Item112BatchedTitle0123456789";
    const BOARD_TEXT: &str = "Board112BatchedName0123456789";
    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("batch.db"))?);
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("comment-batch")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "batched")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("first text")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let batches = Arc::new(std::sync::Mutex::new(Vec::<Batch>::new()));
    let pause = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let (batches, pause) = (Arc::clone(&batches), Arc::clone(&pause));
        board_store_sqlite::test_support::set_commit_probe(
            &store,
            Some(Arc::new(move |values, events| {
                if let Ok(mut batches) = batches.lock() {
                    batches.push((values.to_vec(), events.to_vec()));
                }
                // The first commit pauses the writer, so the edit and the
                // delete queue behind it and reach one collection window.
                if pause.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
            })),
        );
    }
    let first = {
        let (store, ctx) = (Arc::clone(&store), ctx.clone());
        tokio::spawn(async move {
            store
                .react(
                    &ctx,
                    board_store::ReactionTarget {
                        item: item.id,
                        comment: None,
                    },
                    board_core::ReactionName::Eyes,
                )
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let edit = {
        let (store, ctx) = (Arc::clone(&store), ctx.clone());
        tokio::spawn(async move {
            store
                .edit_comment(&ctx, comment.id, CommentBody::parse(TEXT)?, None)
                .await
                .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let delete = {
        let (store, ctx) = (Arc::clone(&store), ctx.clone());
        tokio::spawn(async move { store.delete_comment(&ctx, comment.id).await })
    };
    first.await??;
    let edited = edit.await?.map_err(|error| error.to_string())?;
    assert_eq!(edited.value.comment.body.as_str(), TEXT);
    delete.await??;
    board_store_sqlite::test_support::set_commit_probe(&store, None);

    let batches = batches.lock().map_err(|error| error.to_string())?.clone();
    let has = |batch: &Batch, kind: board_core::EventKind| {
        batch.1.iter().any(|event| event.body.kind() == kind)
    };
    let delete_batch = batches
        .iter()
        .find(|batch| has(batch, board_core::EventKind::CommentDeleted))
        .ok_or("no batch committed the delete")?;
    assert!(
        !has(delete_batch, board_core::EventKind::CommentEdited),
        "the edit committed in the delete's batch"
    );
    assert!(
        !(serde_json::to_string(&delete_batch.0)?
            + &serde_json::to_string(
                &delete_batch.1.iter().map(AsRef::as_ref).collect::<Vec<_>>()
            )?)
            .contains(TEXT),
        "an event or a value that leaves after the delete commit holds the text"
    );

    // An item delete and a board delete end the batch too.
    // An update that writes text queues with each delete; the delete commits
    // alone, so nothing that leaves after its commit holds the text.
    let doomed = store
        .create_item(&ctx, task_input(board.id, "doomed item")?, None)
        .await?
        .value
        .item;
    let doomed_board = store
        .create_board(&ctx, board_input("doomed-board")?)
        .await?
        .value
        .board;
    let title = ItemTitle::parse(ITEM_TEXT)?;
    for (deletes_item, text, reaction) in [
        (true, ITEM_TEXT, board_core::ReactionName::Heart),
        (false, BOARD_TEXT, board_core::ReactionName::Rocket),
    ] {
        let batches = Arc::new(std::sync::Mutex::new(Vec::<Batch>::new()));
        let pause = Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let (batches, pause) = (Arc::clone(&batches), Arc::clone(&pause));
            board_store_sqlite::test_support::set_commit_probe(
                &store,
                Some(Arc::new(move |values, events| {
                    if let Ok(mut batches) = batches.lock() {
                        batches.push((values.to_vec(), events.to_vec()));
                    }
                    if pause.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                })),
            );
        }
        let first = {
            let (store, ctx) = (Arc::clone(&store), ctx.clone());
            tokio::spawn(async move {
                store
                    .react(
                        &ctx,
                        board_store::ReactionTarget {
                            item: item.id,
                            comment: None,
                        },
                        reaction,
                    )
                    .await
                    .map(|_| ())
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let update = {
            let (store, ctx, title) = (Arc::clone(&store), ctx.clone(), title.clone());
            tokio::spawn(async move {
                if deletes_item {
                    let patch = ItemPatch {
                        title: Some(title),
                        ..ItemPatch::default()
                    };
                    store
                        .update_item(&ctx, doomed.id, patch, Precondition::default())
                        .await
                        .map(|_| ())
                } else {
                    let patch = board_core::BoardPatch {
                        name: Some(BOARD_TEXT.to_owned()),
                        ..board_core::BoardPatch::default()
                    };
                    store
                        .update_board(&ctx, doomed_board.id, patch)
                        .await
                        .map(|_| ())
                }
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let delete = {
            let (store, ctx) = (Arc::clone(&store), ctx.clone());
            tokio::spawn(async move {
                if deletes_item {
                    store
                        .delete_item(&ctx, doomed.id, false, false, Precondition::default())
                        .await
                        .map(|_| ())
                } else {
                    store.delete_board(&ctx, doomed_board.id).await.map(|_| ())
                }
            })
        };
        first.await??;
        update.await??;
        delete.await??;
        board_store_sqlite::test_support::set_commit_probe(&store, None);
        let batches = batches.lock().map_err(|error| error.to_string())?.clone();
        let (deleted, updated) = if deletes_item {
            (
                board_core::EventKind::ItemDeleted,
                board_core::EventKind::ItemUpdated,
            )
        } else {
            (
                board_core::EventKind::BoardDeleted,
                board_core::EventKind::BoardUpdated,
            )
        };
        let delete_batch = batches
            .iter()
            .find(|batch| has(batch, deleted))
            .ok_or("no batch committed the delete")?;
        assert!(
            !has(delete_batch, updated),
            "the update committed in the delete's batch"
        );
        assert!(
            !(serde_json::to_string(&delete_batch.0)?
                + &serde_json::to_string(
                    &delete_batch.1.iter().map(AsRef::as_ref).collect::<Vec<_>>()
                )?)
                .contains(text),
            "an event or a value that leaves after the delete commit holds the text"
        );
    }
    Ok(())
}

/// Security boundary: the WAL truncate after a delete is retried
/// until it succeeds. A reader holds the WAL while the delete commits, so
/// the first truncate fails; after the reader ends, a later commit finishes
/// it, and no file holds the text, with the store still open.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_wal_truncate_after_a_delete_is_retried() -> TestResult {
    const SECRET: &str = "ghp_LVP08WalRetrySecret0123456789";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("wal-retry.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("wal-retry")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "wal retry")?, None)
        .await?
        .value
        .item;
    // Filler frames first, so the text's frames sit far from the start of
    // the WAL and a small later write cannot cover them by chance.
    for number in 0..60 {
        store
            .create_item(
                &ctx,
                task_input(board.id, &format!("filler {number}"))?,
                None,
            )
            .await?;
    }
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse(&format!("pasted {SECRET}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let holds = |path: &std::path::Path| -> Result<bool, std::io::Error> {
        Ok(std::fs::read(path)?
            .windows(SECRET.len())
            .any(|window| window == SECRET.as_bytes()))
    };
    let wal = dir.path().join("wal-retry.db-wal");
    assert!(holds(&wal)?, "the WAL holds the text before the delete");

    // A reader holds a snapshot from before the delete.
    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM comments;")?;
    store.delete_comment(&ctx, comment.id).await?;
    // The writer replies before it tries the truncate and waits 100 ms for
    // readers: hold the reader past that, so the first try fails.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        holds(&wal)?,
        "the reader kept the first truncate from finishing"
    );
    reader.execute_batch("COMMIT;")?;
    drop(reader);

    // A later commit retries the truncate.
    store
        .react(
            &ctx,
            board_store::ReactionTarget {
                item: item.id,
                comment: None,
            },
            board_core::ReactionName::Eyes,
        )
        .await?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let held = std::fs::read_dir(dir.path())?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|file| file.is_file())
            .map(|file| holds(&file))
            .collect::<Result<Vec<_>, _>>()?;
        if !held.contains(&true) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "a file still holds the text with the store open"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    store.close().await?;
    Ok(())
}

/// The files in `dir` whose bytes hold `secret`.
fn files_holding(dir: &std::path::Path, secret: &str) -> Result<Vec<String>, std::io::Error> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let file = entry?.path();
        if file.is_file()
            && std::fs::read(&file)?
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
        {
            found.push(file.display().to_string());
        }
    }
    Ok(found)
}

/// Waits up to 5 s until no file in `dir` holds `secret`.
async fn until_no_file_holds(dir: &std::path::Path, secret: &str) -> TestResult {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let held = files_holding(dir, secret)?;
        if held.is_empty() {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("files still hold the text with the store open: {held:?}").into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

fn wal_has(wal: &std::path::Path, needle: &str) -> bool {
    std::fs::read(wal).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
}

async fn wal_cleared(wal: &std::path::Path, needle: &str) -> bool {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while wal_has(wal, needle) {
        if std::time::Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn wal_truncates_after_permanent_removals() -> TestResult {
    use board_core::{
        AttachmentName, ContentType, Fingerprint, IdempotencyKey, MessageBody, ReactionName,
    };
    use board_store::{NewAttachment, ReactionTarget, SendMessage};

    let mut fx = ScopedReadFixture::new().await?;
    let (s, c, wal) = (&fx.store, &mut fx.admin, fx.dir.path().join("board.db-wal"));
    let board = scoped_fixture_board(s, c, "wc").await?;
    let item = s
        .create_item(c, task_input(board, "T")?, None)
        .await?
        .value
        .item
        .id;
    let pre = Precondition::default();
    let target = ReactionTarget {
        item,
        comment: None,
    };
    let att = |name: &str, seed: &str| NewAttachment {
        item,
        comment: None,
        blob: fixture_blob_digest(seed, 4).expect("blob"),
        name: AttachmentName::sanitize(name),
        content_type: ContentType::parse("text/plain").expect("type"),
        quota_bytes: u64::MAX,
        total_quota_bytes: u64::MAX,
        if_owner: None,
        if_board: None,
    };

    let ctrl = s
        .add_comment(
            c,
            item,
            CommentBody::parse("wal-ctrl-text")?,
            CommentKind::Comment,
            None,
            pre,
        )
        .await?
        .value
        .comment
        .id;
    s.delete_comment(c, ctrl).await?;
    assert!(wal_cleared(&wal, "wal-ctrl-text").await, "control");
    let gen0 = s.redaction_generation();

    let a1 = s
        .add_attachment(c, att("wal-att-text.txt", "a1"))
        .await?
        .value
        .id;
    s.delete_attachment(c, a1, None).await?;
    assert!(wal_cleared(&wal, "wal-att-text.txt").await, "attachment");

    for text in ["wal-desc-old-text", "current"] {
        let patch = ItemPatch {
            description: Some(Description::parse(text)?),
            ..ItemPatch::default()
        };
        s.update_item(c, item, patch, pre).await?;
    }
    s.purge_description_revisions(c, item).await?;
    assert!(wal_cleared(&wal, "wal-desc-old-text").await, "description");
    let gen1 = s.redaction_generation();
    assert_eq!(gen1.started, gen0.started + 1);

    c.now = Timestamp(c.now.0 + 7_200_000);
    s.create_item(c, task_input(board, "wal-empty-keep")?, None)
        .await?;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(wal_has(&wal, "wal-empty-keep"), "empty retention");

    let mut keyed = c.clone();
    keyed.idempotency = Some(Idempotency {
        key: IdempotencyKey::parse("wal-idem-key")?,
        method: "react".into(),
        fingerprint: Fingerprint::from_bytes([9; 32]),
    });
    s.react(&keyed, target, ReactionName::Eyes).await?;
    let agent = c.actor.id().ok_or("agent")?;
    let msg = SendMessage {
        recipients: vec![agent],
        subject: None,
        body: MessageBody::parse("wal-msg-text")?,
        reference: None,
        urgent: false,
    };
    s.send_message(c, msg).await?;
    s.mark_read(c, None).await?;
    c.now = Timestamp(c.now.0 + 8 * 86_400_000);
    s.react(c, target, ReactionName::Heart).await?;
    assert!(wal_cleared(&wal, "wal-idem-key").await, "idempotency");
    assert!(wal_cleared(&wal, "wal-msg-text").await, "inbox");

    let a2 = s
        .add_attachment(c, att("wal-busy-att.txt", "a2"))
        .await?
        .value
        .id;
    let reader = Connection::open(fx.dir.path().join("board.db"))?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM items;")?;
    s.delete_attachment(c, a2, None).await?;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(wal_has(&wal, "wal-busy-att.txt"), "busy reader");
    reader.execute_batch("COMMIT;")?;
    drop(reader);
    assert!(wal_cleared(&wal, "wal-busy-att.txt").await, "after reader");

    assert_eq!(s.redaction_generation(), gen1);
    fx.store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wal_truncates_after_revision_delivery_and_inbox_cleanup() -> TestResult {
    use board_core::{MessageBody, MessageId, WikiPath, wiki::WikiLimits};
    use board_store::{DeliveryOutcome, SendMessage};

    let mut fx = ScopedReadFixture::new().await?;
    let (s, c, wal) = (&fx.store, &mut fx.admin, fx.dir.path().join("board.db-wal"));
    let board = scoped_fixture_board(s, c, "wr").await?;
    let created = s.create_item(c, task_input(board, "T")?, None).await?;
    let item = created.value.item.id;
    let pre = Precondition::default();
    until_counts(s, |c| !c.truncate_pending).await?;
    let gen0 = s.redaction_generation();

    let row = delivery_row(s, "wal-deliv", 71, 100).await?;
    let outcome = DeliveryOutcome::Delivered;
    s.finish_delivery(&row.claimed, outcome, Timestamp(200))
        .await?;
    let mut local = c.clone();
    local.actor = ActorRef::LocalAdmin;
    s.disable_agent(&local, row.agent).await?;
    assert!(wal_has(&wal, "wal-deliv"));
    s.maintain_deliveries(Timestamp(200 + 2 * 86_400_000))
        .await?;
    assert!(wal_cleared(&wal, "wal-deliv").await, "delivery");

    for i in 0..21 {
        let text = format!("wal-desc-trim-{i:02}");
        let patch = ItemPatch {
            description: Some(Description::parse(&text)?),
            ..ItemPatch::default()
        };
        s.update_item(c, item, patch, pre).await?;
    }
    assert!(wal_has(&wal, "wal-desc-trim-20"), "burst defers truncate");
    assert!(wal_cleared(&wal, "wal-desc-trim-00").await, "description");

    let orig = CommentBody::parse("wal-cmt-orig")?;
    let added = s
        .add_comment(c, item, orig, CommentKind::Comment, None, pre)
        .await?;
    let cid = added.value.comment.id;
    for i in 0..=board_core::limits::MAX_COMMENT_REVISIONS {
        let text = format!("wal-cmt-edit-{i:02}");
        let body = CommentBody::parse(&text)?;
        s.edit_comment(c, cid, body, None).await?;
    }
    assert!(wal_cleared(&wal, "wal-cmt-orig").await, "comment");

    let limits = WikiLimits::new(1024, 1, 4096, 10)?;
    let path = WikiPath::parse("doc.md")?;
    let created = s
        .create_wiki_page(c, board, path, "wal-wiki-v1".into(), limits)
        .await?;
    let page = created.value.id;
    s.update_wiki_page(c, board, page, 1, "v2".into(), limits)
        .await?;
    s.update_wiki_page(c, board, page, 2, "v3".into(), limits)
        .await?;
    assert!(wal_cleared(&wal, "wal-wiki-v1").await, "wiki");

    let agent = c.actor.id().ok_or("agent")?;
    let raw = Connection::open(fx.dir.path().join("board.db"))?;
    raw.execute(
        "INSERT INTO messages(id,recipient,kind,topic,created_at,data,body) VALUES(?,?,'notification','inbox_warning',1,'{}','wal-old-warn')",
        params![MessageId::new().to_string(), agent.to_string()],
    )?;
    raw.execute(
        "UPDATE agents SET unread_count=8000 WHERE id=?",
        [agent.to_string()],
    )?;
    drop(raw);
    assert!(wal_has(&wal, "wal-old-warn"));
    let msg = SendMessage {
        recipients: vec![agent],
        subject: None,
        body: MessageBody::parse("trigger")?,
        reference: None,
        urgent: false,
    };
    s.send_message(c, msg).await?;
    s.maintain_deliveries(Timestamp(0)).await?;
    assert!(wal_has(&wal, "wal-old-warn"), "superseded defers truncate");
    assert!(wal_cleared(&wal, "wal-old-warn").await, "superseded");

    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    let p_rem = ItemPatch {
        description: Some(Description::parse("wal-rem-wait")?),
        ..ItemPatch::default()
    };
    s.update_item(c, item, p_rem, pre).await?;
    let t0 = std::time::Instant::now();
    assert!(wal_cleared(&wal, "wal-rem-wait").await, "remainder");
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(900),
        "waited full second: {:?}",
        t0.elapsed()
    );

    let p_close = ItemPatch {
        description: Some(Description::parse("wal-close-flush")?),
        ..ItemPatch::default()
    };
    s.update_item(c, item, p_close, pre).await?;
    assert!(wal_has(&wal, "wal-close-flush"), "pending before close");
    assert_eq!(s.redaction_generation(), gen0);
    let idle = Connection::open(fx.dir.path().join("board.db"))?;
    idle.execute_batch("SELECT 1 FROM meta LIMIT 1;")?;
    fx.store.close().await?;
    assert!(!wal_has(&wal, "wal-close-flush"), "flushed on close");
    drop(idle);
    Ok(())
}

/// Security boundary: a truncate that a reader kept from finishing
/// is not lost when boardd restarts. An external reader holds the WAL across
/// the delete, the close and the next open; once it ends, the next store
/// finishes the truncate (it starts with the truncate pending), with the
/// store open and only an ordinary commit after the open.
#[tokio::test(flavor = "multi_thread")]
async fn a_wal_truncate_due_at_close_finishes_after_the_next_open() -> TestResult {
    const SECRET: &str = "ghp_LVP08ReopenTruncate0123456789";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("reopen.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("reopen")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "reopen")?, None)
        .await?
        .value
        .item;
    // Filler frames first, so a small later write cannot cover the text's
    // frames by chance.
    for number in 0..60 {
        store
            .create_item(
                &ctx,
                task_input(board.id, &format!("filler {number}"))?,
                None,
            )
            .await?;
    }
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse(&format!("pasted {SECRET}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;

    // The reader holds a snapshot from before the delete, across the close
    // and the next open: the close cannot truncate either.
    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM comments;")?;
    store.delete_comment(&ctx, comment.id).await?;
    store.close().await?;
    let reopened = SqliteStore::open(&path)?;
    assert_ne!(
        files_holding(dir.path(), SECRET)?,
        Vec::<String>::new(),
        "the held WAL still has the text after the reopen"
    );
    reader.execute_batch("COMMIT;")?;
    drop(reader);

    // An ordinary commit after the open: it removes no text itself.
    reopened
        .react(
            &ctx,
            board_store::ReactionTarget {
                item: item.id,
                comment: None,
            },
            board_core::ReactionName::Eyes,
        )
        .await?;
    until_no_file_holds(dir.path(), SECRET).await?;
    reopened.close().await?;
    Ok(())
}

/// Security boundary: when a reader holds the WAL during the
/// upgrade's vacuum, its truncate goes to the writer as pending work. Once
/// the reader ends, the open store finishes the truncate and removes the
/// vacuum marker, with no restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_truncate_after_the_upgrade_vacuum_finishes_with_the_store_open() -> TestResult {
    const SECRET: &str = "ghp_LVP08BusyVacuumTruncate012345";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("busy-vacuum.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store
        .create_board(&ctx, board_input("busy-vacuum")?)
        .await?;
    store.close().await?;

    // Text that an older binary freed with secure_delete off, and the
    // marker that the 0038 migration writes.
    let connection = Connection::open(&path)?;
    connection.execute_batch("PRAGMA secure_delete=OFF;")?;
    connection.execute_batch("CREATE TABLE old_notices(body TEXT NOT NULL);")?;
    connection.execute(
        "INSERT INTO old_notices(body) VALUES(?)",
        [SECRET.repeat(400)],
    )?;
    connection.execute_batch(
        "DROP TABLE old_notices; INSERT INTO meta(key,value) VALUES('vacuum_pending','0038');",
    )?;
    drop(connection);
    assert_ne!(files_holding(dir.path(), SECRET)?, Vec::<String>::new());

    // A reader holds the WAL across the open, so the vacuum's truncate is busy.
    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM meta;")?;
    let upgraded = SqliteStore::open(&path)?;
    let marker = |path: &std::path::Path| -> Result<bool, rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='vacuum_pending')",
            [],
            |row| row.get(0),
        )
    };
    assert_ne!(
        files_holding(dir.path(), SECRET)?,
        Vec::<String>::new(),
        "the held snapshot still needs the old pages"
    );
    reader.execute_batch("COMMIT;")?;
    drop(reader);

    // No restart and no write: the writer's pending truncate finishes.
    until_no_file_holds(dir.path(), SECRET).await?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while marker(&path)? {
        assert!(
            std::time::Instant::now() < deadline,
            "the writer removes the vacuum marker after its truncate"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    upgraded.close().await?;
    Ok(())
}

/// Security boundary: text freed before this release (with
/// `secure_delete` off) stays in free pages, where no later comment delete
/// finds it. The upgrade to schema 38 vacuums the active database once,
/// after the migration commits, then truncates the WAL; a pending marker
/// makes the step repeat after a crash.
#[tokio::test(flavor = "multi_thread")]
async fn the_upgrade_to_38_vacuums_text_freed_before_secure_delete() -> TestResult {
    const SECRET: &str = "ghp_LVP08FreePageSecret0123456789";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("free-pages.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.create_board(&ctx, board_input("free-pages")?).await?;
    store.close().await?;

    // A schema-37 store whose free pages hold text that an older binary
    // freed with secure_delete off.
    let connection = Connection::open(&path)?;
    connection.execute_batch("PRAGMA secure_delete=OFF;")?;
    connection.execute_batch("CREATE TABLE old_notices(body TEXT NOT NULL);")?;
    connection.execute(
        "INSERT INTO old_notices(body) VALUES(?)",
        [SECRET.repeat(400)],
    )?;
    connection.execute_batch("DROP TABLE old_notices;")?;
    downgrade_comment_edits(&connection)?;
    connection.pragma_update(None, "user_version", 37)?;
    drop(connection);
    let holds = |file: &std::path::Path| -> Result<bool, std::io::Error> {
        Ok(std::fs::read(file)?
            .windows(SECRET.len())
            .any(|window| window == SECRET.as_bytes()))
    };
    assert!(
        holds(&path)?,
        "the free pages hold the text before the upgrade"
    );

    let files_with_text = |dir: &std::path::Path| -> Result<Vec<String>, std::io::Error> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let file = entry?.path();
            if file.is_file() && holds(&file)? {
                found.push(file.display().to_string());
            }
        }
        Ok(found)
    };
    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(
        files_with_text(dir.path())?,
        Vec::<String>::new(),
        "no file holds the text after the upgrade, with the store open"
    );
    upgraded.close().await?;
    let connection = Connection::open(&path)?;
    let pending: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='vacuum_pending')",
        [],
        |row| row.get(0),
    )?;
    assert!(!pending, "the step clears its marker");

    // A crash after the migration and before the vacuum leaves the marker:
    // the next open runs the step again.
    connection.execute_batch("PRAGMA secure_delete=OFF;")?;
    connection.execute_batch("CREATE TABLE old_notices(body TEXT NOT NULL);")?;
    connection.execute(
        "INSERT INTO old_notices(body) VALUES(?)",
        [SECRET.repeat(400)],
    )?;
    connection.execute_batch(
        "DROP TABLE old_notices; INSERT INTO meta(key,value) VALUES('vacuum_pending','0038');",
    )?;
    drop(connection);
    assert!(holds(&path)?, "the free pages hold the text again");
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(files_with_text(dir.path())?, Vec::<String>::new());
    reopened.close().await?;
    Ok(())
}

/// Version 39 to 40 replaces `0037`'s count index with
/// `items_status_priority_owner_rank`, and keeps the data, the store id and
/// the cursor. The documented 40 → 39 step puts the old index back. After the
/// upgrade, a grouped page by owner in the unified order (which seeks on one
/// owner and on no owner) reads the old rows.
#[tokio::test(flavor = "multi_thread")]
async fn v39_upgrade_replaces_the_owner_count_index_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v39-owner-rank.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let owner = actor.id().ok_or("the test actor is an agent")?;
    let store_id = store.store_id();
    let ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(10), board_input("v39-owner-rank")?)
        .await?
        .value
        .board;
    let mut created = Vec::new();
    for (n, (priority, owned)) in [
        (Priority::High, true),
        (Priority::Urgent, false),
        (Priority::High, false),
        (Priority::Urgent, true),
        (Priority::Low, true),
    ]
    .into_iter()
    .enumerate()
    {
        let mut input = task_input(board.id, &format!("owner fixture {n}"))?;
        input.priority = priority;
        input.owner = owned.then_some(owner);
        let item = store
            .create_item(&ctx(20 + i64::try_from(n)?), input, None)
            .await?
            .value
            .item;
        created.push(item);
    }
    let head = store.head().await?;
    store.close().await?;

    let index_count = |path: &std::path::Path, name: &str| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?",
            [name],
            |row| row.get(0),
        )
    };
    // Back to version 39: the documented 40 → 39 downgrade, read from
    // ARCHITECTURE.
    fixture_at_v43(&path)?;
    run_in_sqlite3_shell(&path, &runbook_43_to_42()?)?;
    Connection::open(&path)?.execute_batch(&runbook_42_to_41()?)?;
    Connection::open(&path)?.execute_batch(&runbook_41_to_40()?)?;
    Connection::open(&path)?.execute_batch(&runbook_40_to_39()?)?;
    assert_eq!(
        Connection::open(&path)?
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        39
    );
    assert_eq!(index_count(&path, "items_status_priority_owner")?, 1);
    assert_eq!(index_count(&path, "items_status_priority_owner_rank")?, 0);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    for item in &created {
        assert_eq!(upgraded.get_item(item.id).await?.value.card, *item);
    }
    upgraded.check_cursor(&head).await?;
    // No small set: both groups read through the walk, so the page seeks on
    // the one owner and on no owner (a group of 3 cards would else take the
    // small-set path).
    board_store_sqlite::test_support::set_query_small_set_cap(&upgraded, 0);
    let grouped = upgraded
        .query_groups(
            board_store::GroupQuery {
                query: board_store::FilterQuery {
                    boards: vec![board.id],
                    kind: ItemKind::Task,
                    filter: board_core::filter::ResolvedFilter::default(),
                    order: board_core::filter::QueryOrder::Unified,
                    now: Timestamp(100),
                },
                group_by: board_core::filter::Grouping::Owner,
                sub_group_by: None,
            },
            PageRequest {
                limit: 10,
                after: None,
            },
        )
        .await?;
    let ids = |group: &board_core::filter::ItemGroup| {
        group.items.iter().map(|card| card.id).collect::<Vec<_>>()
    };
    // Unified order: urgent before high before low, then rank.
    let (first, second, third, fourth, fifth) = (
        created[0].id,
        created[1].id,
        created[2].id,
        created[3].id,
        created[4].id,
    );
    assert_eq!(
        grouped
            .groups
            .iter()
            .map(|group| (group.key.clone(), group.total, ids(group)))
            .collect::<Vec<_>>(),
        [
            (owner.to_string(), 3, vec![fourth, first, fifth]),
            (
                board_core::filter::NONE_KEY.to_owned(),
                2,
                vec![second, third]
            ),
        ]
    );
    assert_eq!(grouped.cursor, head);
    upgraded.close().await?;

    assert_eq!(
        Connection::open(&path)?
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert_eq!(index_count(&path, "items_status_priority_owner")?, 0);
    assert_eq!(index_count(&path, "items_status_priority_owner_rank")?, 1);
    Ok(())
}

/// Version 40 to 41 adds `items_waiting_since`, and keeps the data, the
/// store id and the cursor. The documented 41 → 40 step drops the index.
/// After the upgrade, a waiting-order page for one agent above the
/// small-set cap seeks in the new index and lists the waits newest first.
#[tokio::test(flavor = "multi_thread")]
async fn v40_upgrade_adds_the_waiting_order_index_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v40-waiting-order.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let me = actor.id().ok_or("the test actor is an agent")?;
    let store_id = store.store_id();
    let ctx = |now| WriteCtx {
        actor: actor.clone(),
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(10), board_input("v40-waiting-order")?)
        .await?
        .value
        .board;
    // The waits are on a second agent: an agent cannot wait on itself.
    let waiter = store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                now: Timestamp(11),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            NewAgent {
                name: AgentName::parse("v40-waiter")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([41; 32]),
        )
        .await?
        .value
        .id;
    let mut waited = Vec::new();
    for n in 0..4_i64 {
        let item = store
            .create_item(
                &ctx(20 + n),
                task_input(board.id, &format!("wait fixture {n}"))?,
                None,
            )
            .await?
            .value
            .item;
        if n != 2 {
            store
                .set_waiting(
                    &ctx(40 + n),
                    item.id,
                    board_core::SetWaiting {
                        agent: waiter,
                        question: board_core::WaitingQuestion::parse("ready?")?,
                        questions: None,
                    },
                    board_core::input::Precondition::default(),
                )
                .await?;
            waited.push(item.id);
        }
    }
    let mut cards = Vec::new();
    for id in &waited {
        cards.push(store.get_item(*id).await?.value.card);
    }
    let head = store.head().await?;
    store.close().await?;

    let index_count = |path: &std::path::Path| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='items_waiting_since'",
            [],
            |row| row.get(0),
        )
    };
    fixture_at_v43(&path)?;
    run_in_sqlite3_shell(&path, &runbook_43_to_42()?)?;
    // The documented 41 → 40 downgrade, read from ARCHITECTURE. The step
    // refuses unless the store is at exactly 41: a store above 41 must run
    // the steps above it first. `execute_batch` stops at the first error,
    // as `sqlite3 -bail` (the runbook's shell) does.
    let step = runbook_step("  -- 41 → 40: drop the 0041 waiting order index.")?;
    let user_version = |path: &std::path::Path| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.pragma_query_value(None, "user_version", |row| row.get(0))
    };
    let above = dir.path().join("above-41.db");
    Connection::open(&path)?.execute(
        "VACUUM INTO ?1",
        [above.to_str().ok_or("a temporary path that is not UTF-8")?],
    )?;
    Connection::open(&above)?.pragma_update(None, "user_version", 42)?;
    // The step refuses a store at 42 also with check constraints off.
    let above_conn = Connection::open(&above)?;
    above_conn.pragma_update(None, "ignore_check_constraints", true)?;
    let refused = above_conn
        .execute_batch(&step)
        .err()
        .ok_or("the step refuses a store at 42 with check constraints off")?;
    drop(above_conn);
    assert!(
        refused
            .to_string()
            .contains("this step needs user_version 41: run the steps above it first"),
        "{refused}"
    );
    assert_eq!(user_version(&above)?, 42);
    assert_eq!(index_count(&above)?, 1);
    // The step refuses a store at 42 that has an extra schema object.
    let extra = dir.path().join("extra-42.db");
    Connection::open(&above)?.execute(
        "VACUUM INTO ?1",
        [extra.to_str().ok_or("a temporary path that is not UTF-8")?],
    )?;
    Connection::open(&extra)?
        .execute_batch("CREATE TABLE pragma_user_version (user_version INTEGER);")?;
    Connection::open(&extra)?
        .execute_batch(&step)
        .err()
        .ok_or("The step refuses a store at 42 that has an extra schema object.")?;
    assert_eq!(user_version(&extra)?, 42);
    assert_eq!(index_count(&extra)?, 1);
    // The 42 → 41 step runs before 41 → 40.
    Connection::open(&path)?.execute_batch(&runbook_42_to_41()?)?;
    // Back to version 40 from exactly 41. The step leaves no temporary
    // table, so the next step can run on the same connection.
    assert_eq!(user_version(&path)?, 41, "run the steps above 41 first");
    let downgrade = Connection::open(&path)?;
    downgrade.execute_batch(&step)?;
    let guard_tables: u32 = downgrade.query_row(
        "SELECT COUNT(*) FROM sqlite_temp_master WHERE name='downgrade_guard'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        guard_tables, 0,
        "the step drops its guard table before COMMIT"
    );
    drop(downgrade);
    assert_eq!(
        Connection::open(&path)?
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        40
    );
    assert_eq!(index_count(&path)?, 0);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    for card in &cards {
        assert_eq!(upgraded.get_item(card.id).await?.value.card, *card);
    }
    upgraded.check_cursor(&head).await?;
    assert_eq!(index_count(&path)?, 1);
    // Above the small-set cap: the page seeks in the new index.
    board_store_sqlite::test_support::set_query_small_set_cap(&upgraded, 0);
    let mut catalog = board_core::filter::Catalog::new(Some(me), Timestamp(100));
    catalog.agents.insert("@v40-waiter".to_owned(), waiter);
    let page = upgraded
        .query_items(
            board_store::FilterQuery {
                boards: vec![board.id],
                kind: ItemKind::Task,
                filter: board_core::filter::resolve(
                    &board_core::filter::parse("waiting:@v40-waiter")?,
                    &catalog,
                )?,
                order: board_core::filter::QueryOrder::Waiting(board_core::filter::Direction::Desc),
                now: Timestamp(100),
            },
            PageRequest {
                limit: 10,
                after: None,
            },
        )
        .await?;
    let mut newest_first = waited.clone();
    newest_first.reverse();
    assert_eq!(
        page.items.iter().map(|card| card.id).collect::<Vec<_>>(),
        newest_first
    );
    assert_eq!(page.cursor, head);
    upgraded.close().await?;
    assert_eq!(
        Connection::open(&path)?
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    Ok(())
}

/// Version 42 to 43 adds `deliveries.lane` and the lane-aware live head
/// index. Existing rows become `immediate`, the store id and the cursor stay.
/// The documented 43 → 42 step releases a pending digest row at once and
/// removes the column; its guard refuses a database that is not at version
/// 43. The schema-42 database it leaves keeps `0041`'s index.
#[tokio::test(flavor = "multi_thread")]
async fn v42_upgrade_adds_delivery_lanes_preserving_data_and_store_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v42-delivery-lanes.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let agent = actor.id().ok_or("the test actor is an agent")?;
    let store_id = store.store_id();
    store
        .update_agent(
            &WriteCtx {
                actor: board_core::ActorRef::LocalAdmin,
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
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
    let mut sent = Vec::new();
    for now in [20, 30] {
        sent.extend(
            store
                .send_message(
                    &WriteCtx {
                        actor: actor.clone(),
                        now: Timestamp(now),
                        idempotency: None,
                        surface: None,
                        client_session: None,
                    },
                    board_store::SendMessage {
                        recipients: vec![agent],
                        subject: None,
                        body: board_core::MessageBody::parse("lane upgrade")?,
                        reference: None,
                        urgent: false,
                    },
                )
                .await?
                .value
                .ids,
        );
    }
    store.close().await?;
    // One row waits in the digest lane.
    fixture_at_v43(&path)?;
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET lane='digest',next_at=9000000 WHERE message_id=?",
        [sent[1].to_string()],
    )?;
    let has_lane = |path: &std::path::Path| -> Result<bool, rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('deliveries') WHERE name='lane')",
            [],
            |row| row.get(0),
        )
    };
    let index_count = |path: &std::path::Path, name: &str| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?",
            [name],
            |row| row.get(0),
        )
    };
    let version = |path: &std::path::Path| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.pragma_query_value(None, "user_version", |row| row.get(0))
    };

    let digest_row = |path: &std::path::Path| -> Result<(String, i64), rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT lane,next_at FROM deliveries WHERE message_id=?",
            [sent[1].to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    };

    // The guard refuses a copy of the store that is not at version 43 in
    // the operator's sqlite3 shell, its error
    // says to run the steps above it first, and nothing changes: not the
    // version, the schema or the data.
    let above = dir.path().join("above-43.db");
    Connection::open(&path)?.execute(
        "VACUUM INTO ?1",
        [above.to_str().ok_or("a temporary path that is not UTF-8")?],
    )?;
    Connection::open(&above)?.pragma_update(None, "user_version", 44)?;
    refused_43_to_42(
        &above,
        "this step needs user_version 43: run the steps above it first",
    )?;
    assert_eq!(version(&above)?, 44);
    assert!(has_lane(&above)?);
    assert_eq!(index_count(&above, "deliveries_live_head_lane")?, 1);
    assert_eq!(index_count(&above, "deliveries_live_head")?, 0);
    assert_eq!(digest_row(&above)?, ("digest".to_owned(), 9_000_000));

    // The guard also refuses while a frozen digest
    // batch is live, since a schema-42 binary would retry its payload without
    // `lane` under the same key. Nothing changes; once the batch is gone the
    // step runs.
    let freeze = |state: &str, key: Option<&str>| -> Result<usize, rusqlite::Error> {
        Connection::open(&path)?.execute(
            "UPDATE deliveries SET state=?,batch_key=? WHERE message_id=?",
            params![state, key, sent[1].to_string()],
        )
    };
    for state in ["pending", "retrying", "in_flight"] {
        freeze(state, Some("batch_frozen_digest"))?;
        refused_43_to_42(&path, "wait_for_the_live_frozen_digest_batches")?;
        assert_eq!(version(&path)?, 43);
        assert!(has_lane(&path)?);
        assert_eq!(index_count(&path, "deliveries_live_head_lane")?, 1);
        assert_eq!(digest_row(&path)?, ("digest".to_owned(), 9_000_000));
    }
    freeze("pending", None)?;

    // The guard also refuses while a live frozen batch
    // of either lane holds a `role_changed` notice, since a schema-42 binary
    // reads its topic as unknown and would resend another body under the
    // same key. Here a frozen immediate batch holds one; nothing changes.
    let notices = dir.path().join("role-changed.db");
    Connection::open(&path)?.execute(
        "VACUUM INTO ?1",
        [notices
            .to_str()
            .ok_or("a temporary path that is not UTF-8")?],
    )?;
    let role = sent[0].to_string();
    Connection::open(&notices)?.execute(
        "UPDATE messages SET topic='role_changed',data=json_set(data,'$.topic','role_changed') WHERE id=?",
        [&role],
    )?;
    let frozen = SqliteStore::open(&notices)?;
    let batch = frozen
        .claim_delivery(Timestamp(35), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("no immediate batch to freeze")?;
    assert_eq!(batch.payload.message_ids, [sent[0]]);
    frozen.close().await?;
    fixture_at_v43(&notices)?;
    let row = |path: &std::path::Path| -> Result<(String, String, String), rusqlite::Error> {
        Connection::open(path)?.query_row(
            "SELECT state,lane,batch_data FROM deliveries WHERE message_id=?",
            [&role],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
    };
    let before = row(&notices)?;
    assert_eq!(before.0, "in_flight");
    refused_43_to_42(
        &notices,
        "wait_for_the_live_batches_with_role_changed_notices",
    )?;
    assert_eq!(version(&notices)?, 43);
    assert!(has_lane(&notices)?);
    assert_eq!(index_count(&notices, "deliveries_live_head_lane")?, 1);
    assert!(row(&notices)? == before, "frozen_row_unchanged=false");
    assert_eq!(digest_row(&notices)?, ("digest".to_owned(), 9_000_000));
    Connection::open(&notices)?.execute(
        "UPDATE deliveries SET state='pending',batch_key=NULL,batch_data=NULL,attempt=0,started_at=NULL,interval_at=NULL,failing_ms=0 WHERE message_id=?",
        [&role],
    )?;
    let notice_read_at = || -> Result<Option<i64>, rusqlite::Error> {
        Connection::open(&notices)?.query_row(
            "SELECT read_at FROM messages WHERE id=? AND topic='role_changed'",
            [&role],
            |row| row.get(0),
        )
    };
    assert_eq!(notice_read_at()?, None);
    refused_43_to_42(&notices, "read_the_role_changed_notices_first")?;
    assert_eq!(version(&notices)?, 43);
    assert!(has_lane(&notices)?);
    assert_eq!(index_count(&notices, "deliveries_live_head_lane")?, 1);
    assert_eq!(digest_row(&notices)?, ("digest".to_owned(), 9_000_000));
    assert_eq!(notice_read_at()?, None);

    let recipient_store = SqliteStore::open(&notices)?;
    let marked = recipient_store
        .mark_read(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp(36),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            Some(vec![sent[0]]),
        )
        .await?;
    assert!(marked.value == [sent[0]], "notice_marked_read=false");
    recipient_store.close().await?;
    fixture_at_v43(&notices)?;
    run_in_sqlite3_shell(&notices, &runbook_43_to_42()?)?;
    assert_eq!(version(&notices)?, 42);
    assert!(!has_lane(&notices)?);
    assert_eq!(notice_read_at()?, Some(36));

    // The guard also refuses while an agent has
    // non-default `delivery_prefs`, which a schema-42 binary drops. Nothing
    // changes; once the agent resets them the step runs. A topic list alone
    // (digests off) is non-default too.
    let prefs = |digest_topics: Vec<board_core::Topic>| board_core::AgentPatch {
        delivery_prefs: Some(board_core::DeliveryPrefsPatch {
            digest_secs: Some(0),
            immediate_topics: Some(vec![]),
            digest_topics: Some(digest_topics),
        }),
        ..board_core::AgentPatch::default()
    };
    let set_prefs = |digest_topics: Vec<board_core::Topic>| {
        let path = path.clone();
        let actor = actor.clone();
        async move {
            let store = SqliteStore::open(&path)?;
            let ctx = WriteCtx {
                actor,
                now: Timestamp(36),
                idempotency: None,
                surface: None,
                client_session: None,
            };
            store
                .update_agent(&ctx, agent, prefs(digest_topics))
                .await?;
            store.close().await?;
            fixture_at_v43(&path)?;
            Ok::<_, Box<dyn std::error::Error>>(())
        }
    };
    set_prefs(vec![board_core::Topic::Comment]).await?;
    refused_43_to_42(&path, "reset_the_agents_delivery_prefs_first")?;
    assert_eq!(version(&path)?, 43);
    assert!(has_lane(&path)?);
    assert_eq!(digest_row(&path)?, ("digest".to_owned(), 9_000_000));
    set_prefs(vec![]).await?;

    // The guard also refuses while a pending row that no batch holds is
    // older than a live frozen batch of its channel. Here, on a copy, an
    // older pending digest row is in front of a retrying immediate batch,
    // with a newer immediate message behind it. Nothing changes.
    let behind = dir.path().join("frozen-behind-digest.db");
    Connection::open(&path)?.execute(
        "VACUUM INTO ?1",
        [behind
            .to_str()
            .ok_or("a temporary path that is not UTF-8")?],
    )?;
    {
        let connection = Connection::open(&behind)?;
        connection.execute(
            "UPDATE deliveries SET lane='digest',next_at=9000000 WHERE message_id=?",
            [sent[0].to_string()],
        )?;
        connection.execute(
            "UPDATE deliveries SET lane='immediate',state='retrying',batch_key='batch_frozen_immediate',batch_data='{\"payload\":{\"messages\":[]}}',attempt=1 WHERE message_id=?",
            [sent[1].to_string()],
        )?;
    }
    {
        let store = SqliteStore::open(&behind)?;
        store
            .send_message(
                &WriteCtx {
                    actor: actor.clone(),
                    now: Timestamp(37),
                    idempotency: None,
                    surface: None,
                    client_session: None,
                },
                board_store::SendMessage {
                    recipients: vec![agent],
                    subject: None,
                    body: board_core::MessageBody::parse("behind the frozen batch")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
        store.close().await?;
    }
    fixture_at_v43(&behind)?;
    let queue =
        |path: &std::path::Path| -> Result<Vec<(String, String, Option<String>)>, rusqlite::Error> {
            Connection::open(path)?
                .prepare("SELECT lane,state,batch_key FROM deliveries ORDER BY seq")?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        };
    let before = queue(&behind)?;
    assert_eq!(
        before,
        [
            ("digest".to_owned(), "pending".to_owned(), None),
            (
                "immediate".to_owned(),
                "retrying".to_owned(),
                Some("batch_frozen_immediate".to_owned())
            ),
            ("immediate".to_owned(), "pending".to_owned(), None),
        ]
    );
    refused_43_to_42(
        &behind,
        "wait_for_the_frozen_batches_behind_older_pending_rows",
    )?;
    assert_eq!(version(&behind)?, 43);
    assert!(has_lane(&behind)?);
    assert_eq!(queue(&behind)?, before);

    // The two updates are events: the cursor the upgrade keeps is this one.
    let head = {
        let store = SqliteStore::open(&path)?;
        let head = store.head().await?;
        store.close().await?;
        fixture_at_v43(&path)?;
        head
    };

    // A frozen immediate batch that is retrying with
    // an open interval (one a degrade of the digest lane left open) keeps its
    // key and payload, and the step closes its interval, since schema 42
    // would charge the whole wait to its retry budget.
    let frozen_row = |path: &std::path::Path| -> Result<
        (String, String, String, i64, Option<i64>),
        rusqlite::Error,
    > {
        Connection::open(path)?.query_row(
            "SELECT state,batch_key,batch_data,failing_ms,interval_at FROM deliveries WHERE message_id=?",
            [&role],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
    };
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET state='retrying',batch_key='batch_frozen_immediate',batch_data='{\"payload\":{\"messages\":[]}}',attempt=1,failing_ms=7,interval_at=37 WHERE message_id=?",
        [&role],
    )?;
    let open = frozen_row(&path)?;
    assert_eq!(open.4, Some(37));

    // The documented 43 → 42 step removes lanes and keeps the 0042 migration.
    run_in_sqlite3_shell(&path, &runbook_43_to_42()?)?;
    let closed = (open.0, open.1, open.2, open.3, None);
    assert_eq!(
        frozen_row(&path)?,
        closed,
        "the step closes the interval and keeps the batch"
    );
    assert_eq!(version(&path)?, 42);
    assert!(!has_lane(&path)?);
    assert_eq!(index_count(&path, "items_waiting_since")?, 1, "0041 stays");
    assert_eq!(index_count(&path, "deliveries_live_head")?, 1);
    assert_eq!(index_count(&path, "deliveries_live_head_lane")?, 0);
    let released = || -> Result<i64, rusqlite::Error> {
        Connection::open(&path)?.query_row(
            "SELECT next_at FROM deliveries WHERE message_id=?",
            [sent[1].to_string()],
            |row| row.get(0),
        )
    };
    assert_eq!(released()?, 0, "digest_row_due=false");
    refused_43_to_42(
        &path,
        "this step needs user_version 43: run the steps above it first",
    )?;
    assert_eq!(version(&path)?, 42);
    assert!(!has_lane(&path)?);
    assert_eq!(index_count(&path, "deliveries_live_head")?, 1);
    assert!(frozen_row(&path)? == closed, "frozen_row_unchanged=false");
    assert_eq!(released()?, 0, "digest_row_unchanged=false");
    Connection::open(&path)?.execute(
        "UPDATE deliveries SET state='pending',batch_key=NULL,batch_data=NULL,attempt=0,failing_ms=0 WHERE message_id=?",
        [&role],
    )?;

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    upgraded.check_cursor(&head).await?;
    let batch = upgraded
        .claim_delivery(Timestamp(40), &board_store::ChannelExclusion::new())
        .await?
        .ok_or("no batch after the upgrade")?;
    assert_eq!(batch.payload.message_ids, sent);
    // An immediate batch names no lane, as before lanes.
    assert_eq!(batch.payload.lane, None);
    upgraded.close().await?;
    assert_eq!(version(&path)?, SCHEMA_VERSION);
    assert!(dir.path().join("v42-delivery-lanes.db.pre-43.bak").exists());
    assert!(has_lane(&path)?);
    assert_eq!(index_count(&path, "deliveries_live_head")?, 0);
    assert_eq!(index_count(&path, "deliveries_live_head_lane")?, 1);
    let lanes: Vec<String> = {
        let connection = Connection::open(&path)?;
        let mut statement = connection.prepare("SELECT DISTINCT lane FROM deliveries")?;
        statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?
    };
    assert_eq!(lanes, ["immediate"]);

    // A database at version 42 that already has the
    // `lane` column (a partial manual change) but not the lane index gets
    // the index on open, which every claim needs by name, and loses the old
    // head index.
    board_order_predecessor(&path)?;
    {
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "DROP INDEX deliveries_live_head_lane;
             CREATE INDEX deliveries_live_head ON deliveries(channel_id,seq) WHERE state IN ('pending','retrying','in_flight');",
        )?;
        connection.pragma_update(None, "user_version", 42)?;
    }
    SqliteStore::open(&path)?.close().await?;
    assert_eq!(version(&path)?, SCHEMA_VERSION);
    assert!(has_lane(&path)?);
    assert_eq!(index_count(&path, "deliveries_live_head")?, 0);
    assert_eq!(index_count(&path, "deliveries_live_head_lane")?, 1);
    Ok(())
}

/// A `digest_secs` change moves only the pending,
/// unbatched digest rows whose due time is earlier, in one statement per
/// channel inside the agent update's transaction. Of 300 rows, 5 can move:
/// they move to the next digest time; the overdue rows, the rows already due
/// before it, an immediate row and a frozen digest row keep their `next_at`.
/// A refused update moves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn digest_prefs_change_moves_only_movable_rows() -> TestResult {
    const ROWS: usize = 300;
    const NOW: i64 = 1_000_000_000;
    const FAR: i64 = NOW + 2 * 86_400_000;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("digest-lower.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let agent = actor.id().ok_or("the test actor is an agent")?;
    let ctx = |actor: board_core::ActorRef, now: i64| WriteCtx {
        actor,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store
        .update_agent(
            &ctx(board_core::ActorRef::LocalAdmin, 10),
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
    for n in 0..ROWS {
        store
            .send_message(
                &ctx(actor.clone(), 20 + i64::try_from(n)?),
                board_store::SendMessage {
                    recipients: vec![agent],
                    subject: None,
                    body: board_core::MessageBody::parse("digest backlog")?,
                    reference: None,
                    urgent: false,
                },
            )
            .await?;
    }
    // Rows in `seq` order: 290 overdue digest rows, 5 movable ones, one
    // immediate row and one frozen digest row due as late, and 3 digest rows
    // due before the next digest time.
    let movable = 290..295;
    {
        let connection = Connection::open(&path)?;
        let seqs: Vec<i64> = connection
            .prepare("SELECT seq FROM deliveries ORDER BY seq")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        assert_eq!(seqs.len(), ROWS);
        for (n, seq) in seqs.iter().enumerate() {
            let (lane, next_at, state, key) = match n {
                0..290 => ("digest", NOW - 1_000, "pending", None),
                290..295 => ("digest", FAR, "pending", None),
                295 => ("immediate", FAR, "pending", None),
                296 => ("digest", FAR, "retrying", Some("batch_frozen")),
                _ => ("digest", NOW + 1, "pending", None),
            };
            connection.execute(
                "UPDATE deliveries SET lane=?,next_at=?,state=?,batch_key=? WHERE seq=?",
                params![lane, next_at, state, key, seq],
            )?;
        }
    }
    let next_at = || -> Result<Vec<i64>, rusqlite::Error> {
        Connection::open(&path)?
            .prepare("SELECT next_at FROM deliveries ORDER BY seq")?
            .query_map([], |row| row.get(0))?
            .collect()
    };
    let before = next_at()?;
    let patch = |digest_secs| board_core::AgentPatch {
        delivery_prefs: Some(board_core::DeliveryPrefsPatch {
            digest_secs: Some(digest_secs),
            ..board_core::DeliveryPrefsPatch::default()
        }),
        ..board_core::AgentPatch::default()
    };
    assert!(matches!(
        store
            .update_agent(&ctx(actor.clone(), NOW), agent, patch(59))
            .await,
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(next_at()?, before, "a refused update moves nothing");
    let prefs = store
        .update_agent(&ctx(actor.clone(), NOW), agent, patch(600))
        .await?
        .value
        .delivery_prefs;
    let due = prefs.next_digest_at(agent, Timestamp(NOW)).0;
    assert!(NOW + 1 < due && due < FAR);
    let after = next_at()?;
    for (n, (old, new)) in before.iter().zip(&after).enumerate() {
        let expected = if movable.contains(&n) { due } else { *old };
        assert_eq!(*new, expected, "row {n}");
    }
    store.close().await?;
    Ok(())
}

/// Runs a runbook script the way the `sqlite3` shell runs it: statement by
/// statement, and after a failed statement it goes on with the next one
/// unless `.bail on` came first. With bail on it stops and closes the
/// connection, which rolls back an open transaction.
// shortcut: a statement ends at a line that ends in `;`, as in every runbook
// step; use a real SQL splitter if a step puts `;` inside a string.
fn run_in_sqlite3_shell(
    path: &std::path::Path,
    script: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let connection = Connection::open(path)?;
    let mut bail = false;
    let mut first_error = None;
    let mut statement = String::new();
    for line in script.lines() {
        let trimmed = line.trim();
        if trimmed == ".bail on" {
            bail = true;
            continue;
        }
        if statement.is_empty() && (trimmed.is_empty() || trimmed.starts_with("--")) {
            continue;
        }
        statement.push_str(line);
        statement.push('\n');
        if !trimmed.ends_with(';') {
            continue;
        }
        if let Err(error) = connection.execute_batch(&statement) {
            if bail {
                return Err(error.into());
            }
            first_error.get_or_insert(error);
        }
        statement.clear();
    }
    first_error.map_or(Ok(()), |error| Err(error.into()))
}

/// One SQL step of the ARCHITECTURE runbook, from its first line to the end
/// of its code block, read from the file so a test runs what an operator runs.
fn runbook_step(first_line: &str) -> Result<String, Box<dyn std::error::Error>> {
    let doc = std::fs::read_to_string(format!(
        "{}/../../docs/ARCHITECTURE.md",
        env!("CARGO_MANIFEST_DIR")
    ))?;
    let lines: Vec<&str> = doc.lines().collect();
    let at = lines
        .iter()
        .position(|line| *line == first_line)
        .ok_or_else(|| format!("the runbook has no step {first_line:?}"))?;
    let open = lines[..at]
        .iter()
        .rposition(|line| line.trim_start().starts_with("```"))
        .filter(|open| lines[*open].trim() == "```sql")
        .ok_or_else(|| format!("the step {first_line:?} is not in a sql code block"))?;
    let mut sql = String::new();
    for line in &lines[open + 1..] {
        if line.trim() == "```" {
            break;
        }
        sql.push_str(line.strip_prefix("  ").unwrap_or(line));
        sql.push('\n');
    }
    Ok(sql)
}

/// The 38 → 37 step.
fn runbook_38_to_37() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 38 → 37, only before any LVP-08 data exists.")
}

/// The 39 → 38 step, which runs before 38 → 37.
fn runbook_39_to_38() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 39 → 38: remove the due date column and its indexes.")
}

/// The 40 → 39 step, which runs before 39 → 38.
fn runbook_40_to_39() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 40 → 39: put back the 0037 count index.")
}

fn runbook_48_to_47() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 48 → 47: drop the event actor index.")
}

fn runbook_49_to_48() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 49 → 48: drop the event board index.")
}

fn runbook_50_to_49() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 50 → 49: remove the board appearance format marker.")
}

fn runbook_51_to_50() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 51 → 50: remove the project milestones table, column, indexes and triggers.")
}

fn board_order_step() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 54 → 53: remove personal board order.")
}

fn board_order_predecessor(path: &std::path::Path) -> TestResult {
    run_in_sqlite3_shell(path, &board_order_step()?)
}

#[tokio::test(flavor = "multi_thread")]
async fn board_order_upgrade_and_downgrade_keep_workspace() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board-order.db");
    let before = SqliteStore::open(&path)?;
    let actor = test_actor(&before).await?;
    let head = before.head().await?;
    before.close().await?;
    board_order_predecessor(&path)?;
    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(
        upgraded.get_board_order(&actor).await?,
        board_core::board::BoardOrder::default()
    );
    assert!(dir.path().join("board-order.db.pre-54.bak").exists());
    upgraded.close().await?;
    Connection::open(&path)?.pragma_update(None, "user_version", 55)?;
    refused_44_to_43(
        &path,
        &board_order_step()?,
        "this step needs user_version 54",
        55,
    )?;
    let conn = Connection::open(&path)?;
    assert_eq!(
        conn.query_row("SELECT count(*) FROM agent_board_order", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

fn step_down_52_to_51(path: &std::path::Path) -> TestResult {
    board_order_predecessor(path)?;
    Connection::open(path)?.pragma_update(None, "user_version", 52)?;
    run_in_sqlite3_shell(
        path,
        &runbook_step("  -- 52 → 51: remove the project appearance format marker.")?,
    )
}

fn step_down_51_to_50(path: &std::path::Path) -> TestResult {
    step_down_52_to_51(path)?;
    run_in_sqlite3_shell(path, &runbook_51_to_50()?)
}

fn downgrade_to_event_actor(path: &std::path::Path) -> TestResult {
    step_down_51_to_50(path)?;
    run_in_sqlite3_shell(path, &runbook_50_to_49()?)?;
    run_in_sqlite3_shell(path, &runbook_49_to_48()?)
}

/// Builds a real schema-50 SQLite database by running migrations 0002 through
/// 0050 from scratch (never stepping a newer database down).
fn create_real_v50_db(path: &std::path::Path, store_id: board_core::StoreId) -> TestResult {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", false)?;
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(include_str!("../../migrations/0002_agents.sql"))?;
    tx.execute_batch(
        "DROP TABLE task_labels; DROP TABLE task_links; DROP TABLE comments; \
         DROP TABLE tasks; DROP TABLE statuses; DROP TABLE projects; \
         DROP TABLE events; DROP TABLE idempotency;",
    )?;
    tx.execute_batch(include_str!("../../migrations/0003_boards_items.sql"))?;
    tx.execute(
        "INSERT INTO meta(key,value) VALUES('store_id',?1)",
        [store_id.to_string()],
    )?;
    let mut steps = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))? {
        let p = entry?.path();
        let Some(name) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((num, _)) = name.split_once('_') else {
            continue;
        };
        let num: u32 = num.parse()?;
        if (4..=50).contains(&num) {
            steps.insert(num, p);
        }
    }
    assert!(steps.keys().copied().eq(4..=50));
    for (_, p) in steps {
        tx.execute_batch(&std::fs::read_to_string(p)?)?;
    }
    tx.execute("DELETE FROM meta WHERE key = 'vacuum_pending'", [])?;
    tx.pragma_update(None, "user_version", 50_u32)?;
    tx.commit()?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(())
}

/// Reads every row of `table` for the given `cols`, ordered deterministically.
fn snapshot_sqlite_table(
    conn: &Connection,
    table: &str,
    cols: &[String],
) -> TestResult<Vec<Vec<rusqlite::types::Value>>> {
    let list = cols
        .iter()
        .map(|c| format!("\"{c}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn.prepare(&format!("SELECT {list} FROM \"{table}\" ORDER BY {list}"))?;
    let width = cols.len();
    let rows = stmt
        .query_map([], |row| {
            (0..width)
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<rusqlite::Result<Vec<_>>>()
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[tokio::test(flavor = "multi_thread")]
async fn project_milestones_v50_upgrade_and_downgrade_guards() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("milestones-upgrade.db");
    let store_id = board_core::StoreId::new();
    create_real_v50_db(&path, store_id)?;

    let agent_id = board_core::AgentId::new();
    let board_id = board_core::BoardId::new();
    let p_status = board_core::StatusId::new();
    let t_status = board_core::StatusId::new();
    let p1_proj = board_core::ProjectId::new();
    let p2_proj = board_core::ProjectId::new();
    let p1_id = board_core::ItemId::Project(p1_proj);
    let p2_id = board_core::ItemId::Project(p2_proj);
    let t1_id = board_core::ItemId::Task(board_core::TaskId::new());
    let t2_id = board_core::ItemId::Task(board_core::TaskId::new());
    let comment_id = board_core::CommentId::new();
    let author = AgentRef {
        id: agent_id,
        name: AgentName::parse("tester")?,
        presence: None,
    };
    let make_card = |id: board_core::ItemId,
                     kind: ItemKind,
                     status_id: board_core::StatusId,
                     number: u64,
                     title: &str,
                     project_id: Option<board_core::ProjectId>,
                     comment_count: u64,
                     with_field: bool|
     -> TestResult<String> {
        let mut fields = serde_json::Map::new();
        if with_field {
            fields.insert("milestone".into(), serde_json::json!("MVP"));
        }
        Ok(serde_json::json!({
            "id": id,
            "board_id": board_id,
            "kind": kind,
            "number": number,
            "title": title,
            "status_id": status_id,
            "rank": "a0",
            "fields": fields,
            "project_id": project_id,
            "version": 1,
            "comment_count": comment_count,
            "created_by": author,
            "created_at": 10,
            "updated_at": 10,
            "status_changed_at": 10,
        })
        .to_string())
    };
    let p1_json = make_card(
        p1_id,
        ItemKind::Project,
        p_status,
        1,
        "Alpha",
        None,
        0,
        false,
    )?;
    let p2_json = make_card(
        p2_id,
        ItemKind::Project,
        p_status,
        2,
        "Beta",
        None,
        0,
        false,
    )?;
    let t1_json = make_card(
        t1_id,
        ItemKind::Task,
        t_status,
        3,
        "Alpha task",
        Some(p1_proj),
        1,
        true,
    )?;
    let t2_json = make_card(t2_id, ItemKind::Task, t_status, 4, "Loose", None, 0, false)?;
    let comment_json = serde_json::json!({
        "id": comment_id,
        "item_id": t1_id,
        "author": author,
        "body": "pre-upgrade note",
        "kind": "comment",
        "created_at": 11,
    })
    .to_string();

    let seeded_tables = [
        "meta",
        "agents",
        "boards",
        "board_aliases",
        "board_members",
        "statuses",
        "items",
        "item_fields",
        "comments",
    ];
    let (v50_tables, v50_cols, before_rows) = {
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.execute(
            "INSERT INTO agents(id,name,token_sha256,kind,state,created_at,data) \
             VALUES(?1,'tester',zeroblob(32),'agent','active',1,'{}')",
            [agent_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO boards(id,slug,name,description,instructions,instructions_version,\
             version,created_by,created_at,updated_at,next_number,data) \
             VALUES(?1,'milestones','Milestones','','',0,1,?2,2,2,5,'{}')",
            params![board_id.to_string(), agent_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO board_aliases(slug,board_id) VALUES('old-milestones',?1)",
            [board_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO board_members(board_id,agent_id,joined_at,role) VALUES(?1,?2,2,'admin')",
            params![board_id.to_string(), agent_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO statuses(id,board_id,kind,name,category,position,data) \
             VALUES(?1,?3,'project','Active','active',0,'{}'),\
                   (?2,?3,'task','Todo','queued',0,'{}')",
            params![
                p_status.to_string(),
                t_status.to_string(),
                board_id.to_string()
            ],
        )?;
        for (id, kind, st, num, title, proj, cc, json) in [
            (
                p1_id,
                "project",
                p_status,
                1_i64,
                "Alpha",
                None::<String>,
                0_i64,
                &p1_json,
            ),
            (p2_id, "project", p_status, 2, "Beta", None, 0, &p2_json),
            (
                t1_id,
                "task",
                t_status,
                3,
                "Alpha task",
                Some(p1_id.to_string()),
                1,
                &t1_json,
            ),
            (t2_id, "task", t_status, 4, "Loose", None, 0, &t2_json),
        ] {
            conn.execute(
                "INSERT INTO items(id,board_id,kind,status_id,number,title,description,priority,\
                 rank,project_id,version,comment_count,created_by,created_by_name,created_at,\
                 updated_at,status_changed_at,card,data) \
                 VALUES(?1,?2,?3,?4,?5,?6,'',0,'a0',?7,1,?8,?9,'tester',10,10,10,?10,?10)",
                params![
                    id.to_string(),
                    board_id.to_string(),
                    kind,
                    st.to_string(),
                    num,
                    title,
                    proj,
                    cc,
                    agent_id.to_string(),
                    json,
                ],
            )?;
        }
        conn.execute(
            "INSERT INTO item_fields(item,key,value) VALUES(?1,'milestone','MVP')",
            [t1_id.to_string()],
        )?;
        conn.execute(
            "INSERT INTO comments(id,item_id,created_at,author,author_name,data) \
             VALUES(?1,?2,11,?3,'tester',?4)",
            params![
                comment_id.to_string(),
                t1_id.to_string(),
                agent_id.to_string(),
                comment_json,
            ],
        )?;
        conn.execute(
            "INSERT INTO events(tag,at,actor_name,kind,data) VALUES
             (7,11,'tester','settings_changed','{\"key\":\"fixture\",\"value\":true}')",
            [],
        )?;
        let all_tables: Vec<String> = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(
            !all_tables.iter().any(|t| t == "project_milestones"),
            "real v50 database must not have project_milestones"
        );
        let mut cols_map = std::collections::BTreeMap::new();
        let mut snap = std::collections::BTreeMap::new();
        for table in &all_tables {
            let cols: Vec<String> = conn
                .prepare(&format!("PRAGMA table_info(\"{table}\")"))?
                .query_map([], |row| row.get(1))?
                .collect::<rusqlite::Result<_>>()?;
            assert!(
                !(table == "items" && cols.iter().any(|c| c == "milestone_id")),
                "real v50 items table must not have milestone_id"
            );
            let rows = snapshot_sqlite_table(&conn, table, &cols)?;
            if seeded_tables.contains(&table.as_str()) {
                assert!(!rows.is_empty(), "{table} must be populated before upgrade");
            }
            snap.insert(table.clone(), rows);
            cols_map.insert(table.clone(), cols);
        }
        (all_tables, cols_map, snap)
    };

    let step = runbook_51_to_50()?;
    let pre_count = board_store_sqlite::token_pass::count(&path, &std::fs::metadata(&path)?)?;
    assert_eq!(pre_count.schema_version, 50);
    refused_44_to_43(&path, &step, "this step needs user_version 51", 50)?;

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    let head = upgraded.head().await?;
    assert_eq!(head.seq.0, 1);
    let loaded = upgraded.get_item(t1_id).await?.value.card;
    assert!(loaded.milestone.is_none());
    assert_eq!(
        loaded
            .fields
            .get(&board_core::FieldKey::parse("milestone")?)
            .map(board_core::FieldValue::as_str),
        Some("MVP")
    );
    assert_eq!(upgraded.get_item(t2_id).await?.value.card.id, t2_id);
    let comments = upgraded.list_comments(t1_id, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].id, comment_id);
    upgraded.close().await?;
    assert!(dir.path().join("milestones-upgrade.db.pre-51.bak").exists());

    let post_copy = dir.path().join("milestones-post.db");
    Connection::open(&path)?.execute("VACUUM INTO ?", [post_copy.to_str().ok_or("copy path")?])?;
    let post_count =
        board_store_sqlite::token_pass::count(&post_copy, &std::fs::metadata(&post_copy)?)?;
    assert_eq!(post_count.schema_version, SCHEMA_VERSION);
    step_down_52_to_51(&path)?;
    step_down_52_to_51(&post_copy)?;

    let version = |file: &std::path::Path| {
        Connection::open(file)?.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
    };
    let conn = Connection::open(&post_copy)?;
    conn.execute(
        "UPDATE items SET card=json_set(card,'$.icon',NULL) WHERE id=?1",
        [p1_id.to_string()],
    )?;
    let refused = SqliteStore::open(&post_copy);
    let guard = "expected item JSON without icon or color";
    assert!(refused.is_err_and(|error| error.to_string().contains(guard)));
    assert_eq!(version(&post_copy)?, 51);
    drop(conn);
    let direct = SqliteStore::open(&path)?;
    assert_eq!(direct.head().await?, head);
    direct.close().await?;
    assert_eq!(version(&path)?, SCHEMA_VERSION);
    let backup = dir.path().join("milestones-upgrade.db.pre-52.bak");
    assert_eq!(version(&backup)?, 51);
    step_down_52_to_51(&path)?;

    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    for table in &v50_tables {
        let after = snapshot_sqlite_table(&conn, table, &v50_cols[table])?;
        assert_eq!(after, before_rows[table], "{table} rows changed on upgrade");
    }
    let milestone_rows: i64 =
        conn.query_row("SELECT count(*) FROM project_milestones", [], |row| {
            row.get(0)
        })?;
    assert_eq!(milestone_rows, 0);
    let non_null_milestones: i64 = conn.query_row(
        "SELECT count(*) FROM items WHERE milestone_id IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(non_null_milestones, 0);

    let m1 = board_core::MilestoneId::new().to_string();
    let m2 = board_core::MilestoneId::new().to_string();
    assert!(
        conn.execute(
            "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,'Bad','bad',0)",
            params![&m1, t1_id.to_string()],
        )
        .is_err()
    );
    conn.execute(
        "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,'MVP','mvp',0)",
        params![&m1, p1_id.to_string()],
    )?;
    // Guard: a project that owns milestones cannot change kind away from 'project'.
    assert!(
        conn.execute(
            "UPDATE items SET kind = 'task' WHERE id = ?1",
            [p1_id.to_string()],
        )
        .is_err()
    );
    // Refuses downgrade when any milestone row exists.
    refused_44_to_43(&path, &step, "project milestone data must be absent", 51)?;
    conn.execute(
        "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,'MVP','mvp',0)",
        params![&m2, p2_id.to_string()],
    )?;
    assert!(
        conn.execute(
            "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,'mvp','mvp',1)",
            params![board_core::MilestoneId::new().to_string(), p1_id.to_string()],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,'Two','two',0)",
            params![board_core::MilestoneId::new().to_string(), p1_id.to_string()],
        )
        .is_err()
    );
    let m3 = board_core::MilestoneId::new().to_string();
    conn.execute(
        "INSERT INTO project_milestones(id,project_id,name,name_fold,position) VALUES(?1,?2,'Phase 2','phase 2',1)",
        params![&m3, p1_id.to_string()],
    )?;
    let reparent_err = conn
        .execute(
            "UPDATE project_milestones SET project_id=?1 WHERE id=?2",
            params![p2_id.to_string(), &m3],
        )
        .err()
        .ok_or("reparenting a milestone must fail")?;
    assert!(
        reparent_err
            .to_string()
            .contains("milestone_project_immutable"),
        "expected milestone_project_immutable, got {reparent_err}"
    );
    conn.execute("DELETE FROM project_milestones WHERE id=?1", params![&m3])?;
    assert!(
        conn.execute(
            "UPDATE items SET milestone_id=?1 WHERE id=?2",
            params![&m1, p1_id.to_string()],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE items SET milestone_id=?1 WHERE id=?2",
            params![&m1, t2_id.to_string()],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE items SET milestone_id=?1 WHERE id=?2",
            params![&m2, t1_id.to_string()],
        )
        .is_err()
    );
    conn.execute(
        "UPDATE items SET milestone_id=?1 WHERE id=?2",
        params![&m1, t1_id.to_string()],
    )?;
    // Refuses downgrade when a task carries a milestone.
    refused_44_to_43(&path, &step, "project milestone data must be absent", 51)?;
    assert!(
        conn.execute("DELETE FROM project_milestones WHERE id=?1", [&m1])
            .is_err()
    );
    // Refuses downgrade when a task has milestone_id even if project_milestones is empty.
    conn.execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM project_milestones;")?;
    refused_44_to_43(&path, &step, "project milestone data must be absent", 51)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    conn.execute(
        "UPDATE items SET milestone_id=NULL WHERE id=?1",
        [t1_id.to_string()],
    )?;
    drop(conn);
    run_in_sqlite3_shell(&path, &step)?;
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), store_id);
    reopened.close().await?;
    Connection::open(&path)?.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
    assert!(matches!(
        SqliteStore::open(&path),
        Err(StoreError::Unavailable(_))
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn board_appearance_upgrade_and_downgrade_guards() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("appearance.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let write = WriteCtx {
        actor,
        now: Timestamp(42),
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("appearance-create")?,
            method: "create_board".into(),
            fingerprint: board_core::Fingerprint::from_bytes([5; 32]),
        }),
        surface: None,
        client_session: None,
    };
    let created = store
        .create_board(&write, board_input("appearance")?)
        .await?;
    let store_id = store.store_id();
    store.close().await?;

    step_down_51_to_50(&path)?;
    let step = runbook_50_to_49()?;
    run_in_sqlite3_shell(&path, &step)?;
    refused_44_to_43(&path, &step, "this step needs user_version 50", 49)?;
    let reopened = SqliteStore::open(&path)?;
    assert_eq!(reopened.store_id(), store_id);
    assert_eq!(reopened.head().await?, created.cursor);
    assert_eq!(
        reopened.get_board(created.value.board.id).await?.value,
        created.value
    );
    assert_eq!(
        reopened
            .list_members(created.value.board.id, PageRequest::first())
            .await?
            .items
            .len(),
        1
    );
    reopened.close().await?;
    step_down_51_to_50(&path)?;

    for (table, column, path_in_json, value, row) in [
        ("boards", "data", "$.icon", r#""folder""#, "1=1"),
        (
            "events",
            "data",
            "$.changes",
            r#"[{"field":"icon","from":"folder","to":null}]"#,
            "kind='board_created'",
        ),
        (
            "idempotency",
            "result",
            "$.board.color",
            r##""#112233""##,
            "1=1",
        ),
    ] {
        let conn = Connection::open(&path)?;
        conn.execute(
            &format!("UPDATE {table} SET {column}=json_set({column},?1,json(?2)) WHERE {row}"),
            [path_in_json, value],
        )?;
        refused_44_to_43(&path, &step, "board appearance data must be absent", 50)?;
        conn.execute(
            &format!("UPDATE {table} SET {column}=json_remove({column},?1) WHERE {row}"),
            [path_in_json],
        )?;
    }
    let conn = Connection::open(&path)?;
    let item_result = r#"{"item":{"fields":{"id":"brd_fixture","icon":"folder","color":"blue"}}}"#;
    conn.execute(
        "INSERT INTO idempotency (agent,key,method,fingerprint,result,cursor,created_at)
         SELECT agent,'item-key','create_item',fingerprint,?1,cursor,created_at
         FROM idempotency WHERE method='create_board'",
        [item_result],
    )?;
    run_in_sqlite3_shell(&path, &step)?;
    let preserved: String = conn.query_row(
        "SELECT result FROM idempotency WHERE key='item-key'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(preserved, item_result);
    conn.execute(
        "UPDATE boards SET data=json_set(data,'$.icon','folder')",
        [],
    )?;
    assert!(SqliteStore::open(&path).is_err());
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |r| r.get::<_, u32>(0))?,
        49
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn project_appearance_downgrade_guards() -> TestResult {
    use board_store::conformance::{clear_fixture_project_appearance, fixture_project_appearance};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("appearance.db");
    let store = SqliteStore::open(&path)?;
    let (ctx, styled) = fixture_project_appearance(&store).await?;
    let step = runbook_step("  -- 52 → 51: remove the project appearance format marker.")?;
    let refuse = |p: &std::path::Path| {
        let connection = Connection::open(p)?;
        connection.pragma_update(None, "user_version", 52)?;
        let result = refused_44_to_43(p, &step, "project appearance data must be absent", 52);
        connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        result
    };
    refuse(&path)?;
    clear_fixture_project_appearance(&store, &ctx, styled).await?;
    refuse(&path)?;
    store
        .delete_item(&ctx, styled, false, false, Precondition::default())
        .await?;
    store.close().await?;

    let card = r#"{"id":"prj_fixture","kind":"project","icon":"folder"}"#;
    let event = |data: &str| {
        format!(
            "INSERT INTO events(tag,at,actor_name,kind,data) VALUES(7,11,'tester','item_updated','{data}')"
        )
    };
    let replay = |data: &str| format!("UPDATE idempotency SET result='{data}'");
    let created = |data| event(data).replace("'item_updated'", "'item_created'");
    let color = r##"{"id":"prj_fixture","kind":"project","color":"#112233"}"##;
    #[rustfmt::skip]
    let cases = [
        ("current item", "UPDATE items SET card=json_set(card,'$.icon','folder')".into()),
        ("card color", format!("UPDATE items SET card='{color}'")),
        ("data icon", format!("UPDATE items SET data='{card}'")),
        ("data color", format!("UPDATE items SET data='{color}'")),
        ("event card", event(&format!(r#"{{"item":{card}}}"#))),
        ("event color", event(&format!(r#"{{"item":{color}}}"#))),
        ("created change", created(r#"{"changes":[{"field":"icon","from":"folder"}]}"#)),
        ("set change", event(r#"{"changes":[{"field":"icon","to":"folder"}]}"#)),
        ("cleared change", event(r#"{"changes":[{"field":"icon","from":"folder","to":null}]}"#)),
        ("null change", event(r#"{"changes":[{"field":"color","from":null}]}"#)),
        ("null change target", event(r#"{"changes":[{"field":"color","to":null}]}"#)),
        ("plain replay", replay(card)),
        ("wrapped plain replay", replay(&format!(r#"{{"item":{card}}}"#))),
        ("direct hosted replay", replay(&format!(r#"{{"hosted_scope":{{}},"payload":{card}}}"#))),
        ("hosted replay", replay(&format!(r#"{{"hosted_scope":{{}},"payload":{{"item":{card}}}}}"#))),
    ];
    for (name, sql) in cases {
        let case = dir.path().join(format!("{name}.db"));
        Connection::open(&path)?
            .execute("VACUUM INTO ?", [case.to_str().ok_or("fixture path")?])?;
        Connection::open(&case)?.execute_batch(&sql)?;
        refuse(&case).map_err(|error| format!("{name}: {error}"))?;
    }
    step_down_52_to_51(&path)?;
    let version: u32 =
        Connection::open(&path)?.pragma_query_value(None, "user_version", |row| row.get(0))?;
    assert_eq!(version, 51);
    refused_44_to_43(&path, &step, "this step needs user_version 52", 51)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_assignment_upgrade_and_downgrade_preserve_liveness() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy-owner.db");
    let store = SqliteStore::open(&path)?;
    let store_id = store.store_id();
    let (ctx, item) = board_store::conformance::fixture_project_appearance(&store).await?;
    let owner = ctx.actor.id().ok_or("fixture actor")?;
    let legacy = store
        .set_owner(
            &ctx,
            item,
            SetOwner {
                owner: Some(owner),
                ..SetOwner::default()
            },
            Precondition::default(),
        )
        .await?
        .value;
    store.close().await?;
    board_order_predecessor(&path)?;
    let step = runbook_step("  -- 53 → 52: restore the single owner activity clock.")?;
    run_in_sqlite3_shell(&path, &step)?;
    let store = SqliteStore::open(&path)?;
    assert_eq!(store.store_id(), store_id);
    let card = store.get_item(item).await?.value.card;
    assert_eq!(card.owner_assigned_at, None);
    assert_eq!(card.owner_active_at, legacy.owner_liveness_at());
    assert_eq!(card.owner_liveness_at(), Some(ctx.now));
    assert!(dir.path().join("legacy-owner.db.pre-53.bak").exists());

    let assigned_at = Timestamp(ctx.now.0 + 1);
    let creator = WriteCtx {
        now: assigned_at,
        ..ctx.clone()
    };
    let mut task = task_input(card.board_id, "Delegated task")?;
    task.owner = test_actor(&store).await?.id();
    let assigned = store.create_item(&creator, task, None).await?.value.item;
    assert_eq!(assigned.owner_assigned_at, Some(assigned_at));
    assert_eq!(assigned.owner_active_at, None);
    store.close().await?;

    let constraint = "this step needs user_version 53";
    refused_44_to_43(&path, &step, constraint, 54)?;
    board_order_predecessor(&path)?;
    run_in_sqlite3_shell(&path, &step)?;
    refused_44_to_43(&path, &step, constraint, 52)?;

    let connection = Connection::open(&path)?;
    let has_assignment_column: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('items') WHERE name='owner_assigned_at')",
        [],
        |row| row.get(0),
    )?;
    assert!(!has_assignment_column);
    for (id, at) in [(item, ctx.now), (assigned.id, assigned_at)] {
        let (indexed, card, detail): (i64, String, String) = connection.query_row(
            "SELECT owner_active_at, card, data FROM items WHERE id=?",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(indexed, at.0);
        for json in [card, detail] {
            let json: serde_json::Value = serde_json::from_str(&json)?;
            assert_eq!(json["owner_active_at"], at.0);
            assert!(json.get("owner_assigned_at").is_none());
        }
    }
    Ok(())
}

/// The board rows of the index, for each event with a scope.
fn scope_rows(path: &std::path::Path) -> TestResult<std::collections::BTreeMap<i64, Vec<String>>> {
    let connection = Connection::open(path)?;
    let mut statement =
        connection.prepare("SELECT seq,board_id FROM event_scope_boards ORDER BY seq,board_id")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut found = std::collections::BTreeMap::<i64, Vec<String>>::new();
    for row in rows {
        let (seq, board) = row?;
        found.entry(seq).or_default().push(board);
    }
    Ok(found)
}

/// Rows that `Event::board_scope` names. An empty scope has none.
fn expected_scope_rows(
    events: &[Arc<board_core::Event>],
) -> TestResult<std::collections::BTreeMap<i64, Vec<String>>> {
    let mut expected = std::collections::BTreeMap::new();
    for event in events {
        let mut boards: Vec<String> = event
            .board_scope()
            .iter()
            .map(ToString::to_string)
            .collect();
        boards.sort();
        boards.dedup();
        if !boards.is_empty() {
            expected.insert(i64::try_from(event.seq.0)?, boards);
        }
    }
    Ok(expected)
}

#[tokio::test(flavor = "multi_thread")]
async fn event_scope_index_matches_each_event_and_upgrade_rebuilds_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("scope.db");
    let store = Arc::new(SqliteStore::open(&path)?);
    let events = board_store::conformance::event_scope_scenario(store.clone()).await?;
    let store = Arc::try_unwrap(store).map_err(|_| "the scenario kept the store")?;
    store.close().await?;
    let expected = expected_scope_rows(&events)?;
    assert!(
        events.iter().any(|event| event.board_scope().is_empty()),
        "an event with an empty scope has no rows"
    );
    assert!(events.iter().any(|event| event.board_scope().len() > 2));
    assert_eq!(scope_rows(&path)?, expected);

    step_down_51_to_50(&path)?;
    run_in_sqlite3_shell(&path, &runbook_50_to_49()?)?;
    let step = runbook_49_to_48()?;
    run_in_sqlite3_shell(&path, &step)?;
    refused_44_to_43(&path, &step, "this step needs user_version 49", 48)?;
    let present = |path: &std::path::Path| -> TestResult<bool> {
        Ok(Connection::open(path)?.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='event_scope_boards')",
            [],
            |row| row.get(0),
        )?)
    };
    assert!(!present(&path)?);
    let upgraded = SqliteStore::open(&path)?;
    upgraded.close().await?;
    assert!(present(&path)?);
    assert_eq!(scope_rows(&path)?, expected);

    Connection::open(&path)?.pragma_update(None, "user_version", i64::from(SCHEMA_VERSION) + 1)?;
    let refused = SqliteStore::open(&path)
        .err()
        .ok_or("opened a newer schema")?;
    assert!(matches!(refused, StoreError::Unavailable(_)), "{refused:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn event_actor_index_upgrade_preserves_store_and_cursor() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("activity.db");
    let store = SqliteStore::open(&path)?;
    test_actor(&store).await?;
    let head = store.head().await?;
    store.close().await?;

    downgrade_to_event_actor(&path)?;
    let step = runbook_48_to_47()?;
    run_in_sqlite3_shell(&path, &step)?;
    refused_44_to_43(&path, &step, "this step needs user_version 48", 47)?;
    let index_keys = || -> TestResult<Option<String>> {
        Ok(Connection::open(&path)?.query_row(
            "SELECT group_concat(name) FROM (SELECT name FROM \
             pragma_index_info('events_actor') ORDER BY seqno)",
            [],
            |row| row.get(0),
        )?)
    };
    assert_eq!(index_keys()?, None);
    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), head.store_id);
    assert_eq!(upgraded.head().await?, head);
    assert_eq!(index_keys()?.as_deref(), Some("actor,seq"));
    upgraded.close().await?;
    Ok(())
}

fn downgrade_to_waits(path: &std::path::Path) -> TestResult {
    downgrade_to_event_actor(path)?;
    run_in_sqlite3_shell(path, &runbook_48_to_47()?)?;
    run_in_sqlite3_shell(path, &favorites_downgrade()?)
}

fn favorites_downgrade() -> TestResult<String> {
    runbook_step("  -- Remove the empty favorites table.")
}

#[tokio::test]
async fn favorites_upgrade_and_downgrade_guards() -> TestResult {
    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let path = dir.path().join("board.db");
    let board = scoped_fixture_board(&store, &admin, "favorites").await?;
    let agent = admin.actor.id().ok_or("agent")?;
    let task = store
        .create_item(&admin, task_input(board, "Task")?, None)
        .await?
        .value
        .item;
    let head = store.head().await?;
    let private = store.inbox_head(agent).await?;
    store.close().await?;
    let step = favorites_downgrade()?;
    downgrade_to_event_actor(&path)?;
    run_in_sqlite3_shell(&path, &runbook_48_to_47()?)?;
    let version = 47_i64;
    let conn = Connection::open(&path)?;
    conn.pragma_update(None, "user_version", version + 1)?;
    refused_44_to_43(&path, &step, "wrong favorites schema", version + 1)?;
    conn.pragma_update(None, "user_version", version)?;
    conn.execute(
        "INSERT INTO favorites(agent,item) VALUES(?,?)",
        params![agent.to_string(), task.id.to_string()],
    )?;
    refused_44_to_43(&path, &step, "favorites data remains", version)?;
    conn.execute("DELETE FROM favorites", [])?;
    drop(conn);
    run_in_sqlite3_shell(&path, &step)?;
    let predecessor = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let (number, _) = name.to_str()?.split_once('_')?;
            number.parse::<u32>().ok()
        })
        .filter(|number| i64::from(*number) < version)
        .max()
        .ok_or("missing predecessor")?;
    let count = board_store_sqlite::token_pass::count(&path, &std::fs::metadata(&path)?)?;
    assert_eq!(count.schema_version, predecessor);
    let store = SqliteStore::open(&path)?;
    assert_eq!(store.store_id(), head.store_id);
    assert_eq!(store.head().await?, head);
    assert_eq!(store.inbox_head(agent).await?, private);
    assert_eq!(store.get_item(task.id).await?.value.card, task);
    let mut keyed = admin;
    keyed.idempotency = Some(Idempotency {
        key: board_core::IdempotencyKey::parse("favorite-key")?,
        method: "favorite".into(),
        fingerprint: board_core::Fingerprint::from_bytes([5; 32]),
    });
    store
        .favorite(&keyed, board_core::ItemRef::Id(task.id))
        .await?;
    store.close().await?;
    downgrade_to_event_actor(&path)?;
    run_in_sqlite3_shell(&path, &runbook_48_to_47()?)?;
    let conn = Connection::open(&path)?;
    conn.execute("DELETE FROM favorites", [])?;
    conn.execute_batch(
        "CREATE TEMP TABLE saved_events AS SELECT * FROM inbox_events; DELETE FROM inbox_events;",
    )?;
    refused_44_to_43(&path, &step, "favorites data remains", version)?;
    conn.execute("DELETE FROM idempotency WHERE method='favorite'", [])?;
    conn.execute("INSERT INTO inbox_events SELECT * FROM saved_events", [])?;
    refused_44_to_43(&path, &step, "favorites data remains", version)?;
    Ok(())
}

#[tokio::test]
async fn favorite_changes_roll_back_and_deletes_notify_each_recipient_once() -> TestResult {
    use board_core::{InboxEventBody, ItemId, ItemRef};

    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let board = scoped_fixture_board(&store, &admin, "favorites").await?;
    let first = WriteCtx {
        actor: fixture_actor(&store, "first-reader", 23, 11).await?,
        ..admin.clone()
    };
    let second = WriteCtx {
        actor: fixture_actor(&store, "second-reader", 24, 11).await?,
        ..admin.clone()
    };
    let reader = first.actor.id().ok_or("reader")?;
    let other = second.actor.id().ok_or("other")?;
    let observer = admin.actor.id().ok_or("observer")?;
    let parent = store
        .create_item(&admin, task_input(board, "Parent")?, None)
        .await?
        .value
        .item;
    let ItemId::Task(parent_id) = parent.id else {
        return Err("expected task".into());
    };
    let mut input = task_input(board, "Child")?;
    input.parent = Some(parent_id);
    let child = store.create_item(&admin, input, None).await?.value.item;
    let path = dir.path().join("board.db");
    let before = store.inbox_head(reader).await?;
    Connection::open(&path)?.execute_batch(
        "CREATE TRIGGER reject_favorite AFTER INSERT ON inbox_events
         WHEN NEW.kind='favorites_changed' BEGIN SELECT RAISE(ABORT,'rollback'); END;",
    )?;
    assert!(store.favorite(&first, ItemRef::Id(child.id)).await.is_err());
    Connection::open(&path)?.execute_batch("DROP TRIGGER reject_favorite;")?;
    let empty = store
        .list_favorites(&first.actor, false, None, None)
        .await?;
    assert_eq!(empty.items.len(), 0);
    assert_eq!(empty.inbox_cursor, before);
    assert_eq!(store.inbox_after(reader, &before, 10).await?.len(), 0);
    let unread = store.unread_count(reader).await?;
    store.favorite(&first, ItemRef::Id(child.id)).await?;
    store.favorite(&first, ItemRef::Id(parent.id)).await?;
    store.favorite(&second, ItemRef::Id(child.id)).await?;
    assert_eq!(store.unread_count(reader).await?, unread);
    let current = store.get_item(child.id).await?.value.card;
    assert_eq!(current.version, child.version);
    for bulk in [false, true] {
        if bulk {
            let single = store
                .create_item(&admin, task_input(board, "Single")?, None)
                .await?
                .value
                .item;
            store.favorite(&first, ItemRef::Id(single.id)).await?;
            let cursor = store.inbox_head(reader).await?;
            store
                .delete_item(&admin, single.id, false, false, Precondition::default())
                .await?;
            let events = store.inbox_after(reader, &cursor, 10).await?;
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].body, InboxEventBody::FavoritesChanged {});
            let page = store
                .list_favorites(&first.actor, false, None, None)
                .await?;
            assert_eq!(page.items.len(), 0);
            for title in ["One", "Two"] {
                let item = store
                    .create_item(&admin, task_input(board, title)?, None)
                    .await?
                    .value
                    .item;
                for ctx in [&first, &second] {
                    store.favorite(ctx, ItemRef::Id(item.id)).await?;
                }
            }
        }
        let heads = [
            (&first.actor, reader, store.inbox_head(reader).await?),
            (&second.actor, other, store.inbox_head(other).await?),
            (&admin.actor, observer, store.inbox_head(observer).await?),
        ];
        if bulk {
            store.delete_board(&admin, board).await?;
        } else {
            store
                .delete_item(&admin, parent.id, true, false, Precondition::default())
                .await?;
        }
        for (actor, agent, cursor) in heads {
            let events = store.inbox_after(agent, &cursor, 10).await?;
            assert_eq!(events.len(), usize::from(agent != observer));
            for event in events {
                assert_eq!(event.recipient, agent);
                assert_eq!(event.body, InboxEventBody::FavoritesChanged {});
            }
            let page = store.list_favorites(actor, false, None, None).await?;
            assert_eq!(page.items.len(), 0);
        }
        let rows: i64 =
            Connection::open(&path)?
                .query_row("SELECT count(*) FROM favorites", [], |row| row.get(0))?;
        assert_eq!(rows, 0);
    }
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn hidden_favorite_delete_notifies_only_current_members() -> TestResult {
    use board_core::{AgentLookup, BoardRef, InboxEventBody, ItemRef};
    use board_store::write_scope::{Target, run};

    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let board = scoped_fixture_board(&store, &admin, "hidden-favorite-delete").await?;
    let reader = WriteCtx {
        actor: fixture_actor(&store, "former-reader", 25, 11).await?,
        ..admin.clone()
    };
    let reader_id = reader.actor.id().ok_or("reader")?;
    let owner = admin.actor.id().ok_or("owner")?;
    store
        .add_member(&admin, board, AgentLookup::Id(reader_id), None)
        .await?;
    let item = store
        .create_item(&admin, task_input(board, "Hidden")?, None)
        .await?
        .value
        .item
        .id;
    store.set_admin_grants_only(true);
    for (agent, ctx) in [(reader_id, &reader), (owner, &admin)] {
        run(
            agent,
            "favorite",
            Target::Item(ItemRef::Id(item), None),
            store.favorite(ctx, ItemRef::Id(item)),
        )
        .await?;
    }
    run(
        owner,
        "remove_member",
        Target::AdminBoard(BoardRef::Id(board)),
        store.remove_member(&admin, board, AgentLookup::Id(reader_id), false),
    )
    .await?;
    let page = store
        .list_favorites(&reader.actor, true, Some(item), None)
        .await?;
    assert_eq!(page.items.len(), 0);
    let before = store.inbox_head(owner).await?;
    run(
        owner,
        "delete_item",
        Target::Item(ItemRef::Id(item), None),
        store.delete_item(&admin, item, false, false, Precondition::default()),
    )
    .await?;
    assert_eq!(
        store.inbox_head(reader_id).await?,
        page.inbox_cursor,
        "a hidden favorite delete must not advance the former member's inbox"
    );
    let events = store.inbox_after(owner, &before, 10).await?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body, InboxEventBody::FavoritesChanged {});
    let rows: i64 = Connection::open(dir.path().join("board.db"))?.query_row(
        "SELECT count(*) FROM favorites WHERE item=?",
        [item.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(rows, 0);
    store.close().await?;
    Ok(())
}

fn runbook_46_to_45() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 46 → 45: remove item_waits and card.waits when single-wait compatible.")
}

fn assert_wait_refusal(path: &std::path::Path, guard: &str, version: i64) -> TestResult {
    let before = std::fs::read(path)?;
    refused_44_to_43(path, &runbook_46_to_45()?, guard, version)?;
    assert!(
        before == std::fs::read(path)?,
        "downgrade fixture {}",
        path.display()
    );
    Ok(())
}

fn check_active_wait_guards(source: &std::path::Path) -> TestResult {
    downgrade_to_waits(source)?;
    let projected = "active wait projections must match";
    let expiry = "the upgrade must reproduce active wait expiry";
    let original = Connection::open(source)?;
    for (index, (setup, guard)) in [
        ("UPDATE items SET card=json_remove(card,'$.wait_id')", projected),
        ("UPDATE items SET data=json_remove(data,'$.waiting_questions')", projected),
        ("UPDATE items SET data=json_set(data,'$.wait_id','other')", projected),
        ("UPDATE items SET card=json_remove(card,'$.waiting_on')", projected),
        ("UPDATE items SET data=json_remove(data,'$.waiting_by')", projected),
        ("UPDATE items SET card=json_set(card,'$.waiting_question','other')", projected),
        ("UPDATE items SET data=json_set(data,'$.waiting_since',0)", projected),
        ("UPDATE items SET waiting_on=waiting_by", projected),
        ("UPDATE items SET waiting_by=NULL", projected),
        ("UPDATE items SET waiting_question=NULL", projected),
        ("UPDATE items SET waiting_since=0", projected),
        ("DELETE FROM item_waits WHERE target_expired=0", projected),
        ("UPDATE item_waits SET target_expired=0 WHERE target_expired=1", expiry),
        (
            "INSERT INTO events(tag,at,board_id,item_id,actor_name,kind,data) \
             SELECT tag,at+1,board_id,item_id,actor_name,kind,json_set(\
             json_remove(data,'$.changes[0].target_expired','$.changes[0].from'),\
             '$.changes[0].to.agent.id',json_extract(data,'$.changes[0].to.asker.id'),\
             '$.changes[0].to.wait_id',(SELECT wait_id FROM item_waits WHERE target_expired=0 LIMIT 1)) \
             FROM events WHERE json_extract(data,'$.changes[0].target_expired')=1",
            expiry,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = source.with_extension(format!("active-{index}.db"));
        original.execute("VACUUM INTO ?", [path.to_str().ok_or("fixture path")?])?;
        assert!(Connection::open(&path)?.execute(setup, [])? > 0);
        assert_wait_refusal(&path, guard, 46)?;
    }
    Ok(())
}

fn check_wait_downgrade_guards(
    source: &std::path::Path,
    recipient: board_core::AgentId,
    asker: board_core::AgentId,
    member: board_core::AgentId,
) -> TestResult {
    use board_core::WaitClearKind::{Answered, Cleared, Commented, Duplicate, Forced, Replaced};
    downgrade_to_waits(source)?;
    let ended = "schema 45 must reproduce each ended wait";
    let single = "items must have at most one wait";
    let cases = [
        (
            "PRAGMA user_version=45",
            "this step needs user_version 46",
            45,
        ),
        (
            "UPDATE item_waits SET state='active',agent_id=asker_id,\
          item_id=(SELECT item_id FROM item_waits WHERE state='active') WHERE state='cleared'",
            single,
            46,
        ),
        (
            "UPDATE item_waits SET data=json_set(data,'$.questions',json((SELECT json_extract(data,'$.questions') \
          FROM item_waits WHERE state='answered'))) WHERE state='active'",
            "structured project waits must be absent",
            46,
        ),
        (
            "UPDATE item_waits SET state='forced' WHERE state='cleared'",
            ended,
            46,
        ),
        (
            "UPDATE item_waits SET state='withdrawn' WHERE state='cleared'",
            ended,
            46,
        ),
        (
            "UPDATE item_waits SET target_expired=1 WHERE state='cleared'",
            ended,
            46,
        ),
        (
            "UPDATE item_waits SET data=json_set(data,'$.clear_kind','commented') WHERE state='cleared'",
            ended,
            46,
        ),
        (
            "UPDATE events SET data=json_set(data,'$.changes[0].clear_kind','withdrawn') \
             WHERE item_id=(SELECT item_id FROM item_waits WHERE state='cleared') \
             AND json_extract(data,'$.changes[0].clear_kind')='cleared'; \
             DELETE FROM item_waits WHERE state='cleared'",
            ended,
            46,
        ),
        (
            "UPDATE events SET data=json_remove(data,'$.changes[0].from.questions') \
          WHERE json_extract(data,'$.changes[0].answers') IS NOT NULL",
            ended,
            46,
        ),
        (
            "UPDATE events SET data=json_remove(data,'$.changes[0].answers') \
          WHERE json_extract(data,'$.changes[0].answers') IS NOT NULL",
            ended,
            46,
        ),
        (
            "WITH RECURSIVE pages(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM pages WHERE n<500) \
          INSERT INTO events(tag,at,actor_name,item_id,kind,data) SELECT 1,50,'fixture',item_id,\
          'item_updated','{}' FROM pages CROSS JOIN item_waits WHERE state='cleared'",
            ended,
            46,
        ),
    ];
    let original = Connection::open(source)?;
    // Schema 45 must reproduce the Rust outcome for both the row and the event.
    for (index, (recorded, actor)) in [
        (Cleared, Some(recipient)),
        (Cleared, Some(asker)),
        (Cleared, Some(member)),
        (Cleared, None),
        (Answered, Some(member)),
        (Forced, Some(member)),
        (Duplicate, Some(member)),
        (Commented, Some(member)),
        (Replaced, Some(member)),
    ]
    .into_iter()
    .enumerate()
    {
        let kind = board_store::effective_wait_clear_kind(
            Some(recorded),
            actor,
            recipient,
            Some(asker),
            None,
        );
        let state = if recorded == Answered {
            "answered"
        } else {
            "cleared"
        };
        for event in [false, true] {
            let path = source.with_extension(format!("kind-{index}-{event}.db"));
            original.execute("VACUUM INTO ?", [path.to_str().ok_or("fixture path")?])?;
            let copy = Connection::open(&path)?;
            let actor = actor.map(|id| id.to_string());
            let rows = copy.execute(
                "UPDATE item_waits SET ended_by=CASE WHEN ?1 THEN ended_by ELSE ?2 END,\
                 data=json_set(data,'$.clear_kind',?3) WHERE state=?4",
                params![event, actor, recorded.as_str(), state],
            )?;
            let events = copy.execute(
                "UPDATE events SET actor=CASE WHEN ?1 THEN ?2 ELSE actor END,\
                 data=json_set(data,'$.changes[0].clear_kind',?3) \
                 WHERE json_extract(data,'$.changes[0].clear_kind')=?4",
                params![event, actor, recorded.as_str(), state],
            )?;
            assert_eq!((rows, events), (1, 1));
            drop(copy);
            if matches!(kind, Cleared | Commented | Duplicate | Answered) {
                run_in_sqlite3_shell(&path, &runbook_46_to_45()?)?;
            } else {
                assert_wait_refusal(&path, ended, 46)?;
            }
        }
    }
    for (newer, older) in [
        ("active", "cleared"),
        ("answered", "cleared"),
        ("answered", "forced"),
        ("answered", "withdrawn"),
    ] {
        let path = source.with_extension(format!("{newer}-{older}.db"));
        original.execute("VACUUM INTO ?", [path.to_str().ok_or("fixture path")?])?;
        let changed = Connection::open(&path)?.execute(
            "UPDATE item_waits SET item_id=(SELECT item_id FROM item_waits WHERE state=?1),\
             ended_seq=0,state=?2,data=json_set(data,'$.clear_kind',?2) WHERE state='cleared'",
            [newer, older],
        )?;
        assert_eq!(changed, 1);
        assert_wait_refusal(&path, single, 46)?;
    }
    for (index, (setup, guard, version)) in cases.into_iter().enumerate() {
        let path = source.with_extension(format!("{index}.db"));
        original.execute("VACUUM INTO ?", [path.to_str().ok_or("fixture path")?])?;
        Connection::open(&path)?.execute_batch(setup)?;
        assert_wait_refusal(&path, guard, version)?;
    }
    Ok(())
}

fn fixture_at_v45(path: &std::path::Path) -> TestResult {
    downgrade_to_waits(path)?;
    run_in_sqlite3_shell(path, &runbook_46_to_45()?)
}

fn fixture_at_v44(path: &std::path::Path) -> TestResult {
    fixture_at_v45(path)?;
    let connection = Connection::open(path)?;
    let count: i64 = connection.query_row(
        "SELECT count(*) FROM events WHERE client_session IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 0, "historical fixture contains client_session data");
    connection.execute_batch(
        "BEGIN; ALTER TABLE events DROP COLUMN client_session; PRAGMA user_version=44; COMMIT;",
    )?;
    Ok(())
}

fn fixture_at_v43(path: &std::path::Path) -> TestResult {
    fixture_at_v44(path)?;
    let connection = Connection::open(path)?;
    for table in ["wiki_revisions", "wiki_pages", "wiki_vault_usage"] {
        let count: i64 =
            connection.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })?;
        assert_eq!(count, 0, "historical fixture contains {table} data");
    }
    connection.execute_batch(
        "BEGIN; DROP TABLE wiki_revisions; DROP TABLE wiki_pages;
         DROP TABLE wiki_vault_usage; PRAGMA user_version=43; COMMIT;",
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiki_v43_upgrade_preserves_board_and_cursor() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("wiki-upgrade.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("wiki-upgrade")?,
                name: "Wiki upgrade fixture".into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let head = store.head().await?;
    store.close().await?;
    fixture_at_v45(&path)?;
    run_in_sqlite3_shell(&path, &runbook_45_to_44()?)?;
    let downgrade = runbook_44_to_43()?;
    run_in_sqlite3_shell(&path, &downgrade)?;
    refused_44_to_43(&path, &downgrade, "this step needs user_version 44", 43)?;
    let count = board_store_sqlite::token_pass::count(&path, &std::fs::metadata(&path)?)?;
    assert_eq!(count.schema_version, 43);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), head.store_id);
    assert_eq!(upgraded.head().await?, head);
    upgraded.check_cursor(&head).await?;
    assert_eq!(upgraded.get_board(board.id).await?.value.board, board);
    let created = upgraded
        .create_wiki_page(
            &ctx,
            board.id,
            board_core::WikiPath::parse("test.md")?,
            "original".into(),
            board_core::WikiLimits::default(),
        )
        .await?;
    assert_eq!(created.value.revision, 1);
    upgraded.close().await?;
    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert!(
        directory
            .path()
            .join("wiki-upgrade.db.pre-44.bak")
            .is_file()
    );
    Ok(())
}

fn runbook_45_to_44() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 45 → 44: remove the events.client_session column.")
}

#[tokio::test(flavor = "multi_thread")]
async fn client_session_v44_upgrade_preserves_store_and_records_session() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("client-session-upgrade.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(1),
        idempotency: None,
        surface: Some(board_core::Surface::Cli),
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("session-upgrade")?,
                name: "Session upgrade fixture".into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board;
    let task = store
        .create_item(
            &ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                kind: ItemKind::Task,
                board: board.id,
                title: ItemTitle::parse("Before upgrade")?,
                description: Description::empty(),
                status: None,
                position: board_core::input::Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                project: None,
                parent: None,
                key: None,
                pull_requests: Vec::new(),
                dependencies: Vec::new(),
                fields: board_core::ItemFields::default(),
            },
            None,
        )
        .await?
        .value
        .item;
    let head = store.head().await?;
    store.close().await?;

    fixture_at_v45(&path)?;
    let downgrade = runbook_45_to_44()?;
    run_in_sqlite3_shell(&path, &downgrade)?;
    refused_44_to_43(&path, &downgrade, "this step needs user_version 45", 44)?;
    let count = board_store_sqlite::token_pass::count(&path, &std::fs::metadata(&path)?)?;
    assert_eq!(count.schema_version, 44);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), head.store_id);
    assert_eq!(upgraded.head().await?, head);
    upgraded.check_cursor(&head).await?;

    let before_history = upgraded.item_history(task.id, PageRequest::first()).await?;
    assert_ne!(before_history.items.len(), 0);
    assert!(
        before_history
            .items
            .iter()
            .all(|event| event.client_session.is_none())
    );

    let session_ctx = WriteCtx {
        actor: actor.clone(),
        now: Timestamp(2),
        idempotency: None,
        surface: Some(board_core::Surface::Cli),
        client_session: Some("ses_upgrade_45".into()),
    };
    let comment_written = upgraded
        .add_comment(
            &session_ctx,
            task.id,
            CommentBody::parse("after upgrade")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        comment_written.value.comment.client_session.as_deref(),
        Some("ses_upgrade_45")
    );
    assert!(
        comment_written
            .events
            .iter()
            .all(|event| event.client_session.as_deref() == Some("ses_upgrade_45"))
    );

    // A token-shaped client_session is rejected by WriteCtx::stored_client_session.
    let token_ctx = WriteCtx {
        actor,
        now: Timestamp(3),
        idempotency: None,
        surface: Some(board_core::Surface::Cli),
        client_session: Some(format!("bat_{}", "a".repeat(52))),
    };
    let token_written = upgraded
        .add_comment(
            &token_ctx,
            task.id,
            CommentBody::parse("token session filtered")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(token_written.value.comment.client_session, None);
    assert!(
        token_written
            .events
            .iter()
            .all(|event| event.client_session.is_none())
    );

    let after_comments = upgraded
        .list_comments(task.id, PageRequest::first())
        .await?;
    assert_eq!(
        after_comments.items[0].client_session.as_deref(),
        Some("ses_upgrade_45")
    );
    assert_eq!(after_comments.items[1].client_session, None);

    let after_history = upgraded.item_history(task.id, PageRequest::first()).await?;
    assert!(
        after_history
            .items
            .iter()
            .any(|event| event.client_session.as_deref() == Some("ses_upgrade_45"))
    );
    upgraded.close().await?;

    let connection = Connection::open(&path)?;
    assert_eq!(
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
        SCHEMA_VERSION
    );
    assert!(
        directory
            .path()
            .join("client-session-upgrade.db.pre-45.bak")
            .is_file()
    );
    fixture_at_v45(&path)?;
    refused_44_to_43(&path, &downgrade, "client_session data must be absent", 45)?;
    Ok(())
}

fn runbook_44_to_43() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 44 → 43: remove the empty wiki tables.")
}

fn refused_44_to_43(
    path: &std::path::Path,
    step: &str,
    constraint: &str,
    version: i64,
) -> TestResult {
    for session in ["", "PRAGMA ignore_check_constraints=ON;\n"] {
        let error = run_in_sqlite3_shell(path, &format!("{session}{step}"))
            .err()
            .ok_or_else(|| format!("constraint={constraint}: refused=false"))?;
        assert!(
            error.to_string().contains(constraint),
            "expected {constraint}: {error}"
        );
        let connection = Connection::open(path)?;
        assert_eq!(
            connection.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
            version
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wiki_v44_downgrade_refuses_data_events_and_keys() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("wiki-downgrade.db");
    let store = SqliteStore::open(&path)?;
    let mut ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &ctx,
            NewBoard {
                slug: BoardSlug::parse("wiki-downgrade")?,
                name: "Wiki downgrade fixture".into(),
                description: String::new(),
                instructions: board_core::Instructions::empty(),
                icon: None,
                color: None,
                task_statuses: None,
                project_statuses: None,
            },
        )
        .await?
        .value
        .board
        .id;
    let limits = board_core::WikiLimits::default();
    let page = store
        .create_wiki_page(
            &ctx,
            board,
            board_core::WikiPath::parse("test.md")?,
            "original".into(),
            limits,
        )
        .await?
        .value;
    ctx.idempotency = Some(Idempotency {
        key: board_core::IdempotencyKey::parse("wiki-downgrade-edit")?,
        method: "wiki.update".into(),
        fingerprint: board_core::Fingerprint::from_bytes([23; 32]),
    });
    store
        .update_wiki_page(&ctx, board, page.id, 1, "replacement".into(), limits)
        .await?;
    store.close().await?;
    fixture_at_v45(&path)?;
    run_in_sqlite3_shell(&path, &runbook_45_to_44()?)?;

    let step = runbook_44_to_43()?;
    let connection = Connection::open(&path)?;
    let counts = || {
        connection.query_row(
            "SELECT (SELECT count(*) FROM wiki_pages),
                (SELECT count(*) FROM wiki_revisions),
                (SELECT count(*) FROM wiki_vault_usage),
                (SELECT count(*) FROM events WHERE kind GLOB 'wiki_*'),
                (SELECT count(*) FROM idempotency WHERE method GLOB 'wiki.*')",
            [],
            |row| {
                Ok([
                    row.get::<_, i64>(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ])
            },
        )
    };
    refused_44_to_43(&path, &step, "wiki data must be absent", 44)?;
    assert_eq!(counts()?, [1, 1, 1, 2, 1]);
    connection.execute_batch(
        "DELETE FROM wiki_revisions; DELETE FROM wiki_pages; DELETE FROM wiki_vault_usage;",
    )?;
    refused_44_to_43(&path, &step, "wiki events must be absent", 44)?;
    assert_eq!(counts()?, [0, 0, 0, 2, 1]);
    connection.execute("DELETE FROM events WHERE kind GLOB 'wiki_*'", [])?;
    refused_44_to_43(&path, &step, "wiki retry results must be absent", 44)?;
    assert_eq!(counts()?, [0, 0, 0, 0, 1]);
    Ok(())
}

/// The 43 → 42 step (delivery lanes), which runs before 42 → 41.
fn runbook_43_to_42() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 43 → 42: release digest rows and remove the delivery lane.")
}

/// Runs the 43 → 42 step as the operator's `sqlite3` shell does and checks
/// that its guard refuses it with the named constraint.
fn refused_43_to_42(
    path: &std::path::Path,
    constraint: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let step = runbook_43_to_42()?;
    for session in ["", "PRAGMA ignore_check_constraints=ON;\n"] {
        let error = run_in_sqlite3_shell(path, &format!("{session}{step}"))
            .err()
            .ok_or_else(|| format!("constraint={constraint}: refused=false"))?;
        assert!(
            error.to_string().contains(constraint),
            "constraint={constraint}: matched=false"
        );
    }
    Ok(())
}

/// The 41 → 40 step (the waiting order index), which runs before 40 → 39.
fn runbook_41_to_40() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 41 → 40: drop the 0041 waiting order index.")
}

/// The 42 → 41 step, which runs before 41 → 40.
fn runbook_42_to_41() -> Result<String, Box<dyn std::error::Error>> {
    runbook_step("  -- 42 → 41: only version-41 inbox kinds; set the version back.")
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_plain_channels_remain_readable() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("legacy-channel.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let agent = actor.id().ok_or("the test actor is an agent")?;
    let mut ctx = WriteCtx {
        actor,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let sent = store
        .send_message(
            &ctx,
            board_store::SendMessage {
                recipients: vec![agent],
                subject: None,
                body: board_core::MessageBody::parse("stored message")?,
                reference: Some(board_core::MessageRef {
                    channel: Some("chn_123".into()),
                    ..board_core::MessageRef::default()
                }),
                urgent: false,
            },
        )
        .await?;
    let [id] = sent.value.ids.as_slice() else {
        return Err("expected one sent message".into());
    };
    store.close().await?;

    let channel = "chn_\0\nbad";
    let json = serde_json::to_string(channel)?;
    {
        let conn = Connection::open(&path)?;
        assert_eq!(
            conn.execute(
                "UPDATE messages SET data=json_set(data,'$.ref.channel',json(?1)) WHERE id=?2",
                params![json, id.to_string()],
            )?,
            1
        );
        assert_eq!(
            conn.execute(
                "UPDATE inbox_events SET data=json_set(data,'$.data.message.ref.channel',json(?1)) \
                 WHERE recipient=?2 AND kind='message_received'",
                params![json, agent.to_string()],
            )?,
            1
        );
    }

    let store = SqliteStore::open(&path)?;
    let page = store
        .list_inbox(
            agent,
            board_store::InboxFilter::default(),
            PageRequest::first(),
        )
        .await?;
    let [listed] = page.items.as_slice() else {
        return Err("expected one listed message".into());
    };
    let has_legacy_channel = |reference: Option<&board_core::MessageRef>| {
        reference.and_then(|reference| reference.channel.as_deref()) == Some(channel)
    };
    assert!(listed.id == *id && has_legacy_channel(listed.reference.as_ref()));

    ctx.now = Timestamp(11);
    let read = store.read_messages(&ctx, vec![*id]).await?;
    let [message] = read.value.as_slice() else {
        return Err("expected one read message".into());
    };
    assert!(message.id == *id && has_legacy_channel(message.reference.as_ref()));

    let replay = store
        .inbox_after(agent, &Cursor::start(store.store_id()), 10)
        .await?;
    assert!(replay.iter().any(|event| matches!(
        &event.body,
        board_core::InboxEventBody::MessageReceived { message }
            if message.id == *id && has_legacy_channel(message.reference.as_ref())
    )));
    store.close().await?;
    Ok(())
}

/// Version 41 to 42 changes only the version, and keeps the data, the store
/// id and the cursor. The documented 42 → 41 step only sets the version
/// back; its guard refuses a database that is not at version 42, or that
/// holds an inbox kind outside the version-41 set, and leaves it unchanged.
/// A store newer than the binary is refused at start, as a version-41
/// binary refuses a version-42 store.
#[tokio::test(flavor = "multi_thread")]
async fn v41_upgrade_raises_the_version_for_inbox_kinds_preserving_data_and_store_id() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("v41-inbox-kinds.db");
    let store = SqliteStore::open(&path)?;
    let actor = test_actor(&store).await?;
    let agent = actor.id().ok_or("the test actor is an agent")?;
    let store_id = store.store_id();
    store
        .send_message(
            &WriteCtx {
                actor: actor.clone(),
                now: Timestamp(10),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            board_store::SendMessage {
                recipients: vec![agent],
                subject: None,
                body: board_core::MessageBody::parse("kept through the downgrade")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    let head = store.head().await?;
    let start = Cursor::start(store_id);
    let kept = store.inbox_after(agent, &start, 10).await?;
    assert_eq!(kept.len(), 1);
    store.close().await?;
    fixture_at_v43(&path)?;
    let connection = Connection::open(&path)?;
    let user_version = |path: &std::path::Path| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.pragma_query_value(None, "user_version", |row| row.get(0))
    };
    let kinds = |connection: &Connection| -> Result<Vec<String>, rusqlite::Error> {
        connection
            .prepare("SELECT kind FROM inbox_events WHERE recipient=? ORDER BY seq")?
            .query_map([agent.to_string()], |row| row.get(0))?
            .collect()
    };
    // Each refusal names its own check, so the operator knows what to do.
    let version_refusal = "CHECK constraint failed: downgrade 42 to 41 needs user_version 42";
    let kind_refusal = "CHECK constraint failed: inbox holds a kind that version 41 cannot read";
    let refusal = |connection: &Connection| -> Result<String, Box<dyn std::error::Error>> {
        match connection.execute_batch(&runbook_42_to_41()?) {
            Ok(()) => Err("the 42 → 41 step ran".into()),
            Err(error) => Ok(error.to_string()),
        }
    };
    assert_eq!(user_version(&path)?, 43);
    // The guard refuses a database above version 42: its newer downgrade
    // steps run first.
    let refused = refusal(&connection)?;
    assert!(refused.contains(version_refusal), "{refused}");
    assert!(!refused.contains(kind_refusal), "{refused}");
    drop(connection);
    assert_eq!(user_version(&path)?, 43, "the refused step changed nothing");
    let connection = Connection::open(&path)?;
    assert_eq!(
        kinds(&connection)?,
        ["message_received"],
        "the refused step changed nothing"
    );
    // The step refuses a store above 42.
    connection.execute_batch("PRAGMA ignore_check_constraints=ON;")?;
    let refused = refusal(&connection)?;
    assert!(refused.contains(version_refusal), "{refused}");
    drop(connection);
    assert_eq!(user_version(&path)?, 43, "the refused step changed nothing");
    run_in_sqlite3_shell(&path, &runbook_43_to_42()?)?;
    assert_eq!(user_version(&path)?, 42);
    // The step refuses a store at 42 that has an extra schema object.
    let extra = dir.path().join("extra-42.db");
    Connection::open(&path)?.execute(
        "VACUUM INTO ?1",
        [extra.to_str().ok_or("a temporary path that is not UTF-8")?],
    )?;
    let extra_connection = Connection::open(&extra)?;
    extra_connection.execute_batch("CREATE TABLE pragma_user_version (user_version INTEGER);")?;
    refusal(&extra_connection)?;
    drop(extra_connection);
    assert_eq!(
        user_version(&extra)?,
        42,
        "the refused step changed nothing"
    );
    let connection = Connection::open(&path)?;
    // The guard refuses a database below version 42.
    connection.execute_batch("PRAGMA user_version=40;")?;
    let refused = refusal(&connection)?;
    assert!(refused.contains(version_refusal), "{refused}");
    assert!(!refused.contains(kind_refusal), "{refused}");
    drop(connection);
    assert_eq!(user_version(&path)?, 40, "the refused step changed nothing");
    let connection = Connection::open(&path)?;
    connection.execute_batch("PRAGMA user_version=42;")?;
    // An inbox kind from after version 41 that a version-41 binary cannot
    // replay: the guard refuses, and the store keeps its version and every
    // row.
    connection.execute(
        "INSERT INTO inbox_events(recipient,seq,tag,at,kind,data) \
         SELECT recipient,2,tag,at,'a_later_kind',data FROM inbox_events \
         WHERE recipient=? AND seq=1",
        [agent.to_string()],
    )?;
    let refused = refusal(&connection)?;
    assert!(refused.contains(kind_refusal), "{refused}");
    assert!(!refused.contains(version_refusal), "{refused}");
    drop(connection);
    let connection = Connection::open(&path)?;
    assert_eq!(
        kinds(&connection)?,
        ["message_received", "a_later_kind"],
        "the refused step changed nothing"
    );
    assert_eq!(user_version(&path)?, 42, "the refused step changed nothing");
    connection.execute("DELETE FROM inbox_events WHERE kind='a_later_kind'", [])?;
    // Back to version 41: the documented 42 → 41 step, read from
    // ARCHITECTURE.
    connection.execute_batch(&runbook_42_to_41()?)?;
    assert_eq!(kinds(&connection)?, ["message_received"]);
    let guard_tables: u32 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_temp_master WHERE name LIKE 'downgrade_%'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        guard_tables, 0,
        "the step drops its guard tables before COMMIT"
    );
    drop(connection);
    assert_eq!(user_version(&path)?, 41);

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);
    upgraded.check_cursor(&head).await?;
    assert_eq!(upgraded.inbox_after(agent, &start, 10).await?, kept);
    upgraded.close().await?;
    assert_eq!(user_version(&path)?, SCHEMA_VERSION);
    assert!(dir.path().join("v41-inbox-kinds.db.pre-42.bak").exists());
    // The runbook has one backup rule that cannot go stale: restore the
    // newest `pre-*.bak` (the most recent upgrade's), after a version check.
    let doc = std::fs::read_to_string(format!(
        "{}/../../docs/ARCHITECTURE.md",
        env!("CARGO_MANIFEST_DIR")
    ))?;
    let prose = doc
        .split("**42 → 41 downgrade (inbox event kinds).**")
        .nth(1)
        .and_then(|rest| rest.split("```sql").next())
        .ok_or("the runbook has no 42 → 41 step")?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for text in [
        "the newest `board.db.pre-*.bak` by modification time",
        "`ls -t \"$BOARD_HOME\"/board.db.pre-*.bak | head -1`",
        "Before the restore, check its version with `sqlite3 <file> 'PRAGMA user_version;'`",
        "version 1 or 2 is the legacy archive, which no binary migrates",
        "fix forward or restore a `board backup` copy",
        "`sqlite3 -init /dev/null -batch -bail \"$BOARD_HOME/board.db\" < downgrade-42-to-41.sql`",
        "never paste it into an interactive `sqlite3` prompt",
    ] {
        assert!(prose.contains(text), "the runbook says {text:?}: {prose}");
    }
    for stale in ["start version", "first opened"] {
        assert!(
            !prose.to_lowercase().contains(stale),
            "the runbook has no per-start-version list: {prose}"
        );
    }

    // A store newer than the binary is refused at start.
    Connection::open(&path)?.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
    let refused = SqliteStore::open(&path);
    assert!(
        matches!(&refused, Err(StoreError::Unavailable(text)) if text.contains("newer than this binary")),
        "{refused:?}"
    );
    Ok(())
}

/// Schema 37 cannot read the new comment history.
/// Each guard clause can stop the downgrade on its own.
/// A store that passes the guard can downgrade to 37 and upgrade again.
#[tokio::test(flavor = "multi_thread")]
async fn the_38_to_37_downgrade_refuses_lvp08_data() -> TestResult {
    const COMPACTION_REFUSAL: &str =
        "CHECK constraint failed: Compaction is not complete. Finish it and retry.";
    // The comment-history data in each store: none, an edited comment, a reaction on
    // the description, or a reaction that was removed again (only its
    // events stay).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Data {
        None,
        Edit,
        Reaction,
        RemovedReaction,
    }
    let sql = runbook_38_to_37()?;
    let comment_store = |name: &'static str, data: Data| async move {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(name);
        let store = SqliteStore::open(&path)?;
        let ctx = WriteCtx {
            actor: test_actor(&store).await?,
            now: Timestamp(10),
            idempotency: None,
            surface: None,
            client_session: None,
        };
        let board = store
            .create_board(&ctx, board_input("downgrade-guard")?)
            .await?
            .value
            .board;
        let item = store
            .create_item(&ctx, task_input(board.id, "guarded")?, None)
            .await?
            .value
            .item;
        let comment = store
            .add_comment(
                &ctx,
                item.id,
                CommentBody::parse("first text")?,
                CommentKind::Comment,
                None,
                Precondition::default(),
            )
            .await?
            .value
            .comment;
        let description = board_store::ReactionTarget {
            item: item.id,
            comment: None,
        };
        if data == Data::Edit {
            store
                .edit_comment(&ctx, comment.id, CommentBody::parse("edited text")?, None)
                .await?;
        }
        if matches!(data, Data::Reaction | Data::RemovedReaction) {
            store
                .react(&ctx, description, board_core::ReactionName::Eyes)
                .await?;
        }
        if data == Data::RemovedReaction {
            store
                .unreact(&ctx, description, board_core::ReactionName::Eyes)
                .await?;
        }
        store.close().await?;
        // The runbook steps down newest first: 43 → 42, 42 → 41, 41 → 40,
        // 40 → 39, then 39 → 38 (due dates), before 38 → 37.
        fixture_at_v43(&path)?;
        run_in_sqlite3_shell(&path, &runbook_43_to_42()?)?;
        Connection::open(&path)?.execute_batch(&runbook_42_to_41()?)?;
        Connection::open(&path)?.execute_batch(&runbook_41_to_40()?)?;
        Connection::open(&path)?.execute_batch(&runbook_40_to_39()?)?;
        Connection::open(&path)?.execute_batch(&runbook_39_to_38()?)?;
        Ok::<_, Box<dyn std::error::Error>>((dir, path))
    };
    let version = |path: &std::path::Path| -> Result<u32, rusqlite::Error> {
        Connection::open(path)?.pragma_query_value(None, "user_version", |row| row.get(0))
    };

    // With comment-history data: refused, and nothing changes.
    let (_edited_dir, edited) = comment_store("edited.db", Data::Edit).await?;
    {
        let connection = Connection::open(&edited)?;
        connection.execute_batch(
            "INSERT OR REPLACE INTO meta(key,value) VALUES('vacuum_pending','0038');",
        )?;
        let refused = connection
            .execute_batch(&sql)
            .expect_err("the step must refuse");
        assert!(refused.to_string().contains(COMPACTION_REFUSAL));
    }
    {
        let connection = Connection::open(&edited)?;
        assert_eq!(
            connection.execute("DELETE FROM meta WHERE key='vacuum_pending'", [])?,
            1
        );
        let refused = connection
            .execute_batch(&sql)
            .expect_err("the step must refuse");
        assert!(
            refused
                .to_string()
                .contains("CHECK constraint failed: safe=1")
        );
    }
    assert_eq!(version(&edited)?, 38);
    let revision: i64 =
        Connection::open(&edited)?
            .query_row("SELECT revision FROM comments", [], |row| row.get(0))?;
    assert_eq!(revision, 1, "the refused step kept the 0038 columns");

    // The step refuses such a store also with check constraints off.
    let (_unchecked_dir, unchecked) = comment_store("unchecked.db", Data::Edit).await?;
    {
        let connection = Connection::open(&unchecked)?;
        connection.pragma_update(None, "ignore_check_constraints", true)?;
        assert!(
            connection.execute_batch(&sql).is_err(),
            "the step refuses a store at 38 with an edited comment and check constraints off"
        );
    }
    assert_eq!(version(&unchecked)?, 38);

    // The step refuses a store at 38 that has an extra schema object.
    let (_extra_dir, extra) = comment_store("extra.db", Data::None).await?;
    Connection::open(&extra)?
        .execute_batch("CREATE TABLE pragma_user_version (user_version INTEGER);")?;
    assert!(
        Connection::open(&extra)?.execute_batch(&sql).is_err(),
        "the step refuses a store at 38 that has an extra schema object"
    );
    assert_eq!(version(&extra)?, 38);

    // Without comment-history data: it steps down, and the store upgrades again.
    // Reactions are the only comment-history data: refused too, with a reaction row
    // or with only the events of a removed reaction.
    for (name, data) in [
        ("reacted.db", Data::Reaction),
        ("unreacted.db", Data::RemovedReaction),
    ] {
        let (_dir, path) = comment_store(name, data).await?;
        assert!(
            Connection::open(&path)?.execute_batch(&sql).is_err(),
            "the guard refuses a store whose only LVP-08 data is {name}"
        );
        assert_eq!(version(&path)?, 38);
    }

    // Fail one guard clause at a time.
    for (clause, change) in [
        ("user_version", "PRAGMA user_version=39;"),
        (
            "redacted event",
            "UPDATE events SET redacted=1 WHERE seq=(SELECT MAX(seq) FROM events);",
        ),
        (
            "event kind",
            "UPDATE events SET kind='comment_edited' WHERE seq=(SELECT MAX(seq) FROM events);",
        ),
        (
            "idempotency method",
            "INSERT INTO idempotency(agent,key,method,fingerprint,result,cursor,created_at) \
             SELECT id,'guard-key','react','f','{}','c',1 FROM agents LIMIT 1;",
        ),
        ("comment revision", "UPDATE comments SET revision=1;"),
        ("deleted comment", "UPDATE comments SET deleted_at=1;"),
        (
            "comment_reactions",
            "INSERT INTO comment_reactions(item,comment_id,agent,name,at) \
             SELECT items.id,NULL,agents.id,'eyes',1 FROM items, agents LIMIT 1;",
        ),
        (
            "blob_erasures",
            "INSERT INTO blob_erasures(key,at) VALUES('guard-key',1);",
        ),
    ] {
        let (_dir, path) = comment_store("clause.db", Data::None).await?;
        Connection::open(&path)?.execute_batch(change)?;
        let before = version(&path)?;
        assert!(
            Connection::open(&path)?.execute_batch(&sql).is_err(),
            "the {clause} clause alone refuses the step"
        );
        assert_eq!(version(&path)?, before, "{clause}: nothing changed");
    }

    let (_plain_dir, plain) = comment_store("plain.db", Data::None).await?;
    let connection = Connection::open(&plain)?;
    connection
        .execute_batch("INSERT OR REPLACE INTO meta(key,value) VALUES('vacuum_pending','0038');")?;
    let refused = match connection.execute_batch(&sql) {
        Ok(()) => return Err("the step ran while compaction was pending".into()),
        Err(error) => error.to_string(),
    };
    assert!(refused.contains(COMPACTION_REFUSAL), "{refused}");
    drop(connection);
    assert_eq!(version(&plain)?, 38);
    let connection = Connection::open(&plain)?;
    assert_eq!(
        connection.execute("DELETE FROM meta WHERE key='vacuum_pending'", [])?,
        1
    );
    connection.execute_batch(&sql)?;
    drop(connection);
    assert_eq!(version(&plain)?, 37);
    let reopened = SqliteStore::open(&plain)?;
    assert_eq!(version(&plain)?, SCHEMA_VERSION);
    reopened.close().await?;
    Ok(())
}

/// A fixed-seed `SplitMix64` for the redaction sweep: no new dependency, and
/// one seed builds the same case on every machine.
struct SweepRng(u64);

impl SweepRng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        let n = u64::try_from(n.max(1)).unwrap_or(u64::MAX);
        usize::try_from(self.next() % n).unwrap_or(0)
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }

    fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
        options
            .get(self.below(options.len()))
            .copied()
            .unwrap_or("")
    }
}

/// The secret-shaped markers of one sweep case: one in every text of an
/// item or board that the case deletes, a different one in every text of
/// what it keeps.
struct SweepMarkers {
    seed: u64,
    next: u32,
    deleted: Vec<String>,
    kept: Vec<String>,
}

impl SweepMarkers {
    fn text(&mut self, doomed: bool) -> String {
        self.next += 1;
        let marker = if doomed {
            format!("sk-live-sweepDEL{:x}n{:04}z", self.seed, self.next)
        } else {
            format!("sk-keep-sweepKEEP{:x}n{:04}z", self.seed, self.next)
        };
        self.push(doomed, marker)
    }

    /// A field key (lowercase only).
    fn key(&mut self, doomed: bool) -> String {
        self.next += 1;
        let marker = if doomed {
            format!("fdel{:x}n{:04}z", self.seed, self.next)
        } else {
            format!("fkeep{:x}n{:04}z", self.seed, self.next)
        };
        self.push(doomed, marker)
    }

    fn push(&mut self, doomed: bool, marker: String) -> String {
        if doomed {
            self.deleted.push(marker.clone());
        } else {
            self.kept.push(marker.clone());
        }
        marker
    }
}

/// A keyed call of a sweep case, replayed after the deletes: the replay
/// must decode (a tombstone for a deleted item or board).
enum SweepReplay {
    CreateItem(WriteCtx, NewItem),
    UpdateItem(WriteCtx, board_core::ItemId, ItemPatch),
    AddComment(WriteCtx, board_core::ItemId, CommentBody),
    Read(WriteCtx, Vec<board_core::MessageId>),
    CreateBoard(WriteCtx, NewBoard),
}

/// Whether a sweep row's kept text must stay (`true`: a row of an item, a
/// board or a keyed item result), or whether a notice placeholder can
/// replace it (`false`: notices and their copies; the plan replaces a
/// whole notice about a deleted item or board).
type SweepRows = std::collections::BTreeMap<String, (bool, String)>;

/// The rows that a delete can rewrite (events, keyed results, notices, the
/// private inbox log, frozen batches, relation records), and the item and
/// comment rows, by table and key.
fn sweep_rows(path: &std::path::Path) -> Result<SweepRows, Box<dyn std::error::Error>> {
    let connection = Connection::open(path)?;
    let mut rows = SweepRows::new();
    for (sql, item_class) in [
        (
            "SELECT 'events:'||seq, data||'|'||redacted, '' FROM events",
            true,
        ),
        (
            "SELECT 'idem:'||agent||':'||key, result, method FROM idempotency",
            true,
        ),
        (
            "SELECT 'msg:'||id, COALESCE(subject,'')||'|'||body||'|'||data, '' FROM messages",
            false,
        ),
        (
            "SELECT 'inbox:'||recipient||':'||seq, data, '' FROM inbox_events",
            false,
        ),
        (
            "SELECT 'delivery:'||seq, batch_data, '' FROM deliveries WHERE batch_data IS NOT NULL",
            false,
        ),
        (
            "SELECT 'rel:'||a||':'||b||':'||kind, COALESCE(data,''), '' FROM item_relations",
            true,
        ),
        ("SELECT 'item:'||id, card||'|'||data, '' FROM items", true),
        ("SELECT 'comment:'||id, data, '' FROM comments", true),
    ] {
        let mut statement = connection.prepare(sql)?;
        let mut found = statement.query([])?;
        while let Some(row) = found.next()? {
            let method: String = row.get(2)?;
            let notice_copy = matches!(method.as_str(), "read_messages" | "mark_read");
            rows.insert(row.get(0)?, (item_class && !notice_copy, row.get(1)?));
        }
    }
    Ok(rows)
}

fn sweep_count(text: &str, marker: &str) -> usize {
    text.matches(marker).count()
}

/// Every event of the store, decoded.
async fn sweep_events(
    store: &SqliteStore,
) -> Result<Vec<board_core::Event>, Box<dyn std::error::Error>> {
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

/// One sweep case: builds boards and items from `seed`, deletes some, and
/// checks the redaction (see `item_and_board_deletes_redact_exactly_the_deleted_text`).
async fn redaction_sweep_case(seed: u64) -> Result<(), String> {
    redaction_sweep_steps(seed)
        .await
        .map_err(|error| format!("seed {seed}: {error}"))
}

async fn redaction_sweep_steps(seed: u64) -> TestResult {
    use board_core::{ItemId, TaskId};
    use std::collections::{BTreeSet, HashSet};
    use std::sync::atomic::{AtomicI64, AtomicU8, Ordering::Relaxed};
    /// A built item, with its final board and fate.
    struct Built {
        id: ItemId,
        board: usize,
        doomed: bool,
        target: bool,
        moves_to: Option<usize>,
        has_parent: bool,
    }
    const SHAPE_KEYS: [&str; 16] = [
        "id",
        "title",
        "description",
        "status_id",
        "slug",
        "name",
        "body",
        "item_id",
        "comment_id",
        "sha256",
        "comment",
        "ref",
        "kind",
        "topic",
        "instructions",
        "fields",
    ];
    const PREFIXES: [&str; 5] = ["web#3 fix", "a/b:", "Ünïcødé ✓", "日本 #9", "x"];
    let mut rng = SweepRng(seed);
    let mut markers = SweepMarkers {
        seed,
        next: 0,
        deleted: Vec::new(),
        kept: Vec::new(),
    };
    let mut replays = Vec::new();
    let now = AtomicI64::new(1_000);
    let keys = AtomicU8::new(0);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("sweep.db");
    let store = SqliteStore::open(&path)?;
    let at = |ctx: &WriteCtx| WriteCtx {
        now: Timestamp(now.fetch_add(1, Relaxed) + 1),
        ..ctx.clone()
    };
    let keyed = |ctx: WriteCtx, method: &str| -> Result<WriteCtx, Box<dyn std::error::Error>> {
        let key = keys.fetch_add(1, Relaxed).wrapping_add(1);
        Ok(WriteCtx {
            idempotency: Some(Idempotency {
                key: board_core::IdempotencyKey::parse(&format!("sweep-{seed}-{key}"))?,
                method: method.into(),
                fingerprint: board_core::Fingerprint::from_bytes([key; 32]),
            }),
            ..ctx
        })
    };
    let admin = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(now.load(Relaxed)),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let watcher = WriteCtx {
        actor: named_actor(&store, "sweep-watcher", 31).await?,
        ..admin.clone()
    };
    let claimer = WriteCtx {
        actor: named_actor(&store, "sweep-claimer", 32).await?,
        ..admin.clone()
    };
    let watcher_id = watcher.actor.id().ok_or("watcher id")?;
    let claimer_id = claimer.actor.id().ok_or("claimer id")?;
    store
        .update_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                ..admin.clone()
            },
            watcher_id,
            board_core::AgentPatch {
                delivery_channels: Some(vec![serde_json::from_value(serde_json::json!({
                    "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":30,"content":"summary"
                }))?]),
                ..board_core::AgentPatch::default()
            },
        )
        .await?;

    // Boards: three now, a fourth later on a released slug. One of the
    // four is deleted (or none).
    let doomed_board = rng.below(5);
    let slugs = [
        format!("s{seed}-web"),
        format!("s{seed}-ops-2"),
        format!("s{seed}-a-b-c"),
    ];
    let mut boards = Vec::new();
    for (index, slug) in slugs.iter().enumerate() {
        let doomed = index == doomed_board;
        let input = NewBoard {
            instructions: board_core::Instructions::parse(&markers.text(doomed))?,
            project_statuses: None,
            slug: BoardSlug::parse(slug)?,
            name: markers.text(doomed),
            description: markers.text(doomed),
            icon: None,
            color: None,
            task_statuses: None,
        };
        let ctx = if rng.chance(50) {
            keyed(at(&admin), "create_board")?
        } else {
            at(&admin)
        };
        let created = store.create_board(&ctx, input.clone()).await?.value;
        if ctx.idempotency.is_some() {
            replays.push(SweepReplay::CreateBoard(ctx, input));
        }
        store.join_board(&at(&watcher), created.board.id).await?;
        store.join_board(&at(&claimer), created.board.id).await?;
        boards.push((created.board.id, doomed));
    }

    // Items, with their final board and fate decided first: an item is
    // deleted when it is a delete target, when its final board is deleted,
    // or when its parent is.
    let mut items: Vec<Built> = Vec::new();
    let mut comments: Vec<(board_core::CommentId, bool)> = Vec::new();
    let count = 6 + rng.below(5);
    for index in 0..count {
        let parent = (rng.chance(30))
            .then(|| {
                let candidates = items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| item.moves_to.is_none())
                    .map(|(at, _)| at)
                    .collect::<Vec<_>>();
                candidates.get(rng.below(candidates.len())).copied()
            })
            .flatten();
        let board = parent.map_or_else(|| rng.below(3), |at| items[at].board);
        let moves_to = (parent.is_none() && rng.chance(25)).then(|| (board + 1 + rng.below(2)) % 3);
        let target = rng.chance(35);
        let doomed = target
            || boards[moves_to.unwrap_or(board)].1
            || parent.is_some_and(|at| items[at].doomed);
        let mut input = task_input(
            boards[board].0,
            &format!("{} {} #{index}", rng.pick(&PREFIXES), markers.text(doomed)),
        )?;
        input.description = Description::parse(&markers.text(doomed))?;
        if rng.chance(50) {
            let key = match rng.below(4) {
                0 => format!("pr/{index}"),
                1 => format!("a.b:{index}"),
                2 => format!("x_y-{index}/w/v"),
                _ => format!("k{index}"),
            };
            input.key = Some(ItemKey::parse(&key)?);
        }
        input.fields.insert(
            board_core::FieldKey::parse(&markers.key(doomed))?,
            board_core::FieldValue::parse(&markers.text(doomed))?,
        );
        // Fields named like a record's fields, with ids of other items
        // (R4-D02): no pass may read an item into them.
        for _ in 0..rng.below(4) {
            let value = if rng.chance(50) && !items.is_empty() {
                items[rng.below(items.len())].id.to_string()
            } else {
                markers.text(doomed)
            };
            input.fields.insert(
                board_core::FieldKey::parse(rng.pick(&SHAPE_KEYS))?,
                board_core::FieldValue::parse(&value)?,
            );
        }
        if rng.chance(40) {
            input.links = vec![board_core::Link {
                kind: board_core::LinkKind::Url,
                target: board_core::LinkTarget::parse(&format!(
                    "https://example.invalid/sweep/{index}"
                ))?,
                title: Some(markers.text(doomed)),
            }];
        }
        input.owner = match rng.below(5) {
            0 | 1 => Some(claimer_id),
            2 => Some(watcher_id),
            _ => None,
        };
        if let Some(at) = parent {
            let ItemId::Task(task) = items[at].id else {
                return Err("task expected".into());
            };
            input.parent = Some(task);
        }
        let fingerprint = input
            .key
            .as_ref()
            .map(|_| board_core::Fingerprint::from_bytes([9; 32]));
        let ctx = if rng.chance(50) {
            keyed(at(&admin), "create_item")?
        } else {
            at(&admin)
        };
        let item = store
            .create_item(&ctx, input.clone(), fingerprint)
            .await?
            .value
            .item;
        if ctx.idempotency.is_some() {
            replays.push(SweepReplay::CreateItem(ctx, input));
        }
        store
            .add_subscribers(
                &at(&admin),
                item.id,
                vec![watcher_id],
                Some(board_core::SubscriptionLevel::All),
                Precondition::default(),
            )
            .await?;
        // A later title and field change.
        let patch = ItemPatch {
            title: Some(ItemTitle::parse(&format!(
                "{} {}",
                rng.pick(&PREFIXES),
                markers.text(doomed)
            ))?),
            set_fields: [(
                board_core::FieldKey::parse(&markers.key(doomed))?,
                board_core::FieldValue::parse(&markers.text(doomed))?,
            )]
            .into(),
            ..ItemPatch::default()
        };
        let ctx = if rng.chance(40) {
            keyed(at(&admin), "update_item")?
        } else {
            at(&admin)
        };
        store
            .update_item(&ctx, item.id, patch.clone(), Precondition::default())
            .await?;
        if ctx.idempotency.is_some() {
            replays.push(SweepReplay::UpdateItem(ctx, item.id, patch));
        }
        // Comments: a mention, a reply, an edit.
        let mut root = None;
        for _ in 0..rng.below(3) {
            let body = CommentBody::parse(&format!("{} @sweep-watcher", markers.text(doomed)))?;
            let ctx = if rng.chance(40) {
                keyed(at(&admin), "add_comment")?
            } else {
                at(&admin)
            };
            let comment = store
                .add_comment(
                    &ctx,
                    item.id,
                    body.clone(),
                    CommentKind::Comment,
                    root,
                    Precondition::default(),
                )
                .await?
                .value
                .comment;
            if ctx.idempotency.is_some() {
                replays.push(SweepReplay::AddComment(ctx, item.id, body));
            }
            root = root.or(Some(comment.id));
            comments.push((comment.id, doomed));
            if rng.chance(30) {
                store
                    .edit_comment(
                        &at(&admin),
                        comment.id,
                        CommentBody::parse(&markers.text(doomed))?,
                        None,
                    )
                    .await?;
            }
            if rng.chance(30) {
                let key = keys.fetch_add(1, Relaxed).wrapping_add(1);
                store
                    .add_attachment(
                        &at(&admin),
                        board_store::NewAttachment {
                            item: item.id,
                            comment: Some(comment.id),
                            blob: fixture_blob_digest(&format!("sweep-{seed}-blob-{key}"), 4)?,
                            name: board_core::AttachmentName::sanitize(&format!(
                                "{}.txt",
                                markers.text(doomed)
                            )),
                            content_type: board_core::ContentType::parse("text/plain")?,
                            quota_bytes: u64::MAX,
                            total_quota_bytes: u64::MAX,
                            if_owner: None,
                            if_board: None,
                        },
                    )
                    .await?;
            }
        }
        if rng.chance(25) {
            let (questions, rendered) =
                board_core::render_wait_questions(vec![board_core::WaitQuestion {
                    id: "q".to_owned(),
                    header: "Q".to_owned(),
                    question: markers.text(doomed),
                    options: vec![
                        board_core::WaitOption {
                            label: "A".to_owned(),
                            description: None,
                        },
                        board_core::WaitOption {
                            label: "B".to_owned(),
                            description: None,
                        },
                    ],
                    multi_select: false,
                    recommended: None,
                    context: None,
                }])?;
            let wait = store
                .set_waiting(
                    &at(&admin),
                    item.id,
                    board_core::SetWaiting {
                        agent: watcher_id,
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
                    &at(&watcher),
                    item.id,
                    board_core::AnswerWait {
                        wait,
                        answers: vec![board_core::WaitAnswer {
                            question_id: "q".to_owned(),
                            selected: vec![0],
                            freeform: Some(markers.text(doomed)),
                        }],
                    },
                    Precondition::default(),
                )
                .await?;
        }
        items.push(Built {
            id: item.id,
            board,
            doomed,
            target,
            moves_to,
            has_parent: parent.is_some(),
        });
    }
    // Moves to another board, with a move message.
    for item in &items {
        if let Some(to) = item.moves_to {
            store
                .move_item_board(
                    &at(&admin),
                    item.id,
                    boards[to].0,
                    None,
                    None,
                    Some(board_core::StatusMessage::parse(
                        &markers.text(item.doomed),
                    )?),
                    Precondition::default(),
                    u64::MAX,
                )
                .await?;
        }
    }
    // Links between items; a link that the rules refuse is skipped.
    let tasks = items
        .iter()
        .filter_map(|item| match item.id {
            ItemId::Task(task) => Some((item.id, task)),
            ItemId::Project(_) => None,
        })
        .collect::<Vec<(ItemId, TaskId)>>();
    for _ in 0..rng.below(5) {
        let (a, _) = tasks[rng.below(tasks.len())];
        let (_, b) = tasks[rng.below(tasks.len())];
        let _ = store
            .update_item(
                &at(&admin),
                a,
                ItemPatch {
                    add_dependencies: vec![b],
                    ..ItemPatch::default()
                },
                Precondition::default(),
            )
            .await;
    }
    for _ in 0..rng.below(4) {
        let (a, _) = tasks[rng.below(tasks.len())];
        let (b, _) = tasks[rng.below(tasks.len())];
        let _ = store.relate_items(&at(&admin), a, b).await;
    }
    for _ in 0..rng.below(3) {
        let (duplicate, _) = tasks[rng.below(tasks.len())];
        let (canonical, _) = tasks[rng.below(tasks.len())];
        let _ = store
            .mark_duplicate(
                &at(&admin),
                duplicate,
                canonical,
                MarkDuplicate {
                    repoint_deps: rng.chance(50),
                    message: None,
                    precondition: Precondition::default(),
                },
            )
            .await;
    }
    // An agent's direct message about an item: its body is the sender's
    // text and stays (the accepted rule), so it holds a kept marker.
    for _ in 0..=rng.below(2) {
        let about = &items[rng.below(items.len())];
        store
            .send_message(
                &at(&admin),
                board_store::SendMessage {
                    recipients: vec![watcher_id],
                    subject: None,
                    body: board_core::MessageBody::parse(&markers.text(false))?,
                    reference: Some(board_core::MessageRef {
                        board: Some(boards[about.moves_to.unwrap_or(about.board)].0),
                        item: Some(about.id),
                        ..board_core::MessageRef::default()
                    }),
                    urgent: false,
                },
            )
            .await?;
    }
    // A frozen batch, retried later.
    if let Some(batch) = store
        .claim_delivery(
            Timestamp(now.load(Relaxed)),
            &board_store::ChannelExclusion::new(),
        )
        .await?
    {
        store
            .finish_delivery(
                &batch,
                board_store::DeliveryOutcome::Retry {
                    next_at: Timestamp(now.load(Relaxed) + 1),
                },
                Timestamp(now.load(Relaxed)),
            )
            .await?;
    }
    // Member-removed notices list the claimer's open claims on each board.
    for (board, _) in &boards {
        store
            .remove_member(
                &at(&admin),
                *board,
                board_core::AgentLookup::Id(claimer_id),
                false,
            )
            .await?;
    }
    // Keyed inbox reads copy the notices.
    for reader in [&watcher, &claimer] {
        let id = reader.actor.id().ok_or("reader id")?;
        let ids = store
            .list_inbox(
                id,
                board_store::InboxFilter::default(),
                PageRequest::first(),
            )
            .await?
            .items
            .iter()
            .map(|message| message.id)
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            let ctx = keyed(at(reader), "read_messages")?;
            store.read_messages(&ctx, ids.clone()).await?;
            replays.push(SweepReplay::Read(ctx, ids));
        }
    }
    // A rename, the release of the old slug, and a new board on it.
    let renamed = rng.below(3);
    store
        .update_board(
            &at(&admin),
            boards[renamed].0,
            board_core::BoardPatch {
                slug: Some(BoardSlug::parse(&format!("s{seed}-renamed"))?),
                ..board_core::BoardPatch::default()
            },
        )
        .await?;
    store
        .release_board_alias(
            &at(&admin),
            boards[renamed].0,
            BoardSlug::parse(&slugs[renamed])?,
        )
        .await?;
    let reused_doomed = doomed_board == 3;
    let reused = store
        .create_board(
            &at(&admin),
            NewBoard {
                instructions: board_core::Instructions::parse(&markers.text(reused_doomed))?,
                project_statuses: None,
                slug: BoardSlug::parse(&slugs[renamed])?,
                name: markers.text(reused_doomed),
                description: markers.text(reused_doomed),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board
        .id;
    boards.push((reused, reused_doomed));
    for _ in 0..=rng.below(2) {
        let target = rng.chance(35);
        let doomed = target || reused_doomed;
        let mut input = task_input(reused, &markers.text(doomed))?;
        input.description = Description::parse(&markers.text(doomed))?;
        let item = store
            .create_item(&at(&admin), input, None)
            .await?
            .value
            .item;
        items.push(Built {
            id: item.id,
            board: 3,
            doomed,
            target,
            moves_to: None,
            has_parent: false,
        });
    }
    if let Some(batch) = store
        .claim_delivery(
            Timestamp(now.load(Relaxed) + 1),
            &board_store::ChannelExclusion::new(),
        )
        .await?
    {
        store
            .finish_delivery(
                &batch,
                board_store::DeliveryOutcome::Retry {
                    next_at: Timestamp(now.load(Relaxed) + 2),
                },
                Timestamp(now.load(Relaxed) + 1),
            )
            .await?;
    }

    // The deletes. Before them: the rows, and the ids that they remove.
    let before = sweep_rows(&path)?;
    let mut doomed_ids = items
        .iter()
        .filter(|item| item.doomed)
        .map(|item| item.id.to_string())
        .collect::<HashSet<_>>();
    doomed_ids.extend(
        comments
            .iter()
            .filter(|(_, doomed)| *doomed)
            .map(|(comment, _)| comment.to_string()),
    );
    doomed_ids.extend(
        boards
            .iter()
            .filter(|(_, doomed)| *doomed)
            .map(|(board, _)| board.to_string()),
    );
    let mut order = items
        .iter()
        .filter(|item| item.target)
        .map(|item| (item.id, item.has_parent))
        .collect::<Vec<_>>();
    for index in (1..order.len()).rev() {
        order.swap(index, rng.below(index + 1));
    }
    let mut gone = BTreeSet::new();
    for (item, _) in order {
        if gone.contains(&item) {
            continue;
        }
        match store
            .delete_item(&at(&admin), item, true, false, Precondition::default())
            .await
        {
            Ok(_) => {
                gone.insert(item);
            }
            // A cascade of an earlier delete removed it.
            Err(StoreError::NotFound { .. }) => {}
            Err(error) => return Err(error.into()),
        }
    }
    for (board, doomed) in &boards {
        if *doomed {
            store.delete_board(&at(&admin), *board).await?;
        }
    }

    // (3) Every event, keyed replay and inbox read still decodes.
    sweep_events(&store).await?;
    for replay in replays {
        let replayed = match replay {
            SweepReplay::CreateItem(ctx, input) => {
                let fingerprint = input
                    .key
                    .as_ref()
                    .map(|_| board_core::Fingerprint::from_bytes([9; 32]));
                store.create_item(&ctx, input, fingerprint).await?.replayed
            }
            SweepReplay::UpdateItem(ctx, item, patch) => {
                store
                    .update_item(&ctx, item, patch, Precondition::default())
                    .await?
                    .replayed
            }
            SweepReplay::AddComment(ctx, item, body) => {
                store
                    .add_comment(
                        &ctx,
                        item,
                        body,
                        CommentKind::Comment,
                        None,
                        Precondition::default(),
                    )
                    .await?
                    .replayed
            }
            SweepReplay::Read(ctx, ids) => store.read_messages(&ctx, ids).await?.replayed,
            SweepReplay::CreateBoard(ctx, input) => store.create_board(&ctx, input).await?.replayed,
        };
        if !replayed {
            return Err("a keyed call did not replay".into());
        }
    }
    for agent in [watcher_id, claimer_id] {
        store
            .list_inbox(
                agent,
                board_store::InboxFilter::default(),
                PageRequest::first(),
            )
            .await?;
        store
            .inbox_after(agent, &Cursor::start(store.store_id()), 500)
            .await?;
    }
    // A compaction step removes leftover bytes after a delete:
    // the file-byte check below waits for it.
    compact_now(&store, &path, std::time::Duration::from_secs(3_600)).await?;
    store.close().await?;

    // (2) A row that names no deleted id and no deleted marker is byte for
    // byte as it was (an item row can change its counters); a row of an
    // item keeps every kept marker that it held.
    let after = sweep_rows(&path)?;
    for (key, (item_class, text)) in &before {
        let touched = markers.deleted.iter().any(|marker| text.contains(marker))
            || doomed_ids
                .iter()
                .any(|id| key.contains(id.as_str()) || text.contains(id.as_str()));
        let now_text = after.get(key).map(|(_, text)| text);
        if !touched && !key.starts_with("item:") {
            if now_text != Some(text) {
                return Err(format!(
                    "{key} names nothing deleted but changed:\nbefore: {text}\nafter:  {}",
                    now_text.map_or("(gone)", String::as_str)
                )
                .into());
            }
            continue;
        }
        if let (true, Some(now_text)) = (item_class, now_text) {
            for marker in &markers.kept {
                if sweep_count(text, marker) != sweep_count(now_text, marker) {
                    return Err(format!(
                        "{key} lost kept text {marker}:\nbefore: {text}\nafter:  {now_text}"
                    )
                    .into());
                }
            }
        }
    }
    // (1) No deleted marker in any table, or in board.db, -wal or -shm.
    for (key, (_, text)) in &after {
        if let Some(marker) = markers.deleted.iter().find(|marker| text.contains(*marker)) {
            return Err(format!("{key} keeps deleted text {marker}: {text}").into());
        }
    }
    let deleted = markers
        .deleted
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_no_marker_stored(dir.path(), &path, &deleted)?;
    Ok(())
}

/// Security boundary (review run 4 of #178): a seeded sweep
/// over the shapes that item and board deletes redact. Each case builds four
/// boards (one renamed, its old slug released and taken by a new board) and
/// items with keys that hold `/`, sub-tasks, moves between boards,
/// dependencies, relations, duplicates, comments with mentions, replies,
/// edits and attachments, fields named like a record's fields that hold
/// other items' ids, waits, owner, duplicate and member-removed notices,
/// direct messages, keyed results, inbox reads and frozen delivery batches.
/// A deleted item or board holds a secret-shaped marker in every text, a
/// kept one a different marker. The case deletes some items and at most one
/// board, then checks: (1) no deleted marker in any table or file byte; (2)
/// a row that names nothing deleted is byte for byte as it was, and a row
/// of an item keeps all of its kept text; (3) every event, keyed replay and
/// inbox read decodes. The file-byte check waits for the compaction after
/// the deletes. `REDACTION_SWEEP_SEED` runs one seed;
/// `REDACTION_SWEEP_CASES` sets how many (default 64, seeds 0 to 63; the
/// full sweep is `REDACTION_SWEEP_CASES=256`).
#[tokio::test(flavor = "multi_thread")]
async fn item_and_board_deletes_redact_exactly_the_deleted_text() {
    let seeds = if let Ok(seed) = std::env::var("REDACTION_SWEEP_SEED") {
        let seed = seed.parse::<u64>().unwrap_or_default();
        seed..seed + 1
    } else {
        let cases = std::env::var("REDACTION_SWEEP_CASES")
            .ok()
            .and_then(|cases| cases.parse::<u64>().ok())
            .unwrap_or(64);
        0..cases
    };
    for seed in seeds {
        // Each case runs in its own task, so an assert's panic still names
        // the seed.
        match tokio::spawn(redaction_sweep_case(seed)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                panic!("redaction sweep failed (REDACTION_SWEEP_SEED={seed}): {error}")
            }
            Err(error) => {
                panic!("redaction sweep panicked (REDACTION_SWEEP_SEED={seed}): {error}")
            }
        }
    }
}

/// The database bytes (page count times page size, as the compaction reads
/// them) and the bytes of the WAL file.
fn db_and_wal_bytes(path: &std::path::Path) -> Result<(u64, u64), Box<dyn std::error::Error>> {
    let db: i64 = Connection::open(path)?.query_row(
        "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
        [],
        |row| row.get(0),
    )?;
    let wal = std::fs::metadata(path.with_extension("db-wal"))?.len();
    Ok((u64::try_from(db)?, wal))
}

/// Whether `meta` holds the vacuum marker.
fn vacuum_marker(path: &std::path::Path) -> Result<bool, rusqlite::Error> {
    Connection::open(path)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key='vacuum_pending')",
        [],
        |row| row.get(0),
    )
}

/// A write that removes no text: the writer makes an idle pass after it.
async fn nudge(store: &SqliteStore, n: u8) -> TestResult {
    named_actor(
        store,
        &format!("compaction-nudge-{n}"),
        200_u8.wrapping_add(n),
    )
    .await?;
    Ok(())
}

/// Waits up to 10 s until the compaction counters satisfy `done`. Each
/// counter only grows, so a state that holds stays held.
async fn until_counts(
    store: &SqliteStore,
    done: impl Fn(&CompactionCounts) -> bool,
) -> Result<CompactionCounts, Box<dyn std::error::Error>> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let counts = board_store_sqlite::test_support::compaction_counts(store);
        if done(&counts) {
            return Ok(counts);
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("compaction counts stay at {counts:?}").into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// Makes a nudge write and waits for the writer's first idle pass after
/// that write's batch: by then, the writer has run any compaction that was
/// due. The writer counts the batch before the write returns, and records
/// the count at each idle pass, so the pass cannot be missed.
async fn idle_pass(
    store: &SqliteStore,
    n: u8,
) -> Result<CompactionCounts, Box<dyn std::error::Error>> {
    nudge(store, n).await?;
    let after = board_store_sqlite::test_support::compaction_counts(store).batches;
    until_counts(store, |counts| counts.idle_after >= after).await
}

/// Moves the compaction clock to `offset`, wakes the writer, and waits until
/// the compaction and its verified WAL truncate removed the marker.
async fn compact_now(
    store: &SqliteStore,
    path: &std::path::Path,
    offset: std::time::Duration,
) -> TestResult {
    board_store_sqlite::test_support::set_compaction_clock(store, offset);
    idle_pass(store, 0).await?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while vacuum_marker(path)? {
        if std::time::Instant::now() >= deadline {
            return Err("the compaction did not remove the marker".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    Ok(())
}

/// Store contract: a comment delete, a revision purge, an
/// item delete and a board delete each record the vacuum marker in their
/// own write transaction; a write that removes no text does not.
#[tokio::test(flavor = "multi_thread")]
async fn every_delete_kind_records_the_vacuum_marker() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("marker.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("marker")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "kept")?, None)
        .await?
        .value
        .item;
    let doomed = store
        .create_item(&ctx, task_input(board.id, "doomed")?, None)
        .await?
        .value
        .item;
    let mut comments = Vec::new();
    for text in ["deleted", "edited"] {
        comments.push(
            store
                .add_comment(
                    &ctx,
                    item.id,
                    CommentBody::parse(text)?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await?
                .value
                .comment
                .id,
        );
    }
    store
        .edit_comment(&ctx, comments[1], CommentBody::parse("edited again")?, None)
        .await?;
    let other = store
        .create_board(&ctx, board_input("marker-gone")?)
        .await?
        .value
        .board;
    assert!(!vacuum_marker(&path)?, "a write that removes no text");
    let clear = || -> Result<(), rusqlite::Error> {
        Connection::open(&path)?.execute("DELETE FROM meta WHERE key='vacuum_pending'", [])?;
        Ok(())
    };

    store.delete_comment(&ctx, comments[0]).await?;
    assert!(vacuum_marker(&path)?, "a comment delete");
    clear()?;
    store.purge_comment_revisions(&ctx, comments[1]).await?;
    assert!(vacuum_marker(&path)?, "a revision purge");
    clear()?;
    store
        .delete_item(&ctx, doomed.id, false, false, Precondition::default())
        .await?;
    assert!(vacuum_marker(&path)?, "an item delete");
    clear()?;
    store.delete_board(&ctx, other.id).await?;
    assert!(vacuum_marker(&path)?, "a board delete");
    store.close().await?;
    Ok(())
}

/// Store and security contract: the writer compacts the
/// store when it is idle and at least 30 s after the first delete since the
/// last pass, so a burst of deletes costs one compaction. The compaction and
/// its verified WAL truncate remove the marker, and no file byte holds the
/// deleted text. The test moves the compaction clock; it does not sleep.
#[tokio::test(flavor = "multi_thread")]
async fn the_idle_compaction_runs_at_most_once_per_interval() -> TestResult {
    use board_store_sqlite::test_support::set_compaction_clock;
    use std::time::Duration;
    const SECRET: &str = "ghp_FB149CompactionSecret01234567";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("interval.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("interval")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "interval")?, None)
        .await?
        .value
        .item;
    let mut comments = Vec::new();
    for n in 0..3 {
        comments.push(
            store
                .add_comment(
                    &ctx,
                    item.id,
                    CommentBody::parse(&format!("pasted {SECRET} {n}"))?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await?
                .value
                .comment
                .id,
        );
    }

    store.delete_comment(&ctx, comments[0]).await?;
    let counts = idle_pass(&store, 1).await?;
    assert_eq!(
        (counts.runs, counts.skips),
        (0, 0),
        "not due right after the delete"
    );
    assert!(vacuum_marker(&path)?);
    // 20 s, not 29 s: the real time that the test takes counts too.
    set_compaction_clock(&store, Duration::from_secs(20));
    let counts = idle_pass(&store, 2).await?;
    assert_eq!((counts.runs, counts.skips), (0, 0), "not due after 20 s");
    set_compaction_clock(&store, Duration::from_secs(30));
    let counts = idle_pass(&store, 3).await?;
    assert_eq!((counts.runs, counts.skips), (1, 0), "due after 30 s");
    assert!(!vacuum_marker(&path)?, "the compaction removes the marker");

    // A burst: two deletes, one compaction, 30 s after the first of them.
    store.delete_comment(&ctx, comments[1]).await?;
    store.delete_comment(&ctx, comments[2]).await?;
    set_compaction_clock(&store, Duration::from_secs(50));
    let counts = idle_pass(&store, 4).await?;
    assert_eq!(
        (counts.runs, counts.skips),
        (1, 0),
        "the burst is not due after 20 s"
    );
    assert!(vacuum_marker(&path)?);
    set_compaction_clock(&store, Duration::from_secs(60));
    let counts = idle_pass(&store, 5).await?;
    assert_eq!(
        (counts.runs, counts.skips),
        (2, 0),
        "one compaction for the burst"
    );
    assert!(!vacuum_marker(&path)?);
    assert_eq!(files_holding(dir.path(), SECRET)?, Vec::<String>::new());
    store.close().await?;
    Ok(())
}

/// Store contract: when the free disk is less than twice
/// the database plus the WAL, the compaction does not run; the marker stays, and a later
/// idle pass, one interval on, compacts. A test hook sets the free disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_on_low_disk_skips_and_keeps_the_marker() -> TestResult {
    use board_store_sqlite::test_support::{set_compaction_clock, set_compaction_free_disk};
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("low-disk.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("low-disk")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "low disk")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("deleted on a full disk")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let size = std::fs::metadata(&path)?.len();
    set_compaction_free_disk(&store, Some(size / 2));
    store.delete_comment(&ctx, comment.id).await?;
    set_compaction_clock(&store, Duration::from_secs(30));
    let counts = idle_pass(&store, 1).await?;
    assert_eq!((counts.runs, counts.skips), (0, 1), "the compaction skips");
    assert!(vacuum_marker(&path)?, "the skip keeps the marker");
    // The next try is one interval after the skip, not at every idle pass.
    set_compaction_free_disk(&store, None);
    let counts = idle_pass(&store, 2).await?;
    assert_eq!((counts.runs, counts.skips), (0, 1));
    set_compaction_clock(&store, Duration::from_secs(60));
    let counts = idle_pass(&store, 3).await?;
    assert_eq!(
        (counts.runs, counts.skips),
        (1, 1),
        "a later idle pass compacts"
    );
    assert!(!vacuum_marker(&path)?);
    store.close().await?;
    Ok(())
}

/// The tables with a rowid but no INTEGER PRIMARY KEY. `VACUUM` may
/// renumber their rowids, so nothing may depend on them (ARCHITECTURE §6,
/// "Rowids through VACUUM"): no column, cursor, event or token stores such a
/// rowid, and no read orders by it. The one read of `items.rowid` joins on
/// it inside one statement and one read snapshot (`query.rs`, the small-set
/// path). A new table here needs the same proof.
const RENUMBERABLE_TABLES: &[&str] = &[
    "agents",
    "attachments",
    "board_members",
    "boards",
    "comment_reactions",
    "comments",
    "delivery_channels",
    "event_scope_boards",
    "hook_cursors",
    "idempotency",
    "inbox_events",
    "inbox_overflow_items",
    "inbox_overflow_topics",
    "instruction_revisions",
    "item_labels",
    "item_links",
    "item_subscribers",
    "items",
    "labels",
    "meta",
    "settings",
    "sqlite_sequence",
    "statuses",
];

/// The live schema's tables that have a rowid but no INTEGER PRIMARY KEY.
fn renumberable_tables(path: &std::path::Path) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let connection = Connection::open(path)?;
    let tables = connection
        .prepare("SELECT name, sql FROM sqlite_master WHERE type='table' ORDER BY name")?
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut found = Vec::new();
    for (table, sql) in tables {
        if sql.is_some_and(|sql| sql.to_uppercase().contains("WITHOUT ROWID")) {
            continue;
        }
        let keys = connection
            .prepare(&format!(
                "SELECT type FROM pragma_table_info('{table}') WHERE pk>0"
            ))?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if !(keys.len() == 1 && keys[0].eq_ignore_ascii_case("INTEGER")) {
            found.push(table);
        }
    }
    Ok(found)
}

/// Every event of the log, in order.
async fn all_events(
    store: &SqliteStore,
) -> Result<Vec<Arc<board_core::Event>>, Box<dyn std::error::Error>> {
    let mut events = Vec::new();
    let mut cursor = Cursor::start(store.store_id());
    loop {
        let page = store
            .events_after(&cursor, &EventFilter::default(), 500)
            .await?;
        let Some(last) = page.last() else {
            return Ok(events);
        };
        cursor = Cursor {
            store_id: store.store_id(),
            seq: last.seq,
            tag: last.tag,
        };
        events.extend(page);
    }
}

/// What the store's reads give back, as text: the references that a
/// renumbered rowid must not change.
async fn reference_view(
    store: &SqliteStore,
    boards: &[board_core::BoardId],
    items: &[board_core::ItemId],
    agents: &[board_core::AgentId],
    events: usize,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut view = Vec::new();
    for board in boards {
        view.push(format!("{:?}", store.get_board(*board).await?.value));
        let labels = store.list_labels(*board, PageRequest::first()).await?;
        view.push(format!("{:?} {:?}", labels.items, labels.next));
    }
    for item in items {
        view.push(format!("{:?}", store.get_item(*item).await?.value));
        let comments = store.list_comments(*item, PageRequest::first()).await?;
        view.push(format!("{:?} {:?}", comments.items, comments.next));
        let attachments = store
            .list_attachments(*item, None, PageRequest::first())
            .await?;
        view.push(format!("{:?} {:?}", attachments.items, attachments.next));
    }
    for agent in agents {
        let inbox = store
            .list_inbox(
                *agent,
                board_store::InboxFilter::default(),
                PageRequest::first(),
            )
            .await?;
        view.push(format!("{:?} {:?}", inbox.items, inbox.next));
        // The unread counts hold the overflow digest.
        view.push(format!("{:?}", store.inbox_counts(*agent).await?));
        view.push(format!(
            "{:?}",
            store
                .inbox_after(*agent, &Cursor::start(store.store_id()), 500)
                .await?
        ));
    }
    view.push(format!("{:?}", store.get_settings().await?.value));
    let log = all_events(store).await?;
    view.extend(log.iter().take(events).map(|event| format!("{event:?}")));
    Ok(view)
}

/// Store contract (orchestrator ruling on plan item 5):
/// `VACUUM` may renumber the rowids of [`RENUMBERABLE_TABLES`], and that is
/// harmless. The live schema has no other table without an INTEGER PRIMARY
/// KEY. The test gives every such table rows, then renumbers their rowids
/// to a reversed order with gaps, runs the compaction, and checks that no
/// reference breaks: foreign keys and integrity, items, comments,
/// attachments, labels, boards, inboxes and their cursors, settings, the
/// event log, and a keyed replay.
#[tokio::test(flavor = "multi_thread")]
async fn renumbered_rowids_break_no_reference() -> TestResult {
    use board_core::{IdempotencyKey, LabelRef, Link, LinkKind, LinkTarget};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("rowids.db");
    let store = SqliteStore::open(&path)?;
    let mut live = renumberable_tables(&path)?;
    live.sort();
    assert_eq!(
        live,
        RENUMBERABLE_TABLES.to_vec(),
        "a table without an INTEGER PRIMARY KEY is not on the list: give it one, or prove \
         that nothing depends on its rowid and list it (here and in ARCHITECTURE §6)"
    );

    let local = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let admin = WriteCtx {
        actor: test_actor(&store).await?,
        ..local.clone()
    };
    let watcher = WriteCtx {
        actor: named_actor(&store, "rowid-watcher", 41).await?,
        ..local.clone()
    };
    let watcher_id = watcher.actor.id().ok_or("watcher id")?;
    let admin_id = admin.actor.id().ok_or("admin id")?;
    for (n, name) in ["rowid-channel-a", "rowid-channel-b"]
        .into_iter()
        .enumerate()
    {
        store
            .register_agent(
                &local,
                NewAgent {
                    name: AgentName::parse(name)?,
                    parent: None,
                    ttl_secs: None,
                    kind: AgentKind::Agent,
                    display_name: None,
                    harness: None,
                    harness_ref: None,
                    delivery_channels: vec![serde_json::from_value(serde_json::json!({
                        "kind":"exec","argv":["/usr/bin/true"],"timeout_secs":30,"content":"summary"
                    }))?],
                },
                TokenDigest::new([50 + u8::try_from(n)?; 32]),
            )
            .await?;
    }
    let mut boards = Vec::new();
    for slug in ["rowid-a", "rowid-b"] {
        let board = store
            .create_board(&admin, board_input(slug)?)
            .await?
            .value
            .board
            .id;
        store.join_board(&watcher, board).await?;
        boards.push(board);
    }
    let mut labels = Vec::new();
    for name in ["first", "second"] {
        labels.push(
            store
                .create_label(
                    &admin,
                    boards[0],
                    board_core::NewLabel {
                        name: board_core::LabelName::parse(name)?,
                        color: None,
                        description: None,
                        group: None,
                        applies_to: board_core::LabelAppliesTo::Any,
                    },
                )
                .await?
                .value
                .id,
        );
    }
    for text in ["first instructions", "second instructions"] {
        store
            .update_board(
                &admin,
                boards[0],
                board_core::input::BoardPatch {
                    instructions: Some(board_core::Instructions::parse(text)?),
                    ..board_core::input::BoardPatch::default()
                },
            )
            .await?;
    }
    let mut items = Vec::new();
    let mut comments = Vec::new();
    for n in 0..6_u8 {
        let mut input = task_input(boards[usize::from(n % 2)], &format!("rowid item {n}"))?;
        input.subscribers = vec![watcher_id];
        input.links = vec![Link {
            kind: LinkKind::Url,
            target: LinkTarget::parse(&format!("https://example.invalid/rowid/{n}"))?,
            title: None,
        }];
        if n % 2 == 0 {
            input.labels = labels.iter().copied().map(LabelRef::Id).collect();
        }
        let item = store.create_item(&admin, input, None).await?.value.item.id;
        for k in 0..2_u8 {
            let keyed = WriteCtx {
                idempotency: Some(Idempotency {
                    key: IdempotencyKey::parse(&format!("rowid-{n}-{k}"))?,
                    method: "add_comment".into(),
                    fingerprint: board_core::Fingerprint::from_bytes([n * 2 + k; 32]),
                }),
                ..admin.clone()
            };
            let comment = store
                .add_comment(
                    &keyed,
                    item,
                    CommentBody::parse(&format!("comment {n} {k} @rowid-watcher"))?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await?
                .value
                .comment
                .id;
            store
                .react(
                    &watcher,
                    board_store::ReactionTarget {
                        item,
                        comment: Some(comment),
                    },
                    board_core::ReactionName::Eyes,
                )
                .await?;
            store
                .add_attachment(
                    &admin,
                    board_store::NewAttachment {
                        item,
                        comment: Some(comment),
                        blob: fixture_blob_digest(&format!("rowid-blob-{n}-{k}"), 4)?,
                        name: board_core::AttachmentName::sanitize(&format!("f{n}{k}.txt")),
                        content_type: board_core::ContentType::parse("text/plain")?,
                        quota_bytes: u64::MAX,
                        total_quota_bytes: u64::MAX,
                        if_owner: None,
                        if_board: None,
                    },
                )
                .await?;
            comments.push((keyed, item, comment));
        }
        items.push(item);
    }
    store
        .send_message(
            &admin,
            board_store::SendMessage {
                recipients: vec![watcher_id],
                subject: None,
                body: board_core::MessageBody::parse("a direct message")?,
                reference: None,
                urgent: false,
            },
        )
        .await?;
    for session in ["rowid-s1", "rowid-s2"] {
        let hook = store.inbox_hook(watcher_id, session, 5).await?;
        store
            .ack_inbox_hook(&watcher, session.to_owned(), hook.through)
            .await?;
    }
    store
        .set_settings(
            &local,
            board_core::SettingsPatch {
                inbox: board_core::InboxSettingsPatch {
                    read_retention: Some(3600),
                    ..board_core::InboxSettingsPatch::default()
                },
                ..board_core::SettingsPatch::default()
            },
        )
        .await?;
    // Deletes leave gaps and record the marker.
    store
        .delete_item(
            &admin,
            items.remove(0),
            true,
            false,
            Precondition::default(),
        )
        .await?;
    store.delete_comment(&admin, comments[3].2).await?;
    // The store writes overflow digests only past 10,000 unread notices:
    // the test writes two of each kind directly.
    let connection = Connection::open(&path)?;
    for (topic, count) in [("comment", 3), ("owner", 1)] {
        connection.execute(
            "INSERT INTO inbox_overflow_topics(recipient,topic,count) VALUES(?,?,?)",
            params![watcher_id.to_string(), topic, count],
        )?;
    }
    for item in &items[..2] {
        let number: i64 = connection.query_row(
            "SELECT json_extract(card,'$.number') FROM items WHERE id=?",
            [item.to_string()],
            |row| row.get(0),
        )?;
        connection.execute(
            "INSERT INTO inbox_overflow_items(recipient,item,board_slug,number,count) \
             VALUES(?,?,'rowid-a',?,2)",
            params![watcher_id.to_string(), item.to_string(), number],
        )?;
    }

    let agents = [admin_id, watcher_id];
    let events = all_events(&store).await?.len();
    let before = reference_view(&store, &boards, &items, &agents, events).await?;

    // Every listed table: rows, then rowids in a reversed order with gaps.
    for table in RENUMBERABLE_TABLES {
        let (rows, max): (i64, i64) = connection.query_row(
            &format!("SELECT count(*), coalesce(max(rowid), 0) FROM \"{table}\""),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert!(rows > 0, "table {table} has rows to renumber");
        connection.execute(&format!("UPDATE \"{table}\" SET rowid = -rowid"), [])?;
        connection.execute(
            &format!("UPDATE \"{table}\" SET rowid = ({max} + 1 + rowid) * 1000 + 7"),
            [],
        )?;
    }
    drop(connection);
    compact_now(&store, &path, std::time::Duration::from_secs(30)).await?;
    assert!(
        board_store_sqlite::test_support::compaction_counts(&store).runs >= 1,
        "the compaction ran"
    );

    let connection = Connection::open(&path)?;
    let broken: Vec<String> = connection
        .prepare("PRAGMA foreign_key_check")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(broken, Vec::<String>::new(), "no foreign key breaks");
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(integrity, "ok");
    drop(connection);
    let after = reference_view(&store, &boards, &items, &agents, events).await?;
    assert_eq!(after.len(), before.len(), "the same reads");
    for (index, (now, was)) in after.iter().zip(&before).enumerate() {
        assert_eq!(now, was, "reference read {index} reads the same");
    }
    let (keyed, item, _) = &comments[0];
    let replayed = store
        .add_comment(
            keyed,
            *item,
            CommentBody::parse("comment 0 0 @rowid-watcher")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert!(replayed.replayed, "a keyed call still replays");
    store.close().await?;
    Ok(())
}

/// Store and security contract: a compaction needs free
/// disk of about twice the database plus the WAL, not one database. With
/// one and a half databases free, it skips and keeps the marker; with twice
/// the database but less than the WAL on top, it skips too.
#[tokio::test(flavor = "multi_thread")]
async fn a_compaction_needs_twice_the_database_free() -> TestResult {
    use board_store_sqlite::test_support::{set_compaction_clock, set_compaction_free_disk};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("headroom.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("headroom")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "headroom")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("deleted with little headroom")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    store.delete_comment(&ctx, comment.id).await?;
    // The delete's truncate copied every page into the file.
    let size = std::fs::metadata(&path)?.len();
    set_compaction_free_disk(&store, Some(size * 3 / 2));
    set_compaction_clock(&store, std::time::Duration::from_secs(30));
    let counts = idle_pass(&store, 1).await?;
    assert_eq!(
        (counts.runs, counts.skips),
        (0, 1),
        "1.5 databases is too little"
    );
    assert!(vacuum_marker(&path)?);
    // Writes that remove no text leave WAL frames, which the check counts.
    for number in 0..40 {
        store
            .create_item(&ctx, task_input(board.id, &format!("wal {number}"))?, None)
            .await?;
    }
    let (db, wal) = db_and_wal_bytes(&path)?;
    assert!(wal > 0, "the writes left WAL frames");
    set_compaction_free_disk(&store, Some(db * 2 + wal - 1));
    set_compaction_clock(&store, std::time::Duration::from_secs(60));
    let counts = idle_pass(&store, 2).await?;
    assert_eq!(
        (counts.runs, counts.skips),
        (0, 2),
        "twice the database without the WAL is too little"
    );
    assert!(vacuum_marker(&path)?);
    set_compaction_free_disk(&store, Some((db + wal) * 4));
    set_compaction_clock(&store, std::time::Duration::from_secs(90));
    let counts = idle_pass(&store, 3).await?;
    assert_eq!((counts.runs, counts.skips), (1, 2), "4 databases is enough");
    store.close().await?;
    Ok(())
}

/// Race guard: while a reader keeps the truncate after a
/// compaction from finishing, a later delete does not start a second
/// compaction (it would add a rewrite to a WAL that cannot shrink). Once the
/// reader ends, the truncate and then the compaction run. The reader's
/// transaction forces the order; no process stops.
#[tokio::test(flavor = "multi_thread")]
async fn no_compaction_starts_while_its_truncate_is_pending() -> TestResult {
    use board_store_sqlite::test_support::set_compaction_clock;
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pinned.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("pinned")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "pinned")?, None)
        .await?
        .value
        .item;
    let mut comments = Vec::new();
    for n in 0..2 {
        comments.push(
            store
                .add_comment(
                    &ctx,
                    item.id,
                    CommentBody::parse(&format!("pinned {n}"))?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await?
                .value
                .comment
                .id,
        );
    }
    store.delete_comment(&ctx, comments[0]).await?;
    // The delete's own truncate runs before this idle pass, with no reader.
    idle_pass(&store, 9).await?;
    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM meta;")?;
    set_compaction_clock(&store, Duration::from_secs(30));
    assert_eq!(
        idle_pass(&store, 1).await?.runs,
        1,
        "the first compaction ran"
    );
    assert!(vacuum_marker(&path)?, "its truncate waits for the reader");

    store.delete_comment(&ctx, comments[1]).await?;
    set_compaction_clock(&store, Duration::from_secs(60));
    assert_eq!(
        idle_pass(&store, 2).await?.runs,
        1,
        "no second compaction while the truncate is pending"
    );
    reader.execute_batch("COMMIT;")?;
    drop(reader);
    until_counts(&store, |counts| counts.runs == 2).await?;
    compact_now(&store, &path, Duration::from_secs(60)).await?;
    store.close().await?;
    Ok(())
}

/// Store contract: after a compaction removes its marker,
/// the truncate of that removal waits at most 100 ms for a reader, as every
/// other truncate of the writer does, so queued writes do not stall. A test
/// probe starts a reader between the removal and the truncate.
#[tokio::test(flavor = "multi_thread")]
async fn the_truncate_after_the_marker_removal_does_not_stall_the_writer() -> TestResult {
    use board_store_sqlite::test_support::{set_compaction_clock, set_compaction_marker_probe};
    use std::sync::Mutex;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("short-truncate.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("short-truncate")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "short truncate")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("short truncate")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    store.delete_comment(&ctx, comment.id).await?;

    let held: Arc<Mutex<Option<Connection>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&held);
    let probe_path = path.clone();
    set_compaction_marker_probe(
        &store,
        Some(Arc::new(move || {
            let reader = Connection::open(&probe_path).and_then(|reader| {
                reader.execute_batch("BEGIN; SELECT count(*) FROM meta;")?;
                Ok(reader)
            });
            if let (Ok(reader), Ok(mut slot)) = (reader, slot.lock()) {
                *slot = Some(reader);
            }
        })),
    );
    set_compaction_clock(&store, std::time::Duration::from_secs(30));
    let start = std::time::Instant::now();
    let counts = idle_pass(&store, 1).await?;
    let elapsed = start.elapsed();
    set_compaction_marker_probe(&store, None);
    assert_eq!(counts.runs, 1);
    assert!(
        held.lock().map_err(|e| e.to_string())?.is_some(),
        "the probe started a reader"
    );
    assert!(!vacuum_marker(&path)?, "the marker is removed");
    assert!(
        elapsed < std::time::Duration::from_secs(4),
        "the writer waited {elapsed:?} for the reader (a 5 s wait is the defect)"
    );
    held.lock().map_err(|e| e.to_string())?.take();
    store.close().await?;
    Ok(())
}

/// Race guard: the writer records a delete's pending
/// compaction before the delete returns, so a test (or a caller) that acts
/// on the reply never sees the delete without its pending compaction. The
/// commit probe runs after the commit and before the replies.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_is_pending_compaction_before_it_returns() -> TestResult {
    use std::sync::Mutex;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("pending-first.db");
    let store = Arc::new(SqliteStore::open(&path)?);
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("pending-first")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "pending first")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("pending first")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    let seen: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let weak = Arc::downgrade(&store);
    board_store_sqlite::test_support::set_commit_probe(
        &store,
        Some(Arc::new(move |_, events| {
            let deleted = events
                .iter()
                .any(|event| matches!(event.body, board_core::EventBody::CommentDeleted { .. }));
            if let (true, Some(store), Ok(mut record)) = (deleted, weak.upgrade(), record.lock()) {
                record.push(board_store_sqlite::test_support::compaction_counts(&store).pending);
            }
        })),
    );
    store.delete_comment(&ctx, comment.id).await?;
    board_store_sqlite::test_support::set_commit_probe(&store, None);
    assert_eq!(
        *seen.lock().map_err(|e| e.to_string())?,
        vec![true],
        "the compaction is pending before the delete's reply"
    );
    Arc::into_inner(store)
        .ok_or("one store owner")?
        .close()
        .await?;
    Ok(())
}

/// Race guard: a reader holds the WAL, so the truncate
/// after a compaction stays pending, and a new delete commits before it
/// finishes. The truncate then finishes, but the marker stays for the new
/// delete, and the next compaction removes it. The reader's transaction
/// forces the order; no process stops.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_during_a_pending_truncate_keeps_its_marker() -> TestResult {
    use board_store_sqlite::test_support::set_compaction_clock;
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("busy-compaction.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("busy-compaction")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "busy")?, None)
        .await?
        .value
        .item;
    let mut comments = Vec::new();
    for n in 0..2 {
        comments.push(
            store
                .add_comment(
                    &ctx,
                    item.id,
                    CommentBody::parse(&format!("comment {n}"))?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await?
                .value
                .comment
                .id,
        );
    }
    store.delete_comment(&ctx, comments[0]).await?;
    // The delete's own truncate runs before this idle pass, with no reader.
    idle_pass(&store, 9).await?;

    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM meta;")?;
    set_compaction_clock(&store, Duration::from_secs(30));
    let counts = idle_pass(&store, 1).await?;
    assert_eq!(counts.runs, 1, "the compaction ran");
    assert!(vacuum_marker(&path)?, "the marker waits for the truncate");
    store.delete_comment(&ctx, comments[1]).await?;
    reader.execute_batch("COMMIT;")?;
    drop(reader);

    // The writer's idle retry finishes the truncate.
    let wal = path.with_extension("db-wal");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::fs::metadata(&wal).map_or(0, |metadata| metadata.len()) > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the truncate finishes"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(vacuum_marker(&path)?, "the marker stays for the new delete");
    compact_now(&store, &path, Duration::from_secs(60)).await?;
    assert_eq!(
        board_store_sqlite::test_support::compaction_counts(&store).runs,
        2
    );
    store.close().await?;
    Ok(())
}

/// Race guard: the compaction at open follows the writer's
/// rules. A marker on disk waits behind a WAL truncate that a reader blocks:
/// the open runs no `VACUUM` while that truncate is pending, keeps the
/// marker, and waits at most 100 ms for the truncate, not the 5 s busy
/// timeout. Once the reader ends, the writer truncates and then compacts.
/// The reader's transaction forces the order; no process stops.
#[tokio::test(flavor = "multi_thread")]
async fn the_open_compaction_waits_for_a_pending_truncate() -> TestResult {
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("open-pending.db");
    SqliteStore::open(&path)?.close().await?;
    // Free pages and the marker, in WAL frames that the reader then holds.
    let raw = Connection::open(&path)?;
    raw.execute_batch(
        "CREATE TABLE scratch(b BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 32)
         INSERT INTO scratch SELECT zeroblob(4000) FROM n;
         DROP TABLE scratch;
         INSERT INTO meta(key,value) VALUES('vacuum_pending','delete');",
    )?;
    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM meta;")?;
    drop(raw);
    let free_pages =
        |conn: &Connection| conn.query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0));
    assert!(free_pages(&reader)? > 0, "the drop left free pages");

    let start = Instant::now();
    let store = SqliteStore::open(&path)?;
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "the open waits at most 100 ms for the truncate, not 5 s: {elapsed:?}"
    );
    assert!(
        free_pages(&Connection::open(&path)?)? > 0,
        "no VACUUM while the truncate is pending"
    );
    assert!(vacuum_marker(&path)?, "the marker stays");

    reader.execute_batch("COMMIT;")?;
    drop(reader);
    compact_now(&store, &path, Duration::from_secs(30)).await?;
    assert_eq!(
        free_pages(&Connection::open(&path)?)?,
        0,
        "the writer compacts after its truncate"
    );
    store.close().await?;
    Ok(())
}

/// Store contract: when a `VACUUM` fails, the writer
/// still truncates the WAL, keeps the marker and keeps taking writes. The
/// next try waits twice the interval (60 s, not 30 s), and a success resets
/// the interval to 30 s. A test hook makes one `VACUUM` fail; the test
/// moves the compaction clock and does not sleep.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_compaction_truncates_keeps_the_marker_and_backs_off() -> TestResult {
    use board_store_sqlite::test_support::{fail_next_vacuum, set_compaction_clock};
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("failed-vacuum.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("failed-vacuum")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "failed vacuum")?, None)
        .await?
        .value
        .item;
    let mut comments = Vec::new();
    for n in 0..2 {
        comments.push(
            store
                .add_comment(
                    &ctx,
                    item.id,
                    CommentBody::parse(&format!("failed vacuum {n}"))?,
                    CommentKind::Comment,
                    None,
                    Precondition::default(),
                )
                .await?
                .value
                .comment
                .id,
        );
    }
    store.delete_comment(&ctx, comments[0]).await?;
    idle_pass(&store, 9).await?;
    for number in 0..20 {
        store
            .create_item(&ctx, task_input(board.id, &format!("wal {number}"))?, None)
            .await?;
    }
    assert!(db_and_wal_bytes(&path)?.1 > 0, "the writes left WAL frames");

    fail_next_vacuum(&store);
    set_compaction_clock(&store, Duration::from_secs(30));
    let counts = until_counts(&store, |counts| counts.skips == 1).await?;
    assert_eq!(counts.runs, 0, "the VACUUM failed");
    assert_eq!(
        db_and_wal_bytes(&path)?.1,
        0,
        "the writer truncates the WAL after the failure"
    );
    assert!(vacuum_marker(&path)?, "the failure keeps the marker");
    store
        .create_item(&ctx, task_input(board.id, "after the failure")?, None)
        .await?;

    set_compaction_clock(&store, Duration::from_secs(61));
    assert_eq!(
        idle_pass(&store, 1).await?.runs,
        0,
        "the next try waits twice the interval"
    );
    compact_now(&store, &path, Duration::from_secs(91)).await?;

    store.delete_comment(&ctx, comments[1]).await?;
    set_compaction_clock(&store, Duration::from_secs(122));
    assert_eq!(
        idle_pass(&store, 2).await?.runs,
        2,
        "a success resets the interval to 30 s"
    );
    store.close().await?;
    Ok(())
}

/// A closed store whose file holds the vacuum marker, free pages, and a
/// table of 4,000 rows, so that a `VACUUM` runs many steps.
async fn marked_store_file(path: &std::path::Path) -> TestResult {
    SqliteStore::open(path)?.close().await?;
    Connection::open(path)?.execute_batch(
        "CREATE TABLE scratch(b BLOB);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 256)
         INSERT INTO scratch SELECT zeroblob(4000) FROM n;
         DROP TABLE scratch;
         CREATE TABLE kept(n INTEGER);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
         INSERT INTO kept SELECT i FROM n;
         INSERT INTO meta(key,value) VALUES('vacuum_pending','delete');",
    )?;
    Ok(())
}

/// The free pages of the database file (0 after a `VACUUM`).
fn free_pages(path: &std::path::Path) -> Result<i64, rusqlite::Error> {
    Connection::open(path)?.query_row("PRAGMA freelist_count", [], |row| row.get(0))
}

/// Opens `path` with a size probe that fails, and checks that neither the
/// open nor the writer runs `VACUUM`, and that the marker stays, until the
/// test clears the fault.
async fn a_probe_fault_skips_the_compaction(
    path: &std::path::Path,
    setup: board_store_sqlite::test_support::CompactionSetup,
) -> TestResult {
    use board_store_sqlite::test_support::{set_compaction_clock, set_compaction_probe_fault};
    use std::time::Duration;
    marked_store_file(path).await?;
    let store = board_store_sqlite::test_support::open_with_compaction(path, setup)?;
    assert!(free_pages(path)? > 0, "no VACUUM at open");
    assert!(vacuum_marker(path)?, "the open keeps the marker");
    set_compaction_clock(&store, Duration::from_secs(30));
    // The writer compacts after its first WAL truncate, at most 1 s after
    // the open.
    let counts = until_counts(&store, |counts| counts.skips >= 1).await?;
    assert_eq!((counts.runs, counts.skips), (0, 1), "the writer skips too");
    assert!(free_pages(path)? > 0, "no VACUUM on the writer");
    assert!(vacuum_marker(path)?, "the writer keeps the marker");
    set_compaction_probe_fault(&store, None);
    compact_now(&store, path, Duration::from_secs(60)).await?;
    assert_eq!(
        free_pages(path)?,
        0,
        "the compaction runs once the size is known"
    );
    store.close().await?;
    Ok(())
}

/// Store contract: when the WAL size cannot be read, the
/// compaction fails closed (it does not take the size as 0). The free disk
/// is ample, so only the WAL size decides.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_wal_size_skips_the_compaction() -> TestResult {
    use board_store_sqlite::test_support::{CompactionSetup, ProbeFault};
    let dir = tempfile::tempdir()?;
    a_probe_fault_skips_the_compaction(
        &dir.path().join("wal-size.db"),
        CompactionSetup {
            free_disk: Some(u64::MAX - 1),
            probe_fault: Some(ProbeFault::WalSize),
            ..CompactionSetup::default()
        },
    )
    .await
}

/// Store contract: when the free disk cannot be read
/// (`statvfs` fails), the compaction fails closed (it does not take the
/// free disk as unlimited).
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_free_disk_skips_the_compaction() -> TestResult {
    use board_store_sqlite::test_support::{CompactionSetup, ProbeFault};
    let dir = tempfile::tempdir()?;
    a_probe_fault_skips_the_compaction(
        &dir.path().join("free-disk.db"),
        CompactionSetup {
            probe_fault: Some(ProbeFault::FreeDisk),
            ..CompactionSetup::default()
        },
    )
    .await
}

/// Store contract: a writer `VACUUM` that uses up its time
/// budget stops and rolls back. The writer truncates the WAL, keeps the
/// marker, keeps taking writes, and counts a failure: the next try waits
/// 60 s, not 30 s. No completion is counted. A zero budget stops it at its
/// first check, so the test does not wait for a slow `VACUUM`.
#[tokio::test(flavor = "multi_thread")]
async fn a_writer_compaction_over_its_budget_stops_and_backs_off() -> TestResult {
    use board_store_sqlite::test_support::{set_compaction_clock, set_compaction_vacuum_budget};
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("writer-budget.db");
    let store = SqliteStore::open(&path)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("writer-budget")?)
        .await?
        .value
        .board;
    let item = store
        .create_item(&ctx, task_input(board.id, "writer budget")?, None)
        .await?
        .value
        .item;
    let comment = store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("deleted over the budget")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?
        .value
        .comment;
    store.delete_comment(&ctx, comment.id).await?;
    idle_pass(&store, 1).await?;
    Connection::open(&path)?.execute_batch(
        "CREATE TABLE kept(n INTEGER);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4000)
         INSERT INTO kept SELECT i FROM n;",
    )?;
    assert!(db_and_wal_bytes(&path)?.1 > 0, "the rows left WAL frames");

    set_compaction_vacuum_budget(&store, Some(Duration::ZERO));
    set_compaction_clock(&store, Duration::from_secs(30));
    let counts = until_counts(&store, |counts| counts.skips == 1).await?;
    assert_eq!(counts.runs, 0, "the VACUUM stopped at its budget");
    assert!(counts.pending, "the compaction stays pending");
    assert!(vacuum_marker(&path)?, "the marker stays");
    assert_eq!(
        db_and_wal_bytes(&path)?.1,
        0,
        "the writer truncates the WAL after the stop"
    );
    store
        .create_item(&ctx, task_input(board.id, "after the stop")?, None)
        .await?;

    set_compaction_vacuum_budget(&store, None);
    set_compaction_clock(&store, Duration::from_secs(61));
    assert_eq!(
        idle_pass(&store, 2).await?.runs,
        0,
        "the stop counts as a failure: the next try waits 60 s"
    );
    compact_now(&store, &path, Duration::from_secs(91)).await?;
    assert_eq!(compaction_runs(&store), 1);
    store.close().await?;
    Ok(())
}

fn compaction_runs(store: &SqliteStore) -> u64 {
    board_store_sqlite::test_support::compaction_counts(store).runs
}

/// Store contract: a `VACUUM` at open that uses up its
/// time budget stops and rolls back, and the store opens with the marker
/// kept. The writer takes writes, and its next try counts that failure: it
/// waits 60 s, not 30 s.
#[tokio::test(flavor = "multi_thread")]
async fn an_open_compaction_over_its_budget_opens_and_backs_off() -> TestResult {
    use board_store_sqlite::test_support::{
        CompactionSetup, open_with_compaction, set_compaction_clock, set_compaction_vacuum_budget,
    };
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("open-budget.db");
    marked_store_file(&path).await?;
    let store = open_with_compaction(
        &path,
        CompactionSetup {
            vacuum_budget: Some(Duration::ZERO),
            ..CompactionSetup::default()
        },
    )?;
    assert!(free_pages(&path)? > 0, "the VACUUM stopped at its budget");
    assert!(vacuum_marker(&path)?, "the marker stays");
    assert_eq!(compaction_runs(&store), 0);
    idle_pass(&store, 1).await?;
    // A compaction waits for the writer's first WAL truncate after the open;
    // after it, only the back-off keeps the next try from running.
    until_counts(&store, |counts| !counts.truncate_pending).await?;

    set_compaction_vacuum_budget(&store, None);
    set_compaction_clock(&store, Duration::from_secs(31));
    assert_eq!(
        idle_pass(&store, 2).await?.runs,
        0,
        "the stop at open counts as a failure: the next try waits 60 s"
    );
    compact_now(&store, &path, Duration::from_secs(61)).await?;
    let counts = board_store_sqlite::test_support::compaction_counts(&store);
    assert_eq!(
        (counts.unfinished, counts.budget_stops),
        (0, 0),
        "a finished VACUUM resets the run"
    );
    assert_eq!(free_pages(&path)?, 0, "the writer compacts later");
    store.close().await?;
    Ok(())
}

/// Store contract: a `VACUUM` that stops at its time
/// budget 3 times in a row logs one maintenance warning
/// (`over_budget_repeated`), at the third stop only, and keeps the back-off;
/// a finished `VACUUM` resets the count. The stop at open counts too. A zero
/// budget and the test clock make the stops, so no back-off is waited for.
#[tokio::test(flavor = "multi_thread")]
async fn repeated_budget_stops_log_one_maintenance_warning() -> TestResult {
    use board_store_sqlite::test_support::{
        CompactionSetup, compaction_counts, open_with_compaction, set_compaction_clock,
    };
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("budget-warning.db");
    marked_store_file(&path).await?;
    let store = open_with_compaction(
        &path,
        CompactionSetup {
            vacuum_budget: Some(Duration::ZERO),
            ..CompactionSetup::default()
        },
    )?;
    let counts = compaction_counts(&store);
    assert_eq!((counts.budget_stops, counts.over_budget_warnings), (1, 0));
    idle_pass(&store, 1).await?;
    until_counts(&store, |counts| !counts.truncate_pending).await?;

    // The back-off doubles after each stop: 60 s, 120 s, then 240 s. Each
    // wait is for `skips`, which the writer counts after it starts the next
    // interval; `budget_stops` grows before that, so a clock set after it
    // could start the interval late.
    set_compaction_clock(&store, Duration::from_secs(61));
    let counts = until_counts(&store, |counts| counts.skips == 1).await?;
    assert_eq!(counts.budget_stops, 2);
    assert_eq!(counts.over_budget_warnings, 0, "no warning at 2 stops");
    set_compaction_clock(&store, Duration::from_secs(61 + 121));
    let counts = until_counts(&store, |counts| counts.skips == 2).await?;
    assert_eq!(counts.budget_stops, 3);
    assert_eq!(
        counts.over_budget_warnings, 1,
        "the third stop in a row logs the maintenance warning"
    );
    assert_eq!(counts.runs, 0);
    assert!(vacuum_marker(&path)?, "the marker stays");
    set_compaction_clock(&store, Duration::from_secs(61 + 121 + 241));
    let counts = idle_pass(&store, 2).await?;
    assert_eq!(
        (counts.skips, counts.budget_stops, counts.runs),
        (2, 3, 0),
        "no fourth try after 3 budget stops and writes do not wait"
    );
    drop(store);
    assert!(
        vacuum_marker(&path)?,
        "the marker survives a crash after the third stop"
    );
    let reopened = SqliteStore::open(&path)?;
    assert!(!vacuum_marker(&path)?, "the next start clears the marker");
    assert_eq!(free_pages(&path)?, 0, "the next start compacts");
    reopened.close().await?;
    Ok(())
}

/// Store contract: the maintenance warning counts every
/// `VACUUM` attempt in a row that did not finish, a budget stop or any other
/// error, and only a finished `VACUUM` resets that count. Two stops, one I/O
/// error and one stop give the warning at the fourth attempt, with
/// `unfinished` = 4 and `stops` = 3.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_between_budget_stops_keeps_the_unfinished_run() -> TestResult {
    use board_store_sqlite::test_support::{
        CompactionSetup, compaction_counts, fail_next_vacuum, open_with_compaction,
        set_compaction_clock, set_compaction_vacuum_budget,
    };
    use std::time::Duration;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("unfinished-run.db");
    marked_store_file(&path).await?;
    let store = open_with_compaction(
        &path,
        CompactionSetup {
            vacuum_budget: Some(Duration::ZERO),
            ..CompactionSetup::default()
        },
    )?;
    let counts = compaction_counts(&store);
    assert_eq!(
        (counts.unfinished, counts.budget_stops),
        (1, 1),
        "a stop at open"
    );
    idle_pass(&store, 1).await?;
    until_counts(&store, |counts| !counts.truncate_pending).await?;

    // The same back-off as the stop-only test: 60 s, 120 s, then 240 s.
    set_compaction_clock(&store, Duration::from_secs(61));
    let counts = until_counts(&store, |counts| counts.skips == 1).await?;
    assert_eq!(
        (counts.unfinished, counts.budget_stops),
        (2, 2),
        "a second stop"
    );
    assert_eq!(counts.over_budget_warnings, 0);

    fail_next_vacuum(&store);
    set_compaction_clock(&store, Duration::from_secs(61 + 121));
    let counts = until_counts(&store, |counts| counts.skips == 2).await?;
    assert_eq!(
        (counts.unfinished, counts.budget_stops),
        (3, 2),
        "an I/O error is an unfinished attempt, not a budget stop"
    );
    assert_eq!(
        counts.over_budget_warnings, 0,
        "the warning comes at a budget stop"
    );

    set_compaction_clock(&store, Duration::from_secs(61 + 121 + 241));
    let counts = until_counts(&store, |counts| counts.skips == 3).await?;
    assert_eq!(
        (counts.unfinished, counts.budget_stops),
        (4, 3),
        "the error did not break the run of unfinished attempts"
    );
    assert_eq!(
        counts.over_budget_warnings, 1,
        "one warning, at unfinished = 4"
    );
    assert_eq!(counts.runs, 0);

    set_compaction_vacuum_budget(&store, None);
    set_compaction_clock(&store, Duration::from_secs(61 + 121 + 241 + 481));
    assert_eq!(idle_pass(&store, 2).await?.runs, 0, "writer stays stopped");
    store.close().await?;
    let reopened = SqliteStore::open(&path)?;
    assert!(!vacuum_marker(&path)?, "next start clears the marker");
    assert_eq!(free_pages(&path)?, 0);
    reopened.close().await?;
    Ok(())
}

/// Store contract: a checkpoint error at open does not
/// stop the open. The store opens with the marker kept, and the writer
/// truncates and compacts later.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_error_at_open_defers_the_compaction() -> TestResult {
    use board_store_sqlite::test_support::{
        CompactionSetup, OpenCheckpointFault, open_with_compaction,
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("open-checkpoint.db");
    marked_store_file(&path).await?;
    let store = open_with_compaction(
        &path,
        CompactionSetup {
            open_checkpoint_fault: Some(OpenCheckpointFault::First),
            ..CompactionSetup::default()
        },
    )?;
    assert!(
        free_pages(&path)? > 0,
        "no VACUUM after the failed truncate"
    );
    assert!(vacuum_marker(&path)?, "the marker stays");
    compact_now(&store, &path, std::time::Duration::from_secs(30)).await?;
    assert_eq!(free_pages(&path)?, 0, "the writer compacts later");
    store.close().await?;
    Ok(())
}

/// Store contract: a checkpoint error after the marker
/// removal at open does not stop the open either. The `VACUUM` ran and the
/// marker is gone; the writer truncates the WAL later.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_error_after_the_marker_at_open_defers_the_truncate() -> TestResult {
    use board_store_sqlite::test_support::{
        CompactionSetup, OpenCheckpointFault, open_with_compaction,
    };
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("open-checkpoint-marker.db");
    marked_store_file(&path).await?;
    let store = open_with_compaction(
        &path,
        CompactionSetup {
            open_checkpoint_fault: Some(OpenCheckpointFault::AfterMarker),
            ..CompactionSetup::default()
        },
    )?;
    assert_eq!(free_pages(&path)?, 0, "the VACUUM ran at open");
    assert!(!vacuum_marker(&path)?, "the marker is gone");
    idle_pass(&store, 1).await?;
    until_counts(&store, |counts| !counts.truncate_pending).await?;
    assert_eq!(
        db_and_wal_bytes(&path)?.1,
        0,
        "the writer truncates the WAL"
    );
    store.close().await?;
    Ok(())
}

/// Store contract: `compact_pending` never migrates, leaves an unmarked store
/// untouched, returns `false` when stopped at its budget, and clears the marker
/// once `VACUUM` and WAL truncation finish.
#[tokio::test(flavor = "multi_thread")]
async fn compact_pending_respects_schema_marker_and_budget() -> TestResult {
    use board_store_sqlite::compact_pending;
    let lim = std::time::Duration::from_secs(60);
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("compact-cmd.db");
    marked_store_file(&path).await?;
    let ver: u32 =
        Connection::open(&path)?.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Connection::open(&path)?.pragma_update(None, "user_version", ver - 1)?;
    assert!(compact_pending(&path, lim).is_err());
    let after: u32 =
        Connection::open(&path)?.pragma_query_value(None, "user_version", |r| r.get(0))?;
    assert_eq!(after, ver - 1, "never migrates");
    Connection::open(&path)?.pragma_update(None, "user_version", ver)?;

    Connection::open(&path)?.execute("DELETE FROM meta WHERE key='vacuum_pending'", [])?;
    assert!(compact_pending(&path, lim)?);
    assert!(free_pages(&path)? > 0, "unmarked store unchanged");

    Connection::open(&path)?.execute(
        "INSERT INTO meta(key,value) VALUES('vacuum_pending','delete')",
        [],
    )?;
    assert!(!compact_pending(&path, std::time::Duration::ZERO)?);
    assert!(vacuum_marker(&path)?, "budget stop keeps marker");
    assert!(free_pages(&path)? > 0);

    assert!(compact_pending(&path, lim)?);
    assert!(!vacuum_marker(&path)?, "done clears marker");
    assert_eq!(free_pages(&path)?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn compact_pending_reports_true_cause_without_paths() -> TestResult {
    use board_store_sqlite::compact_pending;
    let lim = std::time::Duration::from_secs(60);
    let dir = tempfile::tempdir()?;
    let err = compact_pending(&dir.path().join("missing.db"), lim).unwrap_err();
    assert!(err.contains("unable to open database file"), "{err}");
    assert!(!err.contains("missing.db"), "{err}");

    let path = dir.path().join("compact-err.db");
    marked_store_file(&path).await?;
    let reader = Connection::open(&path)?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM meta;")?;
    assert_eq!(compact_pending(&path, lim).unwrap_err(), "WAL busy");
    drop(reader);

    let c = Connection::open(&path)?;
    let sql = "SELECT rootpage FROM sqlite_master WHERE name='kept'";
    let root: u32 = c.query_row(sql, [], |r| r.get(0))?;
    let page: u32 = c.pragma_query_value(None, "page_size", |r| r.get(0))?;
    drop(c);
    let mut bytes = std::fs::read(&path)?;
    let off = usize::try_from((root - 1) * page)?;
    bytes[off..off + 16].fill(0xFF);
    std::fs::write(&path, &bytes)?;
    let corrupt = compact_pending(&path, lim).unwrap_err();
    assert!(corrupt.contains("malformed"), "{corrupt}");
    assert!(!corrupt.contains("compact-err.db"), "{corrupt}");

    let no_meta = dir.path().join("no-meta.db");
    let cur = board_store_sqlite::SCHEMA_VERSION;
    Connection::open(&no_meta)?.pragma_update(None, "user_version", cur)?;
    assert_eq!(compact_pending(&no_meta, lim).unwrap_err(), "SQLite error");
    std::fs::write(&no_meta, b"not a sqlite file")?;
    let bad = compact_pending(&no_meta, lim).unwrap_err();
    assert!(bad.contains("file is not a database"), "{bad}");
    Ok(())
}

/// A token as `board` issues it, built at run time (no token in the source).
fn issued_token(seed: usize) -> String {
    let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
    let body: String = (0..52)
        .map(|k| char::from(alphabet[(k * 7 + seed) % alphabet.len()]))
        .collect();
    format!("bat_{body}")
}

/// Copies `board.db` (and its `-wal`, if any) from `from` into a new
/// folder, as an operator copies a database before a count.
fn copy_database(
    from: &std::path::Path,
) -> Result<(tempfile::TempDir, std::path::PathBuf), Box<dyn std::error::Error>> {
    let copy = tempfile::tempdir()?;
    let path = copy.path().join("board.db");
    std::fs::copy(from.join("board.db"), &path)?;
    if from.join("board.db-wal").exists() {
        std::fs::copy(from.join("board.db-wal"), copy.path().join("board.db-wal"))?;
    }
    Ok((copy, path))
}

/// Security boundary: the token count finds tokens that text stored before
/// the write-time guard holds, in each place, on a read-only copy; a clean
/// store counts 0 everywhere, file scan included. The count holds numbers
/// only.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_count_finds_stored_tokens_by_place_and_a_clean_store_has_none() -> TestResult {
    use board_store_sqlite::token_pass::{self, Handling};
    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut input = board_input("count-clean")?;
    input.description = "a board with no token".into();
    let board = store.create_board(&ctx, input).await?.value.board;
    let mut item = task_input(board.id, "a clean title")?;
    item.description = Description::parse("a clean description\n\nwith two blocks")?;
    let item = store.create_item(&ctx, item, None).await?.value.item;
    store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse("a clean comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store.close().await?;
    let (_clean_copy, clean) = copy_database(dir.path())?;
    let count = token_pass::count(&clean, &std::fs::metadata(&clean)?)?;
    assert_eq!(count.schema_version, SCHEMA_VERSION);
    assert!(count.absent.is_empty(), "absent: {:?}", count.absent);
    assert!(count.columns.iter().any(|column| column.scanned > 0));
    assert!(
        count.columns.iter().all(|column| column.matching == 0),
        "a clean store has a match"
    );
    assert_eq!(count.file_runs, 0, "a clean store has a match in its file");

    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let (title, description, comment, board_text) = (
        issued_token(1),
        issued_token(2),
        issued_token(3),
        issued_token(4),
    );
    // An agent name that has the token shape is counted in place 18 only:
    // its copy in `agents.data` is not profile text (place 17), and its
    // copies in item and comment JSON are not content (places 2 and 9).
    let name_token = issued_token(5);
    let named = WriteCtx {
        actor: fixture_actor(&store, &name_token, 12, 10).await?,
        ..ctx.clone()
    };
    // A delivery channel spec in an agent record is skipped (place 26),
    // as in the channel table.
    let channel_token = issued_token(6);
    store
        .register_agent(
            &WriteCtx {
                actor: ActorRef::LocalAdmin,
                ..ctx.clone()
            },
            NewAgent {
                name: AgentName::parse("count-channel")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: vec![serde_json::from_value(serde_json::json!({
                    "kind": "exec",
                    "argv": ["/usr/bin/true", channel_token],
                    "timeout_secs": 30,
                    "content": "summary"
                }))?],
            },
            TokenDigest::new([13; 32]),
        )
        .await?;
    let mut input = board_input("count-tokens")?;
    input.description = format!("board {board_text}");
    let board = store.create_board(&ctx, input).await?.value.board;
    store
        .create_item(&ctx, task_input(board.id, &format!("title {title}"))?, None)
        .await?;
    // A clean title: only the JSON walk finds this token in `items.data`,
    // as the raw JSON writes the line break as two characters.
    let (head, tail) = description.split_at(20);
    let mut item = task_input(board.id, "a clean title")?;
    item.description = Description::parse(&format!("keep\n\nsplit {head}\n{tail}"))?;
    let item = store.create_item(&ctx, item, None).await?.value.item;
    store
        .add_comment(
            &ctx,
            item.id,
            CommentBody::parse(&format!("comment {comment}"))?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store.close().await?;
    let (_copy, copy) = copy_database(dir.path())?;
    let count = token_pass::count(&copy, &std::fs::metadata(&copy)?)?;
    let matching = |table: &str, column: &str| {
        count
            .columns
            .iter()
            .find(|counted| counted.table == table && counted.column == column)
            .map(|counted| counted.matching)
    };
    assert_eq!(matching("items", "title"), Some(1));
    // The description's token spans one line break, which the raw JSON
    // writes as two characters: only the JSON walk finds it in `data`.
    assert_eq!(matching("items", "description"), Some(1));
    assert_eq!(
        matching("items", "data"),
        Some(2),
        "the title and the split description"
    );
    assert_eq!(matching("items", "card"), Some(1));
    assert_eq!(matching("boards", "description"), Some(1));
    assert_eq!(matching("comments", "data"), Some(1));
    assert_eq!(matching("agents", "name"), Some(1));
    assert_eq!(
        matching("agents", "data"),
        Some(0),
        "the name or a channel spec counts in place 17"
    );
    assert!(matching("events", "data").is_some_and(|events| events >= 3));
    for counted in &count.columns {
        assert!(counted.bytes >= counted.matching * 56, "{counted:?}");
        assert!(
            !matches!(counted.handling, Handling::Skip(_)),
            "{counted:?}"
        );
    }
    assert!(count.file_runs >= 1, "the file scan finds no token");
    let report = format!("{count:?}");
    for token in [
        &title,
        &description,
        &comment,
        &board_text,
        &name_token,
        &channel_token,
    ] {
        assert!(!report.contains(token.as_str()), "the count holds a token");
    }

    // Clean text by the agent with the token-shaped name adds a match to
    // its name's copies (place 18) only, never to item or comment JSON.
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    store.join_board(&named, board.id).await?;
    let named_item = store
        .create_item(&named, task_input(board.id, "a clean item")?, None)
        .await?
        .value
        .item;
    store
        .add_comment(
            &named,
            named_item.id,
            CommentBody::parse("a clean reply")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    store.close().await?;
    let (_named_copy, named_copy) = copy_database(dir.path())?;
    let after = token_pass::count(&named_copy, &std::fs::metadata(&named_copy)?)?;
    let of = |count: &token_pass::Count, table: &str, column: &str| {
        count
            .columns
            .iter()
            .find(|counted| counted.table == table && counted.column == column)
            .map(|counted| counted.matching)
    };
    for (table, column, added) in [
        ("items", "data", 0),
        ("items", "card", 0),
        ("comments", "data", 0),
        ("items", "created_by_name", 1),
        ("comments", "author_name", 1),
    ] {
        let more = of(&after, table, column)
            .zip(of(&count, table, column))
            .and_then(|(after, before)| after.checked_sub(before));
        assert_eq!(more, Some(added), "{table}.{column}");
    }
    Ok(())
}

/// The token pass names every column of the schema that is not INTEGER: a
/// new table or column that it does not name makes the count refuse, so a
/// place that the pass would miss is found before it runs. Model rule M2
/// (every table by name): a table that the place list does not name makes
/// the count refuse, whatever its column types.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_pass_names_every_text_column() -> TestResult {
    use board_store_sqlite::token_pass;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    SqliteStore::open(&path)?.close().await?;
    let (_tables_copy, tables) = copy_database(dir.path())?;
    Connection::open(&tables)?.execute_batch("CREATE TABLE extra_ids (a INTEGER, b INTEGER);")?;
    let (_columns_copy, columns) = copy_database(dir.path())?;
    Connection::open(&columns)?.execute_batch("ALTER TABLE items ADD COLUMN extra_note;")?;
    let connection = Connection::open(&path)?;
    assert_eq!(
        token_pass::schema_drift(&connection)?,
        token_pass::Drift::default(),
        "every TEXT column is named once, and every named column exists"
    );
    // A generated column is a column too.
    connection.execute_batch(
        "CREATE TABLE extra (note TEXT, size INTEGER, shown TEXT AS (note) STORED); \
         ALTER TABLE items ADD COLUMN extra_note; \
         ALTER TABLE items ADD COLUMN extra_view TEXT AS (title) VIRTUAL;",
    )?;
    let mut unnamed = token_pass::schema_drift(&connection)?.unnamed;
    unnamed.sort();
    assert_eq!(
        unnamed,
        [
            "extra.note",
            "extra.shown",
            "items.extra_note",
            "items.extra_view"
        ]
    );
    drop(connection);
    // Each refusal is a fixed text: no table or column name.
    for (what, path, fixed) in [
        (
            "an extra table with only INTEGER columns",
            &tables,
            "refused: the database has tables this tool does not know; update the tool",
        ),
        (
            "an extra table with TEXT columns",
            &path,
            "refused: the database has tables this tool does not know; update the tool",
        ),
        (
            "an extra column",
            &columns,
            "refused: the database has columns this tool does not know; update the tool",
        ),
    ] {
        let refused = token_pass::count(path, &std::fs::metadata(path)?)
            .err()
            .ok_or(what)?;
        assert_eq!(refused.to_string(), fixed, "{what}");
    }
    Ok(())
}

/// Security boundary, model rule M1 (the copy is self-contained): the count
/// refuses a copy with a file next to it that SQLite would read (a
/// `-journal`, which can be a hot rollback journal, or a `-shm`), and a
/// copy whose sidecar files it cannot check (an error other than "not
/// found"). The immutable read skips such a file and can count zero for
/// text that the copy holds (M4). Each refusal is a fixed text.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_count_refuses_a_copy_that_is_not_self_contained() -> TestResult {
    use board_store_sqlite::token_pass;
    let dir = tempfile::tempdir()?;
    SqliteStore::open(&dir.path().join("board.db"))?
        .close()
        .await?;
    let sidecar = "refused: the copy has a -wal, -journal or -shm file next to it; take the \
                   copy with the SQLite online backup (.backup), which leaves none";
    let mut counted = Vec::new();
    for suffix in ["-journal", "-shm"] {
        let (_copy_dir, copy) = copy_database(dir.path())?;
        let mut name = copy.clone().into_os_string();
        name.push(suffix);
        std::fs::write(&name, b"")?;
        match token_pass::count(&copy, &std::fs::metadata(&copy)?) {
            Err(refused) if refused.to_string() == sidecar => {}
            _ => counted.push(suffix),
        }
    }
    // A copy name of 255 bytes: each sidecar name is too long to look up,
    // an error that is not "not found".
    let (copy_dir, copy) = copy_database(dir.path())?;
    let long = copy_dir.path().join(format!("{}.db", "c".repeat(252)));
    std::fs::rename(&copy, &long)?;
    match token_pass::count(&long, &std::fs::metadata(&long)?) {
        Err(refused)
            if refused.to_string()
                == "refused: cannot check for a -wal, -journal or -shm file next to the copy" => {}
        _ => counted.push("a sidecar that cannot be checked"),
    }
    assert!(counted.is_empty(), "counted: {counted:?}");
    Ok(())
}

/// Security boundary, model rule M3 (identity on the opened descriptor):
/// the count reads only the file that the caller checked. When the path
/// names another file at the open (a path changed after the check), the
/// count refuses with a fixed text before it reads the file.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_count_reads_only_the_checked_file() -> TestResult {
    use board_store_sqlite::token_pass;
    let dir = tempfile::tempdir()?;
    SqliteStore::open(&dir.path().join("board.db"))?
        .close()
        .await?;
    let (_checked_copy, checked) = copy_database(dir.path())?;
    let (_other_copy, other) = copy_database(dir.path())?;
    let refused = token_pass::count(&other, &std::fs::metadata(&checked)?)
        .err()
        .ok_or("the count read a file that was not checked")?;
    assert_eq!(
        refused.to_string(),
        "refused: the database copy changed after it was checked; count it again"
    );
    Ok(())
}

/// Security boundary: the count of a clean `.backup` copy of a WAL-mode
/// database makes no file next to the copy, so a second count of the same
/// copy runs and gives the same numbers.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_count_makes_no_sidecar_file_and_counts_a_copy_twice() -> TestResult {
    use board_store_sqlite::token_pass;
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("board.db");
    let store = SqliteStore::open(&source)?;
    let ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store
        .create_item(
            &ctx,
            task_input(
                store
                    .create_board(&ctx, board_input("count-twice")?)
                    .await?
                    .value
                    .board
                    .id,
                &format!("title {}", issued_token(7)),
            )?,
            None,
        )
        .await?;
    store.close().await?;
    let copy_dir = tempfile::tempdir()?;
    // URI characters in the folder name stay part of the path.
    let folder = copy_dir.path().join("a copy ?#%41");
    std::fs::create_dir(&folder)?;
    let copy = folder.join("board.db");
    Connection::open(&source)?.backup(
        rusqlite::MAIN_DB,
        &copy,
        None::<fn(rusqlite::backup::Progress)>,
    )?;
    let header = std::fs::read(&copy)?;
    assert_eq!(header[18..20], [2, 2], "the backup is not in WAL mode");
    let files = || -> std::io::Result<Vec<std::ffi::OsString>> {
        let mut names = std::fs::read_dir(&folder)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    };
    let before = files()?;
    let first = token_pass::count(&copy, &std::fs::metadata(&copy)?)?;
    assert_eq!(files()?, before, "the count made a file next to the copy");
    let second = token_pass::count(&copy, &std::fs::metadata(&copy)?)?;
    assert_eq!(first, second);
    assert!(first.columns.iter().any(|column| column.matching > 0));
    Ok(())
}

/// Security boundary: the token count reads only a board database that it
/// knows, and never a copy with a `-wal` file (SQLite can make a `-shm`
/// file beside it). Each refusal is a fixed text, with no path.
#[tokio::test(flavor = "multi_thread")]
async fn the_token_count_refuses_a_wal_copy_and_a_file_that_is_not_a_board_database() -> TestResult
{
    use board_store_sqlite::token_pass;
    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    test_actor(&store).await?;
    // A copy of a live database: its -wal comes too.
    let (_wal_copy, wal) = copy_database(dir.path())?;
    store.close().await?;
    assert!(wal.with_file_name("board.db-wal").exists(), "no -wal");
    let refused = token_pass::count(&wal, &std::fs::metadata(&wal)?)
        .err()
        .ok_or("the count read a -wal copy")?;
    assert!(
        !wal.with_file_name("board.db-shm").exists(),
        "the count made a -shm"
    );
    assert_eq!(
        refused.to_string(),
        "refused: the copy has a -wal, -journal or -shm file next to it; take the copy \
         with the SQLite online backup (.backup), which leaves none"
    );

    let other = tempfile::tempdir()?;
    let empty = other.path().join("empty.db");
    std::fs::write(&empty, b"")?;
    let foreign = other.path().join("foreign.db");
    Connection::open(&foreign)?.execute_batch(
        "PRAGMA user_version=7; CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT);",
    )?;
    let (_newer_copy, newer) = copy_database(dir.path())?;
    Connection::open(&newer)?.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
    // Board metadata with no board tables, and a copy without one table.
    let (_meta_copy, meta_only) = copy_database(dir.path())?;
    let bare = other.path().join("meta-only.db");
    let connection = Connection::open(&bare)?;
    connection.execute("ATTACH ?1 AS source", [meta_only.to_str().ok_or("path")?])?;
    connection.execute_batch(&format!(
        "CREATE TABLE meta AS SELECT * FROM source.meta; DETACH source; \
         PRAGMA user_version={SCHEMA_VERSION};"
    ))?;
    drop(connection);
    let (_short_copy, short) = copy_database(dir.path())?;
    Connection::open(&short)?.execute_batch("DROP TABLE task_deps;")?;
    for (what, path) in [
        ("an empty file", &empty),
        ("a file that is not a board database", &foreign),
        ("a newer schema", &newer),
        ("board metadata with no board tables", &bare),
        ("a copy without a board table", &short),
    ] {
        let refused = token_pass::count(path, &std::fs::metadata(path)?)
            .err()
            .ok_or(what)?;
        assert_eq!(
            refused.to_string(),
            "refused: the file is not a board database of a schema version this tool knows",
            "{what}"
        );
    }

    // A named pipe is refused before any read: no open blocks on it.
    let pipe = other.path().join("pipe.db");
    nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU)?;
    let (send, receive) = std::sync::mpsc::channel();
    let reader = pipe.clone();
    let approved = std::fs::metadata(&pipe)?;
    std::thread::spawn(move || {
        let _ = send.send(
            token_pass::count(&reader, &approved)
                .err()
                .map(|e| e.to_string()),
        );
    });
    let refused = receive.recv_timeout(std::time::Duration::from_secs(5));
    if refused.is_err() {
        // Free the blocked count: a non-blocking open of the write end, so
        // this open itself never blocks.
        use std::os::unix::fs::OpenOptionsExt as _;
        drop(
            std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
                .open(&pipe),
        );
    }
    assert_eq!(
        refused.ok().flatten().as_deref(),
        Some("refused: the database copy is not a regular file"),
        "a named pipe"
    );
    Ok(())
}

/// The erase syncs the WAL file that SQLite writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_wal_sync_covers_the_wal_file_that_sqlite_writes() -> TestResult {
    let dir = tempfile::tempdir()?;
    let real = dir.path().join("real");
    let links = dir.path().join("links");
    std::fs::create_dir(&real)?;
    std::fs::create_dir(&links)?;
    std::fs::File::create(real.join("board.db"))?;
    let link = links.join("board.db");
    std::os::unix::fs::symlink(real.join("board.db"), &link)?;
    let store: Arc<dyn Store> =
        Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&link)).await??);
    board_store::conformance::attachment_usage_contract(Arc::clone(&store)).await?;
    assert!(
        real.join("board.db-wal").exists(),
        "SQLite writes its WAL next to the resolved database file"
    );
    drop(store);
    Ok(())
}

#[test]
fn wal_path_keeps_non_utf8_bytes() {
    use std::os::unix::ffi::OsStrExt as _;

    let path = board_store_sqlite::test_support::wal_path_of(b"/tmp/d\xff/board.db");
    assert_eq!(path.as_os_str().as_bytes(), b"/tmp/d\xff/board.db-wal");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wal_sync_uses_os_path_bytes() -> TestResult {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

    let temp = tempfile::tempdir()?;
    let dir = temp.path().join(OsStr::from_bytes(b"d\xff"));
    std::fs::create_dir(&dir)?;
    let path = dir.join("board.db");
    let store: Arc<dyn Store> =
        Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??);
    board_store::conformance::attachment_usage_contract(store).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listing_pending_blob_erasures_does_not_sync_the_wal() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("board.db");
    let store = tokio::task::spawn_blocking(move || SqliteStore::open(&path)).await??;
    let key = "pending-key".to_owned();
    store.record_blob_erasure(key.clone()).await?;
    board_store_sqlite::test_support::fail_wal_sync(&store, true);
    assert_eq!(store.pending_blob_erasures().await?, vec![key]);
    assert!(matches!(
        store.checked_blob_erasures().await,
        Err(StoreError::Unavailable(message)) if message == "the erasure records are not on disk yet"
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_answer_wait_checks_stored_result_on_both_replay_paths() -> TestResult {
    const EXPECTED_REFUSAL: &str = "the stored wait text cannot be used again";
    let refused_text = format!("bat_{}", "a".repeat(52));
    assert!(
        board_core::holds_token(&refused_text),
        "replayed_answer_wait: fixture has the refused shape"
    );

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("answer-replay.db");
    let store = SqliteStore::open(&path)?;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let asker_agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("answer-replay-asker")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([31; 32]),
        )
        .await?
        .value;
    let target_agent = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("answer-replay-target")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([32; 32]),
        )
        .await?
        .value;
    let target_id = target_agent.id;
    let asker_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&asker_agent),
            token_digest: TokenDigest::new([31; 32]),
        },
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let target_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&target_agent),
            token_digest: TokenDigest::new([32; 32]),
        },
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &asker_ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("answer-replay")?,
                name: "Answer replay".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    store.join_board(&target_ctx, board.id).await?;

    let new_task = |title: &str| -> Result<NewItem, Box<dyn std::error::Error>> {
        Ok(NewItem {
            appearance: board_core::appearance::ProjectAppearance::default(),
            estimate: None,
            due: None,
            creator_level: None,
            board: board.id,
            kind: ItemKind::Task,
            title: ItemTitle::parse(title)?,
            description: Description::empty(),
            status: None,
            position: Position::Bottom,
            owner: None,
            subscribers: Vec::new(),
            priority: Priority::None,
            labels: Vec::new(),
            create_missing: false,
            links: Vec::new(),
            fields: board_core::ItemFields::new(),
            pull_requests: Vec::new(),
            key: None,
            project: None,
            parent: None,
            dependencies: Vec::new(),
        })
    };
    let clean_task = store
        .create_item(&asker_ctx, new_task("Clean answer replay")?, None)
        .await?
        .value
        .item;
    let active_task = store
        .create_item(&asker_ctx, new_task("Active answer replay")?, None)
        .await?
        .value
        .item;
    let (questions, rendered) =
        board_core::render_wait_questions(vec![board_core::WaitQuestion {
            id: "choice".to_owned(),
            header: "Choice".to_owned(),
            question: "Pick one option".to_owned(),
            options: vec![board_core::WaitOption {
                label: "Safe option".to_owned(),
                description: None,
            }],
            multi_select: false,
            recommended: None,
            context: None,
        }])?;
    let clean_wait = store
        .set_waiting(
            &asker_ctx,
            clean_task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: rendered.clone(),
                questions: Some(questions.clone()),
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    let clean_key = board_core::IdempotencyKey::parse("answer-replay-clean")?;
    let clean_fp = board_core::Fingerprint::from_bytes([61; 32]);
    let clean_ctx = WriteCtx {
        actor: target_ctx.actor.clone(),
        now: Timestamp(20),
        idempotency: Some(Idempotency {
            key: clean_key.clone(),
            method: "answer_wait".into(),
            fingerprint: clean_fp.clone(),
        }),
        surface: None,
        client_session: None,
    };
    let clean_answer = board_core::AnswerWait {
        wait: clean_wait,
        answers: vec![board_core::WaitAnswer {
            question_id: "choice".to_owned(),
            selected: vec![0],
            freeform: None,
        }],
    };
    let clean_written = store
        .answer_wait(
            &clean_ctx,
            clean_task.id,
            clean_answer.clone(),
            Precondition::default(),
        )
        .await?;
    let active_wait = store
        .set_waiting(
            &asker_ctx,
            active_task.id,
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
    store.close().await?;

    let connection = Connection::open(&path)?;
    let (clean_result, clean_cursor, clean_inbox_cursor): (String, String, Option<String>) =
        connection.query_row(
            "SELECT result,cursor,inbox_cursor FROM idempotency WHERE agent=? AND key=?",
            params![target_id.to_string(), clean_key.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    let base_answered: board_store::WaitAnswered = serde_json::from_str(&clean_result)?;
    let rows = [
        ("label", 62_u8),
        ("body", 63),
        ("freeform", 64),
        ("author-name", 65),
        ("card-title", 66),
        ("card-key", 67),
        ("card-owner-name", 68),
    ];
    for (what, fp_byte) in rows {
        let mut mutated = base_answered.clone();
        match what {
            "label" => {
                let group = mutated
                    .comment
                    .structured
                    .as_mut()
                    .ok_or("label: missing structured")?;
                group.answers[0].selected[0].label = format!("option {refused_text}");
            }
            "body" => {
                mutated.comment.body = CommentBody::parse(&format!("body {refused_text}"))?;
            }
            "freeform" => {
                let group = mutated
                    .comment
                    .structured
                    .as_mut()
                    .ok_or("freeform: missing structured")?;
                group.answers[0].freeform = Some(format!("note {refused_text}"));
            }
            "author-name" => {
                mutated.comment.author.name = AgentName::parse(&refused_text)?;
            }
            "card-title" => {
                mutated.item.title = ItemTitle::parse(&format!("title {refused_text}"))?;
            }
            "card-key" => {
                mutated.item.key = Some(ItemKey::parse(&refused_text)?);
            }
            "card-owner-name" => {
                mutated.item.owner = Some(AgentRef {
                    name: AgentName::parse(&refused_text)?,
                    ..mutated.comment.author.clone()
                });
            }
            _ => return Err(format!("unexpected row {what}").into()),
        }
        let key = format!("answer-replay-{what}");
        let fp = board_core::Fingerprint::from_bytes([fp_byte; 32]);
        connection.execute(
            "INSERT INTO idempotency(agent,key,method,fingerprint,result,cursor,created_at,\
             inbox_cursor) VALUES(?,?,?,?,?,?,?,?)",
            params![
                target_id.to_string(),
                key,
                "answer_wait",
                fp.to_string(),
                serde_json::to_string(&mutated)?,
                &clean_cursor,
                20_i64,
                &clean_inbox_cursor,
            ],
        )?;
    }
    drop(connection);

    let reopened = SqliteStore::open(&path)?;
    let clean_lookup = reopened
        .lookup_idempotency(
            target_id,
            &clean_key,
            "answer_wait",
            &clean_fp,
            Timestamp(30),
        )
        .await?
        .ok_or("clean lookup: missing stored result")?;
    let clean_decoded: board_store::WaitAnswered = serde_json::from_value(clean_lookup.value)?;
    assert_eq!(
        clean_decoded.comment, clean_written.value.comment,
        "clean lookup: comment mismatch"
    );
    let clean_replay = reopened
        .answer_wait(
            &clean_ctx,
            clean_task.id,
            clean_answer,
            Precondition::default(),
        )
        .await?;
    assert!(
        clean_replay.replayed,
        "clean writer replay: expected replayed"
    );
    assert_eq!(
        clean_replay.value.comment, clean_written.value.comment,
        "clean writer replay: comment mismatch"
    );

    for (what, fp_byte) in rows {
        let key = board_core::IdempotencyKey::parse(&format!("answer-replay-{what}"))?;
        let fp = board_core::Fingerprint::from_bytes([fp_byte; 32]);
        let before_head = reopened.head().await?;
        let before_card = reopened.get_item(active_task.id).await?.value.card;

        match reopened
            .lookup_idempotency(target_id, &key, "answer_wait", &fp, Timestamp(30))
            .await
        {
            Err(StoreError::Invalid(message)) => {
                assert!(
                    !message.contains(&refused_text),
                    "{what} lookup: echoed stored text"
                );
                assert_eq!(
                    message, EXPECTED_REFUSAL,
                    "{what} lookup: unexpected refusal text"
                );
            }
            Ok(_) => return Err(format!("{what} lookup: accepted refused stored result").into()),
            Err(error) => return Err(format!("{what} lookup: unexpected error: {error}").into()),
        }

        let replay_ctx = WriteCtx {
            actor: target_ctx.actor.clone(),
            now: Timestamp(30),
            idempotency: Some(Idempotency {
                key,
                method: "answer_wait".into(),
                fingerprint: fp,
            }),
            surface: None,
            client_session: None,
        };
        match reopened
            .answer_wait(
                &replay_ctx,
                active_task.id,
                board_core::AnswerWait {
                    wait: active_wait,
                    answers: vec![board_core::WaitAnswer {
                        question_id: "choice".to_owned(),
                        selected: vec![0],
                        freeform: None,
                    }],
                },
                Precondition::default(),
            )
            .await
        {
            Err(StoreError::Invalid(message)) => {
                assert!(
                    !message.contains(&refused_text),
                    "{what} writer replay: echoed stored text"
                );
                assert_eq!(
                    message, EXPECTED_REFUSAL,
                    "{what} writer replay: unexpected refusal text"
                );
            }
            Ok(_) => {
                return Err(format!("{what} writer replay: accepted refused stored result").into());
            }
            Err(error) => {
                return Err(format!("{what} writer replay: unexpected error: {error}").into());
            }
        }
        assert_eq!(
            reopened.head().await?,
            before_head,
            "{what} writer replay: changed store head"
        );
        assert_eq!(
            reopened.get_item(active_task.id).await?.value.card,
            before_card,
            "{what} writer replay: changed active task"
        );
    }
    Ok(())
}

/// Polls a future once. A write puts its job in the writer queue on that
/// first poll; `unconstrained` keeps the task budget from ending the poll
/// early.
async fn poll_once<F: std::future::Future + ?Sized>(mut future: std::pin::Pin<&mut F>) {
    tokio::task::unconstrained(std::future::poll_fn(move |cx| {
        let _ = future.as_mut().poll(cx);
        std::task::Poll::Ready(())
    }))
    .await;
}

/// Writes queue behind a held writer while the writer clock is before a
/// delegate expiry. The clock then passes the expiry, and the writer runs
/// them: credential, admin, member and parent checks use the writer clock.
#[tokio::test(flavor = "multi_thread")]
async fn queued_writes_check_expiry_at_the_writer_clock() -> TestResult {
    use board_core::{AgentLookup, AgentPatch, BoardRole, ConflictReason};
    use std::future::Future;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{Mutex, mpsc};

    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(
        &dir.path().join("writer-clock-expiry.db"),
    )?);
    let clock = Arc::new(AtomicI64::new(10_000));
    let reader = Arc::clone(&clock);
    test_support::set_writer_clock(
        &store,
        Arc::new(move || Timestamp(reader.load(Ordering::SeqCst))),
    );
    let local = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(10_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let mut ctxs = Vec::new();
    for (name, ttl, byte) in [
        ("clock-owner", None, 91),
        ("clock-member", None, 92),
        ("clock-backup", Some(60), 93),
    ] {
        let digest = TokenDigest::new([byte; 32]);
        let new = NewAgent {
            name: AgentName::parse(name)?,
            parent: None,
            ttl_secs: ttl,
            kind: AgentKind::Agent,
            display_name: None,
            harness: None,
            harness_ref: None,
            delivery_channels: Vec::new(),
        };
        let agent = store.register_agent(&local, new, digest).await?.value;
        ctxs.push((
            agent.id,
            WriteCtx {
                actor: ActorRef::Agent {
                    agent: AgentRef::from(&agent),
                    token_digest: digest,
                },
                ..local.clone()
            },
        ));
    }
    let [
        (owner, owner_ctx),
        (member, member_ctx),
        (backup, backup_ctx),
    ] = <[_; 3]>::try_from(ctxs).map_err(|_| "three agents")?;
    let board = |slug: &str| -> TestResult<NewBoard> {
        Ok(NewBoard {
            slug: BoardSlug::parse(slug)?,
            name: slug.into(),
            description: String::new(),
            instructions: board_core::Instructions::empty(),
            icon: None,
            color: None,
            task_statuses: None,
            project_statuses: None,
        })
    };
    let shared = store
        .create_board(&owner_ctx, board("clock-shared")?)
        .await?
        .value
        .board
        .id;
    store
        .add_member(
            &owner_ctx,
            shared,
            AgentLookup::Id(backup),
            Some(BoardRole::Admin),
        )
        .await?;
    let handoff = store
        .create_board(&backup_ctx, board("clock-handoff")?)
        .await?
        .value
        .board
        .id;
    store.join_board(&member_ctx, handoff).await?;
    let third = store
        .create_board(&owner_ctx, board("clock-third")?)
        .await?
        .value
        .board
        .id;

    // The next commit holds the writer thread until the test releases it.
    let (entered, held) = mpsc::channel::<()>();
    let (release, released) = mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(Some((entered, released))));
    {
        let gate = Arc::clone(&gate);
        test_support::set_commit_probe(
            &store,
            Some(Arc::new(move |_, _| {
                let taken = gate.lock().ok().and_then(|mut slot| slot.take());
                if let Some((entered, released)) = taken {
                    let _ = entered.send(());
                    let _ = released.recv();
                }
            })),
        );
    }
    let holder = {
        let (store, ctx) = (Arc::clone(&store), owner_ctx.clone());
        tokio::spawn(async move {
            store
                .update_agent(
                    &ctx,
                    owner,
                    AgentPatch {
                        display_name: Some(Some("holds the writer".into())),
                        ..Default::default()
                    },
                )
                .await
        })
    };
    tokio::task::spawn_blocking(move || held.recv()).await??;
    let before = store.head().await?;
    let child = NewAgent {
        name: AgentName::parse("clock-child")?,
        parent: Some(AgentLookup::Id(backup)),
        ttl_secs: Some(60),
        kind: AgentKind::Agent,
        display_name: None,
        harness: None,
        harness_ref: None,
        delivery_channels: Vec::new(),
    };
    let (late, demoted, removed, added, registered) = {
        let queued = async {
            tokio::join!(
                store.update_agent(
                    &backup_ctx,
                    backup,
                    AgentPatch {
                        display_name: Some(Some("too late".into())),
                        ..Default::default()
                    },
                ),
                store.set_member_role(
                    &owner_ctx,
                    shared,
                    AgentLookup::Id(owner),
                    BoardRole::Member,
                ),
                store.remove_member(&local, handoff, AgentLookup::Id(backup), false),
                store.add_member(&owner_ctx, third, AgentLookup::Id(backup), None),
                store.register_agent(&local, child, TokenDigest::new([94; 32])),
            )
        };
        let mut queued = std::pin::pin!(queued);
        // One poll sends each write to the writer queue, at writer clock
        // 10 000.
        std::future::poll_fn(|cx| {
            assert!(queued.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        // The backup expires at 70 000. The request times stay at 10 000.
        clock.store(80_000, Ordering::SeqCst);
        release.send(())?;
        holder.await??;
        queued.await
    };
    test_support::set_commit_probe(&store, None);
    assert!(matches!(late, Err(StoreError::Unauthorized)), "{late:?}");
    assert!(
        matches!(&demoted, Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == shared),
        "{demoted:?}"
    );
    assert!(
        matches!(&removed, Err(StoreError::Conflict(ConflictReason::LastAdmin { board })) if *board == handoff),
        "{removed:?}"
    );
    assert!(matches!(added, Err(StoreError::Invalid(_))), "{added:?}");
    assert!(
        matches!(registered, Err(StoreError::Invalid(_))),
        "{registered:?}"
    );
    assert_eq!(
        store.head().await?,
        before,
        "refused writes append no event"
    );

    let swept = store
        .expire_agents(
            &WriteCtx {
                now: Timestamp(80_000),
                ..local
            },
            10,
        )
        .await?;
    assert!(swept.value.contains(&backup));
    let roles = store
        .list_members(handoff, PageRequest::first())
        .await?
        .items
        .iter()
        .map(|row| (row.agent.id, row.role))
        .collect::<Vec<_>>();
    assert_eq!(roles, vec![(member, BoardRole::Admin)]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_pick_check_uses_writer_clock() -> TestResult {
    const EXPIRED_TARGET_REFUSAL: &str = "owners, subscribers and waited-on agents must be active";
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("writer-clock.db");
    let store = SqliteStore::open(&path)?;
    let clock_now = Arc::new(std::sync::atomic::AtomicI64::new(10_000));
    let clock_reader = Arc::clone(&clock_now);
    test_support::set_writer_clock(
        &store,
        Arc::new(move || Timestamp(clock_reader.load(std::sync::atomic::Ordering::SeqCst))),
    );

    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(10_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let asker = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("clock-wait-asker")?,
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([41; 32]),
        )
        .await?
        .value;
    let target = store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse("clock-wait-target")?,
                parent: None,
                ttl_secs: Some(60),
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([42; 32]),
        )
        .await?
        .value;
    let target_id = target.id;
    let asker_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&asker),
            token_digest: TokenDigest::new([41; 32]),
        },
        now: Timestamp(20_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let target_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&target),
            token_digest: TokenDigest::new([42; 32]),
        },
        now: Timestamp(20_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(
            &asker_ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("writer-clock")?,
                name: "Writer clock".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    store.join_board(&target_ctx, board.id).await?;
    let task = store
        .create_item(
            &asker_ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse("Writer clock wait check")?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;

    // Writer clock before expiry (70_000): set_waiting and reactivate_wait both work.
    clock_now.store(50_000, std::sync::atomic::Ordering::SeqCst);
    let wait_id = store
        .set_waiting(
            &asker_ctx,
            task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: board_core::WaitingQuestion::parse("Before expiry?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?
        .value
        .wait_id;
    store
        .clear_waiting(&asker_ctx, task.id, wait_id, Precondition::default())
        .await?;
    let asker_mid = WriteCtx {
        now: Timestamp(30_000),
        ..asker_ctx.clone()
    };
    store
        .reactivate_wait(&asker_mid, task.id, wait_id, Precondition::default())
        .await?;
    store
        .clear_waiting(&asker_mid, task.id, wait_id, Precondition::default())
        .await?;

    // The writes are queued while the clock reads BEFORE the expiry; the clock
    // moves AFTER the expiry while they wait; the writer starts them later and
    // refuses both. A check that read the clock when the write was submitted
    // would accept them. The steps follow each other without a pause: the
    // commit probe says the writer is held, and the first poll of a write
    // puts its job in the queue.
    clock_now.store(50_000, std::sync::atomic::Ordering::SeqCst);
    let paused = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let held = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (paused, held) = (Arc::clone(&paused), Arc::clone(&held));
        let armed = std::sync::atomic::AtomicBool::new(true);
        test_support::set_commit_probe(
            &store,
            Some(Arc::new(move |_, _| {
                // The first commit holds the writer until the test releases it.
                if armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    held.store(true, std::sync::atomic::Ordering::SeqCst);
                    while paused.load(std::sync::atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                }
            })),
        );
    }
    let asker_before = WriteCtx {
        now: Timestamp(40_000),
        ..asker_ctx.clone()
    };
    let (held_write, set_refused, reactivate_refused) = {
        let hold = store.add_comment(
            &asker_ctx,
            task.id,
            CommentBody::parse("Holds the writer")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        );
        let set = store.set_waiting(
            &asker_before,
            task.id,
            board_core::SetWaiting {
                agent: target_id,
                question: board_core::WaitingQuestion::parse("After writer clock?")?,
                questions: None,
            },
            Precondition::default(),
        );
        let reactivate =
            store.reactivate_wait(&asker_before, task.id, wait_id, Precondition::default());
        tokio::pin!(hold, set, reactivate);
        poll_once(hold.as_mut()).await;
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while !held.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "the writer did not reach the commit probe")?;
        poll_once(set.as_mut()).await;
        poll_once(reactivate.as_mut()).await;
        clock_now.store(75_000, std::sync::atomic::Ordering::SeqCst);
        paused.store(false, std::sync::atomic::Ordering::SeqCst);
        tokio::join!(hold, set, reactivate)
    };
    held_write?;
    assert!(
        matches!(
            &set_refused,
            Err(StoreError::Invalid(message)) if message == EXPIRED_TARGET_REFUSAL
        ),
        "expected invalid refusal from set_waiting, got {set_refused:?}"
    );
    assert!(
        matches!(
            &reactivate_refused,
            Err(StoreError::Invalid(message)) if message == EXPIRED_TARGET_REFUSAL
        ),
        "expected invalid refusal from reactivate_wait, got {reactivate_refused:?}"
    );
    test_support::set_commit_probe(&store, None);
    store.close().await?;
    Ok(())
}

/// The notice of an expired wait target is frozen for delivery without the
/// item title, also when the title is the question; the notice of an ordinary
/// wait keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn wait_marker_notice_is_frozen_without_the_item_title() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("marker-title.db");
    let store = SqliteStore::open(&path)?;
    let base_now = Timestamp::now().0;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let register = |name: &'static str, ttl: Option<u64>, byte: u8| {
        let admin = admin.clone();
        let store = &store;
        async move {
            store
                .register_agent(
                    &admin,
                    NewAgent {
                        name: AgentName::parse(name)?,
                        parent: None,
                        ttl_secs: ttl,
                        kind: AgentKind::Agent,
                        display_name: None,
                        harness: None,
                        harness_ref: None,
                        delivery_channels: Vec::new(),
                    },
                    TokenDigest::new([byte; 32]),
                )
                .await
                .map(|written| written.value)
        }
    };
    let asker = register("title-asker", None, 81).await?;
    let target = register("title-target", Some(60), 82).await?;
    let asker_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&asker),
            token_digest: TokenDigest::new([81; 32]),
        },
        now: Timestamp(base_now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let target_ctx = WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(&target),
            token_digest: TokenDigest::new([82; 32]),
        },
        ..asker_ctx.clone()
    };
    let board = store
        .create_board(
            &asker_ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("marker-title")?,
                name: "Marker title".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    store.join_board(&target_ctx, board.id).await?;
    let question = "Which option should we use for this change?";
    let item = store
        .create_item(
            &asker_ctx,
            NewItem {
                appearance: board_core::appearance::ProjectAppearance::default(),
                estimate: None,
                due: None,
                creator_level: None,
                board: board.id,
                kind: ItemKind::Task,
                title: ItemTitle::parse(question)?,
                description: Description::empty(),
                status: None,
                position: Position::Bottom,
                owner: None,
                subscribers: Vec::new(),
                priority: Priority::None,
                labels: Vec::new(),
                create_missing: false,
                links: Vec::new(),
                fields: board_core::ItemFields::new(),
                pull_requests: Vec::new(),
                key: None,
                project: None,
                parent: None,
                dependencies: Vec::new(),
            },
            None,
        )
        .await?
        .value
        .item;
    store
        .set_waiting(
            &asker_ctx,
            item.id,
            board_core::SetWaiting {
                agent: target.id,
                question: board_core::WaitingQuestion::parse(question)?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    let sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now + 60_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    store.expire_agents(&sweep, 10).await?;

    let waiting_on = |agent| {
        let store = &store;
        async move {
            store
                .list_inbox(
                    agent,
                    board_store::InboxFilter {
                        topic: Some(board_core::Topic::WaitingOn),
                        ..board_store::InboxFilter::default()
                    },
                    PageRequest::first(),
                )
                .await
                .map(|page| page.items)
        }
    };
    let marker_notice = waiting_on(asker.id).await?;
    assert_eq!(marker_notice.len(), 1);
    let marker_seq = marker_notice[0]
        .reference
        .as_ref()
        .and_then(|reference| reference.seq);
    assert_eq!(
        marker_notice[0].reference.as_ref().and_then(|r| r.item),
        Some(item.id)
    );
    let ordinary_notice = waiting_on(target.id).await?;
    assert_eq!(ordinary_notice.len(), 1);
    let ordinary_seq = ordinary_notice[0]
        .reference
        .as_ref()
        .and_then(|reference| reference.seq);

    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let waiting_on_topic = Some(board_core::Topic::WaitingOn);
    assert!(test_support::hides_item_title(
        &conn,
        waiting_on_topic,
        marker_seq
    )?);
    assert!(!test_support::hides_item_title(
        &conn,
        waiting_on_topic,
        ordinary_seq
    )?);
    assert!(!test_support::hides_item_title(
        &conn,
        Some(board_core::Topic::Status),
        marker_seq
    )?);
    store.close().await?;
    Ok(())
}

fn marker_context(agent: &board_core::Agent, byte: u8, now: i64) -> WriteCtx {
    WriteCtx {
        actor: ActorRef::Agent {
            agent: AgentRef::from(agent),
            token_digest: TokenDigest::new([byte; 32]),
        },
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    }
}

async fn marker_agent(
    store: &SqliteStore,
    name: &str,
    ttl_secs: Option<u64>,
    byte: u8,
    now: i64,
) -> Result<board_core::Agent, Box<dyn std::error::Error>> {
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    Ok(store
        .register_agent(
            &admin,
            NewAgent {
                name: AgentName::parse(name)?,
                parent: None,
                ttl_secs,
                kind: AgentKind::Agent,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            },
            TokenDigest::new([byte; 32]),
        )
        .await?
        .value)
}

fn marker_new_item(
    board: board_core::BoardId,
    title: &str,
) -> Result<NewItem, Box<dyn std::error::Error>> {
    Ok(NewItem {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: None,
        due: None,
        creator_level: None,
        board,
        kind: ItemKind::Task,
        title: ItemTitle::parse(title)?,
        description: Description::empty(),
        status: None,
        position: Position::Bottom,
        owner: None,
        subscribers: Vec::new(),
        priority: Priority::None,
        labels: Vec::new(),
        create_missing: false,
        links: Vec::new(),
        fields: board_core::ItemFields::new(),
        pull_requests: Vec::new(),
        key: None,
        project: None,
        parent: None,
        dependencies: Vec::new(),
    })
}

/// The write of an expiry marker reads the card of the item and the asker
/// only. The marker of an item whose subscriber record is damaged still
/// commits, and the marker of an item whose stored data is damaged still
/// commits when the inbox of the asker is full. An ordinary event of an item
/// with a subscriber still notifies that subscriber.
#[tokio::test(flavor = "multi_thread")]
async fn wait_marker_reads_only_card_and_asker() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("marker-reads.db");
    let store = SqliteStore::open(&path)?;
    let base_now = Timestamp::now().0;
    let subscriber = marker_agent(&store, "reads-subscriber", None, 91, base_now).await?;
    let asker_a = marker_agent(&store, "reads-asker-a", None, 92, base_now).await?;
    let asker_b = marker_agent(&store, "reads-asker-b", None, 93, base_now).await?;
    let target_a = marker_agent(&store, "reads-target-a", Some(60), 94, base_now).await?;
    let target_b = marker_agent(&store, "reads-target-b", Some(120), 95, base_now).await?;
    let ctx_a = marker_context(&asker_a, 92, base_now + 1);
    let ctx_b = marker_context(&asker_b, 93, base_now + 1);
    let board = store
        .create_board(
            &ctx_a,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("marker-reads")?,
                name: "Marker reads".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    for (agent, byte) in [
        (&subscriber, 91),
        (&asker_b, 93),
        (&target_a, 94),
        (&target_b, 95),
    ] {
        store
            .join_board(&marker_context(agent, byte, base_now + 2), board.id)
            .await?;
    }
    let inbox_of = |agent: board_core::AgentId, topic: Option<board_core::Topic>| {
        let store = &store;
        async move {
            store
                .list_inbox(
                    agent,
                    board_store::InboxFilter {
                        topic,
                        ..board_store::InboxFilter::default()
                    },
                    PageRequest::first(),
                )
                .await
                .map(|page| page.items)
        }
    };

    // An ordinary event of an item with a subscriber notifies the subscriber.
    let plain = store
        .create_item(&ctx_a, marker_new_item(board.id, "Ordinary event")?, None)
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &ctx_a,
            plain.id,
            vec![subscriber.id],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let notices_before = inbox_of(subscriber.id, None).await?.len();
    store
        .add_comment(
            &ctx_b,
            plain.id,
            CommentBody::parse("An ordinary comment")?,
            CommentKind::Comment,
            None,
            Precondition::default(),
        )
        .await?;
    assert_eq!(
        inbox_of(subscriber.id, None).await?.len(),
        notices_before + 1,
        "an ordinary event still notifies the subscriber of the item"
    );

    // The subscriber record of the first item is damaged: the marker must not
    // read it.
    let item_a = store
        .create_item(&ctx_a, marker_new_item(board.id, "Subscribed wait")?, None)
        .await?
        .value
        .item;
    store
        .add_subscribers(
            &ctx_a,
            item_a.id,
            vec![subscriber.id],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    store
        .set_waiting(
            &ctx_a,
            item_a.id,
            board_core::SetWaiting {
                agent: target_a.id,
                question: board_core::WaitingQuestion::parse("Can you answer before expiry?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    // The inbox of the second asker is full and the stored data of the second
    // item is damaged: the overflow count needs no more than the board slug
    // and the item number.
    let item_b = store
        .create_item(&ctx_b, marker_new_item(board.id, "Full inbox wait")?, None)
        .await?
        .value
        .item;
    store
        .set_waiting(
            &ctx_b,
            item_b.id,
            board_core::SetWaiting {
                agent: target_b.id,
                question: board_core::WaitingQuestion::parse("Can you answer this too?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    {
        let connection = Connection::open(&path)?;
        connection.execute(
            "UPDATE agents SET data='damaged' WHERE id=?",
            [subscriber.id.to_string()],
        )?;
        connection.execute(
            "UPDATE agents SET unread_count=10500 WHERE id=?",
            [asker_b.id.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET data='damaged' WHERE id=?",
            [item_b.id.to_string()],
        )?;
    }

    let sweep_at = |offset: i64| WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now + offset),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let first = store
        .expire_agents(&sweep_at(61_000), 10)
        .await
        .map_err(|error| format!("sweep with a damaged subscriber record: {error}"))?;
    assert_eq!(first.value, vec![target_a.id]);
    let notices = inbox_of(asker_a.id, Some(board_core::Topic::WaitingOn)).await?;
    assert_eq!(notices.len(), 1, "the asker is notified once");
    assert_eq!(
        notices[0].reference.as_ref().and_then(|r| r.item),
        Some(item_a.id)
    );

    let second = store
        .expire_agents(&sweep_at(121_000), 10)
        .await
        .map_err(|error| format!("sweep with a full inbox and damaged item data: {error}"))?;
    assert_eq!(second.value, vec![target_b.id]);
    let connection =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let counted: (String, i64, i64) = connection.query_row(
        "SELECT board_slug,number,count FROM inbox_overflow_items WHERE recipient=? AND item=?",
        [asker_b.id.to_string(), item_b.id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(
        counted,
        ("marker-reads".to_owned(), i64::try_from(item_b.number)?, 1)
    );
    let wt = Some(board_core::Topic::InboxWarning);
    let w1 = inbox_of(asker_b.id, wt).await?;
    assert_eq!(w1.len(), 1);
    drop(connection);
    let sql = "UPDATE agents SET unread_count=8001 WHERE id=?";
    Connection::open(&path)?.execute(sql, [asker_b.id.to_string()])?;
    let msg = board_store::SendMessage {
        recipients: vec![asker_b.id],
        subject: None,
        body: board_core::MessageBody::parse("recross")?,
        reference: None,
        urgent: false,
    };
    store.send_message(&ctx_a, msg).await?;
    let w2 = inbox_of(asker_b.id, wt).await?;
    assert!(w2.len() == 1 && w2[0].id != w1[0].id);
    store.close().await?;
    Ok(())
}

/// The marker events stored for an item.
fn stored_markers(connection: &Connection, item: &str) -> Result<i64, rusqlite::Error> {
    connection.query_row(
        "SELECT count(*) FROM events e WHERE e.item_id=?1 AND e.kind='item_updated' \
         AND EXISTS (SELECT 1 FROM json_each(e.data,'$.changes') c \
                     WHERE json_extract(c.value,'$.target_expired')=1)",
        [item],
        |row| row.get(0),
    )
}

/// The messages stored for an item and one recipient.
fn stored_messages(
    connection: &Connection,
    item: &str,
    recipient: board_core::AgentId,
) -> Result<i64, rusqlite::Error> {
    connection.query_row(
        "SELECT count(*) FROM messages WHERE item=?1 AND recipient=?2",
        [item, &recipient.to_string()],
        |row| row.get(0),
    )
}

/// The unread count, the inbox sequence, the messages and the inbox events of
/// an agent.
fn inbox_state(
    connection: &Connection,
    agent: board_core::AgentId,
) -> Result<(i64, i64, i64, i64), rusqlite::Error> {
    connection.query_row(
        "SELECT unread_count,inbox_seq,\
         (SELECT count(*) FROM messages WHERE recipient=agents.id),\
         (SELECT count(*) FROM inbox_events WHERE recipient=agents.id) \
         FROM agents WHERE id=?1",
        [agent.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
}

/// No step of a marker stops the expiry sweep. One expiring agent has a wait
/// on each of five boards. On four of them one thing is damaged: the status
/// rows are missing, the card is unreadable, the slug is invalid, or the board
/// data is unreadable. The sweep still commits: the agent is disabled, it has
/// no membership, and each wait that can be shown gets its marker and one
/// notice. A wait whose card or board slug cannot be read is skipped and
/// leaves no event and no notice. The status rows and the board data are not
/// read for a marker, so those two waits are marked. A sixth wait has an asker
/// whose agent row is damaged: it is skipped, and no inbox event is published
/// for it.
#[tokio::test(flavor = "multi_thread")]
async fn wait_marker_never_fails_the_sweep() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("marker-never-fails.db");
    let store = SqliteStore::open(&path)?;
    let base_now = Timestamp::now().0;
    let asker = marker_agent(&store, "never-asker", None, 96, base_now).await?;
    let target = marker_agent(&store, "never-target", Some(60), 97, base_now).await?;
    let ctx = marker_context(&asker, 96, base_now + 1);
    let target_ctx = marker_context(&target, 97, base_now + 1);
    let mut cases = Vec::new();
    for (index, name) in ["control", "status", "card", "slug", "data"]
        .into_iter()
        .enumerate()
    {
        let board = store
            .create_board(
                &ctx,
                NewBoard {
                    instructions: board_core::Instructions::empty(),
                    project_statuses: None,
                    slug: BoardSlug::parse(&format!("never-{name}"))?,
                    name: format!("Never {name}"),
                    description: String::new(),
                    icon: None,
                    color: None,
                    task_statuses: None,
                },
            )
            .await?
            .value
            .board;
        store.join_board(&target_ctx, board.id).await?;
        let item = store
            .create_item(
                &ctx,
                marker_new_item(board.id, &format!("Never {name}"))?,
                None,
            )
            .await?
            .value
            .item;
        store
            .set_waiting(
                &ctx,
                item.id,
                board_core::SetWaiting {
                    agent: target.id,
                    question: board_core::WaitingQuestion::parse(&format!("Question {index}?"))?,
                    questions: None,
                },
                Precondition::default(),
            )
            .await?;
        cases.push((name, board.id, item.id));
    }
    {
        let connection = Connection::open(&path)?;
        for (name, board, item) in &cases {
            match *name {
                "status" => {
                    connection.pragma_update(None, "foreign_keys", false)?;
                    connection
                        .execute("DELETE FROM statuses WHERE board_id=?", [board.to_string()])?
                }
                "card" => connection.execute(
                    "UPDATE items SET card='damaged' WHERE id=?",
                    [item.to_string()],
                )?,
                "slug" => connection.execute(
                    "UPDATE boards SET slug='not a slug!' WHERE id=?",
                    [board.to_string()],
                )?,
                "data" => connection.execute(
                    "UPDATE boards SET data='damaged' WHERE id=?",
                    [board.to_string()],
                )?,
                _ => 0,
            };
        }
    }
    // A wait whose asker row is damaged is skipped and has no inbox event.
    let damaged_asker = marker_agent(&store, "never-asker-b", None, 98, base_now).await?;
    let damaged_ctx = marker_context(&damaged_asker, 98, base_now + 1);
    let damaged_board = store
        .create_board(
            &damaged_ctx,
            NewBoard {
                instructions: board_core::Instructions::empty(),
                project_statuses: None,
                slug: BoardSlug::parse("never-asker")?,
                name: "Never asker".into(),
                description: String::new(),
                icon: None,
                color: None,
                task_statuses: None,
            },
        )
        .await?
        .value
        .board;
    store.join_board(&target_ctx, damaged_board.id).await?;
    let damaged_item = store
        .create_item(
            &damaged_ctx,
            marker_new_item(damaged_board.id, "Never asker")?,
            None,
        )
        .await?
        .value
        .item;
    store
        .set_waiting(
            &damaged_ctx,
            damaged_item.id,
            board_core::SetWaiting {
                agent: target.id,
                question: board_core::WaitingQuestion::parse("Question asker?")?,
                questions: None,
            },
            Precondition::default(),
        )
        .await?;
    Connection::open(&path)?.execute(
        "UPDATE agents SET data='damaged' WHERE id=?",
        [damaged_asker.id.to_string()],
    )?;
    let damaged_before = inbox_state(&Connection::open(&path)?, damaged_asker.id)?;
    let mut inbox_feed = store.inbox_feed();
    let sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now + 61_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let swept = store
        .expire_agents(&sweep, 10)
        .await
        .map_err(|error| format!("a damaged row stopped the sweep: {error}"))?;
    assert_eq!(swept.value, vec![target.id]);
    // The feed holds every event of the commit before the call returns.
    let mut published = Vec::new();
    while let Ok(Ok(event)) =
        tokio::time::timeout(std::time::Duration::ZERO, inbox_feed.recv()).await
    {
        published.push(event.recipient);
    }
    assert!(
        !published.contains(&damaged_asker.id),
        "a skipped wait has no inbox event"
    );
    assert!(
        published.contains(&asker.id),
        "the notices of the other waits are published"
    );

    let connection =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let (state, memberships): (String, i64) = connection.query_row(
        "SELECT state,(SELECT count(*) FROM board_members WHERE agent_id=agents.id) \
         FROM agents WHERE id=?",
        [target.id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((state.as_str(), memberships), ("disabled", 0));
    // The rollback is durable: a skipped wait leaves no stored event, no
    // message, no inbox event and no change of the counters of its asker.
    assert_eq!(
        inbox_state(&connection, damaged_asker.id)?,
        damaged_before,
        "a skipped wait changes nothing for its asker"
    );
    for (name, _, item) in &cases {
        let shown = i64::from(!matches!(*name, "card" | "slug"));
        assert_eq!(
            stored_markers(&connection, &item.to_string())?,
            shown,
            "stored markers of the {name} wait"
        );
        assert_eq!(
            stored_messages(&connection, &item.to_string(), asker.id)?,
            shown,
            "stored messages of the {name} wait"
        );
    }
    assert_eq!(
        (
            stored_markers(&connection, &damaged_item.id.to_string())?,
            stored_messages(&connection, &damaged_item.id.to_string(), damaged_asker.id)?
        ),
        (0, 0),
        "a skipped wait has no stored marker and no message"
    );
    let marked: Vec<board_core::ItemId> = swept
        .events
        .iter()
        .filter_map(|event| match &event.body {
            board_core::EventBody::ItemUpdated {
                changes: Some(changes),
                item,
                ..
            } if changes.iter().any(|change| {
                matches!(
                    change,
                    board_core::ItemChange::WaitingOn {
                        target_expired: true,
                        ..
                    }
                )
            }) =>
            {
                Some(item.id)
            }
            _ => None,
        })
        .collect();
    let notified: Vec<board_core::ItemId> = store
        .list_inbox(
            asker.id,
            board_store::InboxFilter {
                topic: Some(board_core::Topic::WaitingOn),
                ..board_store::InboxFilter::default()
            },
            PageRequest::first(),
        )
        .await?
        .items
        .iter()
        .filter_map(|notice| notice.reference.as_ref().and_then(|r| r.item))
        .collect();
    for (name, _, item) in &cases {
        let shown = !matches!(*name, "card" | "slug");
        assert_eq!(
            marked.contains(item),
            shown,
            "the marker of the {name} wait: expected {shown}"
        );
        assert_eq!(
            notified.contains(item),
            shown,
            "the notice of the {name} wait: expected {shown}"
        );
    }
    assert_eq!(marked.len(), 3);
    assert_eq!(notified.len(), 3);
    assert!(
        !swept
            .events
            .iter()
            .any(|event| event.item == Some(damaged_item.id)),
        "the skipped wait has no event"
    );
    drop(connection);
    store.close().await?;
    Ok(())
}

/// The marker pass reads each wait row on its own and checks it against its
/// card. One expiring agent has thirteen waits: each wait whose row or card
/// does not match is skipped and leaves nothing stored; the three valid waits,
/// around the others, each get one marker and one message, in the order the
/// waits began.
#[tokio::test(flavor = "multi_thread")]
async fn wait_marker_checks_each_wait_row() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("marker-rows.db");
    let store = SqliteStore::open(&path)?;
    let base_now = Timestamp::now().0;
    let asker = marker_agent(&store, "rows-asker", None, 101, base_now).await?;
    let target = marker_agent(&store, "rows-target", Some(60), 102, base_now).await?;
    let other = marker_agent(&store, "rows-other", None, 103, base_now).await?;
    let ctx = marker_context(&asker, 101, base_now + 1);
    let target_ctx = marker_context(&target, 102, base_now + 1);
    let new_board = |slug: &str| -> Result<NewBoard, Box<dyn std::error::Error>> {
        Ok(NewBoard {
            instructions: board_core::Instructions::empty(),
            project_statuses: None,
            slug: BoardSlug::parse(slug)?,
            name: slug.into(),
            description: String::new(),
            icon: None,
            color: None,
            task_statuses: None,
        })
    };
    let board = store
        .create_board(&ctx, new_board("rows-board")?)
        .await?
        .value
        .board;
    let elsewhere = store
        .create_board(&ctx, new_board("rows-elsewhere")?)
        .await?
        .value
        .board;
    store.join_board(&target_ctx, board.id).await?;
    let names = [
        "first",
        "bad-id",
        "null-id",
        "second",
        "blob-id",
        "other-target",
        "no-wait",
        "other-board",
        "other-item",
        "other-asker",
        "other-question",
        "other-start",
        "third",
    ];
    let mut items = Vec::new();
    for (index, name) in names.into_iter().enumerate() {
        let item = store
            .create_item(&ctx, marker_new_item(board.id, name)?, None)
            .await?
            .value
            .item;
        let at = marker_context(&asker, 101, base_now + 10 + i64::try_from(index)?);
        store
            .set_waiting(
                &at,
                item.id,
                board_core::SetWaiting {
                    agent: target.id,
                    question: board_core::WaitingQuestion::parse(&format!("Question {name}?"))?,
                    questions: None,
                },
                Precondition::default(),
            )
            .await?;
        items.push((name, item.id));
    }
    let id_of = |name: &str| {
        items
            .iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, id)| *id)
    };
    {
        let connection = Connection::open(&path)?;
        connection.pragma_update(None, "foreign_keys", false)?;
        connection.execute(
            "UPDATE items SET card=json_set(card,'$.waiting_on.id',?,'$.waiting_on.name','rows-other') \
             WHERE id=?",
            [other.id.to_string(), id_of("other-target").ok_or("item")?.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET card=json_remove(card,'$.waiting_on') WHERE id=?",
            [id_of("no-wait").ok_or("item")?.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET card=json_set(card,'$.board_id',?) WHERE id=?",
            [
                elsewhere.id.to_string(),
                id_of("other-board").ok_or("item")?.to_string(),
            ],
        )?;
        connection.execute(
            "UPDATE items SET card=json_set(card,'$.id',?) WHERE id=?",
            [
                id_of("first").ok_or("item")?.to_string(),
                id_of("other-item").ok_or("item")?.to_string(),
            ],
        )?;
        connection.execute(
            "UPDATE items SET waiting_by=? WHERE id=?",
            [
                other.id.to_string(),
                id_of("other-asker").ok_or("item")?.to_string(),
            ],
        )?;
        connection.execute(
            "UPDATE items SET waiting_question='Another question?' WHERE id=?",
            [id_of("other-question").ok_or("item")?.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET waiting_since=waiting_since+1000 WHERE id=?",
            [id_of("other-start").ok_or("item")?.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET id='not an id' WHERE id=?",
            [id_of("bad-id").ok_or("item")?.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET id=NULL WHERE id=?",
            [id_of("null-id").ok_or("item")?.to_string()],
        )?;
        connection.execute(
            "UPDATE items SET id=x'0102' WHERE id=?",
            [id_of("blob-id").ok_or("item")?.to_string()],
        )?;
    }
    let sweep = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(base_now + 61_000),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let swept = store
        .expire_agents(&sweep, 10)
        .await
        .map_err(|error| format!("a damaged wait row stopped the sweep: {error}"))?;
    assert_eq!(swept.value, vec![target.id]);
    let marked: Vec<board_core::ItemId> = swept
        .events
        .iter()
        .filter_map(|event| match &event.body {
            board_core::EventBody::ItemUpdated {
                changes: Some(changes),
                item,
                ..
            } if changes.iter().any(|change| {
                matches!(
                    change,
                    board_core::ItemChange::WaitingOn {
                        target_expired: true,
                        ..
                    }
                )
            }) =>
            {
                Some(item.id)
            }
            _ => None,
        })
        .collect();
    let valid: Vec<board_core::ItemId> = ["first", "second", "third"]
        .into_iter()
        .filter_map(id_of)
        .collect();
    assert_eq!(
        marked, valid,
        "the valid waits get a marker, in the order the waits began"
    );
    let connection =
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    for (name, id) in &items {
        let shown = i64::from(matches!(*name, "first" | "second" | "third"));
        let stored = id.to_string();
        assert_eq!(
            stored_markers(&connection, &stored)?,
            shown,
            "stored markers of the {name} wait"
        );
        assert_eq!(
            stored_messages(&connection, &stored, asker.id)?,
            shown,
            "stored messages of the {name} wait"
        );
    }
    drop(connection);
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn hosted_keyed_retry_checks_expiry_at_the_store_clock() -> TestResult {
    use std::sync::atomic::{AtomicI64, Ordering};

    let dir = tempfile::tempdir()?;
    let store = Arc::new(SqliteStore::open(&dir.path().join("board.db"))?);
    let clock = Arc::new(AtomicI64::new(0));
    let reader = Arc::clone(&clock);
    test_support::set_writer_clock(
        &store,
        Arc::new(move || Timestamp(reader.load(Ordering::Relaxed))),
    );
    let store: Arc<dyn Store> = store;
    board_store::conformance::write_time_expiry_contract((store, clock)).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn item_waits_upgrade_preserves_waits_store_id_and_history() -> TestResult {
    use board_core::ConflictReason::WaitCleared;
    use board_core::WaitClearKind::{Cleared, Commented, Unknown, Withdrawn};
    use board_store::write_scope::{Target, run};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("waits-upgrade.db");
    let store = SqliteStore::open(&path)?;
    let asker = test_actor(&store).await?;
    let recipient = named_actor(&store, "upgrade-wait-target", 77).await?;
    let second_asker = named_actor(&store, "upgrade-wait-asker2", 78).await?;
    let recipient_id = recipient.id().ok_or("recipient id")?;
    let ctx = |actor: ActorRef, now: i64| WriteCtx {
        actor,
        now: Timestamp(now),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx(asker.clone(), 2), board_input("waits-upgrade")?)
        .await?
        .value
        .board;
    store
        .join_board(&ctx(second_asker.clone(), 3), board.id)
        .await?;
    let mut proj_in = task_input(board.id, "Waiting project")?;
    proj_in.kind = ItemKind::Project;
    let task_struct = store
        .create_item(
            &ctx(asker.clone(), 4),
            task_input(board.id, "Structured task")?,
            None,
        )
        .await?
        .value
        .item;
    let task_plain = store
        .create_item(
            &ctx(asker.clone(), 5),
            task_input(board.id, "Plain task")?,
            None,
        )
        .await?
        .value
        .item;
    let proj = store
        .create_item(&ctx(asker.clone(), 6), proj_in, None)
        .await?
        .value
        .item;
    let questions = vec![board_core::WaitQuestion {
        id: "q1".into(),
        header: "Choice".into(),
        question: "Pick one".into(),
        options: vec![board_core::WaitOption {
            label: "A".into(),
            description: Some("First choice".into()),
        }],
        multi_select: false,
        recommended: Some(0),
        context: Some("https://example.test/choices".into()),
    }];
    let wait_in = |q: &str, qs| -> Result<board_core::SetWaiting, Box<dyn std::error::Error>> {
        Ok(board_core::SetWaiting {
            agent: recipient_id,
            question: board_core::WaitingQuestion::parse(q)?,
            questions: qs,
        })
    };
    let w_struct = store
        .set_waiting(
            &ctx(asker.clone(), 10),
            task_struct.id,
            wait_in("placeholder", Some(questions))?,
            Precondition::default(),
        )
        .await?
        .value;
    let w_plain = store
        .set_waiting(
            &ctx(asker.clone(), 20),
            task_plain.id,
            wait_in("Pre-identity plain question", None)?,
            Precondition::default(),
        )
        .await?
        .value;
    let w_proj = store
        .set_waiting(
            &ctx(asker.clone(), 30),
            proj.id,
            wait_in("Project question", None)?,
            Precondition::default(),
        )
        .await?
        .value;
    let (head, store_id) = (store.head().await?, store.store_id());
    let struct_wait_id = w_struct.wait_id.ok_or("missing structured wait_id")?;
    store.close().await?;

    fixture_at_v45(&path)?;
    assert_eq!(
        board_store_sqlite::token_pass::count(&path, &std::fs::metadata(&path)?)?.schema_version,
        45
    );
    Connection::open(&path)?.execute(
        "UPDATE items SET card=json_remove(card,'$.wait_id'), data=json_remove(data,'$.wait_id') WHERE id=?1",
        [task_plain.id.to_string()],
    )?;
    let fixture = Connection::open(&path)?;
    let markers = fixture.execute(
        "UPDATE events SET data=json_set(data,'$.changes[0].target_expired',json('true'),\
         '$.changes[0].from',json_extract(data,'$.changes[0].to')) \
         WHERE item_id=? AND json_extract(data,'$.changes[0].field')='waiting_on'",
        [proj.id.to_string()],
    )?;
    assert_eq!(markers, 1);

    let legacy = dir.path().join("expiry-without-id.db");
    fixture.execute("VACUUM INTO ?", [legacy.to_str().ok_or("fixture path")?])?;
    Connection::open(&legacy)?.execute_batch(
        "UPDATE items SET card=json_remove(card,'$.wait_id'),data=json_remove(data,'$.wait_id') WHERE kind='project';
         UPDATE events SET data=json_remove(data,'$.changes[0].from.wait_id','$.changes[0].to.wait_id')
         WHERE json_extract(data,'$.changes[0].target_expired')=1",
    )?;
    let migrated = SqliteStore::open(&legacy)?;
    let expired = migrated
        .get_wait(proj.id)
        .await?
        .wait
        .ok_or("expired project wait")?;
    assert!(expired.target_expired);
    let expiry_copy = dir.path().join("expiry-copy.db");
    migrated.backup(&expiry_copy).await?;
    migrated.close().await?;
    downgrade_to_waits(&expiry_copy)?;
    assert_wait_refusal(
        &expiry_copy,
        "the upgrade must reproduce active wait expiry",
        46,
    )?;

    let mut sources = Vec::new();
    for card in [&w_struct, &w_plain, &w_proj] {
        let json: String = fixture.query_row(
            "SELECT card FROM items WHERE id=?",
            [card.id.to_string()],
            |row| row.get(0),
        )?;
        let source: board_core::ItemCard = serde_json::from_str(&json)?;
        assert_eq!(source.waiting_questions, card.waiting_questions);
        sources.push((source, card.waits[0].clone()));
    }
    let last: String = fixture.query_row(
        "SELECT max(id) FROM items WHERE waiting_on IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    let projections = || {
        fixture.query_row(
            "SELECT group_concat(hex(card)||':'||hex(data),',') FROM (SELECT card,data FROM items ORDER BY id)",
            [],
            |row| row.get::<_, String>(0),
        )
    };
    let mut diagnostics = Vec::new();
    for column in ["card", "data"] {
        let original: String = fixture.query_row(
            &format!("SELECT {column} FROM items WHERE id=?"),
            [&last],
            |row| row.get(0),
        )?;
        let expected =
            format!("cannot decode items.{column} for item {last} during wait migration");
        for (shape, value) in [
            ("shape", "'[]'"),
            ("blob", "X'7B7D'"),
            ("utf8", "CAST(X'FF' AS TEXT)"),
        ] {
            fixture.execute(
                &format!("UPDATE items SET {column}={value} WHERE id=?"),
                [&last],
            )?;
            let before = projections()?;
            if !matches!(SqliteStore::open(&path), Err(StoreError::Internal(message)) if message == expected)
            {
                diagnostics.push((column, shape));
            }
            let rolled_back: bool = fixture.query_row(
                "SELECT user_version=45 AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='item_waits') \
                 FROM pragma_user_version",
                [], |row| row.get(0),
            )?;
            assert!(rolled_back && projections()? == before);
            fixture.execute(
                &format!("UPDATE items SET {column}=? WHERE id=?"),
                [&original, &last],
            )?;
        }
    }
    assert!(
        diagnostics.is_empty(),
        "migration diagnostics: {diagnostics:?}"
    );

    let columns = dir.path().join("wait-from-columns.db");
    fixture.execute("VACUUM INTO ?", [columns.to_str().ok_or("fixture path")?])?;
    let changed = Connection::open(&columns)?.execute(
        "UPDATE items SET waiting_by=NULL,\
         card=json_remove(card,'$.waiting_on','$.waiting_by','$.waiting_question','$.waiting_since','$.wait_id'),\
         data=json_remove(data,'$.waiting_on','$.waiting_by','$.waiting_question','$.waiting_since','$.wait_id') \
         WHERE id=?",
        [task_plain.id.to_string()],
    )?;
    assert_eq!(changed, 1);
    let column_store = SqliteStore::open(&columns)?;
    let detail = column_store.get_item(task_plain.id).await?.value;
    let wait = column_store
        .get_wait(task_plain.id)
        .await?
        .wait
        .ok_or("wait from columns")?;
    assert_eq!(column_store.store_id(), store_id);
    assert_eq!(column_store.head().await?, head);
    assert_eq!(detail.card.version, w_plain.version);
    assert_eq!(wait.agent.id, recipient_id);
    assert_eq!(wait.asker, None);
    assert_eq!(Some(&wait.question), w_plain.waiting_question.as_ref());
    assert_eq!(wait.since, w_plain.waiting_since);
    assert_eq!(
        detail.card.waiting_on.as_ref(),
        Some(&wait.agent),
        "recipient from item column"
    );
    assert_eq!(detail.card.waiting_by, None);
    assert_eq!(detail.card.waiting_question, w_plain.waiting_question);
    assert_eq!(detail.card.waiting_since, wait.since);
    assert_eq!(detail.card.wait_id, Some(wait.wait_id));
    assert_eq!(detail.card.waits[0].wait_id, wait.wait_id);
    let column_copy = dir.path().join("column-copy.db");
    column_store.backup(&column_copy).await?;
    column_store.close().await?;
    fixture_at_v45(&column_copy)?;
    let again = SqliteStore::open(&column_copy)?;
    assert_eq!(again.get_wait(task_plain.id).await?.wait, Some(wait));
    again.close().await?;

    let upgraded = SqliteStore::open(&path)?;
    assert_eq!(upgraded.store_id(), store_id);
    assert_eq!(upgraded.head().await?, head);

    let mut plain = None;
    for (source, mut preview) in sources {
        let detail = upgraded.get_item(source.id).await?.value;
        let read = upgraded.get_wait(source.id).await?;
        let wait = read.wait.ok_or("migrated wait")?;
        assert_eq!(read.cursor, head);
        assert_eq!(detail.card.id, source.id);
        assert_eq!(detail.card.version, source.version);
        assert_eq!(detail.card.wait_id, Some(wait.wait_id));
        assert_eq!(wait.state, board_core::WaitState::Active);
        assert_eq!(Some(&wait.agent), source.waiting_on.as_ref());
        assert_eq!(wait.asker, source.waiting_by);
        assert_eq!(Some(&wait.question), source.waiting_question.as_ref());
        assert_eq!(wait.questions, source.waiting_questions);
        assert_eq!(wait.since, source.waiting_since);
        if source.id == task_plain.id {
            assert_eq!(source.wait_id, None);
            plain = Some(wait.wait_id);
            preview.wait_id = wait.wait_id;
        } else {
            assert_eq!(source.wait_id, Some(wait.wait_id));
        }
        preview.target_expired = source.id == proj.id;
        assert_eq!(wait.target_expired, preview.target_expired);
        assert_eq!(detail.card.waits, [preview]);
        assert_eq!(detail.active_waits, read.waits);
        assert_eq!(read.waits, [wait]);
    }
    let ranked = || {
        fixture.query_row(
            "SELECT count(*) FROM item_waits w INDEXED BY item_waits_active_agent_rank \
             JOIN items i ON i.id=w.item_id AND i.board_id=w.board_id AND i.number=w.item_number \
             AND i.waiting_by IS w.asker_id AND i.waiting_since=w.since AND i.waiting_question=w.question \
             WHERE w.state='active' AND w.agent_id=?",
            [recipient_id.to_string()],
            |row| row.get::<_, i64>(0),
        )
    };
    assert_eq!(ranked()?, 3);
    assert_eq!(
        fixture.query_row("SELECT count(*) FROM item_waits", [], |row| row
            .get::<_, i64>(0))?,
        3
    );

    let key: String = fixture.query_row(
        "SELECT group_concat(coalesce(name,'expression')) FROM (SELECT name FROM \
         pragma_index_info('item_waits_active_key') ORDER BY seqno) WHERE EXISTS(SELECT 1 FROM \
         pragma_index_list('item_waits') WHERE name='item_waits_active_key' AND [unique] AND partial)",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(key, "item_id,agent_id");
    let found = upgraded
        .find_items(
            board_store::FindItemsQuery {
                sort: board_core::ItemSort::Waiting,
                ..board_store::FindItemsQuery::from_search(board_store::ItemSearch {
                    waiting_on: Some(recipient_id),
                    ..board_store::ItemSearch::default()
                })
            },
            PageRequest::first(),
        )
        .await?;
    let found_ids: Vec<_> = found.items.iter().map(|c| c.id).collect();
    assert_eq!(found_ids, vec![task_struct.id, task_plain.id, proj.id]);
    assert_eq!(found.items[1].wait_id, plain);

    assert_eq!(ranked()?, 3);
    let second = ctx(second_asker, 40);
    let added = upgraded
        .set_waiting_with_replace(
            &second,
            task_struct.id,
            wait_in("Second asker question", None)?,
            None,
            Precondition::default(),
        )
        .await;
    assert!(
        matches!(added, Err(StoreError::Conflict(board_core::ConflictReason::WaitExists { wait_id, .. })) if wait_id == struct_wait_id)
    );
    assert_eq!(upgraded.head().await?, head);
    let writer = ctx(asker, 41);
    let pages = async |agent, prefer_board, expected: &[board_core::ItemId]| -> TestResult {
        let mut query = board_store::FindItemsQuery::from_search(board_store::ItemSearch {
            waiting_on: Some(agent),
            ..Default::default()
        });
        query.prefer_board = prefer_board;
        let all = upgraded
            .find_items(query.clone(), PageRequest::first())
            .await?;
        assert_eq!(
            all.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            expected
        );
        let mut after = None;
        for id in expected {
            let page = upgraded
                .find_items(query.clone(), PageRequest { limit: 1, after })
                .await?;
            assert_eq!(page.items.len(), 1);
            assert_eq!(page.items[0].id, *id);
            after = page.next;
        }
        assert!(after.is_none());
        Ok(())
    };
    pages(recipient_id, None, &found_ids).await?;
    pages(recipient_id, Some(board.id), &found_ids).await?;
    let reader = named_actor(&upgraded, "destination-reader", 79).await?;
    let viewer = reader.id().ok_or("reader")?;
    let dest = upgraded
        .create_board(&writer, board_input("wait-destination")?)
        .await?
        .value
        .board
        .id;
    let reader = ctx(reader, 42);
    let target = ctx(recipient, 43);
    upgraded.join_board(&reader, dest).await?;
    upgraded.join_board(&target, dest).await?;
    let structured = task_struct.id;
    let answer = |wait| board_core::AnswerWait {
        wait,
        answers: vec![board_core::WaitAnswer {
            question_id: "q1".into(),
            selected: vec![0],
            freeform: None,
        }],
    };
    let answer_path = dir.path().join("answer.db");
    upgraded.backup(&answer_path).await?;
    check_active_wait_guards(&answer_path)?;
    let answers = SqliteStore::open(&answer_path)?;
    let written = answers
        .answer_wait(
            &target,
            structured,
            answer(w_struct.wait_id),
            Precondition::default(),
        )
        .await?
        .value;
    let resolved = written.comment.structured.ok_or("structured answer")?;
    assert_eq!(written.comment.item_id, structured);
    assert_eq!(resolved.wait_id, struct_wait_id);
    assert_eq!(resolved.answers[0].selected[0].label, "A");
    assert_eq!(
        answers
            .get_wait(structured)
            .await?
            .wait
            .ok_or("answer")?
            .state,
        board_core::WaitState::Answered
    );
    answers
        .clear_waiting(&target, task_plain.id, plain, Precondition::default())
        .await?;
    let cursor = answers.head().await?;
    let compatible = dir.path().join("compatible.db");
    answers.backup(&compatible).await?;
    answers.close().await?;
    fixture_at_v45(&compatible)?;
    assert_eq!(
        Connection::open(&compatible)?
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
        45
    );
    for (index, (source, actor, expected)) in [
        (&compatible, target.actor.id(), Commented),
        (&compatible, writer.actor.id(), Withdrawn),
        (&compatible, None, Unknown),
        (&answer_path, target.actor.id(), Cleared),
        (&answer_path, writer.actor.id(), Withdrawn),
        (&answer_path, second.actor.id(), Unknown),
        (&answer_path, None, Unknown),
    ]
    .into_iter()
    .enumerate()
    {
        let sample = source.with_extension(format!("history-{index}.db"));
        Connection::open(source)?
            .execute("VACUUM INTO ?", [sample.to_str().ok_or("fixture path")?])?;
        let actor = actor.map(|id| id.to_string());
        let connection = Connection::open(&sample)?;
        let count = connection.execute(
            "UPDATE events SET actor=?1,data=json_remove(\
             CASE WHEN ?2 THEN data ELSE json_remove(data,'$.changes[0].comment') END,\
             '$.changes[0].answers','$.changes[0].clear_kind') \
             WHERE item_id=?3 AND kind='item_updated' AND json_extract(data,'$.changes[0].from.wait_id')=?4 \
             AND json_extract(data,'$.changes[0].answers') IS NOT NULL",
            params![
                actor,
                source == &compatible && matches!(expected, Commented | Unknown),
                structured.to_string(),
                struct_wait_id.to_string()
            ],
        )?;
        assert_eq!(count, 1, "structured answer event in {}", source.display());
        if source.as_path() == answer_path.as_path() {
            let changed = connection.execute(
                "UPDATE item_waits SET ended_by=?1,state='cleared',ended_comment=NULL,\
                 data=json_set(data,'$.clear_kind','cleared') WHERE wait_id=?2",
                params![actor, struct_wait_id.to_string()],
            )?;
            assert_eq!(changed, 1);
            let changed = connection.execute(
                "UPDATE events SET data=json_set(data,'$.changes[0].clear_kind','cleared') \
                 WHERE item_id=? AND json_extract(data,'$.changes[0].from.wait_id')=?",
                params![structured.to_string(), struct_wait_id.to_string()],
            )?;
            assert_eq!(changed, 1);
        }
        drop(connection);
        let history = SqliteStore::open(&sample)?;
        let read = history
            .get_wait(structured)
            .await?
            .wait
            .ok_or("wait history")?;
        assert_eq!(read.clear_kind, Some(expected), "wait history kind");
        let copy = sample.with_extension("check.db");
        history.backup(&copy).await?;
        downgrade_to_waits(&copy)?;
        let pre = Precondition::default();
        if matches!(expected, Commented | Cleared) {
            run_in_sqlite3_shell(&copy, &runbook_46_to_45()?)?;
            history
                .answer_wait(&target, structured, answer(w_struct.wait_id), pre)
                .await?;
        } else {
            assert_wait_refusal(&copy, "schema 45 must reproduce each ended wait", 46)?;
            let results = [
                history
                    .answer_wait(&target, structured, answer(w_struct.wait_id), pre)
                    .await
                    .err(),
                history
                    .reactivate_wait(&second, structured, w_struct.wait_id, pre)
                    .await
                    .err(),
            ];
            for result in results {
                assert!(matches!(
                    result,
                    Some(StoreError::Conflict(
                        board_core::ConflictReason::WaitCleared
                    ))
                ));
            }
            assert_eq!(history.head().await?, cursor);
            let result = history
                .reactivate_wait(&writer, structured, w_struct.wait_id, pre)
                .await;
            if expected == Withdrawn {
                assert_eq!(result?.value.wait_id, w_struct.wait_id);
            } else {
                assert!(matches!(
                    result,
                    Err(StoreError::Conflict(
                        board_core::ConflictReason::WaitCleared
                    ))
                ));
            }
        }
        history.close().await?;
    }
    let reopened = SqliteStore::open(&compatible)?;
    assert_eq!(reopened.head().await?, cursor);
    let answered = reopened.get_wait(structured).await?.wait.ok_or("answer")?;
    assert_eq!(answered.state, board_core::WaitState::Answered);
    assert_eq!(answered.wait_id, struct_wait_id);
    assert_eq!(answered.questions, w_struct.waiting_questions);
    let cleared = reopened
        .get_wait(task_plain.id)
        .await?
        .wait
        .ok_or("clear")?;
    assert_eq!(cleared.state, board_core::WaitState::Cleared);
    assert_eq!(Some(cleared.wait_id), plain);
    assert!(
        reopened
            .get_wait(proj.id)
            .await?
            .wait
            .ok_or("project")?
            .target_expired
    );
    reopened.close().await?;
    check_wait_downgrade_guards(
        &answer_path,
        recipient_id,
        writer.actor.id().ok_or("asker")?,
        second.actor.id().ok_or("member")?,
    )?;
    let projects = SqliteStore::open(&answer_path)?;
    let mut project = task_input(board.id, "Structured project")?;
    project.kind = ItemKind::Project;
    let project_id = projects
        .create_item(&writer, project, None)
        .await?
        .value
        .item
        .id;
    let project_wait = projects
        .set_waiting(
            &writer,
            project_id,
            wait_in("Choice", w_struct.waiting_questions.clone())?,
            Precondition::default(),
        )
        .await?
        .value;
    projects
        .clear_waiting(
            &target,
            project_id,
            project_wait.wait_id,
            Precondition::default(),
        )
        .await?;
    let project_copy = dir.path().join("project-copy.db");
    projects.backup(&project_copy).await?;
    projects.close().await?;
    downgrade_to_waits(&project_copy)?;
    assert_wait_refusal(&project_copy, "structured project waits must be absent", 46)?;
    for (item, wait) in [(task_plain.id, plain), (structured, w_struct.wait_id)] {
        upgraded
            .clear_waiting(&target, item, wait, Precondition::default())
            .await?;
    }
    let events_only = Connection::open(&path)?.execute(
        "DELETE FROM item_waits WHERE item_id=?",
        [structured.to_string()],
    )?;
    assert_eq!(events_only, 1);
    upgraded.set_admin_grants_only(true);
    for (item, id) in [(task_plain.id, plain), (structured, w_struct.wait_id)] {
        let reference = board_core::ItemRef::Id(item);
        let scope = Target::Item(reference.clone(), None);
        let same = upgraded
            .get_wait_for_member(&reference, None, recipient_id)
            .await?;
        assert_eq!(same.wait.ok_or("ended wait")?.wait_id, id.ok_or("wait id")?);
        upgraded
            .move_item_board(
                &ctx(ActorRef::LocalAdmin, 44),
                item,
                dest,
                None,
                None,
                None,
                Precondition::default(),
                u64::MAX,
            )
            .await?;
        let head = upgraded.head().await?;
        let card = upgraded.get_item(item).await?.value.card;
        let local = ctx(ActorRef::LocalAdmin, 45);
        let back = upgraded.reactivate_wait(&local, item, id, Precondition::default());
        assert!(matches!(back.await, Err(StoreError::Conflict(WaitCleared))));
        for wait in [None, id] {
            let filter = board_store::WaitFilter {
                wait,
                ..Default::default()
            };
            let read = upgraded
                .get_wait_filtered_for_member(&reference, None, filter, viewer)
                .await?;
            let restore = run(
                viewer,
                "reactivate_wait",
                scope.clone(),
                upgraded.reactivate_wait(&reader, item, wait, Precondition::default()),
            )
            .await;
            let hidden = read.wait.is_none() && read.waits.is_empty();
            let refused = matches!(
                restore,
                Err(StoreError::Conflict(
                    board_core::ConflictReason::WaitCleared
                ))
            );
            assert_eq!((hidden, refused), (true, true));
        }
        assert!(matches!(
            run(
                recipient_id,
                "answer_wait",
                scope,
                upgraded.answer_wait(&target, item, answer(id), Precondition::default())
            )
            .await,
            Err(StoreError::Conflict(
                board_core::ConflictReason::WaitCleared
            ))
        ));
        assert_eq!(upgraded.head().await?, head);
        assert_eq!(upgraded.get_item(item).await?.value.card, card);
        if item == task_plain.id {
            let moved = dir.path().join("moved-end.db");
            upgraded.backup(&moved).await?;
            downgrade_to_waits(&moved)?;
            assert_wait_refusal(&moved, "ended waits must match the current board", 46)?;
        }
    }
    assert_eq!(ranked()?, 1);
    let admin = ctx(
        ActorRef::LocalAdminOnBehalfOf {
            agent: w_plain.waiting_on.ok_or("recipient")?,
        },
        45,
    );
    upgraded.set_admin_grants_only(false);
    upgraded
        .reactivate_wait(&admin, task_plain.id, plain, Precondition::default())
        .await?;
    upgraded.set_admin_grants_only(true);
    assert_eq!(ranked()?, 2);
    pages(recipient_id, Some(dest), &[task_plain.id, proj.id]).await?;
    upgraded
        .move_item_board(
            &admin,
            task_plain.id,
            board.id,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;
    assert_eq!(ranked()?, 2);
    let copy = dir.path().join("waits-upgrade-clean.db");
    upgraded.backup(&copy).await?;
    let other = second.actor.id().ok_or("second recipient")?;
    upgraded
        .set_waiting_with_replace(
            &admin,
            proj.id,
            board_core::SetWaiting {
                agent: other,
                ..wait_in("Project status", None)?
            },
            None,
            Precondition::default(),
        )
        .await?;
    pages(recipient_id, None, &[proj.id, task_plain.id]).await?;
    pages(other, None, &[proj.id]).await?;
    upgraded.close().await?;
    downgrade_to_waits(&copy)?;
    assert_wait_refusal(&copy, "ended waits must match the current board", 46)?;
    assert_eq!(
        board_store_sqlite::token_pass::count(&copy, &std::fs::metadata(&copy)?)?.schema_version,
        46
    );
    Ok(())
}

#[tokio::test]
async fn an_unreadable_item_is_omitted_like_a_missing_one() -> TestResult {
    let ScopedReadFixture { dir, store, admin } = ScopedReadFixture::new().await?;
    let vis_b = scoped_fixture_board(&store, &admin, "visible").await?;
    let hid_b = scoped_fixture_board(&store, &admin, "hidden").await?;
    let viewer = fixture_actor(&store, "scoped-viewer", 20, 10)
        .await?
        .id()
        .ok_or("viewer")?;
    store
        .add_member(&admin, vis_b, board_core::AgentLookup::Id(viewer), None)
        .await?;
    let vis = store
        .create_item(&admin, task_input(vis_b, "V")?, None)
        .await?
        .value
        .item;
    let hid = store
        .create_item(&admin, task_input(hid_b, "H")?, None)
        .await?
        .value
        .item;
    // Stored JSON on the ungranted board and item does not decode; the batch
    // omits the item.
    Connection::open(dir.path().join("board.db"))?.execute_batch(&format!(
        "UPDATE items SET card='{{bad' WHERE id='{}';\
         UPDATE boards SET data='{{bad' WHERE id='{hid_b}';",
        hid.id
    ))?;
    let vis_ref = format!("visible#{}", vis.number);
    let refs = [
        hid.id.to_string(),
        format!("hidden#{}", hid.number),
        format!("{hid_b}#{}", hid.number),
        vis_ref.clone(),
    ];
    let out = store.resolve_items(&refs, Some(viewer)).await?.value;
    assert_eq!(out.len(), 1);
    assert_eq!(
        (out[0].reference.as_str(), out[0].item.id),
        (vis_ref.as_str(), vis.id)
    );
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_moved_item_alias_is_unreadable_without_destination_membership() -> TestResult {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let source = scoped_fixture_board(&store, &admin, "alias-source").await?;
    let target = scoped_fixture_board(&store, &admin, "alias-target").await?;
    let viewer = fixture_actor(&store, "alias-viewer", 20, 10)
        .await?
        .id()
        .ok_or("viewer")?;
    store
        .add_member(&admin, source, board_core::AgentLookup::Id(viewer), None)
        .await?;
    let mut input = task_input(source, "Moved task")?;
    input.key = Some(ItemKey::parse("moved-key")?);
    let item = store
        .create_item(
            &admin,
            input,
            Some(board_core::Fingerprint::from_bytes([1; 32])),
        )
        .await?
        .value
        .item;
    store
        .move_item_board(
            &admin,
            item.id,
            target,
            None,
            None,
            None,
            Precondition::default(),
            u64::MAX,
        )
        .await?;

    let statements = Arc::new(AtomicUsize::new(0));
    let trace_count = Arc::clone(&statements);
    test_support::on_every_reader(&store, move |connection| {
        let count = Arc::clone(&trace_count);
        connection
            .trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |_: TraceEvent<'_>| {
                    count.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .map_err(|error| StoreError::Internal(error.to_string()))
    })
    .await?;
    for (alias, missing) in [
        (format!("alias-source#{}", item.number), "alias-source#999"),
        ("alias-source/moved-key".to_owned(), "alias-source/absent"),
    ] {
        let mut counts = [0; 2];
        for (reference, count) in [alias, missing.to_owned()].into_iter().zip(&mut counts) {
            let batch = store.resolve_items(&[reference], Some(viewer)).await?;
            assert_eq!(batch.value, [] as [board_core::ResolvedRef; 0]);
            *count = statements.swap(0, Ordering::Relaxed);
        }
        assert!(counts[0] > 0);
        assert_eq!(counts[0], counts[1]);
    }
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn an_empty_or_oversized_batch_is_refused() -> TestResult {
    use std::task::{Context, Poll, Waker};

    let ScopedReadFixture {
        dir: _dir, store, ..
    } = ScopedReadFixture::new().await?;
    let permits = test_support::hold_read_permits(&store).await?;
    let mut context = Context::from_waker(Waker::noop());
    let over = vec!["ops#1".to_owned(); board_core::limits::MAX_RESOLVE_REFS + 1];
    for batch in [&[][..], &over[..]] {
        let mut read = store.resolve_items(batch, None);
        assert!(matches!(
            read.as_mut().poll(&mut context),
            Poll::Ready(Err(StoreError::Invalid(_)))
        ));
    }
    drop(permits);
    store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_between_two_lookups_keeps_one_snapshot() -> TestResult {
    use std::time::Duration;
    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let src = scoped_fixture_board(&store, &admin, "snap-source").await?;
    let dst = scoped_fixture_board(&store, &admin, "snap-target").await?;
    let item = store
        .create_item(&admin, task_input(src, "Snap")?, None)
        .await?
        .value
        .item;
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let hold = std::sync::Mutex::new(Some((ready_tx, go_rx)));
    let probe: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Ok(mut slot) = hold.lock()
            && let Some((ready, go)) = slot.take()
        {
            let _ = ready.send(());
            let _ = go.recv_timeout(Duration::from_secs(10));
        }
    });
    let refs = [format!("snap-source#{}", item.number), item.id.to_string()];
    let batch = test_support::interleave_member_read(probe, store.resolve_items(&refs, None));
    let writer = async {
        tokio::time::timeout(Duration::from_secs(2), ready_rx)
            .await
            .map_err(|_| "snapshot probe did not run")??;
        let pre = Precondition::default();
        let moved = store
            .move_item_board(&admin, item.id, dst, None, None, None, pre, u64::MAX)
            .await?;
        go_tx.send(())?;
        Ok::<_, Box<dyn std::error::Error>>(moved.cursor)
    };
    let (resolved, move_cursor) = tokio::join!(batch, writer);
    let (resolved, move_cursor) = (resolved?, move_cursor?);
    assert_eq!(resolved.value.len(), 2);
    for e in &resolved.value {
        assert_eq!(e.item.board_id, src);
        assert_eq!(e.item.board_slug.as_str(), "snap-source");
        assert_eq!(e.item.number, item.number);
    }
    assert!(resolved.cursor.seq < move_cursor.seq);
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn viewer_role_maps_unrecognized_db_role_to_unknown_and_never_persists()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("board.db");
    let store = SqliteStore::open(&path)?;
    let admin = WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let digest = TokenDigest::new([0x55; 32]);
    let agent = store
        .register_agent(
            &admin,
            serde_json::from_value(serde_json::json!({ "name": "future-role", "kind": "agent" }))?,
            digest,
        )
        .await?
        .value;
    let member = agent.id;
    let creator = WriteCtx {
        actor: ActorRef::Agent {
            agent: board_core::AgentRef::from(&agent),
            token_digest: digest,
        },
        ..admin.clone()
    };
    let board = store
        .create_board(
            &creator,
            serde_json::from_value(serde_json::json!({ "slug": "role-unk", "name": "Role Unk" }))?,
        )
        .await?
        .value
        .board
        .id;

    // Simulate a newer daemon storing a role unknown to this build.
    let raw = rusqlite::Connection::open(&path)?;
    raw.execute_batch("PRAGMA ignore_check_constraints = ON;")?;
    raw.execute(
        "UPDATE board_members SET role = 'observer' WHERE board_id = ?1 AND agent_id = ?2",
        rusqlite::params![board.to_string(), member.to_string()],
    )?;

    let view = store
        .get_board_view(board, ItemKind::Task, 5, Some(member))
        .await?;
    assert_eq!(view.viewer_role, Some(board_core::BoardRole::Unknown));

    let hosted = store
        .get_board_view_for_member(board, ItemKind::Task, 5, member)
        .await?;
    assert_eq!(hosted.viewer_role, Some(board_core::BoardRole::Unknown));

    let listed = store
        .list_boards(PageRequest::first(), Some(member))
        .await?;
    let found = listed
        .items
        .iter()
        .find(|b| b.id == board)
        .ok_or("board missing from list_boards")?;
    assert_eq!(found.viewer_role, Some(board_core::BoardRole::Unknown));

    // Stored boards.data never contains a per-viewer viewer_role field.
    let stored_json: String = raw.query_row(
        "SELECT data FROM boards WHERE id = ?1",
        [board.to_string()],
        |row| row.get(0),
    )?;
    assert!(
        !stored_json.contains("viewer_role"),
        "boards.data must never persist viewer_role: {stored_json}"
    );

    // Inject viewer_role into boards.data as if a future daemon wrote it, then
    // update the board through the normal API and verify save_board strips it.
    let injected: String = raw.query_row(
        "SELECT data FROM boards WHERE id = ?1",
        [board.to_string()],
        |row| row.get::<_, String>(0),
    )?;
    let mut data: serde_json::Value = serde_json::from_str(&injected)?;
    data["viewer_role"] = serde_json::json!("admin");
    let patched = serde_json::to_string(&data)?;
    raw.execute(
        "UPDATE boards SET data = ?1 WHERE id = ?2",
        rusqlite::params![patched, board.to_string()],
    )?;
    // The injected JSON now has viewer_role; update the board to trigger save_board.
    store
        .update_board(
            &admin,
            board,
            board_core::input::BoardPatch {
                name: Some("Role Unk Renamed".into()),
                ..board_core::input::BoardPatch::default()
            },
        )
        .await?;
    let after_update: String = raw.query_row(
        "SELECT data FROM boards WHERE id = ?1",
        [board.to_string()],
        |row| row.get(0),
    )?;
    assert!(
        !after_update.contains("viewer_role"),
        "save_board must strip viewer_role even when boards.data contained it: {after_update}"
    );

    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn expired_idempotency_key_can_be_reused() -> TestResult {
    reuse_expired_key(true).await
}

#[tokio::test]
async fn local_expired_idempotency_key_can_be_reused() -> TestResult {
    reuse_expired_key(false).await
}

async fn reuse_expired_key(hosted: bool) -> TestResult {
    use board_core::{AgentLookup, BoardRef};
    use board_store::write_scope::{Target, run};

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let admin_ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let agent = named_actor(&store, "expire-key-agent", 50).await?;
    let agent_id = agent.id().ok_or("agent id")?;
    let board = scoped_fixture_board(&store, &admin_ctx, "expire-key-board").await?;
    store
        .add_member(&admin_ctx, board, AgentLookup::Id(agent_id), None)
        .await?;

    store.set_admin_grants_only(hosted);
    let key = board_core::IdempotencyKey::parse("expire-reuse-key")?;
    let fp_a = board_core::Fingerprint::from_bytes([50; 32]);
    let retention = board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS;

    // First use at time 100.
    let first_ctx = WriteCtx {
        actor: agent.clone(),
        now: Timestamp(100),
        idempotency: Some(Idempotency {
            key: key.clone(),
            method: "create_item".into(),
            fingerprint: fp_a,
        }),
        surface: None,
        client_session: None,
    };
    let first_id = run(
        agent_id,
        "create_item",
        Target::Board(BoardRef::Id(board)),
        store.create_item(&first_ctx, task_input(board, "First expired")?, None),
    )
    .await?
    .value
    .item
    .id;

    let prune_ctx = WriteCtx {
        now: Timestamp(retention + 50),
        idempotency: None,
        ..first_ctx.clone()
    };
    run(
        agent_id,
        "create_item",
        Target::Board(BoardRef::Id(board)),
        store.create_item(&prune_ctx, task_input(board, "Before expiry")?, None),
    )
    .await?;

    let fp_b = board_core::Fingerprint::from_bytes([51; 32]);
    let second_ctx = WriteCtx {
        actor: agent.clone(),
        now: Timestamp(retention + 101),
        idempotency: Some(Idempotency {
            key: key.clone(),
            method: "create_item".into(),
            fingerprint: fp_b,
        }),
        surface: None,
        client_session: None,
    };
    let second_id = run(
        agent_id,
        "create_item",
        Target::Board(BoardRef::Id(board)),
        store.create_item(&second_ctx, task_input(board, "Second after expiry")?, None),
    )
    .await?
    .value
    .item
    .id;

    assert_ne!(first_id, second_id, "expired key allows a fresh create");
    store.close().await?;
    Ok(())
}

/// In hosted mode, claiming an item for a proposed owner who is not a board
/// member is refused with `ProposedOwnerNotMember`.
#[tokio::test]
async fn hosted_claim_item_refuses_non_member_proposed_owner() -> TestResult {
    use board_core::{AgentLookup, ItemRef};
    use board_store::{
        ForbiddenReason,
        write_scope::{Target, run},
    };

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let admin_ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let claimer = named_actor(&store, "claim-member", 52).await?;
    let claimer_id = claimer.id().ok_or("claimer id")?;
    let outsider = named_actor(&store, "claim-outsider", 53).await?;
    let outsider_id = outsider.id().ok_or("outsider id")?;
    let board = scoped_fixture_board(&store, &admin_ctx, "claim-member-board").await?;
    store
        .add_member(&admin_ctx, board, AgentLookup::Id(claimer_id), None)
        .await?;

    let item = store
        .create_item(&admin_ctx, task_input(board, "Claimed item")?, None)
        .await?
        .value
        .item
        .id;

    store.set_admin_grants_only(true);

    let claim_ctx = WriteCtx {
        actor: claimer.clone(),
        now: Timestamp(20),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let claim = ClaimItem {
        owner: outsider_id,
        to_status: None,
        steal: false,
        reopen: false,
        message: None,
    };
    let result = run(
        claimer_id,
        "claim_item",
        Target::Item(ItemRef::Id(item), None),
        store.claim_item(&claim_ctx, item, claim, Precondition::default()),
    )
    .await;

    assert!(
        matches!(
            result,
            Err(StoreError::Forbidden(
                ForbiddenReason::ProposedOwnerNotMember { .. }
            ))
        ),
        "expected ProposedOwnerNotMember, got {result:?}"
    );
    store.close().await?;
    Ok(())
}

/// In hosted mode, `claim_next_task` for a non-member proposed owner is
/// refused with `ProposedOwnerNotMember` even when the queue is empty.
#[tokio::test]
async fn hosted_claim_next_task_refuses_non_member_proposed_owner() -> TestResult {
    use board_core::{AgentLookup, BoardRef, ClaimNext, ClaimNextOwner};
    use board_store::{
        ForbiddenReason,
        write_scope::{Target, run},
    };

    let dir = tempfile::tempdir()?;
    let store = SqliteStore::open(&dir.path().join("board.db"))?;
    let admin_ctx = WriteCtx {
        actor: test_actor(&store).await?,
        now: Timestamp(10),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let claimer = named_actor(&store, "next-member", 54).await?;
    let claimer_id = claimer.id().ok_or("claimer id")?;
    let outsider = named_actor(&store, "next-outsider", 55).await?;
    let outsider_id = outsider.id().ok_or("outsider id")?;
    let board = scoped_fixture_board(&store, &admin_ctx, "next-member-board").await?;
    store
        .add_member(&admin_ctx, board, AgentLookup::Id(claimer_id), None)
        .await?;

    store.set_admin_grants_only(true);

    let claim_ctx = WriteCtx {
        actor: claimer.clone(),
        now: Timestamp(20),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let claim = ClaimNext {
        board,
        owner: ClaimNextOwner::Unowned(outsider_id),
        from: Vec::new(),
        to_status: None,
        project: None,
        labels: Vec::new(),
        min_priority: None,
        message: None,
        reopen: false,
    };
    let result = run(
        claimer_id,
        "claim_next_task",
        Target::Board(BoardRef::Id(board)),
        store.claim_next_task(&claim_ctx, claim),
    )
    .await;

    assert!(
        matches!(
            result,
            Err(StoreError::Forbidden(
                ForbiddenReason::ProposedOwnerNotMember { .. }
            ))
        ),
        "expected ProposedOwnerNotMember, got {result:?}"
    );
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn hosted_replay_refuses_rows_without_scope() -> TestResult {
    use board_core::{AgentLookup, BoardRef};
    use board_store::write_scope::{Target, run};

    let ScopedReadFixture {
        dir: _dir,
        store,
        admin,
    } = ScopedReadFixture::new().await?;
    let board = scoped_fixture_board(&store, &admin, "local-writes").await?;
    let actor = admin.actor.id().ok_or("admin id")?;
    let member = named_actor(&store, "target", 56).await?;
    let lookup = AgentLookup::Id(member.id().ok_or("member id")?);
    let keyed = |method: &str| -> TestResult<WriteCtx> {
        Ok(WriteCtx {
            idempotency: Some(Idempotency {
                key: board_core::IdempotencyKey::parse(method)?,
                method: method.into(),
                fingerprint: board_core::Fingerprint::from_bytes([56; 32]),
            }),
            ..admin.clone()
        })
    };
    let add = keyed("add_member")?;
    store.add_member(&add, board, lookup, None).await?;
    let create = keyed("create_item")?;
    let item = store
        .create_item(&create, task_input(board, "Local item")?, None)
        .await?;
    assert!(item.value.created);

    store.set_admin_grants_only(true);
    let reference = BoardRef::Id(board);
    for (ctx, method, target) in [
        (&add, "add_member", Target::AdminBoard(reference.clone())),
        (&create, "create_item", Target::Board(reference)),
    ] {
        let result = run(actor, method, target, store.lookup_scoped_idempotency(ctx)).await;
        assert!(
            matches!(result, Err(StoreError::NotFound { what: "item" })),
            "{method}"
        );
    }
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_partial_schema_51_refuses_upgrade() -> TestResult {
    let dir = tempfile::TempDir::new()?;
    let path = dir.path().join("partial51.sqlite");
    let store = SqliteStore::open(&path)?;
    store.close().await?;
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "DROP TRIGGER project_milestones_project_update; PRAGMA user_version = 50;",
        )?;
    }
    let err = SqliteStore::open(&path)
        .err()
        .ok_or("expected partial schema 51 refusal")?;
    assert!(
        matches!(err, StoreError::Unavailable(ref msg) if msg.contains("incomplete schema 51")),
        "expected Unavailable for partial schema 51, got {err:?}"
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_milestone_catalog_and_live_projections() -> TestResult {
    let dir = tempfile::TempDir::new()?;
    let path = dir.path().join("milestones.sqlite");
    let store = Arc::new(SqliteStore::open(&path)?);
    assert!(store.supports_milestones());
    board_store::conformance::milestone_catalog_contract(store.clone()).await?;

    // Live ItemCard.milestone projection across all read/emit paths + >2,000-task counts.
    let agent = named_actor(&store, "ms-proj", 88).await?;
    let aid = agent.id().ok_or("agent id")?;
    let ctx = WriteCtx {
        actor: agent,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let created = store
        .create_board(&ctx, board_input("ms-live")?)
        .await?
        .value;
    let board = created.board.id;
    let active_st = created
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Active)
        .ok_or("active status")?
        .id;
    let done_st = created
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Done)
        .ok_or("done status")?
        .id;
    let queued_st = created
        .task_statuses
        .iter()
        .find(|s| s.category == StatusCategory::Queued)
        .ok_or("queued status")?
        .id;

    let mut pin = task_input(board, "Project Live")?;
    pin.kind = ItemKind::Project;
    let project = match store.create_item(&ctx, pin, None).await?.value.item.id {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project".into()),
    };
    let ms = store
        .create_project_milestone(&ctx, project, board_core::MilestoneName::parse("Alpha")?)
        .await?
        .value;
    let mut tin = task_input(board, "Mentioned milestone task")?;
    tin.project = Some(project);
    tin.description = board_core::Description::parse("Ping @ms-proj for milestone")?;
    let task_id = store.create_item(&ctx, tin, None).await?.value.item.id;
    let task_tid = match task_id {
        board_core::ItemId::Task(id) => id,
        board_core::ItemId::Project(_) => return Err("expected task".into()),
    };
    store
        .set_task_milestone(
            &ctx,
            task_tid,
            project,
            Some(ms.id),
            Precondition::default(),
        )
        .await?;
    let check_name = |card: &board_core::ItemCard, want: &str| -> TestResult {
        let m = card.milestone.as_deref().ok_or("projected milestone")?;
        assert_eq!(m.id, ms.id);
        assert_eq!(m.name.as_str(), want);
        Ok(())
    };
    check_name(&store.get_item(task_id).await?.value.card, "Alpha")?;
    let listed = store
        .list_items(
            board_core::input::ItemQuery {
                board,
                kind: ItemKind::Task,
                status: None,
                owner: board_core::OwnerFilter::Any,
                subscriber: None,
                project: Some(project),
                label: None,
                parent: None,
                blocked: None,
                pull_request: None,
                repo: None,
                active_before: None,
                owner_state: None,
                sort: board_core::ItemSort::Rank,
                fields: Vec::new(),
            },
            PageRequest {
                limit: 10,
                after: None,
            },
        )
        .await?;
    let found_list = listed
        .items
        .iter()
        .find(|c| c.id == task_id)
        .ok_or("list card")?;
    check_name(found_list, "Alpha")?;
    let view = store
        .get_board_view(board, ItemKind::Task, 50, Some(aid))
        .await?;
    let found_view = view
        .columns
        .iter()
        .flat_map(|c| &c.items)
        .find(|c| c.id == task_id)
        .ok_or("board view card")?;
    check_name(found_view, "Alpha")?;
    let queried = store
        .query_items(
            board_store::FilterQuery {
                boards: vec![board],
                kind: ItemKind::Task,
                filter: board_core::filter::ResolvedFilter::default(),
                order: board_core::filter::QueryOrder::Rank,
                now: Timestamp(100),
            },
            PageRequest {
                limit: 10,
                after: None,
            },
        )
        .await?;
    let found_query = queried
        .items
        .iter()
        .find(|c| c.id == task_id)
        .ok_or("query card")?;
    check_name(found_query, "Alpha")?;
    let found = store
        .find_items(
            board_store::FindItemsQuery::from_search(board_store::ItemSearch {
                title: Some(board_core::TitleQuery::parse("Mentioned milestone")?),
                ..Default::default()
            }),
            PageRequest::first(),
        )
        .await?;
    let found_find = found
        .items
        .iter()
        .find(|c| c.id == task_id)
        .ok_or("find card")?;
    check_name(found_find, "Alpha")?;
    let mentions = store.mentions_of(aid, PageRequest::first()).await?;
    let found_mention = mentions
        .items
        .iter()
        .find(|m| m.item.id == task_id)
        .ok_or("mention")?;
    check_name(&found_mention.item, "Alpha")?;

    // Live rename updates card projection immediately; update_item emits projected milestone and never persists it in JSON.
    store
        .rename_project_milestone(
            &ctx,
            project,
            ms.id,
            board_core::MilestoneName::parse("Beta")?,
        )
        .await?;
    check_name(&store.get_item(task_id).await?.value.card, "Beta")?;
    let updated = store
        .update_item(
            &ctx,
            task_id,
            board_core::input::ItemPatch {
                title: Some(board_core::ItemTitle::parse("Mentioned milestone task v2")?),
                ..Default::default()
            },
            Precondition::default(),
        )
        .await?;
    check_name(&updated.value.item, "Beta")?;
    Arc::try_unwrap(store)
        .map_err(|_| "store Arc has multiple owners")?
        .close()
        .await?;

    // Verify raw JSON never stores "milestone", then seed 2,050 extra tasks for >2,000 exact count check.
    {
        let conn = Connection::open(&path)?;
        let (card_json, data_json): (String, String) = conn.query_row(
            "SELECT card, data FROM items WHERE id=?1",
            params![task_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!(
            !card_json.contains("\"milestone\""),
            "card JSON leaked milestone: {card_json}"
        );
        assert!(
            !data_json.contains("\"milestone\""),
            "data JSON leaked milestone: {data_json}"
        );
        let tx = conn.unchecked_transaction()?;
        for i in 0_i64..2050 {
            let tid = board_core::TaskId::new().to_string();
            let (st, mid) = match i {
                0..=1199 => (done_st.to_string(), Some(ms.id.to_string())),
                1200..=1699 => (active_st.to_string(), Some(ms.id.to_string())),
                _ => (queued_st.to_string(), None),
            };
            tx.execute(
                "INSERT INTO items(id,board_id,kind,status_id,number,title,description,priority,rank,project_id,milestone_id,version,comment_count,created_by,created_by_name,created_at,updated_at,status_changed_at,card,data) \
                 VALUES(?1,?2,'task',?3,?4,'Bulk','',0,'z0',?5,?6,1,0,?7,'ms-proj',1,1,1,'{}','{}')",
                params![
                    tid,
                    board.to_string(),
                    st,
                    i + 100,
                    project.to_string(),
                    mid,
                    aid.to_string()
                ],
            )?;
        }
        tx.commit()?;
    }

    let store = SqliteStore::open(&path)?;
    let catalog = store
        .list_project_milestones(project, Some(aid))
        .await?
        .value;
    assert_eq!(catalog.milestones.len(), 1);
    assert_eq!(
        catalog.milestones[0].counts,
        board_core::MilestoneCounts {
            scope: 1701,
            started: 500,
            completed: 1200,
        }
    );
    assert_eq!(
        catalog.unassigned,
        board_core::MilestoneCounts {
            scope: 350,
            started: 0,
            completed: 0,
        }
    );
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_milestone_delete_redacts_raw_events_and_hosted_replays() -> TestResult {
    use board_store::write_scope::{Target, run};

    let dir = tempfile::TempDir::new()?;
    let path = dir.path().join("ms-redact.sqlite");
    let store = SqliteStore::open(&path)?;
    let agent = named_actor(&store, "ms-red", 91).await?;
    let aid = agent.id().ok_or("agent id")?;
    let ctx = WriteCtx {
        actor: agent,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("ms-red")?)
        .await?
        .value
        .board
        .id;
    let mut pin = task_input(board, "SecretProj")?;
    pin.kind = ItemKind::Project;
    let project = match store.create_item(&ctx, pin, None).await?.value.item.id {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project".into()),
    };
    let mut tin = task_input(board, "TaskRed")?;
    tin.project = Some(project);
    let task_id = match store.create_item(&ctx, tin, None).await?.value.item.id {
        board_core::ItemId::Task(id) => id,
        board_core::ItemId::Project(_) => return Err("expected task".into()),
    };

    store.set_admin_grants_only(true);
    let key_create = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("hosted-ms-create")?,
            method: "create_project_milestone".into(),
            fingerprint: board_core::Fingerprint::from_bytes([71; 32]),
        }),
        ..ctx.clone()
    };
    let ms = run(
        aid,
        "create_project_milestone",
        Target::Item(board_core::ItemRef::Id(project.into()), None),
        store.create_project_milestone(
            &key_create,
            project,
            board_core::MilestoneName::parse("HostedSecretMs")?,
        ),
    )
    .await?
    .value;
    let key_set = WriteCtx {
        idempotency: Some(Idempotency {
            key: board_core::IdempotencyKey::parse("hosted-ms-set")?,
            method: "set_task_milestone".into(),
            fingerprint: board_core::Fingerprint::from_bytes([72; 32]),
        }),
        ..ctx.clone()
    };
    run(
        aid,
        "set_task_milestone",
        Target::Relation(
            board_core::ItemRef::Id(task_id.into()),
            board_core::ItemRef::Id(project.into()),
        ),
        store.set_task_milestone(
            &key_set,
            task_id,
            project,
            Some(ms.id),
            Precondition::default(),
        ),
    )
    .await?;
    store.set_admin_grants_only(false);

    store
        .delete_item(&ctx, project.into(), false, true, Precondition::default())
        .await?;
    store.close().await?;

    let conn = Connection::open(&path)?;
    let leaked_events: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events WHERE data LIKE '%HostedSecretMs%'",
        [],
        |r| r.get(0),
    )?;
    let leaked_idem: i64 = conn.query_row(
        "SELECT COUNT(*) FROM idempotency WHERE result LIKE '%HostedSecretMs%'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(leaked_events, 0);
    assert_eq!(leaked_idem, 0);
    Ok(())
}

#[tokio::test]
async fn sqlite_milestone_detach_spans_multiple_batches_in_id_order() -> TestResult {
    let dir = tempfile::TempDir::new()?;
    let path = dir.path().join("ms-batches.sqlite");
    let store = SqliteStore::open(&path)?;
    let agent = named_actor(&store, "ms-batch", 92).await?;
    let ctx = WriteCtx {
        actor: agent,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("ms-batch")?)
        .await?
        .value
        .board
        .id;
    let mut pin = task_input(board, "BatchProj")?;
    pin.kind = ItemKind::Project;
    let project = match store.create_item(&ctx, pin, None).await?.value.item.id {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project".into()),
    };
    let ms = store
        .create_project_milestone(&ctx, project, board_core::MilestoneName::parse("BatchMs")?)
        .await?
        .value;
    let mut task_ids = Vec::with_capacity(135);
    for idx in 0..135 {
        let mut tin = task_input(board, &format!("BatchTask {idx}"))?;
        tin.project = Some(project);
        let id = match store.create_item(&ctx, tin, None).await?.value.item.id {
            board_core::ItemId::Task(id) => id,
            board_core::ItemId::Project(_) => return Err("expected task".into()),
        };
        store
            .set_task_milestone(&ctx, id, project, Some(ms.id), Precondition::default())
            .await?;
        task_ids.push(board_core::ItemId::Task(id));
    }
    task_ids.sort_by_key(ToString::to_string);

    let deleted = store
        .delete_project_milestone(&ctx, project, ms.id, true)
        .await?;
    assert_eq!(deleted.value, ms.id);
    assert_eq!(deleted.events.len(), 136);
    let emitted_ids: Vec<_> = deleted.events[..135]
        .iter()
        .map(|ev| match &ev.body {
            board_core::EventBody::ItemUpdated { item, .. } => item.id,
            other => panic!("expected ItemUpdated, got {other:?}"),
        })
        .collect();
    assert_eq!(emitted_ids, task_ids);
    assert!(matches!(
        &deleted.events[135].body,
        board_core::EventBody::ProjectMilestoneDeleted { milestone_id, .. }
            if *milestone_id == ms.id
    ));
    store.close().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_noop_replies_without_milestone_match_stored_card() -> TestResult {
    use board_store::write_scope::{Target, run};

    let dir = tempfile::TempDir::new()?;
    let path = dir.path().join("ms-noop-parity.sqlite");
    let store = SqliteStore::open(&path)?;
    let agent = named_actor(&store, "ms-noop", 93).await?;
    let aid = agent.id().ok_or("agent id")?;
    let other = named_actor(&store, "ms-noop-other", 94).await?;
    let other_id = other.id().ok_or("other agent id")?;
    let ctx = WriteCtx {
        actor: agent,
        now: Timestamp(100),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let board = store
        .create_board(&ctx, board_input("ms-noop")?)
        .await?
        .value
        .board
        .id;
    let mut pin = task_input(board, "NoopProj")?;
    pin.kind = ItemKind::Project;
    let project = match store.create_item(&ctx, pin, None).await?.value.item.id {
        board_core::ItemId::Project(id) => id,
        board_core::ItemId::Task(_) => return Err("expected project".into()),
    };
    let mut tin = task_input(board, "NoopTask")?;
    tin.project = Some(project);
    let task_id = store.create_item(&ctx, tin, None).await?.value.item.id;

    let read_stored = |conn: &Connection| -> TestResult<String> {
        let raw: String = conn.query_row(
            "SELECT card FROM items WHERE id=?1",
            [task_id.to_string()],
            |r| r.get(0),
        )?;
        let expected: board_core::ItemCard = serde_json::from_str(&raw)?;
        Ok(serde_json::to_string(&expected)?)
    };
    let conn = Connection::open(&path)?;
    let target = Target::Item(board_core::ItemRef::Id(task_id), None);

    let clear_local = store
        .clear_waiting(&ctx, task_id, None, Precondition::default())
        .await?
        .value;
    assert_eq!(serde_json::to_string(&clear_local)?, read_stored(&conn)?);
    store.set_admin_grants_only(true);
    let clear_hosted = run(
        aid,
        "clear_waiting",
        target.clone(),
        store.clear_waiting(&ctx, task_id, None, Precondition::default()),
    )
    .await?
    .value;
    assert_eq!(serde_json::to_string(&clear_hosted)?, read_stored(&conn)?);
    store.set_admin_grants_only(false);

    store
        .add_subscribers(
            &ctx,
            task_id,
            vec![aid],
            Some(board_core::SubscriptionLevel::All),
            Precondition::default(),
        )
        .await?;
    let sub_local = store
        .set_subscription_level(
            &ctx,
            task_id,
            aid,
            board_core::SubscriptionLevel::All,
            Precondition::default(),
        )
        .await?
        .value;
    assert_eq!(serde_json::to_string(&sub_local)?, read_stored(&conn)?);
    store.set_admin_grants_only(true);
    let sub_hosted = run(
        aid,
        "set_subscription_level",
        target.clone(),
        store.set_subscription_level(
            &ctx,
            task_id,
            aid,
            board_core::SubscriptionLevel::All,
            Precondition::default(),
        ),
    )
    .await?
    .value;
    assert_eq!(serde_json::to_string(&sub_hosted)?, read_stored(&conn)?);
    store.set_admin_grants_only(false);

    store
        .ask(
            &ctx,
            task_id,
            board_core::input::SetWaiting {
                agent: other_id,
                question: board_core::WaitingQuestion::parse("ready?")?,
                questions: None,
            },
            false,
            Precondition::default(),
        )
        .await?;
    let reactivate_local = store
        .reactivate_wait(&ctx, task_id, None, Precondition::default())
        .await?
        .value;
    assert_eq!(
        serde_json::to_string(&reactivate_local)?,
        read_stored(&conn)?
    );
    store.set_admin_grants_only(true);
    let reactivate_hosted = run(
        aid,
        "reactivate_wait",
        target,
        store.reactivate_wait(&ctx, task_id, None, Precondition::default()),
    )
    .await?
    .value;
    assert_eq!(
        serde_json::to_string(&reactivate_hosted)?,
        read_stored(&conn)?
    );
    store.set_admin_grants_only(false);

    drop(conn);
    store.close().await?;
    Ok(())
}
