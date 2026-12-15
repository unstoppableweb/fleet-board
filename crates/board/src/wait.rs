//! Client-side task waits over the resumable board event stream.

use super::{
    ApiError, App, Client, ClientError, DaemonStatusMethod, DaemonStatusParams, GetItemMethod,
    GetItemParams, ListStatusesMethod, ListStatusesParams, Result,
};
use board_client::ClientEvent;
use board_core::{
    BoardId, BoardRef, Cursor, EventBody, ItemCard, ItemChange, ItemId, ItemKind, ItemRef, Status,
    StatusCategory, StatusId, StatusName, StatusSnapshot,
};
use board_mcp::MissedFlag;
use board_protocol::{
    ErrorCode,
    rpc::{EventBatch, EventsAfterMethod, EventsAfterParams},
};
use futures::StreamExt as _;
use std::{future::Future, time::Duration};

/// A task wait ended because the task or its board was deleted. The CLI
/// reports it as `not_found` (exit 5); `board mcp` as `item_deleted`.
#[derive(Debug)]
pub(crate) struct TaskDeleted(pub(crate) String);

impl std::fmt::Display for TaskDeleted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TaskDeleted {}

/// What the task must reach.
pub(crate) enum Condition {
    Status(StatusName),
    Category(StatusCategory),
}

/// The task's status and its board's task statuses, as last observed.
struct Observed {
    status: StatusId,
    statuses: Vec<ObservedStatus>,
}

/// The part of a status needed to evaluate a wait condition.
struct ObservedStatus {
    id: StatusId,
    name: StatusName,
    category: StatusCategory,
}

impl From<Status> for ObservedStatus {
    fn from(status: Status) -> Self {
        Self {
            id: status.id,
            name: status.name,
            category: status.category,
        }
    }
}

impl From<StatusSnapshot> for ObservedStatus {
    fn from(status: StatusSnapshot) -> Self {
        Self {
            id: status.id,
            name: status.name,
            category: status.category,
        }
    }
}

impl Observed {
    fn matches(&self, condition: &Condition) -> bool {
        let Some(status) = self.statuses.iter().find(|s| s.id == self.status) else {
            return false;
        };
        match condition {
            Condition::Status(wanted) => status.name.as_str().eq_ignore_ascii_case(wanted.as_str()),
            Condition::Category(wanted) => status.category == *wanted,
        }
    }

    fn set_status(&mut self, status: StatusSnapshot) {
        let status = ObservedStatus::from(status);
        match self.statuses.iter_mut().find(|known| known.id == status.id) {
            Some(known) => *known = status,
            None => self.statuses.push(status),
        }
    }
}

/// Waits until one task's current status matches the requested condition.
///
/// Exit 2 when it does (at once if it already does), 0 on timeout or Ctrl-C.
/// The deadline covers the whole wait, including the reads it makes.
pub(super) async fn run(
    app: &App,
    client: &Client,
    raw_item: String,
    raw_status: Option<String>,
    category: Option<StatusCategory>,
    duration: Option<Duration>,
) -> Result<u8> {
    let condition = match (raw_status, category) {
        (Some(raw), None) => Condition::Status(
            StatusName::parse(&raw)
                .map_err(|error| ApiError::invalid_request(error.to_string()))?,
        ),
        (None, Some(category)) => Condition::Category(category),
        _ => {
            return Err(
                ApiError::invalid_request("provide exactly one of --status or --category").into(),
            );
        }
    };
    let item = app
        .item(&raw_item)
        .map_err(|error| ApiError::invalid_request(format!("{error:#}")))?;
    let deadline = match duration {
        Some(duration) => Some(
            tokio::time::Instant::now()
                .checked_add(duration)
                .ok_or_else(|| ApiError::invalid_request("timeout is too large"))?,
        ),
        None => None,
    };
    let missed = MissedFlag::default();
    tokio::select! {
        () = expire(deadline) => {
            if let Some(line) = missed_timeout_line(app.json, missed.get()) {
                if app.json {
                    println!("{line}");
                } else {
                    eprintln!("{line}");
                }
            }
            Ok(0)
        }
        signal = tokio::signal::ctrl_c() => { signal?; Ok(0) }
        result = watch(client, item, &condition, &missed) => result.map_err(|error| {
            match error.downcast::<TaskDeleted>() {
                Ok(deleted) => ApiError::not_found(deleted.0).into(),
                Err(error) => error,
            }
        }),
    }
}

/// The line a timed-out wait prints when it skipped events (a reset of its
/// event stream) and took a new snapshot: the task may have entered and
/// left the status in that gap. `None` for a plain timeout, which prints
/// nothing (#217 review run 2, R2-D01).
fn missed_timeout_line(json: bool, missed: bool) -> Option<String> {
    if !missed {
        return None;
    }
    Some(if json {
        serde_json::json!({ "matched": false, "reason": "timeout", "may_have_missed": true })
            .to_string()
    } else {
        "board: task wait timed out after its event stream reset; the task may have reached \
         and left the status in the gap"
            .to_owned()
    })
}

async fn expire(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Waits, without a deadline, until the task meets `condition`: `Ok(2)`, or
/// a [`TaskDeleted`] error. Shared by `board task wait` and `board mcp`.
/// `missed` is set when the event stream resets and the wait takes a new
/// snapshot: the events in between are skipped.
pub(crate) async fn watch(
    client: &Client,
    item: ItemRef,
    condition: &Condition,
    missed: &MissedFlag,
) -> Result<u8> {
    let snapshot = read(client, &item).await?;
    let item_id = snapshot.item_id;
    let mut board_id = snapshot.board_id;
    let mut observed = snapshot.observed;
    if let Condition::Status(wanted) = condition
        && !observed
            .statuses
            .iter()
            .any(|status| status.name.as_str().eq_ignore_ascii_case(wanted.as_str()))
    {
        return Err(ApiError::invalid_request("unknown task status on this board").into());
    }
    if observed.matches(condition) {
        return Ok(2);
    }

    // Follow from the snapshot's own position, so no change after it is
    // missed and none before it is applied on top of it.
    let item = ItemRef::Id(item_id);
    let mut seen = snapshot.cursor.seq;
    let mut resume = snapshot.cursor;
    let replay_page = move |params| client.call::<EventsAfterMethod>(params);
    loop {
        let stream = client.events(vec![BoardRef::Id(board_id)], None, Some(resume));
        futures::pin_mut!(stream);
        let mut rebind = false;
        while let Some(event) = stream.next().await {
            match event? {
                // Already reflected in the latest snapshot.
                ClientEvent::Event(event) if event.seq <= seen => continue,
                // Each event carries the state it recorded, so a status the task
                // enters and leaves again is still seen.
                ClientEvent::Event(event) => match event.body()? {
                    Some(EventBody::ItemDeleted {
                        item_id: deleted, ..
                    }) if deleted == item_id => {
                        return Err(TaskDeleted(format!("task {item_id} was deleted")).into());
                    }
                    Some(EventBody::BoardDeleted { .. }) => {
                        return Err(TaskDeleted(format!(
                            "the board of task {item_id} was deleted"
                        ))
                        .into());
                    }
                    Some(
                        EventBody::ItemUpdated { item: card, .. }
                        | EventBody::ItemMoved { item: card, .. }
                        | EventBody::ItemClaimed { item: card, .. }
                        | EventBody::ItemReleased { item: card, .. },
                    ) if card.id == item_id => observed.status = card.status_id,
                    Some(EventBody::ItemBoardChanged {
                        item: card,
                        departure: true,
                        to,
                        changes,
                        ..
                    }) if card.id == item_id => {
                        if let Some(status) = changes.iter().find_map(|change| match change {
                            ItemChange::Status { to, .. } => Some(to.clone()),
                            _ => None,
                        }) {
                            observed.set_status(status);
                        }
                        observed.status = card.status_id;
                        if observed.matches(condition) {
                            return Ok(2);
                        }
                        let departure_cursor = event.cursor;
                        let replay_cursor = client
                            .call::<DaemonStatusMethod>(DaemonStatusParams {})
                            .await?
                            .cursor;
                        let replay = replay_target_events(
                            replay_page,
                            ReplayProgress {
                                after: departure_cursor,
                                board_id: to.board_id,
                                observed,
                                reset: false,
                            },
                            item_id,
                            replay_cursor,
                            condition,
                            missed,
                        )
                        .await?;
                        let Some(replay_progress) = replay else {
                            return Ok(2);
                        };
                        let snapshot_result = read(client, &item).await;
                        let snapshot = match snapshot_result {
                            Ok(snapshot) => snapshot,
                            Err(error) if is_not_found(&error) => {
                                let latest_cursor = client
                                    .call::<DaemonStatusMethod>(DaemonStatusParams {})
                                    .await?
                                    .cursor;
                                if replay_target_events(
                                    replay_page,
                                    replay_progress,
                                    item_id,
                                    latest_cursor,
                                    condition,
                                    missed,
                                )
                                .await?
                                .is_none()
                                {
                                    return Ok(2);
                                }
                                return Err(TaskDeleted(format!(
                                    "task {item_id} was deleted: {error:#}"
                                ))
                                .into());
                            }
                            Err(error) => return Err(error),
                        };
                        let already_reset = replay_progress.reset;
                        let Some(progress) = replay_target_events(
                            replay_page,
                            replay_progress,
                            item_id,
                            snapshot.cursor,
                            condition,
                            missed,
                        )
                        .await?
                        else {
                            return Ok(2);
                        };
                        let snapshot = if progress.reset
                            && !already_reset
                            && !snapshot.observed.matches(condition)
                        {
                            read(client, &item).await?
                        } else {
                            snapshot
                        };
                        board_id = snapshot.board_id;
                        resume = snapshot.cursor;
                        seen = resume.seq;
                        observed = snapshot.observed;
                        if observed.matches(condition) {
                            return Ok(2);
                        }
                        rebind = true;
                        break;
                    }
                    Some(EventBody::ItemBoardChanged {
                        item: card,
                        departure: false,
                        changes,
                        ..
                    }) if card.id == item_id => {
                        if let Some(status) = changes.iter().find_map(|change| match change {
                            ItemChange::Status { to, .. } => Some(to.clone()),
                            _ => None,
                        }) {
                            observed.set_status(status);
                        }
                        observed.status = card.status_id;
                    }
                    Some(
                        EventBody::StatusCreated { status } | EventBody::StatusUpdated { status },
                    ) if status.kind == ItemKind::Task => {
                        observed.set_status(StatusSnapshot {
                            id: status.id,
                            name: status.name,
                            category: status.category,
                        });
                    }
                    Some(EventBody::StatusesReordered {
                        kind: ItemKind::Task,
                        statuses,
                    }) => {
                        observed.statuses =
                            statuses.into_iter().map(ObservedStatus::from).collect();
                    }
                    Some(EventBody::StatusDeleted {
                        status_id,
                        kind: ItemKind::Task,
                        moved_to,
                        ..
                    }) => {
                        observed.statuses.retain(|status| status.id != status_id);
                        if observed.status == status_id
                            && let Some(moved_to) = moved_to
                        {
                            observed.status = moved_to;
                        }
                    }
                    _ => continue,
                },
                // The replay is gone: take a new consistent snapshot and follow
                // again from ITS cursor, on its board, with a new stream. The
                // old stream would resume from the reset frame's cursor, not
                // from the snapshot that this wait now stands on (#217 review
                // run 3, R3-D01).
                ClientEvent::Reset { .. } => {
                    missed.set();
                    let snapshot = read(client, &item).await?;
                    rebind = true;
                    board_id = snapshot.board_id;
                    resume = snapshot.cursor;
                    seen = resume.seq;
                    observed = snapshot.observed;
                }
                ClientEvent::Presence(_) | ClientEvent::PresenceResync => continue,
            }
            if observed.matches(condition) {
                return Ok(2);
            }
            if rebind {
                break;
            }
        }
        if rebind {
            continue;
        }
        anyhow::bail!("board event stream ended before the task reached its status");
    }
}

/// Replays retained events from a move's departure through a supplied log
/// cursor, following the task across each board move.
struct ReplayProgress {
    after: Cursor,
    board_id: BoardId,
    observed: Observed,
    reset: bool,
}

async fn replay_target_events<Page>(
    mut read_page: impl FnMut(EventsAfterParams) -> Page + Send,
    mut progress: ReplayProgress,
    item_id: ItemId,
    through: Cursor,
    condition: &Condition,
    missed: &MissedFlag,
) -> Result<Option<ReplayProgress>>
where
    Page: Future<Output = std::result::Result<EventBatch, ClientError>> + Send,
{
    // Private scan cursors use the range outside the signed event sequence.
    let position = |cursor: Cursor| i64::try_from(cursor.seq.0).ok().map(|_| cursor.seq);
    let reached = |cursor| position(cursor).is_some_and(|seq| seq >= through.seq);
    loop {
        if progress.reset || reached(progress.after) {
            return Ok(Some(progress));
        }
        let page_after = progress.after;
        let batch = match read_page(EventsAfterParams {
            after: progress.after,
            boards: vec![BoardRef::Id(progress.board_id)],
            item: None,
            limit: Some(500),
            budgeted: false,
        })
        .await
        {
            Ok(batch) => Some(batch),
            Err(ClientError::Api(err)) if err.code == ErrorCode::SnapshotRequired => None,
            Err(err) => return Err(err.into()),
        };
        let Some(batch) = batch.filter(|batch| batch.snapshot_required != Some(true)) else {
            missed.set();
            progress.reset = true;
            return Ok(Some(progress));
        };
        let mut rebound = false;
        for envelope in &batch.events {
            if envelope.seq.0 > through.seq.0 {
                return Ok(Some(progress));
            }
            if envelope.board == Some(progress.board_id) {
                let body = envelope.body()?;
                progress.after = envelope.cursor;
                if let Some(body) = body {
                    match &body {
                        EventBody::ItemDeleted {
                            item_id: deleted, ..
                        } if *deleted == item_id => {
                            return Err(TaskDeleted(format!("task {item_id} was deleted")).into());
                        }
                        EventBody::BoardDeleted { board_id } if *board_id == progress.board_id => {
                            return Err(TaskDeleted(format!(
                                "the board of task {item_id} was deleted"
                            ))
                            .into());
                        }
                        _ => {}
                    }
                    let moved_to = match &body {
                        EventBody::ItemBoardChanged {
                            item,
                            to,
                            departure: true,
                            ..
                        } if item.id == item_id => Some(to.board_id),
                        _ => None,
                    };
                    observe_event(&mut progress.observed, envelope.item, body, item_id);
                    if progress.observed.matches(condition) {
                        return Ok(None);
                    }
                    if let Some(board) = moved_to {
                        progress.board_id = board;
                        rebound = true;
                        break;
                    }
                }
            }
        }
        if rebound {
            continue;
        }
        if !batch.has_more.unwrap_or(batch.events.len() >= 500)
            || reached(batch.cursor)
            || batch.cursor == page_after
            || position(batch.cursor)
                .zip(position(page_after))
                .is_some_and(|(next, previous)| next <= previous)
        {
            return Ok(Some(progress));
        }
        progress.after = batch.cursor;
    }
}

fn is_not_found(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Api(api)) if api.code == ErrorCode::NotFound
    )
}

fn observe_event(
    observed: &mut Observed,
    event_item: Option<board_core::ItemId>,
    body: EventBody,
    item_id: board_core::ItemId,
) {
    match body {
        EventBody::ItemUpdated { item, changes, .. }
        | EventBody::ItemMoved { item, changes, .. }
        | EventBody::ItemClaimed { item, changes, .. }
        | EventBody::ItemReleased { item, changes, .. }
            if item.id == item_id && event_item == Some(item_id) =>
        {
            observe_status_changes(observed, changes);
            observed.status = item.status_id;
        }
        EventBody::ItemBoardChanged { item, changes, .. }
            if item.id == item_id && event_item == Some(item_id) =>
        {
            observe_status_changes(observed, Some(changes));
            observed.status = item.status_id;
        }
        EventBody::StatusCreated { status } | EventBody::StatusUpdated { status }
            if status.kind == ItemKind::Task =>
        {
            observed.set_status(StatusSnapshot {
                id: status.id,
                name: status.name,
                category: status.category,
            });
        }
        EventBody::StatusesReordered {
            kind: ItemKind::Task,
            statuses,
        } => {
            observed.statuses = statuses.into_iter().map(ObservedStatus::from).collect();
        }
        EventBody::StatusDeleted {
            status_id,
            kind: ItemKind::Task,
            moved_to,
            ..
        } => {
            observed.statuses.retain(|status| status.id != status_id);
            if observed.status == status_id
                && let Some(moved_to) = moved_to
            {
                observed.status = moved_to;
            }
        }
        _ => {}
    }
}

fn observe_status_changes(observed: &mut Observed, changes: Option<Vec<ItemChange>>) {
    if let Some(status) = changes.and_then(|changes| {
        changes.into_iter().find_map(|change| match change {
            ItemChange::Status { to, .. } => Some(to),
            _ => None,
        })
    }) {
        observed.set_status(status);
    }
}

/// The task's status and its board's task statuses at one log position.
struct Snapshot {
    item_id: board_core::ItemId,
    board_id: BoardId,
    observed: Observed,
    cursor: Cursor,
}

/// Attempts at a consistent snapshot before giving up on a task that keeps
/// changing between reads.
const SNAPSHOT_ATTEMPTS: usize = 8;

/// Reads the statuses between two reads of the task. When the task's version
/// did not change, its status held for the whole interval, so it pairs with
/// the statuses at their own cursor: one consistent position to follow from.
async fn read(client: &Client, item: &ItemRef) -> Result<Snapshot> {
    let mut before = read_card(client, item).await?;
    for _ in 0..SNAPSHOT_ATTEMPTS {
        let list = client
            .call::<ListStatusesMethod>(ListStatusesParams {
                board: BoardRef::Id(before.board_id),
                kind: ItemKind::Task,
            })
            .await?;
        let after = read_card(client, item).await?;
        if after.version == before.version {
            return Ok(Snapshot {
                item_id: after.id,
                board_id: after.board_id,
                observed: Observed {
                    status: after.status_id,
                    statuses: list
                        .statuses
                        .into_iter()
                        .map(ObservedStatus::from)
                        .collect(),
                },
                cursor: list.cursor,
            });
        }
        before = after;
    }
    Err(ApiError::new(
        ErrorCode::Unavailable,
        "the task kept changing while task wait read it; retry",
    )
    .into())
}

async fn read_card(client: &Client, item: &ItemRef) -> Result<ItemCard> {
    let card = client
        .call::<GetItemMethod>(GetItemParams { item: item.clone() })
        .await?
        .item
        .card;
    if card.kind != ItemKind::Task {
        return Err(ApiError::invalid_request("task wait requires a task item").into());
    }
    Ok(card)
}

#[cfg(test)]
mod tests {
    use super::missed_timeout_line;

    #[tokio::test]
    async fn hosted_replay_continues_then_reports_a_snapshot_gap() {
        assert_replay_snapshot_gap(false, 1).await;
    }

    #[tokio::test]
    async fn replay_treats_snapshot_error_as_a_gap() {
        assert_replay_snapshot_gap(true, 1).await;
    }

    #[tokio::test]
    async fn hosted_replay_accepts_an_opaque_scan_cursor() {
        assert_replay_snapshot_gap(false, 1 << 63).await;
    }

    async fn assert_replay_snapshot_gap(typed_error: bool, continuation: u64) {
        use super::*;
        let start = Cursor::start(board_core::StoreId::new());
        let cursor = |seq| Cursor {
            seq: board_core::Seq(seq),
            ..start
        };
        let mut after = Vec::new();
        let missed = MissedFlag::default();
        let result = replay_target_events(
            |params| {
                after.push(params.after);
                let reset = params.after != start;
                std::future::ready(if reset && typed_error {
                    Err(ClientError::Api(ApiError::snapshot_required(
                        "event log changed",
                    )))
                } else {
                    Ok(EventBatch {
                        events: Vec::new(),
                        cursor: cursor(if reset { 2 } else { continuation }),
                        has_more: Some(!reset),
                        snapshot_required: Some(reset),
                    })
                })
            },
            ReplayProgress {
                after: start,
                board_id: BoardId::new(),
                observed: Observed {
                    status: StatusId::new(),
                    statuses: Vec::new(),
                },
                reset: false,
            },
            ItemId::Task(board_core::TaskId::new()),
            cursor(3),
            &Condition::Category(StatusCategory::Done),
            &missed,
        )
        .await
        .expect("replay runs")
        .expect("condition does not match");
        assert_eq!(after, [start, cursor(continuation)]);
        assert!(result.reset && missed.get());
    }

    /// A timed-out wait that skipped events says so in both output modes;
    /// a plain timeout prints nothing (#217 review run 2, R2-D01).
    #[test]
    fn a_timeout_after_skipped_events_says_so() {
        assert_eq!(
            missed_timeout_line(false, false),
            None,
            "a plain timeout printed text"
        );
        assert_eq!(
            missed_timeout_line(true, false),
            None,
            "a plain timeout printed JSON"
        );
        let text = missed_timeout_line(false, true).expect("no text for a flagged timeout");
        assert!(
            text.starts_with("board: task wait timed out"),
            "the text line changed"
        );
        assert!(
            text.contains("may have reached and left the status"),
            "the text line changed"
        );
        let json = missed_timeout_line(true, true).expect("no JSON for a flagged timeout");
        let value: serde_json::Value = serde_json::from_str(&json).expect("the JSON line parses");
        assert_eq!(
            value,
            serde_json::json!({ "matched": false, "reason": "timeout", "may_have_missed": true }),
            "the JSON line changed"
        );
    }
}
