//! Attachment publication, collection and backup races.

use std::{
    fmt, fs,
    io::{self, Cursor},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use board_blob::{
    BlobError, BlobKey, BlobLock, BlobObject, BlobPage, BlobRef, BlobSpace, BlobStat, BlobStore,
    LocalBlobStore, Marker, PinnedBlobRoot, Staged,
};
use board_core::{
    ActorRef, Attachment, IdempotencyKey, ItemId, ItemRef, PageRequest, StoreId, Timestamp,
};
use board_daemon::{AttachmentLimits, Board, DaemonMeta, attachments::UploadRequest};
use board_protocol::{ApiError, ErrorCode, Request};
use board_store::Store;
use board_store_sqlite::{
    SqliteStore,
    test_support::{self, CommitFault},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::{Barrier, Notify, Semaphore},
    task::JoinSet,
    time::{sleep, timeout},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OWNER_UNKNOWN: &str = "attachment storage owner is unknown; retry later";
const ANOTHER: &str = "attachment storage belongs to another database; see the daemon log";
const UNAVAILABLE: &str = "attachment storage is unavailable";
const UNINSPECTABLE: &str = "attachment storage could not be inspected; retry later";
const UNADOPTED: &str =
    "attachment storage has files but no owner record; see the daemon log and the restore guide";
const DELETE_BUSY: &str = "delete capacity is busy; retry later";

#[derive(Debug, Default)]
struct Gate {
    entered: Notify,
    release: Notify,
}

impl Gate {
    async fn stop(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }
}

/// Releases a gate when dropped, also when a test returns early.
struct ReleaseGate<'a>(&'a Gate);

impl Drop for ReleaseGate<'_> {
    fn drop(&mut self) {
        self.0.release.notify_one();
    }
}

#[derive(Default)]
struct BeforePublish(Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl fmt::Debug for BeforePublish {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("BeforePublish").finish_non_exhaustive()
    }
}

impl BeforePublish {
    fn run(&self) -> Result<(), BlobError> {
        let hook = self
            .0
            .lock()
            .map_err(|_| BlobError::Internal("publish hook lock failed".to_owned()))?
            .take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(())
    }
}

struct ControlledBlobStore {
    inner: Arc<LocalBlobStore>,
    stage_barrier: Option<Barrier>,
    publish_gate: Option<Arc<Gate>>,
    publish_before_gate: Option<(Arc<Gate>, Arc<AtomicBool>)>,
    before_publish: Arc<BeforePublish>,
    copy_gate: Option<Arc<Gate>>,
    space: Option<Arc<SpaceScript>>,
    /// Stops each delete before it runs.
    delete_gate: Option<Arc<Gate>>,
    /// Arms `delete_gate` for one delete only.
    delete_once: Option<Arc<AtomicBool>>,
    /// The number of deletes that fail before they run.
    failing_deletes: Arc<AtomicU64>,
    fail_delete_many_once: Arc<AtomicBool>,
    store_deletes: AtomicU64,
    /// Keys whose every delete fails (a file that keeps failing).
    failing_keys: Arc<std::sync::Mutex<Vec<String>>>,
    /// The number of publications.
    published: Arc<AtomicU64>,
    /// Stops the next marker check once armed.
    marker_gate: Option<(Arc<Gate>, Arc<AtomicBool>)>,
    marker_read: Arc<std::sync::Mutex<MarkerRead>>,
    fail_pin: Arc<AtomicBool>,
    fail_listing: Arc<AtomicBool>,
    fail_write: Arc<AtomicBool>,
    pin_budget: Arc<AtomicU64>,
    internal: Arc<AtomicBool>,
}

impl fmt::Debug for ControlledBlobStore {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ControlledBlobStore")
            .finish_non_exhaustive()
    }
}

impl ControlledBlobStore {
    fn plain(inner: Arc<LocalBlobStore>) -> Self {
        Self {
            inner,
            stage_barrier: None,
            publish_gate: None,
            publish_before_gate: None,
            before_publish: Arc::default(),
            copy_gate: None,
            space: None,
            delete_gate: None,
            delete_once: None,
            failing_deletes: Arc::new(AtomicU64::new(0)),
            fail_delete_many_once: Arc::default(),
            store_deletes: AtomicU64::new(0),
            failing_keys: Arc::new(std::sync::Mutex::new(Vec::new())),
            published: Arc::new(AtomicU64::new(0)),
            marker_read: Arc::new(std::sync::Mutex::new(MarkerRead::Real)),
            fail_pin: Arc::new(AtomicBool::new(false)),
            fail_listing: Arc::new(AtomicBool::new(false)),
            fail_write: Arc::new(AtomicBool::new(false)),
            pin_budget: Arc::new(AtomicU64::new(u64::MAX)),
            internal: Arc::new(AtomicBool::new(false)),
            marker_gate: None,
        }
    }
}

fn scripted_failure(internal: &AtomicBool, message: &str) -> BlobError {
    if internal.load(Ordering::Acquire) {
        BlobError::Internal("scripted internal failure".to_owned())
    } else {
        BlobError::Unavailable(message.to_owned())
    }
}

#[derive(Clone, Copy, Debug)]
enum MarkerRead {
    Real,
    Hidden,
    HiddenOnce,
    ForeignThenReal(StoreId),
    AbsentThenIo,
    Fail,
}

/// Scripted free space: `available` is read when `space()` is called, and
/// while `armed` the next call waits on the gate after reading it, so the
/// caller holds a sample that goes stale.
#[derive(Debug)]
struct SpaceScript {
    total: u64,
    available: AtomicU64,
    armed: AtomicBool,
    gate: Gate,
}

#[async_trait]
impl BlobStore for ControlledBlobStore {
    async fn pin_root(&self) -> Result<Arc<dyn PinnedBlobRoot>, BlobError> {
        if self.fail_pin.load(Ordering::Acquire) {
            return Err(scripted_failure(&self.internal, "scripted pin failure"));
        }
        match self.pin_budget.load(Ordering::Acquire) {
            u64::MAX => {}
            0 => return Err(scripted_failure(&self.internal, "scripted pin failure")),
            left => self.pin_budget.store(left - 1, Ordering::Release),
        }
        Ok(Arc::new(ControlledBlobRoot {
            inner: self.inner.pin_root().await?,
            publish_gate: self.publish_gate.clone(),
            publish_before_gate: self.publish_before_gate.clone(),
            before_publish: Arc::clone(&self.before_publish),
            published: Arc::clone(&self.published),
            delete_gate: self.delete_gate.clone(),
            delete_once: self.delete_once.clone(),
            failing_deletes: Arc::clone(&self.failing_deletes),
            fail_delete_many_once: Arc::clone(&self.fail_delete_many_once),
            failing_keys: Arc::clone(&self.failing_keys),
            marker_read: Arc::clone(&self.marker_read),
            marker_gate: self.marker_gate.clone(),
            fail_listing: Arc::clone(&self.fail_listing),
            fail_write: Arc::clone(&self.fail_write),
            internal: Arc::clone(&self.internal),
        }))
    }

    async fn stage(
        &self,
        body: &mut (dyn AsyncRead + Send + Unpin),
        max_bytes: u64,
    ) -> Result<Staged, BlobError> {
        let staged = self.inner.stage(body, max_bytes).await?;
        if let Some(barrier) = &self.stage_barrier {
            timeout(Duration::from_secs(10), barrier.wait())
                .await
                .map_err(|_| BlobError::Internal("both uploads must reach staging".into()))?;
        }
        Ok(staged)
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        self.before_publish.run()?;
        let blob = self.inner.publish(staged).await?;
        self.published.fetch_add(1, Ordering::AcqRel);
        if let Some(gate) = &self.publish_gate {
            gate.stop().await;
        }
        Ok(blob)
    }

    async fn discard(&self, staged: Staged) {
        self.inner.discard(staged).await;
    }

    async fn get(&self, key: &BlobKey) -> Result<BlobObject, BlobError> {
        self.inner.get(key).await
    }

    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
        self.inner.stat(key).await
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.store_deletes.fetch_add(1, Ordering::Relaxed);
        self.pin_root().await?.delete(key).await
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        self.store_deletes.fetch_add(1, Ordering::Relaxed);
        self.inner.delete_many(keys).await
    }

    async fn space(&self) -> Result<Option<BlobSpace>, BlobError> {
        let Some(script) = &self.space else {
            return self.inner.space().await;
        };
        let available = script.available.load(Ordering::Acquire);
        if script.armed.swap(false, Ordering::AcqRel) {
            script.gate.stop().await;
        }
        Ok(Some(BlobSpace {
            available_bytes: available,
            total_bytes: script.total,
        }))
    }

    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        self.inner.read_store_id().await
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        self.inner.write_store_id(id).await
    }

    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError> {
        self.inner.list(after, limit).await
    }

    async fn copy_to_dir(&self, key: &BlobKey, dest_root: &Path) -> Result<u64, BlobError> {
        if let Some(gate) = &self.copy_gate {
            gate.stop().await;
        }
        self.inner.copy_to_dir(key, dest_root).await
    }

    async fn presign_get(
        &self,
        key: &BlobKey,
        ttl: Duration,
    ) -> Result<Option<url::Url>, BlobError> {
        self.inner.presign_get(key, ttl).await
    }
}

struct ControlledBlobRoot {
    inner: Arc<dyn PinnedBlobRoot>,
    publish_gate: Option<Arc<Gate>>,
    publish_before_gate: Option<(Arc<Gate>, Arc<AtomicBool>)>,
    before_publish: Arc<BeforePublish>,
    published: Arc<AtomicU64>,
    delete_gate: Option<Arc<Gate>>,
    delete_once: Option<Arc<AtomicBool>>,
    failing_deletes: Arc<AtomicU64>,
    fail_delete_many_once: Arc<AtomicBool>,
    failing_keys: Arc<std::sync::Mutex<Vec<String>>>,
    marker_read: Arc<std::sync::Mutex<MarkerRead>>,
    marker_gate: Option<(Arc<Gate>, Arc<AtomicBool>)>,
    fail_listing: Arc<AtomicBool>,
    fail_write: Arc<AtomicBool>,
    internal: Arc<AtomicBool>,
}

impl fmt::Debug for ControlledBlobRoot {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ControlledBlobRoot")
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl PinnedBlobRoot for ControlledBlobRoot {
    async fn confirm_marker(&self, expected: StoreId) -> Result<Marker, BlobError> {
        if let Some((gate, armed)) = &self.marker_gate
            && armed.swap(false, Ordering::AcqRel)
        {
            gate.stop().await;
        }
        let mode = {
            let mut mode = self
                .marker_read
                .lock()
                .map_err(|_| BlobError::Internal("marker read lock failed".to_owned()))?;
            match *mode {
                MarkerRead::HiddenOnce | MarkerRead::ForeignThenReal(_) => {
                    std::mem::replace(&mut *mode, MarkerRead::Real)
                }
                MarkerRead::AbsentThenIo => std::mem::replace(&mut *mode, MarkerRead::Fail),
                mode => mode,
            }
        };
        match mode {
            MarkerRead::Real => self.inner.confirm_marker(expected).await,
            MarkerRead::ForeignThenReal(id) => Ok(Marker::Present(id)),
            MarkerRead::Hidden | MarkerRead::HiddenOnce | MarkerRead::AbsentThenIo => {
                Ok(Marker::Absent)
            }
            MarkerRead::Fail => Err(scripted_failure(
                &self.internal,
                "scripted marker read failure",
            )),
        }
    }

    async fn install_marker(&self, id: StoreId) -> Result<(), BlobError> {
        if self.fail_write.load(Ordering::Acquire) {
            return Err(scripted_failure(
                &self.internal,
                "scripted marker write failure",
            ));
        }
        self.inner.install_marker(id).await
    }

    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        let mode = {
            let mut mode = self
                .marker_read
                .lock()
                .map_err(|_| BlobError::Internal("marker read lock failed".to_owned()))?;
            if matches!(*mode, MarkerRead::ForeignThenReal(_)) {
                std::mem::replace(&mut *mode, MarkerRead::Real)
            } else {
                *mode
            }
        };
        match mode {
            MarkerRead::Real | MarkerRead::HiddenOnce => self.inner.read_store_id().await,
            MarkerRead::ForeignThenReal(id) => Ok(Some(id)),
            MarkerRead::Hidden | MarkerRead::AbsentThenIo => Ok(None),
            MarkerRead::Fail => Err(scripted_failure(
                &self.internal,
                "scripted marker read failure",
            )),
        }
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        if self.fail_write.load(Ordering::Acquire) {
            return Err(scripted_failure(
                &self.internal,
                "scripted marker write failure",
            ));
        }
        self.inner.write_store_id(id).await
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        if let Some(gate) = &self.delete_gate
            && self
                .delete_once
                .as_ref()
                .is_none_or(|armed| armed.swap(false, Ordering::AcqRel))
        {
            gate.stop().await;
        }
        if self
            .failing_deletes
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(BlobError::Unavailable("scripted delete failure".to_owned()));
        }
        if self
            .failing_keys
            .lock()
            .map_err(|_| BlobError::Internal("failing keys poisoned".to_owned()))?
            .contains(&key.to_string())
        {
            return Err(BlobError::Unavailable("scripted key failure".to_owned()));
        }
        self.inner.delete(key).await
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        if self
            .fail_delete_many_once
            .fetch_and(false, Ordering::AcqRel)
        {
            return Err(BlobError::Unavailable(
                "scripted batch delete failure".to_owned(),
            ));
        }
        self.inner.delete_many(keys).await
    }

    async fn list_page(&self, after: Option<&BlobKey>, limit: u32) -> Result<BlobPage, BlobError> {
        if self.fail_listing.load(Ordering::Acquire) {
            return Err(scripted_failure(&self.internal, "scripted listing failure"));
        }
        self.inner.list_page(after, limit).await
    }

    async fn list_group(&self, after: Option<&BlobKey>) -> Result<BlobPage, BlobError> {
        if self.fail_listing.load(Ordering::Acquire) {
            return Err(scripted_failure(&self.internal, "scripted listing failure"));
        }
        self.inner.list_group(after).await
    }

    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
        self.inner.stat(key).await
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        self.before_publish.run()?;
        let blob = if let Some((gate, armed)) = &self.publish_before_gate
            && armed.swap(false, Ordering::AcqRel)
        {
            let gate = Arc::clone(gate);
            let inner = Arc::clone(&self.inner);
            tokio::spawn(async move {
                gate.stop().await;
                let result = inner.publish(staged).await;
                gate.entered.notify_one();
                result
            })
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))??
        } else {
            self.inner.publish(staged).await?
        };
        self.published.fetch_add(1, Ordering::AcqRel);
        if let Some(gate) = &self.publish_gate {
            gate.stop().await;
        }
        Ok(blob)
    }
}

fn meta() -> DaemonMeta {
    DaemonMeta {
        version: "test".to_owned(),
        build: "attachments-test".to_owned(),
        pid: 1,
        started_at: Timestamp(1),
        http_url: None,
        fleet_bin: None,
    }
}

async fn dispatch(board: &Board, actor: &ActorRef, request: Value) -> Result<Value, ApiError> {
    let request = serde_json::from_value::<Request>(request)
        .map_err(|error| ApiError::invalid_request(error.to_string()))?;
    board.dispatch(request, actor).await
}

fn assert_storage_refusal<T>(
    result: Result<T, ApiError>,
    retryable: bool,
    message: &str,
) -> TestResult {
    let error = result.err().ok_or("expected storage refusal")?;
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert_eq!(error.retryable, retryable);
    assert_eq!(error.message, message);
    Ok(())
}

async fn setup(blobs: Arc<dyn BlobStore>) -> TestResult<(TempDir, Arc<Board>, ActorRef, ItemId)> {
    setup_with(blobs, None, None).await
}

/// Sets optional hooks after upload admission and delete commit.
async fn setup_with(
    blobs: Arc<dyn BlobStore>,
    admitted: Option<board_daemon::attachments::UploadHook>,
    deleted: Option<board_daemon::attachments::UploadHook>,
) -> TestResult<(TempDir, Arc<Board>, ActorRef, ItemId)> {
    let (temp, board, actor, item, _) = Box::pin(setup_parts(blobs, admitted, deleted)).await?;
    Ok((temp, board, actor, item))
}

/// Returns the test setup and its SQLite store.
async fn setup_parts(
    blobs: Arc<dyn BlobStore>,
    admitted: Option<board_daemon::attachments::UploadHook>,
    deleted: Option<board_daemon::attachments::UploadHook>,
) -> TestResult<(TempDir, Arc<Board>, ActorRef, ItemId, Arc<SqliteStore>)> {
    Box::pin(setup_with_lock(
        blobs,
        BlobLock::default(),
        admitted,
        deleted,
    ))
    .await
}

async fn setup_with_lock(
    blobs: Arc<dyn BlobStore>,
    lock: BlobLock,
    admitted: Option<board_daemon::attachments::UploadHook>,
    deleted: Option<board_daemon::attachments::UploadHook>,
) -> TestResult<(TempDir, Arc<Board>, ActorRef, ItemId, Arc<SqliteStore>)> {
    let temp = tempfile::tempdir()?;
    let database = temp.path().join("board.db");
    let store = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&database)).await??);
    let store_trait: Arc<dyn Store> = Arc::clone(&store) as Arc<dyn Store>;
    let mut board = Board::new(store_trait, meta()).with_attachments(
        blobs,
        lock,
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    if let Some(hook) = admitted {
        board = board.with_upload_admitted_hook(hook);
    }
    if let Some(hook) = deleted {
        board = board.with_delete_committed_hook(hook);
    }
    let board = Arc::new(board);

    let registration = dispatch(
        &board,
        &ActorRef::LocalAdmin,
        json!({"method":"register_agent","params":{"name":"attachment-race"}}),
    )
    .await?;
    let token = registration["token"]
        .as_str()
        .ok_or("registration omitted token")?;
    let actor = board.authenticate(token).await?.actor();
    dispatch(
        &board,
        &actor,
        json!({"method":"create_board","params":{"slug":"attachments-race"}}),
    )
    .await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Upload target"}}),
    )
    .await?;
    let item = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    Ok((temp, board, actor, item, store))
}

fn upload_request(item: ItemId, size: u64) -> UploadRequest {
    UploadRequest {
        item: ItemRef::Id(item),
        comment: None,
        name: "same.bin".to_owned(),
        content_type: Some("application/octet-stream".to_owned()),
        content_length: Some(size),
        idempotency_key: None,
        if_owner: None,
        if_board: None,
    }
}

#[tokio::test]
async fn unconfirmed_upload_keeps_the_committed_record_and_file() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = local.clone();
    let (_home, normal, actor, item) = setup(Arc::clone(&blobs)).await?;
    let gate = super::retry::GateStore::around(Arc::clone(normal.store())).report_unknown_upload();
    let board = Board::new(Arc::new(gate), meta()).with_attachments(
        blobs,
        BlobLock::default(),
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    let service = board.attachments().ok_or("expected attachment storage")?;
    for (key, bytes, count) in [
        (None, b"sample A".as_slice(), 1),
        (Some("upload"), b"sample B".as_slice(), 2),
    ] {
        let mut request = upload_request(item, u64::try_from(bytes.len())?);
        request.name = format!("upload-{count}.bin");
        request.idempotency_key = key.map(IdempotencyKey::parse).transpose()?;
        let mut body = Cursor::new(bytes);
        let result = timeout(
            Duration::from_secs(10),
            service.upload(request, &actor, None, &mut body),
        )
        .await?;
        let error = result.err().ok_or("expected an unconfirmed upload")?;
        let reply = serde_json::to_value(board_protocol::Response::Err(error))?;
        assert_eq!(reply["error"]["code"], "unavailable");
        assert_eq!(reply["error"]["details"]["outcome"], "unknown");
        assert_eq!(reply["error"]["retryable"], key.is_some());
        let records = normal
            .store()
            .list_attachments(item, None, PageRequest::first())
            .await?;
        assert_eq!(records.items.len(), count);
        assert!(
            holds_file(&local, bytes).await?,
            "expected the attachment file"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collector_waits_for_deduplicating_upload_to_commit_its_row() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let bytes = b"old unreferenced attachment";
    let mut old_body = Cursor::new(bytes.to_vec());
    let old_stage = local.stage(&mut old_body, 1024).await?;
    let old_blob = local.publish(old_stage).await?;

    let gate = Arc::new(Gate::default());
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore {
        inner: Arc::clone(&local),
        publish_gate: Some(Arc::clone(&gate)),
        copy_gate: None,
        space: None,
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    // The blob store already belongs to this database (the restore guard
    // would otherwise refuse the pass before it ever waits for the lock),
    // and no grace period: only the lock can keep the old blob alive.
    local.write_store_id(board.store().store_id()).await?;
    service.set_collection_grace_for_testing(Duration::ZERO);
    let upload_actor = actor.clone();
    let upload_size = u64::try_from(bytes.len())?;
    let upload = tokio::spawn(async move {
        let mut body = Cursor::new(bytes.to_vec());
        service
            .upload(
                upload_request(item, upload_size),
                &upload_actor,
                None,
                &mut body,
            )
            .await
    });
    timeout(Duration::from_secs(5), gate.entered.notified()).await?;

    let collector_service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let (started, has_started) = tokio::sync::oneshot::channel();
    let mut collector = tokio::spawn(async move {
        let _ = started.send(());
        collector_service.collect_garbage().await
    });
    has_started.await?;
    sleep(Duration::from_millis(50)).await;
    assert!(
        !collector.is_finished(),
        "collector passed the shared upload lock"
    );

    gate.release.notify_one();
    let uploaded = timeout(Duration::from_secs(5), upload).await???;
    let size = u64::try_from(bytes.len())?;
    assert_eq!(uploaded.attachment.size, size);
    let stats = timeout(Duration::from_secs(5), &mut collector).await???;
    assert_eq!(stats.deleted, 0);
    assert_eq!(local.stat(&old_blob.key).await?.size, size);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_keeps_snapshot_blobs_while_attachments_are_deleted() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore {
        inner: Arc::clone(&local),
        publish_gate: None,
        copy_gate: Some(Arc::clone(&gate)),
        space: None,
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    service.set_collection_grace_for_testing(Duration::from_millis(10));
    let bytes = b"backup snapshot attachment";
    let mut body = Cursor::new(bytes.to_vec());
    let uploaded = service
        .upload(
            upload_request(item, u64::try_from(bytes.len())?),
            &actor,
            None,
            &mut body,
        )
        .await?;
    let destination = temp.path().join("backup");
    let backup_service = Arc::clone(&service);
    let backup_destination = destination.clone();
    let backup = tokio::spawn(async move { backup_service.backup(&backup_destination).await });
    timeout(Duration::from_secs(5), gate.entered.notified()).await?;

    let retained_bytes = b"kept outside the backup snapshot";
    let mut retained_body = Cursor::new(retained_bytes.to_vec());
    service
        .upload(
            upload_request(item, u64::try_from(retained_bytes.len())?),
            &actor,
            None,
            &mut retained_body,
        )
        .await?;
    // The delete commits. Its erase waits while the backup copies the file.
    let mut delete = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move {
            dispatch(
                &board,
                &actor,
                json!({"method":"delete_attachment","params":{"attachment":uploaded.attachment.id}}),
            )
            .await
        }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while board.store().pending_blob_erasures().await?.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the delete did not commit"
        );
        sleep(Duration::from_millis(10)).await;
    }
    let collector_service = Arc::clone(&service);
    let (started, has_started) = tokio::sync::oneshot::channel();
    let mut collector = tokio::spawn(async move {
        let _ = started.send(());
        collector_service.collect_garbage().await
    });
    has_started.await?;
    sleep(Duration::from_millis(50)).await;
    assert!(
        !collector.is_finished(),
        "collector passed the shared backup lock"
    );
    assert!(
        !delete.is_finished(),
        "the delete's erase passed the shared backup lock"
    );

    gate.release.notify_one();
    let result = timeout(Duration::from_secs(5), backup).await???;
    assert_eq!(result.attachments, 1);
    let size = u64::try_from(bytes.len())?;
    assert_eq!(result.bytes, size);
    let stats = timeout(Duration::from_secs(5), &mut collector).await???;
    assert_eq!(stats.deleted, 0);
    timeout(Duration::from_secs(5), &mut delete)
        .await??
        .map_err(|error| format!("{error:?}"))?;
    // The erase removes the file after the backup. The collector has no work.
    let uploaded_key = format!("sha256/{}", uploaded.attachment.sha256).parse()?;
    assert!(matches!(
        local.stat(&uploaded_key).await,
        Err(BlobError::NotFound)
    ));
    sleep(Duration::from_millis(25)).await;
    assert_eq!(service.collect_garbage().await?.deleted, 0);

    let backup_database = destination.join("board.db");
    let backup_store =
        tokio::task::spawn_blocking(move || SqliteStore::open(&backup_database)).await??;
    let (snapshot_attachment, key) = backup_store
        .attachment_blob(uploaded.attachment.id)
        .await?
        .value;
    assert_eq!(snapshot_attachment.size, size);
    let backup_blobs = LocalBlobStore::open(destination.join("attachments")).await?;
    assert_eq!(backup_blobs.stat(&key.parse()?).await?.size, size);
    backup_store.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backup_finishes_after_disconnect_and_before_shutdown() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let blobs = Arc::new(ControlledBlobStore {
        copy_gate: Some(Arc::clone(&gate)),
        ..ControlledBlobStore::plain(local)
    });
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let _release = ReleaseGate(&gate);
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let bytes = b"backup after disconnect";
    let mut body = Cursor::new(bytes);
    let uploaded = service
        .upload(
            upload_request(item, u64::try_from(bytes.len())?),
            &actor,
            None,
            &mut body,
        )
        .await?;
    let destination = temp.path().join("backup");
    let partial = temp.path().join("backup.partial");
    let params = json!({"method":"backup","params":{"dir":destination}});
    let request = tokio::spawn({
        let board = Arc::clone(&board);
        let params = params.clone();
        async move { dispatch(&board, &ActorRef::LocalAdmin, params).await }
    });
    timeout(Duration::from_secs(5), gate.entered.notified()).await?;
    request.abort();
    assert!(matches!(request.await, Err(error) if error.is_cancelled()));

    let retry = timeout(
        Duration::from_secs(5),
        dispatch(&board, &ActorRef::LocalAdmin, params),
    )
    .await;
    assert!(
        matches!(&retry, Ok(Err(error)) if error.code == ErrorCode::InvalidRequest
            && error.message == "backup partial directory already exists"),
        "backup retry must refuse the partial directory: {retry:?}"
    );
    assert!(
        partial.is_dir(),
        "disconnected backup lost the partial directory"
    );
    assert!(!destination.exists());

    let mut drain = std::pin::pin!(service.drain());
    assert!(
        futures::poll!(&mut drain).is_pending(),
        "shutdown drain must wait for the disconnected backup"
    );
    gate.release.notify_one();
    timeout(Duration::from_secs(5), &mut drain).await?;
    assert!(!partial.exists());
    assert!(destination.join("board.db").is_file());
    let backup_blobs = LocalBlobStore::open(destination.join("attachments")).await?;
    let key = format!("sha256/{}", uploaded.attachment.sha256).parse()?;
    assert_eq!(
        backup_blobs.stat(&key).await?.size,
        uploaded.attachment.size
    );
    Ok(())
}

/// The restore guard: a blob store recorded for another database is never
/// collected, even when its orphan is past the grace period. The control at
/// the end proves the grace alone would not have kept the orphan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collector_refuses_a_blob_store_recorded_for_another_database() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = local.clone();
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    service.set_collection_grace_for_testing(Duration::from_millis(10));
    let mut referenced_body = Cursor::new(b"referenced".to_vec());
    service
        .upload(upload_request(item, 10), &actor, None, &mut referenced_body)
        .await?;

    let mut orphan_body = Cursor::new(b"orphan".to_vec());
    let orphan_stage = local.stage(&mut orphan_body, 1024).await?;
    let orphan = local.publish(orphan_stage).await?;
    let own_id = local
        .read_store_id()
        .await?
        .ok_or("the upload recorded no store id")?;
    let marker = temp.path().join("attachments/store_id");
    let other_id = StoreId::new().to_string();
    tokio::fs::write(&marker, &other_id).await?;

    // Two passes past the grace: the orphan would be eligible, but the store
    // belongs to another database.
    assert_storage_refusal(service.collect_garbage().await, false, ANOTHER)?;
    sleep(Duration::from_millis(25)).await;
    assert_storage_refusal(service.collect_garbage().await, false, ANOTHER)?;
    let mut warm_body = Cursor::new(b"new upload".to_vec());
    let warm_upload = service
        .upload(upload_request(item, 10), &actor, None, &mut warm_body)
        .await;
    assert!(matches!(
        warm_upload,
        Err(ApiError {
            code: ErrorCode::Unavailable,
            retryable: false,
            ..
        })
    ));
    assert_eq!(local.stat(&orphan.key).await?.size, 6);
    assert_eq!(tokio::fs::read_to_string(&marker).await?, other_id);

    let restarted = Board::new(Arc::clone(board.store()), meta()).with_attachments(
        local.clone(),
        BlobLock::default(),
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    let service_after_restart = restarted
        .attachments()
        .ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"new upload".to_vec());
    let upload = service_after_restart
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert!(matches!(
        upload,
        Err(ApiError {
            code: ErrorCode::Unavailable,
            retryable: false,
            ..
        })
    ));
    assert_eq!(tokio::fs::read_to_string(&marker).await?, other_id);

    // Control: with this database's id back, the same passes collect it.
    tokio::fs::write(&marker, own_id.to_string()).await?;
    service.collect_garbage().await?;
    sleep(Duration::from_millis(25)).await;
    service.collect_garbage().await?;
    assert!(matches!(
        local.stat(&orphan.key).await,
        Err(BlobError::NotFound)
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pin_lists_the_detached_directory() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = LocalBlobStore::open(&root).await?;
    let staged = local.stage(&mut Cursor::new(b"old blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    let pinned = local.pin_root().await?;

    tokio::fs::rename(&root, temp.path().join("saved")).await?;
    tokio::fs::create_dir(&root).await?;

    assert_eq!(pinned.list(None, 10).await?, vec![blob.key]);
    assert_eq!(local.list(None, 10).await?, Vec::<BlobKey>::new());
    Ok(())
}

async fn seed_flat_upload_digest(
    home: &TempDir,
    attachment: &Attachment,
    flat: &str,
) -> TestResult<board_core::Fingerprint> {
    seed_upload_digest(home, attachment, b"board.attachment.add.v1\0", flat).await
}

async fn seed_upload_digest(
    home: &TempDir,
    attachment: &Attachment,
    domain: &[u8],
    name: &str,
) -> TestResult<board_core::Fingerprint> {
    use sha2::{Digest as _, Sha256};

    let mut digest = Sha256::new();
    digest.update(domain);
    for field in [
        attachment.item_id.to_string().as_str(),
        "",
        name,
        attachment.sha256.as_str(),
    ] {
        digest.update(u64::try_from(field.len())?.to_be_bytes());
        digest.update(field.as_bytes());
    }
    digest.update([0]);
    digest.update(1_u64.to_be_bytes());
    let old = board_core::Fingerprint::from_bytes(digest.finalize().into());
    rewrite_delete_ledger(
        home,
        "UPDATE idempotency SET fingerprint=? WHERE key='upgrade-upload'".into(),
        Some(old.to_string()),
    )
    .await?;
    Ok(old)
}

async fn assert_flat_upload_retry(case: &str, raw: &str, flat: &str) -> TestResult {
    assert!(!board_core::holds_token(raw));
    assert!(!board_core::holds_token(flat));
    assert_eq!(
        board_core::AttachmentName::legacy_upload_name(raw).as_str(),
        flat
    );
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments disabled")?;
    let key = IdempotencyKey::parse("upgrade-upload")?;
    let request = |name: &str| UploadRequest {
        name: name.to_owned(),
        content_type: None,
        idempotency_key: Some(key.clone()),
        ..upload_request(item, 1)
    };
    let first = service
        .upload(request(flat), &actor, None, &mut Cursor::new(b"x"))
        .await?;
    assert_eq!(first.attachment.name.as_str(), flat);
    let old = seed_flat_upload_digest(&home, &first.attachment, flat).await?;
    let saved = board
        .store()
        .lookup_idempotency(
            actor.id().ok_or("upload actor")?,
            &key,
            "attachment.add",
            &old,
            Timestamp::now(),
        )
        .await?
        .ok_or("missing live v1 row")?;
    assert_eq!(saved.cursor, first.cursor);
    let retry = service
        .upload(request(raw), &actor, None, &mut Cursor::new(b"x"))
        .await;
    let refused = matches!(&retry,
        Err(ApiError { code: ErrorCode::InvalidRequest, details: Some(details), .. })
            if details["reason"] == "token_in_text" && details["field"] == "attachment.name"
    );
    assert!(
        !refused,
        "{case} retry must replay the flat upload, not token_in_text"
    );
    let replay = retry.map_err(|_| "unexpected replay error")?;
    assert!(replay.replayed);
    assert_eq!(replay.attachment, first.attachment);
    assert_eq!(replay.cursor, first.cursor);
    assert!(
        serde_json::to_value(&replay.attachment)?
            .get("path")
            .is_none()
    );
    assert_eq!(board.store().head().await?, first.cursor);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_replays_at_the_path_edge() -> TestResult {
    let folder = "x".repeat(198);
    let leaf = format!("note{}", "a".repeat(53));
    let raw = format!("{folder}/{leaf}");
    let flat = format!("{folder}{leaf}");
    assert_eq!((raw.len(), flat.len()), (256, 255));
    assert_flat_upload_retry("255-byte edge", &raw, &flat).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_uploads_share_one_result_per_key() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let mut controlled = ControlledBlobStore::plain(Arc::clone(&local));
    controlled.stage_barrier = Some(Barrier::new(2));
    let (home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    local.write_store_id(board.store().store_id()).await?;
    let service = board.attachments().ok_or("attachments disabled")?;
    let key = IdempotencyKey::parse("upgrade-upload")?;
    let upload = async |name: &str| {
        let request = UploadRequest {
            name: name.to_owned(),
            content_type: None,
            idempotency_key: Some(key.clone()),
            ..upload_request(item, 1)
        };
        service
            .upload(request, &actor, None, &mut Cursor::new(b"x"))
            .await
    };
    let flat = "docsreport.txt";
    let folder = "docs/report.txt";
    let start = board.store().head().await?;
    let (left, right) = tokio::join!(Box::pin(upload(flat)), Box::pin(upload(flat)));
    let (left, right) = (left?, right?);
    assert_ne!(left.replayed, right.replayed);
    assert_eq!(left.attachment, right.attachment);
    assert_eq!(left.cursor, right.cursor);
    assert_eq!(left.cursor.seq.0, start.seq.0 + 1);
    assert_eq!(board.store().head().await?, left.cursor);

    for (domain, matching, different) in [
        (None, flat, folder),
        (Some(b"board.attachment.add.v2\0"), flat, folder),
        (Some(b"board.attachment.add.v1\0"), folder, "other.txt"),
    ] {
        if let Some(domain) = domain {
            seed_upload_digest(&home, &left.attachment, domain, flat).await?;
        }
        let (retry, change) = tokio::join!(Box::pin(upload(matching)), Box::pin(upload(different)));
        let retry = retry?;
        assert!(retry.replayed);
        assert_eq!(retry.attachment, left.attachment);
        assert_eq!(retry.cursor, left.cursor);
        assert!(
            matches!(change, Err(ApiError { code: ErrorCode::Conflict, details: Some(details), .. })
            if details["reason"] == "idempotency_key_reused")
        );
        assert_eq!(board.store().head().await?, left.cursor);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_uses_the_name_rule_of_the_stored_digest() -> TestResult {
    use board_core::AttachmentName;

    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments disabled")?;
    let key = IdempotencyKey::parse("upgrade-upload")?;
    let folder = "x/".repeat(7);
    let body = "a".repeat(53);
    let original = format!("{folder}bat-{body}");
    let folded = format!("{folder}bat/{body}");
    assert_eq!(AttachmentName::sanitize(&folded).as_str(), original);
    assert_ne!(AttachmentName::replay_path(&folded).as_str(), original);
    let request = |name: &str| UploadRequest {
        name: name.to_owned(),
        content_type: None,
        idempotency_key: Some(key.clone()),
        ..upload_request(item, 1)
    };
    let saved = service
        .upload(request(&original), &actor, None, &mut Cursor::new(b"x"))
        .await?;
    let equivalent = service
        .upload(request(&folded), &actor, None, &mut Cursor::new(b"x"))
        .await?;
    assert!(equivalent.replayed);
    assert_eq!(equivalent.attachment, saved.attachment);
    assert_eq!(equivalent.cursor, saved.cursor);
    seed_upload_digest(
        &home,
        &saved.attachment,
        b"board.attachment.add.v2\0",
        &original,
    )
    .await?;
    let changed = service
        .upload(request(&folded), &actor, None, &mut Cursor::new(b"x"))
        .await;
    assert!(
        matches!(changed, Err(ApiError { code: ErrorCode::Conflict, details: Some(details), .. })
        if details["reason"] == "idempotency_key_reused"),
        "distinct stored paths require distinct keys"
    );
    assert_eq!(board.store().head().await?, saved.cursor);
    let replay = service
        .upload(request(&original), &actor, None, &mut Cursor::new(b"x"))
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.attachment, saved.attachment);
    assert_eq!(replay.cursor, saved.cursor);
    assert_eq!(board.store().head().await?, saved.cursor);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_replays_the_stored_path_and_cursor() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments disabled")?;
    let folder = "x/".repeat(7);
    let body = "a".repeat(53);
    let raw = format!("{folder}bat/{body}");
    let name = format!("{folder}bat_{body}").parse::<board_core::AttachmentName>()?;
    assert!(!board_core::secret::holds_attachment_token(&raw));
    assert_ne!(board_core::AttachmentName::sanitize(&raw), name);
    let key = IdempotencyKey::parse("path-upload")?;
    local.write_store_id(board.store().store_id()).await?;
    let staged = local.stage(&mut Cursor::new(b"x"), 1024).await?;
    let blob = local.publish(staged).await?;
    let sha256 = board_core::Sha256Hex::parse(&blob.sha256)?;
    let ctx = board_store::WriteCtx {
        actor: actor.clone(),
        now: Timestamp::now(),
        idempotency: Some(board_store::Idempotency {
            key: key.clone(),
            method: "attachment.add".to_owned(),
            fingerprint: board_store::attachment_add_v2_fingerprint(
                item, None, &name, None, &sha256, blob.size,
            ),
        }),
        surface: None,
        client_session: None,
    };
    let new = board_store::NewAttachment {
        item,
        comment: None,
        blob: board_core::BlobDigest {
            key: blob.key.to_string(),
            size: blob.size,
            sha256,
        },
        name,
        content_type: board_core::ContentType::parse("text/plain")?,
        quota_bytes: 1024,
        total_quota_bytes: 1024,
        if_owner: None,
        if_board: None,
    };
    let saved = board.store().add_attachment(&ctx, new).await?;
    let request = UploadRequest {
        name: raw,
        content_type: None,
        idempotency_key: Some(key),
        ..upload_request(item, 1)
    };
    let replay = service
        .upload(request.clone(), &actor, None, &mut Cursor::new(b"x"))
        .await?;
    assert!(replay.replayed);
    assert_eq!(replay.attachment, saved.value);
    assert_eq!(replay.cursor, saved.cursor);
    let changed = service
        .upload(request, &actor, None, &mut Cursor::new(b"y"))
        .await;
    assert!(
        matches!(changed, Err(ApiError { code: ErrorCode::Conflict, details: Some(details), .. })
        if details["reason"] == "idempotency_key_reused")
    );
    assert_eq!(board.store().head().await?, saved.cursor);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_checks_the_name_at_the_path_edge() -> TestResult {
    let folder = "x".repeat(198);
    let leaf = format!("bat_{}", "a".repeat(53));
    let raw = format!("{folder}/{leaf}");
    let flat = format!("{folder}{leaf}");
    assert_eq!((raw.len(), flat.len()), (256, 255));
    assert_upload_name_refused(&raw, Some(&flat)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_replays_across_a_segment_fold() -> TestResult {
    let leaf = "a".repeat(52);
    let raw = format!("{}bat/{leaf}", "x/".repeat(7));
    let flat = format!("{}bat{leaf}", "x".repeat(7));
    assert_eq!((raw.len(), flat.len()), (70, 62));
    assert_flat_upload_retry("ninth-segment fold", &raw, &flat).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn raw_attachment_token_is_refused_without_reading_the_body() -> TestResult {
    assert_upload_name_refused(&format!("docs/bat_{}", "a".repeat(52)), None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_checks_folder_names() -> TestResult {
    assert_upload_name_refused(&format!("item-bat_{}x/note", "a".repeat(52)), None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_checks_leaf_names() -> TestResult {
    assert_upload_name_refused(&format!("docs/item-bat_{}9.txt", "a".repeat(52)), None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_checks_mixed_case_names() -> TestResult {
    assert_upload_name_refused(&format!("BaT_{}Z", "aB27".repeat(13)), None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_checks_percent_encoded_names() -> TestResult {
    assert_upload_name_refused(&format!("bat%5F{}x", "a".repeat(52)), None).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_checks_reference_encoded_names() -> TestResult {
    assert_upload_name_refused(&format!("bat&#95;{}9", "a".repeat(52)), None).await
}

async fn assert_upload_name_refused(name: &str, flat: Option<&str>) -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments disabled")?;
    let key = IdempotencyKey::parse("upgrade-upload")?;
    let request = |name: &str| UploadRequest {
        name: name.to_owned(),
        content_type: None,
        idempotency_key: Some(key.clone()),
        ..upload_request(item, 1)
    };
    if let Some(flat) = flat {
        assert_eq!(
            board_core::AttachmentName::legacy_upload_name(name).as_str(),
            flat
        );
        let first = service
            .upload(request("note.txt"), &actor, None, &mut Cursor::new(b"x"))
            .await?;
        seed_flat_upload_digest(&home, &first.attachment, flat).await?;
    }
    let head = board.store().head().await?;
    let mut body = Cursor::new(b"x");
    let result = service.upload(request(name), &actor, None, &mut body).await;
    let replay = result.as_ref().is_ok_and(|reply| reply.replayed);
    let refused = matches!(result,
        Err(ApiError { code: ErrorCode::InvalidRequest, details: Some(details), retryable: false, .. })
            if details["reason"] == "token_in_text" && details["field"] == "attachment.name"
    );
    assert_eq!(
        (
            refused,
            replay,
            body.position(),
            board.store().head().await? == head
        ),
        (true, false, 0, true),
        "upload name refusal must preserve the body and head"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_replays_a_flat_v1_result_across_the_upgrade() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments disabled")?;
    let key = IdempotencyKey::parse("upgrade-upload")?;
    let request = |name: &str| UploadRequest {
        name: name.to_owned(),
        content_type: None,
        idempotency_key: Some(key.clone()),
        ..upload_request(item, 1)
    };
    let flat = "docsreport.txt";
    let folder = "docs/report.txt";
    let first = service
        .upload(request(flat), &actor, None, &mut Cursor::new(b"x"))
        .await?;
    let collision = service
        .upload(request(folder), &actor, None, &mut Cursor::new(b"x"))
        .await;
    assert!(
        matches!(collision, Err(ApiError { code: ErrorCode::Conflict, details: Some(ref details), .. }) if details["reason"] == "idempotency_key_reused"),
        "a new flat upload must not replay as a folder"
    );

    let old = seed_flat_upload_digest(&home, &first.attachment, flat).await?;
    let uploader = actor.id().ok_or("upload actor")?;
    let legacy = || {
        board
            .store()
            .lookup_idempotency(uploader, &key, "attachment.add", &old, Timestamp::now())
    };
    assert_eq!(
        legacy().await?.ok_or("v1 fixture missing")?.cursor,
        first.cursor
    );
    let retry = service
        .upload(request(folder), &actor, None, &mut Cursor::new(b"x"))
        .await;
    assert!(
        retry.is_ok(),
        "v1 folder retry must replay the saved flat upload: {:?}",
        retry
            .as_ref()
            .err()
            .and_then(|error| error.details.as_ref())
            .and_then(|details| details["reason"].as_str())
    );
    let replay = retry?;
    assert!(replay.replayed);
    assert_eq!(replay.cursor, first.cursor);
    assert_eq!(replay.attachment, first.attachment);
    assert_eq!(replay.attachment.name.as_str(), flat);
    assert!(
        serde_json::to_value(&replay.attachment)?
            .get("path")
            .is_none()
    );
    let changed = service
        .upload(request(folder), &actor, None, &mut Cursor::new(b"y"))
        .await;
    assert!(
        matches!(changed, Err(ApiError { code: ErrorCode::Conflict, details: Some(ref details), .. }) if details["reason"] == "idempotency_key_reused")
    );
    assert_eq!(board.store().head().await?, first.cursor);
    rewrite_delete_ledger(
        &home,
        "UPDATE idempotency SET created_at=0 WHERE key='upgrade-upload'".into(),
        None,
    )
    .await?;
    assert!(legacy().await?.is_none());
    match service
        .upload(request(folder), &actor, None, &mut Cursor::new(b"x"))
        .await
    {
        Ok(fresh) => {
            assert!(!fresh.replayed);
            assert_ne!(fresh.attachment.id, first.attachment.id);
        }
        Err(error) => {
            assert_eq!(error.code, ErrorCode::Conflict);
            assert_eq!(
                error.details.ok_or("missing conflict reason")?["reason"],
                "idempotency_key_reused"
            );
        }
    }
    Ok(())
}

/// A keyed retry of an upload that committed replays even when admission
/// would now refuse it: here the original filled the board's quota, so a
/// fresh upload is refused, but the retry is answered from the idempotency
/// ledger with the original attachment and cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_upload_retry_replays_when_its_own_bytes_fill_the_quota() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local: Arc<dyn BlobStore> =
        Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    // The setup's limits are 1 MiB per file and 4 MiB per board.
    let mib: usize = 1024 * 1024;
    let size = u64::try_from(mib)?;
    for filler in 0..3_u8 {
        let mut body = Cursor::new(vec![filler; mib]);
        service
            .upload(upload_request(item, size), &actor, None, &mut body)
            .await?;
    }
    let key = IdempotencyKey::parse("fill-the-quota")?;
    let keyed = || UploadRequest {
        idempotency_key: Some(key.clone()),
        ..upload_request(item, size)
    };
    let mut body = Cursor::new(vec![9_u8; mib]);
    let first = service.upload(keyed(), &actor, None, &mut body).await?;
    assert!(!first.replayed);

    // The board is full: a new upload is refused.
    let mut body = Cursor::new(vec![7_u8; 1]);
    let refused = service
        .upload(upload_request(item, 1), &actor, None, &mut body)
        .await;
    assert!(matches!(
        refused,
        Err(ApiError { code: ErrorCode::Conflict, details: Some(ref details), .. })
            if details["reason"] == "quota_exceeded"
    ));

    // The retry of the upload that filled it replays.
    let mut body = Cursor::new(vec![9_u8; mib]);
    let retry = service.upload(keyed(), &actor, None, &mut body).await?;
    assert!(retry.replayed);
    assert_eq!(retry.attachment, first.attachment);
    assert_eq!(retry.cursor, first.cursor);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyed_retry_replays_after_the_marker_changed() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let key = IdempotencyKey::parse("retry-upload")?;
    let keyed = || UploadRequest {
        idempotency_key: Some(key.clone()),
        ..upload_request(item, 10)
    };
    let mut body = Cursor::new(b"keyed blob");
    let first = service.upload(keyed(), &actor, None, &mut body).await?;
    assert!(!first.replayed);

    fs::write(root.join("store_id"), StoreId::new().to_string())?;
    let mut body = Cursor::new(b"keyed blob");
    let retry = service.upload(keyed(), &actor, None, &mut body).await?;
    assert!(retry.replayed);
    assert_eq!(retry.attachment.id, first.attachment.id);
    let page = board
        .store()
        .list_attachments(item, None, PageRequest::first())
        .await?;
    assert_eq!(page.items, vec![first.attachment]);
    assert_eq!(local.list(None, 100).await?.len(), 1);
    Ok(())
}

/// An upload into a blob root that holds blobs but records no store id must
/// not make an empty database that root's owner: it is refused, the root
/// stays unadopted, and the restored blob survives collection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_cannot_adopt_a_restored_root_for_an_empty_database() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let mut restored_body = Cursor::new(b"restored blob".to_vec());
    let restored_stage = local.stage(&mut restored_body, 1024).await?;
    let restored = local.publish(restored_stage).await?;
    let blobs: Arc<dyn BlobStore> = local.clone();
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    service.set_collection_grace_for_testing(Duration::from_millis(10));

    let mut body = Cursor::new(b"new upload".to_vec());
    let refused = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert!(matches!(
        refused,
        Err(ApiError {
            code: ErrorCode::Unavailable,
            retryable: false,
            ..
        })
    ));
    assert_eq!(local.read_store_id().await?, None);

    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    sleep(Duration::from_millis(25)).await;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert_eq!(local.stat(&restored.key).await?.size, 13);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_blob_blocks_adoption_even_when_attachments_exist() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let mut body = Cursor::new(b"first blob");
    let uploaded = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let uploaded_key = format!("sha256/{}", uploaded.attachment.sha256).parse()?;
    assert_eq!(store.attachment_bytes_total().await?, 10);
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;
    let staged = local.stage(&mut Cursor::new(b"unknown blob"), 1024).await?;
    let blob = local.publish(staged).await?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert!(!marker.exists());
    assert_eq!(local.stat(&uploaded_key).await?.size, 10);
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    let row = store.get_attachment(uploaded.attachment.id).await?;
    assert_eq!(row.value.id, uploaded.attachment.id);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_of_known_blobs_is_not_adopted() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let mut body = Cursor::new(b"first blob");
    let uploaded = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let uploaded_key = format!("sha256/{}", uploaded.attachment.sha256).parse()?;
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    store.record_blob_erasure(blob.key.to_string()).await?;
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert!(!marker.exists());
    assert_eq!(local.stat(&uploaded_key).await?.size, 10);
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    let row = store.get_attachment(uploaded.attachment.id).await?;
    assert_eq!(row.value.id, uploaded.attachment.id);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_database_without_attachments_does_not_adopt_a_root_of_pending_files() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    store.record_blob_erasure(blob.key.to_string()).await?;
    assert_eq!(store.attachment_bytes_total().await?, 0);

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert!(!root.join("store_id").exists());
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_zero_byte_attachment_does_not_open_adoption() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let mut body = Cursor::new(b"");
    let uploaded = service
        .upload(upload_request(item, 0), &actor, None, &mut body)
        .await?;
    assert_eq!(uploaded.attachment.size, 0);
    assert_eq!(store.attachment_bytes_total().await?, 0);
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    store.record_blob_erasure(blob.key.to_string()).await?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert!(!marker.exists());
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_marker_error_in_the_recheck_stays_retryable() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    *controlled
        .marker_read
        .lock()
        .map_err(|_| "marker read lock failed")? = MarkerRead::AbsentThenIo;
    let (_board_home, board, _, _) = Box::pin(setup(Arc::new(controlled))).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let staged = local.stage(&mut Cursor::new(b"unknown blob"), 1024).await?;
    let blob = local.publish(staged).await?;

    assert_storage_refusal(service.collect_garbage().await, true, UNAVAILABLE)?;
    assert!(!root.join("store_id").exists());
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_concurrent_adopter_is_not_a_refusal() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    *controlled
        .marker_read
        .lock()
        .map_err(|_| "marker read lock failed")? = MarkerRead::HiddenOnce;
    let (_board_home, board, _, _) = Box::pin(setup(Arc::new(controlled))).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    local.write_store_id(board.store().store_id()).await?;
    let marker = root.join("store_id");
    let original_marker = fs::read(&marker)?;
    let staged = local.stage(&mut Cursor::new(b"unknown blob"), 1024).await?;
    let blob = local.publish(staged).await?;

    service.collect_garbage().await?;
    assert_eq!(fs::read(&marker)?, original_marker);
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_blob_in_a_later_shard_blocks_adoption() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    local.write_store_id(store.store_id()).await?;
    let mut blobs = Vec::with_capacity(41);
    for index in 0..41 {
        let payload = index.to_string().into_bytes();
        let staged = local.stage(&mut Cursor::new(payload.clone()), 1024).await?;
        blobs.push((local.publish(staged).await?.key, payload));
    }
    blobs.sort_unstable();
    let size = u64::try_from(blobs[0].1.len())?;
    let uploaded = service
        .upload(
            upload_request(item, size),
            &actor,
            None,
            &mut Cursor::new(blobs[0].1.clone()),
        )
        .await?;
    assert_eq!(
        format!("sha256/{}", uploaded.attachment.sha256),
        blobs[0].0.as_str()
    );
    for (key, _) in &blobs[1..40] {
        store.record_blob_erasure(key.to_string()).await?;
    }
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert!(!marker.exists());
    let keys = blobs.into_iter().map(|(key, _)| key).collect::<Vec<_>>();
    assert_eq!(local.list(None, 100).await?, keys);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_with_only_unexpected_entries_is_not_empty() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"first blob");
    let uploaded = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let key = format!("sha256/{}", uploaded.attachment.sha256).parse::<BlobKey>()?;
    local.delete(&key).await?;
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;
    fs::remove_dir(root.join("sha256").join(&key.as_str()[7..9]))?;
    let stray = root.join("sha256").join("stray");
    fs::write(&stray, b"not a blob")?;
    let shard = root.join("sha256/ab");
    fs::create_dir(&shard)?;

    let id = uploaded.attachment.id;
    for (unreadable, retryable, message) in [
        (false, false, UNADOPTED),
        (true, false, UNADOPTED),
        (true, true, UNINSPECTABLE),
    ] {
        if unreadable && nix::unistd::geteuid().is_root() {
            break;
        }
        if retryable {
            fs::remove_file(&stray)?;
        }
        if unreadable {
            fs::set_permissions(&shard, fs::Permissions::from_mode(0o000))?;
        }
        let mut body = Cursor::new(b"new upload");
        let upload = service
            .upload(upload_request(item, 10), &actor, None, &mut body)
            .await;
        let collection = service.collect_garbage().await;
        let delete = dispatch(
            &board,
            &actor,
            json!({"method":"delete_attachment","params":{"attachment":id}}),
        )
        .await;
        if unreadable {
            fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
        }
        assert_storage_refusal(upload, retryable, message)?;
        assert_storage_refusal(collection, retryable, message)?;
        assert_storage_refusal(delete, retryable, message)?;
        assert!(!marker.exists());
        assert_eq!(board.store().get_attachment(id).await?.value.id, id);
        if !retryable {
            assert_eq!(fs::read(&stray)?, b"not a blob");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_shard_is_not_an_empty_root() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let staged = local
        .stage(&mut Cursor::new(b"restored blob"), 1024)
        .await?;
    let blob = local.publish(staged).await?;
    let digest = &blob.key.as_str()[7..];
    let shard = root.join("sha256").join(&digest[..2]);
    let (_board_home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;

    fs::set_permissions(&shard, fs::Permissions::from_mode(0o000))?;
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(upload, true, UNINSPECTABLE)?;

    fs::set_permissions(&shard, fs::Permissions::from_mode(0o000))?;
    let collection = service.collect_garbage().await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(collection, true, UNINSPECTABLE)?;
    assert!(!root.join("store_id").exists());
    assert!(shard.join(digest).is_file());
    assert_eq!(board.store().attachment_bytes_total().await?, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stray_entry_after_an_unreadable_shard_blocks_adoption() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    fs::create_dir_all(root.join("sha256/ab"))?;
    let stray = root.join("sha256/ab/stray");
    fs::write(&stray, b"not a blob")?;
    let shard = root.join("sha256/00");
    fs::DirBuilder::new().mode(0o000).create(&shard)?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert!(!root.join("store_id").exists());
    assert_eq!(fs::read(&stray)?, b"not a blob");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_shard_beside_a_blob_blocks_adoption() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"first blob");
    let uploaded = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let uploaded_key = format!("sha256/{}", uploaded.attachment.sha256).parse()?;
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;
    let staged = local
        .stage(&mut Cursor::new(b"restored blob"), 1024)
        .await?;
    let blob = local.publish(staged).await?;
    assert!(&blob.key.as_str()[7..9] > "00");
    let shard = root.join("sha256/00");
    fs::DirBuilder::new().mode(0o000).create(&shard)?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(upload, true, UNINSPECTABLE)?;
    assert!(!marker.exists());
    assert_eq!(local.stat(&uploaded_key).await?.size, 10);
    assert_eq!(local.stat(&blob.key).await?.size, 13);

    fs::set_permissions(&shard, fs::Permissions::from_mode(0o000))?;
    let collection = service.collect_garbage().await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(collection, true, UNINSPECTABLE)?;
    assert!(!marker.exists());
    assert_eq!(local.stat(&uploaded_key).await?.size, 10);
    assert_eq!(local.stat(&blob.key).await?.size, 13);

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert!(!marker.exists());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_inaccessible_empty_shard_is_retryable_not_final() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local)).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    assert_eq!(board.store().attachment_bytes_total().await?, 0);
    let marker = root.join("store_id");
    let shard = root.join("sha256/ab");
    fs::DirBuilder::new().mode(0o000).create(&shard)?;
    let mut body = Cursor::new(b"new upload");
    let refused = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(refused, true, UNINSPECTABLE)?;
    assert!(!marker.exists());
    assert_eq!(board.store().attachment_bytes_total().await?, 0);

    body.set_position(0);
    service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    assert_eq!(
        fs::read_to_string(&marker)?,
        board.store().store_id().to_string()
    );
    Ok(())
}

/// A free-space sample taken while another upload releases its reservation
/// is stale (that upload's bytes are now on disk but no longer reserved),
/// so the reservation samples again instead of spending the reserve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_sample_taken_across_a_release_is_taken_again() -> TestResult {
    let mib: u64 = 1024 * 1024;
    let gib: u64 = 1024 * mib;
    // 10 GiB volume: the reserve is 1 GiB, and there is room for exactly
    // one 1 MiB upload above it.
    let script = Arc::new(SpaceScript {
        total: 10 * gib,
        available: AtomicU64::new(gib + mib),
        armed: AtomicBool::new(false),
        gate: Gate::default(),
    });
    let publish_gate = Arc::new(Gate::default());
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore {
        inner: Arc::clone(&local),
        publish_gate: Some(Arc::clone(&publish_gate)),
        copy_gate: None,
        space: Some(Arc::clone(&script)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);

    // Upload A reserves the room and stops at publish.
    let first_service = Arc::clone(&service);
    let first_actor = actor.clone();
    let first = tokio::spawn(async move {
        let mut body = Cursor::new(vec![1_u8; 1024 * 1024]);
        first_service
            .upload(
                upload_request(item, 1024 * 1024),
                &first_actor,
                None,
                &mut body,
            )
            .await
    });
    timeout(Duration::from_secs(5), publish_gate.entered.notified()).await?;

    // Upload B samples free space (still showing A's room), then waits.
    script.armed.store(true, Ordering::Release);
    let second_service = Arc::clone(&service);
    let second = tokio::spawn(async move {
        let mut body = Cursor::new(vec![2_u8; 1024 * 1024]);
        second_service
            .upload(upload_request(item, 1024 * 1024), &actor, None, &mut body)
            .await
    });
    timeout(Duration::from_secs(5), script.gate.entered.notified()).await?;

    // A publishes and releases its reservation; its bytes are now on disk.
    publish_gate.release.notify_one();
    timeout(Duration::from_secs(5), first).await???;
    script.available.store(gib, Ordering::Release);
    script.gate.release.notify_one();

    // B must sample again and find only the reserve left.
    let refused = timeout(Duration::from_secs(5), second).await??;
    assert!(matches!(
        refused,
        Err(ApiError {
            code: ErrorCode::Unavailable,
            retryable: true,
            ..
        })
    ));
    Ok(())
}

/// The keys of every blob file in the store, and the content of each.
async fn blob_contents(local: &LocalBlobStore) -> TestResult<Vec<(BlobKey, Vec<u8>)>> {
    let mut out = Vec::new();
    for key in local.list(None, 100).await? {
        let mut object = local.get(&key).await?;
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut object.reader, &mut bytes).await?;
        out.push((key, bytes));
    }
    Ok(out)
}

/// Security boundary: a comment delete erases the blob files that
/// only that comment used before it returns, and keeps a file that another
/// comment still uses. A delete whose erase did not run (an interrupted
/// daemon) leaves a durable record that the next daemon completes. An item
/// delete and a board delete erase the files that only their deleted items
/// used before they return, too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_comment_delete_erases_its_exclusive_attachment_files() -> TestResult {
    const SECRET: &[u8] = b"ghp_LVP08BlobSecret0123456789";
    const SHARED: &[u8] = b"a file two comments share";
    const LATER: &[u8] = b"ghp_LVP08InterruptedBlob0123456789";
    const ITEM_FILE: &[u8] = b"ghp_112ItemDeleteBlob0123456789";
    const BOARD_FILE: &[u8] = b"ghp_112BoardDeleteBlob0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let comment = |body: &'static str| {
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move {
            let added = dispatch(
                &board,
                &actor,
                json!({"method":"add_comment","params":{"item":item,"body":body}}),
            )
            .await?;
            added["comment"]["id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| ApiError::internal("comment id missing"))
        }
    };
    let upload = |comment: String, bytes: &'static [u8]| {
        let (service, actor) = (Arc::clone(&service), actor.clone());
        async move {
            let mut request = upload_request(item, u64::try_from(bytes.len()).unwrap_or(0));
            request.comment = Some(comment.parse().map_err(|_| ApiError::internal("id"))?);
            let mut body = Cursor::new(bytes.to_vec());
            service.upload(request, &actor, None, &mut body).await
        }
    };
    let first = comment("has a secret file").await?;
    let second = comment("shares a file").await?;
    upload(first.clone(), SECRET).await?;
    upload(first.clone(), SHARED).await?;
    upload(second, SHARED).await?;
    assert_eq!(blob_contents(&local).await?.len(), 2);

    dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":{"comment":first}}),
    )
    .await?;
    let left = blob_contents(&local).await?;
    assert_eq!(
        left.iter()
            .map(|(_, bytes)| bytes.as_slice())
            .collect::<Vec<_>>(),
        vec![SHARED],
        "the delete erased the exclusive file and kept the shared one"
    );

    // An interrupted delete: the store commits, no erase runs. A daemon that
    // starts later completes the erase from the durable record.
    let third = comment("interrupted").await?;
    upload(third.clone(), LATER).await?;
    board
        .store()
        .delete_comment(
            &board_store::WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            third.parse()?,
        )
        .await?;
    assert!(
        blob_contents(&local)
            .await?
            .iter()
            .any(|(_, bytes)| bytes == LATER),
        "the store itself does no file I/O"
    );
    let restarted = Board::new(Arc::clone(board.store()), meta()).with_attachments(
        Arc::clone(&local) as Arc<dyn BlobStore>,
        BlobLock::default(),
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    restarted
        .attachments()
        .ok_or("attachments were not enabled")?
        .erase_pending_blobs()
        .await?;
    let left = blob_contents(&local).await?;
    assert_eq!(
        left.iter()
            .map(|(_, bytes)| bytes.as_slice())
            .collect::<Vec<_>>(),
        vec![SHARED],
        "the next daemon erased the interrupted delete's file"
    );

    // An item delete erases the files that only the item
    // used, and keeps a file that a remaining comment uses.
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Doomed"}}),
    )
    .await?;
    let doomed = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let on_doomed = erase_case_comment(&board, &actor, doomed).await?;
    erase_case_upload(&board, &actor, doomed, &on_doomed, ITEM_FILE).await?;
    erase_case_upload(&board, &actor, doomed, &on_doomed, SHARED).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"delete_item","params":{"item":doomed}}),
    )
    .await?;
    assert!(
        !holds_file(&local, ITEM_FILE).await?,
        "the item delete erased its file"
    );
    assert!(
        holds_file(&local, SHARED).await?,
        "a remaining comment's file stays"
    );

    // A board delete erases the files of every item on the board.
    dispatch(
        &board,
        &actor,
        json!({"method":"create_board","params":{"slug":"doomed-board"}}),
    )
    .await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"doomed-board","kind":"task","title":"On a doomed board"}}),
    )
    .await?;
    let on_board = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let comment = erase_case_comment(&board, &actor, on_board).await?;
    erase_case_upload(&board, &actor, on_board, &comment, BOARD_FILE).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"delete_board","params":{"board":"doomed-board"}}),
    )
    .await?;
    assert!(
        !holds_file(&local, BOARD_FILE).await?,
        "the board delete erased its file"
    );
    assert!(
        holds_file(&local, SHARED).await?,
        "a remaining comment's file stays"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

/// Adds a comment on `item` and returns its id.
async fn erase_case_comment(board: &Board, actor: &ActorRef, item: ItemId) -> TestResult<String> {
    let added = dispatch(
        board,
        actor,
        json!({"method":"add_comment","params":{"item":item,"body":"erase case"}}),
    )
    .await?;
    Ok(added["comment"]["id"]
        .as_str()
        .ok_or("comment id missing")?
        .to_owned())
}

/// Uploads `bytes` to `comment` on `item`.
async fn erase_case_upload(
    board: &Board,
    actor: &ActorRef,
    item: ItemId,
    comment: &str,
    bytes: &'static [u8],
) -> Result<board_daemon::attachments::AttachmentUploaded, ApiError> {
    let service = board
        .attachments()
        .ok_or_else(|| ApiError::internal("attachments were not enabled"))?;
    let mut request = upload_request(item, u64::try_from(bytes.len()).unwrap_or(0));
    request.comment = Some(comment.parse().map_err(|_| ApiError::internal("id"))?);
    let mut body = Cursor::new(bytes.to_vec());
    service.upload(request, actor, None, &mut body).await
}

/// Whether the blob store holds a file with `bytes`. A file that an erase
/// removes while this reads it counts as gone.
async fn holds_file(local: &LocalBlobStore, bytes: &[u8]) -> TestResult<bool> {
    for key in local.list(None, 100).await? {
        let mut object = match local.get(&key).await {
            Ok(object) => object,
            Err(BlobError::NotFound) => continue,
            Err(error) => return Err(error.into()),
        };
        let mut content = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut object.reader, &mut content).await?;
        if content == bytes {
            return Ok(true);
        }
    }
    Ok(false)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_publication_leaves_no_file_after_a_delete() -> TestResult {
    const BYTES: &[u8] = b"cancelled publication";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(false));
    let blobs = Arc::new(ControlledBlobStore {
        publish_before_gate: Some((Arc::clone(&gate), Arc::clone(&armed))),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let lock = BlobLock::default();
    let committed = Arc::new(Gate::default());
    let hook = armed_hook(&committed, &Arc::new(AtomicBool::new(true)));
    let (_home, board, actor, item, store) =
        Box::pin(setup_with_lock(blobs, lock.clone(), None, Some(hook))).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let request = upload_request(item, u64::try_from(BYTES.len())?);
    let first = service
        .upload(request.clone(), &actor, None, &mut Cursor::new(BYTES))
        .await?;
    armed.store(true, Ordering::Release);
    let upload = tokio::spawn({
        let actor = actor.clone();
        async move {
            service
                .upload(request, &actor, None, &mut Cursor::new(BYTES))
                .await
        }
    });
    let wait = Duration::from_secs(10);
    timeout(wait, gate.entered.notified()).await?;
    upload.abort();
    assert!(upload.await.is_err_and(|error| error.is_cancelled()));
    let held = {
        let mut probe = std::pin::pin!(lock.exclusive());
        futures::poll!(&mut probe).is_pending()
    };
    let request = json!({"method":"delete_attachment","params":{"attachment":first.attachment.id}});
    let mut delete = tokio::spawn(async move { dispatch(&board, &actor, request).await });
    timeout(wait, committed.entered.notified()).await?;
    committed.release.notify_one();
    if !held {
        timeout(wait, &mut delete).await???;
    }
    gate.release.notify_one();
    timeout(wait, gate.entered.notified()).await?;
    if held {
        timeout(wait, delete).await???;
    }
    assert!(
        !holds_file(&local, BYTES).await?,
        "the cancelled upload published the file after the delete"
    );
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    let attachments = store
        .list_attachments(item, None, PageRequest::first())
        .await?;
    assert_eq!(attachments.items.len(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_blob_key_stays_pending() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (_home, board, _, _) = Box::pin(setup(local.clone())).await?;
    let store = board.store();
    local.write_store_id(store.store_id()).await?;
    store.record_blob_erasure("invalid-key".to_owned()).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let report = service.erase_pending_blobs().await?;
    assert_eq!(report.failed, 1, "the invalid key must remain pending");
    assert_eq!(report.erased, 0);
    assert_eq!(store.pending_blob_erasures().await?, vec!["invalid-key"]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_erase_drain_waits_for_failed_upload_cleanup() -> TestResult {
    const BYTES: &[u8] = b"failed upload cleanup";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let publish_gate = Arc::new(Gate::default());
    let cleanup_gate = Arc::new(Gate::default());
    let cleanup_hook = armed_hook(&cleanup_gate, &Arc::new(AtomicBool::new(true)));
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore {
        publish_gate: Some(Arc::clone(&publish_gate)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let (_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    board
        .attachments()
        .ok_or("attachments were not enabled")?
        .set_cleanup_hook_for_testing(cleanup_hook);
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = tokio::spawn({
        let board = Arc::clone(&board);
        let actor = actor.clone();
        let comment = comment.clone();
        async move { erase_case_upload(&board, &actor, item, &comment, BYTES).await }
    });
    timeout(Duration::from_secs(10), publish_gate.entered.notified()).await?;
    board
        .store()
        .delete_comment(
            &board_store::WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            comment.parse()?,
        )
        .await?;
    publish_gate.release.notify_one();
    timeout(Duration::from_secs(10), cleanup_gate.entered.notified()).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut drain = std::pin::pin!(service.drain());
    assert!(
        futures::poll!(&mut drain).is_pending(),
        "drain must wait for cleanup"
    );
    cleanup_gate.release.notify_one();
    timeout(Duration::from_secs(10), &mut drain).await?;
    let result = timeout(Duration::from_secs(10), upload).await??;
    assert!(result.is_err(), "the attachment commit must fail");
    assert!(!holds_file(&local, BYTES).await?);
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_erase_pass_and_the_collector_delete_through_the_checked_handle() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = Arc::new(ControlledBlobStore::plain(Arc::clone(&local)));
    let (_board_home, board, _, _) = Box::pin(setup(controlled.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    local.write_store_id(store.store_id()).await?;
    service.set_collection_grace_for_testing(Duration::ZERO);
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let pending = local.publish(staged).await?;
    store.record_blob_erasure(pending.key.to_string()).await?;
    let staged = local
        .stage(&mut Cursor::new(b"unreferenced blob"), 1024)
        .await?;
    let orphan = local.publish(staged).await?;

    assert_eq!(service.erase_pending_blobs().await?.erased, 1);
    assert!(matches!(
        local.stat(&pending.key).await,
        Err(BlobError::NotFound)
    ));
    assert_eq!(service.collect_garbage().await?.deleted, 1);
    assert!(matches!(
        local.stat(&orphan.key).await,
        Err(BlobError::NotFound)
    ));
    assert_eq!(controlled.store_deletes.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_collector_fallback_deletes_through_the_checked_handle() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = Arc::new(ControlledBlobStore::plain(Arc::clone(&local)));
    let (_board_home, board, _, _) = Box::pin(setup(controlled.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    local.write_store_id(board.store().store_id()).await?;
    service.set_collection_grace_for_testing(Duration::ZERO);
    let staged = local
        .stage(&mut Cursor::new(b"unreferenced blob"), 1024)
        .await?;
    let orphan = local.publish(staged).await?;

    controlled
        .fail_delete_many_once
        .store(true, Ordering::Release);
    assert_eq!(service.collect_garbage().await?.deleted, 1);
    assert!(matches!(
        local.stat(&orphan.key).await,
        Err(BlobError::NotFound)
    ));
    assert!(!controlled.fail_delete_many_once.load(Ordering::Acquire));
    assert_eq!(controlled.store_deletes.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn erase_keeps_files_and_records_when_the_owner_is_unknown() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, _, _, sqlite) =
        Box::pin(setup_parts(local.clone(), None, None)).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    let pending = vec![blob.key.to_string()];
    store.record_blob_erasure(blob.key.to_string()).await?;
    let marker = root.join("store_id");
    for (label, contents, retryable, message) in [
        ("other", Some(StoreId::new().to_string()), false, ANOTHER),
        ("empty", Some(String::new()), true, OWNER_UNKNOWN),
        ("malformed", Some("invalid id".to_owned()), false, ANOTHER),
        ("missing", None, false, UNADOPTED),
    ] {
        if let Some(contents) = &contents {
            tokio::fs::write(&marker, contents).await?;
        } else {
            tokio::fs::remove_file(&marker).await?;
        }
        assert!(
            matches!(
                service.erase_pending_blobs().await,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: actual,
                    message: text,
                    ..
                }) if actual == retryable && text == message
            ),
            "marker: {label}"
        );
        if let Some(contents) = contents {
            assert_eq!(tokio::fs::read_to_string(&marker).await?, contents);
        } else {
            assert!(!marker.exists());
        }
        assert_eq!(local.stat(&blob.key).await?.size, 12, "marker: {label}");
        assert_eq!(
            store.pending_blob_erasures().await?,
            pending,
            "marker: {label}"
        );
    }
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    for (owner, retryable, message) in [
        (StoreId::new(), false, ANOTHER),
        (
            store.store_id(),
            true,
            "the erasure records are not on disk yet",
        ),
    ] {
        tokio::fs::write(&marker, owner.to_string()).await?;
        assert_storage_refusal(service.erase_pending_blobs().await, retryable, message)?;
        assert_eq!(local.stat(&blob.key).await?.size, 12);
        assert_eq!(store.pending_blob_erasures().await?, pending);
    }
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, false);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deletes_keep_rows_when_the_owner_differs() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = erase_case_upload(&board, &actor, item, &comment, b"retained blob").await?;
    let attachment = upload.attachment.id;
    let board_ref = board_core::BoardRef::Id(upload.attachment.board_id);
    let marker = root.join("store_id");
    let other_id = StoreId::new().to_string();
    fs::write(&marker, &other_id)?;

    for (method, params) in [
        ("delete_comment", json!({"comment":comment})),
        ("delete_item", json!({"item":item})),
        ("delete_board", json!({"board":board_ref})),
        ("delete_attachment", json!({"attachment":attachment})),
    ] {
        let result = dispatch(&board, &actor, json!({"method":method,"params":params})).await;
        assert!(
            matches!(
                result,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: false,
                    message,
                    ..
                }) if message == ANOTHER
            ),
            "method: {method}"
        );
    }
    let store = board.store();
    store.resolve_board(&board_ref).await?;
    store.resolve_item(&ItemRef::Id(item)).await?;
    let comments = store.list_comments(item, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].id.to_string(), comment);
    assert_eq!(store.get_attachment(attachment).await?.value.id, attachment);
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    assert!(holds_file(&local, b"retained blob").await?);
    assert_eq!(fs::read_to_string(&marker)?, other_id);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmarked_root_refuses_only_a_standalone_attachment_delete() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let comment = erase_case_comment(&board, &actor, item).await?;
    let on_comment = erase_case_upload(&board, &actor, item, &comment, b"comment blob").await?;
    let mut body = Cursor::new(b"standalone blob");
    let standalone = service
        .upload(upload_request(item, 15), &actor, None, &mut body)
        .await?
        .attachment;
    let marker = root.join("store_id");
    fs::remove_file(&marker)?;
    let erase_refused =
        |what: &str| format!("the {what} is deleted, but its file erase was refused: {UNADOPTED}");

    let params = json!({"attachment":standalone.id});
    let refused = dispatch(
        &board,
        &actor,
        json!({"method":"delete_attachment","params":params}),
    )
    .await;
    assert_storage_refusal(refused, false, UNADOPTED)?;
    assert_eq!(store.get_attachment(standalone.id).await?.value, standalone);
    assert!(holds_file(&local, b"standalone blob").await?);
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());

    let params = json!({"comment":comment});
    let answer = dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":params}),
    )
    .await;
    let removed = store.get_attachment(on_comment.attachment.id).await;
    assert!(removed.is_err(), "the comment delete must commit");
    assert_storage_refusal(answer, false, &erase_refused("comment"))?;
    let params = json!({"item":item});
    let answer = dispatch(
        &board,
        &actor,
        json!({"method":"delete_item","params":params}),
    )
    .await;
    assert!(store.resolve_item(&ItemRef::Id(item)).await.is_err());
    assert_storage_refusal(answer, false, &erase_refused("item"))?;
    let board_ref = board_core::BoardRef::Id(standalone.board_id);
    let params = json!({"board":board_ref});
    dispatch(
        &board,
        &actor,
        json!({"method":"delete_board","params":params}),
    )
    .await?;
    assert!(store.resolve_board(&board_ref).await.is_err());

    assert_storage_refusal(service.erase_pending_blobs().await, false, UNADOPTED)?;
    let mut pending = store.pending_blob_erasures().await?;
    pending.sort();
    let mut expected = [&on_comment.attachment, &standalone]
        .map(|attachment| format!("sha256/{}", attachment.sha256))
        .to_vec();
    expected.sort();
    assert_eq!(pending, expected);
    assert!(holds_file(&local, b"comment blob").await?);
    assert!(holds_file(&local, b"standalone blob").await?);
    assert!(!marker.exists());
    local.write_store_id(store.store_id()).await?;
    assert_eq!(service.erase_pending_blobs().await?.erased, 2);
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    Ok(())
}

async fn assert_deletes_refused(
    board: &Board,
    actor: &ActorRef,
    item: ItemId,
    comment: &str,
    attachment: &Attachment,
    retryable: bool,
    message: &str,
) -> TestResult {
    let board_ref = board_core::BoardRef::Id(attachment.board_id);
    let id = attachment.id;
    for (method, params) in [
        ("delete_comment", json!({"comment":comment})),
        ("delete_item", json!({"item":item})),
        ("delete_board", json!({"board":board_ref})),
        ("delete_attachment", json!({"attachment":id})),
    ] {
        let result = dispatch(board, actor, json!({"method":method,"params":params})).await;
        assert!(
            matches!(
                result,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: actual,
                    message: text,
                    ..
                }) if actual == retryable && text == message
            ),
            "method: {method}"
        );
    }
    let store = board.store();
    store.resolve_board(&board_ref).await?;
    store.resolve_item(&ItemRef::Id(item)).await?;
    let comments = store.list_comments(item, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].id.to_string(), comment);
    assert_eq!(store.get_attachment(id).await?.value.id, id);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marker_errors_refuse_by_class() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let marker_read = Arc::clone(&controlled.marker_read);
    let (_board_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = erase_case_upload(&board, &actor, item, &comment, b"retained blob").await?;
    let attachment = upload.attachment;
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    let pending = vec![blob.key.to_string()];
    store.record_blob_erasure(blob.key.to_string()).await?;

    *marker_read.lock().map_err(|_| "marker read lock failed")? = MarkerRead::Fail;
    assert_deletes_refused(
        &board,
        &actor,
        item,
        &comment,
        &attachment,
        true,
        OWNER_UNKNOWN,
    )
    .await?;
    assert_storage_refusal(service.erase_pending_blobs().await, true, OWNER_UNKNOWN)?;
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    assert_eq!(store.pending_blob_erasures().await?, pending);
    assert_storage_refusal(service.collect_garbage().await, true, UNAVAILABLE)?;
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, true, UNAVAILABLE)?;

    let marker = root.join("store_id");
    let other_id = StoreId::new().to_string();
    tokio::fs::write(&marker, &other_id).await?;
    *marker_read.lock().map_err(|_| "marker read lock failed")? = MarkerRead::Hidden;
    assert_storage_refusal(service.collect_garbage().await, false, UNADOPTED)?;
    assert_eq!(tokio::fs::read_to_string(&marker).await?, other_id);
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_eq!(tokio::fs::read_to_string(&marker).await?, other_id);

    *marker_read.lock().map_err(|_| "marker read lock failed")? = MarkerRead::Real;
    tokio::fs::write(&marker, [b'a'; 129]).await?;
    assert_storage_refusal(service.collect_garbage().await, false, ANOTHER)?;
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, false, ANOTHER)?;
    assert_storage_refusal(service.erase_pending_blobs().await, false, ANOTHER)?;
    assert_deletes_refused(&board, &actor, item, &comment, &attachment, false, ANOTHER).await?;
    assert_eq!(tokio::fs::read(&marker).await?, [b'a'; 129]);
    tokio::fs::write(&marker, b"invalid id").await?;
    assert_deletes_refused(&board, &actor, item, &comment, &attachment, false, ANOTHER).await?;
    assert_eq!(local.stat(&blob.key).await?.size, 12);
    assert_eq!(store.pending_blob_erasures().await?, pending);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_marker_is_a_retryable_refusal() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = erase_case_upload(&board, &actor, item, &comment, b"retained blob").await?;
    let attachment = upload.attachment;
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    let pending = vec![blob.key.to_string()];
    store.record_blob_erasure(blob.key.to_string()).await?;
    let files = local.list(None, 100).await?;
    let marker = root.join("store_id");
    fs::write(&marker, b"")?;

    for (retryable, message) in [(true, OWNER_UNKNOWN), (false, ANOTHER)] {
        if !retryable {
            fs::File::options()
                .write(true)
                .open(&marker)?
                .set_modified(SystemTime::now() - Duration::from_secs(60))?;
        }
        assert_deletes_refused(
            &board,
            &actor,
            item,
            &comment,
            &attachment,
            retryable,
            message,
        )
        .await?;
        let mut body = Cursor::new(b"new upload");
        let upload = service
            .upload(upload_request(item, 10), &actor, None, &mut body)
            .await;
        assert_storage_refusal(upload, retryable, message)?;
        assert_storage_refusal(
            service.check_blob_root_owner(true).await,
            retryable,
            message,
        )?;
        assert_storage_refusal(service.erase_pending_blobs().await, retryable, message)?;
        assert_storage_refusal(service.collect_garbage().await, retryable, message)?;
        assert_eq!(store.pending_blob_erasures().await?, pending);
        let attachments = store
            .list_attachments(item, None, PageRequest::first())
            .await?;
        assert_eq!(
            attachments.items.as_slice(),
            std::slice::from_ref(&attachment)
        );
        assert_eq!(local.list(None, 100).await?, files);
        assert_eq!(local.stat(&blob.key).await?.size, 12);
        assert_eq!(fs::read(&marker)?, Vec::<u8>::new());
    }

    fs::write(&marker, store.store_id().to_string())?;
    let mut body = Cursor::new(b"new upload");
    service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_against_an_unsynced_marker_commits_nothing() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"first blob");
    service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;

    board_blob::fail_marker_sync(&root);
    let mut body = Cursor::new(b"second blob");
    let refused = service
        .upload(upload_request(item, 11), &actor, None, &mut body)
        .await;
    assert!(matches!(
        refused,
        Err(ApiError {
            code: ErrorCode::Unavailable,
            retryable: true,
            ..
        })
    ));
    let page = board
        .store()
        .list_attachments(item, None, PageRequest::first())
        .await?;
    assert_eq!(page.items.len(), 1);
    assert_eq!(local.list(None, 100).await?.len(), 1);

    let mut body = Cursor::new(b"second blob");
    service
        .upload(upload_request(item, 11), &actor, None, &mut body)
        .await?;
    assert_eq!(local.list(None, 100).await?.len(), 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsynced_marker_stops_every_destructive_path() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    let comment = erase_case_comment(&board, &actor, item).await?;
    let delete = json!({"method":"delete_comment","params":{"comment":comment}});
    let staged = local
        .stage(&mut Cursor::new(b"unreferenced blob"), 1024)
        .await?;
    let orphan = local.publish(staged).await?;
    service.set_collection_grace_for_testing(Duration::ZERO);

    let pinned = local.pin_root().await?;
    let store_id = store.store_id();
    board_blob::links_unsupported(&root, 1);
    board_blob::fail_marker_sync(&root);
    assert!(matches!(
        pinned.write_store_id(store_id).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(
        fs::read_to_string(root.join("store_id"))?,
        store_id.to_string()
    );

    board_blob::fail_marker_sync(&root);
    let refused = dispatch(&board, &actor, delete.clone()).await;
    assert_storage_refusal(refused, true, OWNER_UNKNOWN)?;
    let comments = store.list_comments(item, PageRequest::first()).await?;
    assert_eq!(comments.items.len(), 1);
    assert_eq!(comments.items[0].body.as_str(), "erase case");

    board_blob::fail_marker_sync(&root);
    assert_storage_refusal(service.collect_garbage().await, true, UNAVAILABLE)?;
    assert_eq!(local.stat(&orphan.key).await?.size, 17);

    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    let pending = vec![blob.key.to_string()];
    store.record_blob_erasure(blob.key.to_string()).await?;
    board_blob::fail_marker_sync(&root);
    assert_storage_refusal(service.erase_pending_blobs().await, true, OWNER_UNKNOWN)?;
    assert_eq!(store.pending_blob_erasures().await?, pending);
    assert_eq!(local.stat(&blob.key).await?.size, 12);

    assert_eq!(service.erase_pending_blobs().await?.erased, 1);
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    assert!(matches!(
        local.stat(&blob.key).await,
        Err(BlobError::NotFound)
    ));
    dispatch(&board, &actor, delete).await?;
    assert_eq!(service.collect_garbage().await?.deleted, 1);
    assert!(matches!(
        local.stat(&orphan.key).await,
        Err(BlobError::NotFound)
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_foreign_marker_answers_non_retryable_even_when_a_sync_would_fail() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, _, _) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let foreign_id = StoreId::new();
    let marker = root.join("store_id");
    fs::write(&marker, foreign_id.to_string())?;

    board_blob::fail_marker_sync(&root);
    assert_storage_refusal(service.check_blob_root_owner(true).await, false, ANOTHER)?;
    assert_eq!(fs::read_to_string(&marker)?, foreign_id.to_string());
    let pinned = local.pin_root().await?;
    assert!(matches!(
        pinned.confirm_marker(foreign_id).await,
        Err(BlobError::Unavailable(_))
    ));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_collector_returns_an_owner_refusal_from_its_erase() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, _, _) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store = board.store();
    local.write_store_id(store.store_id()).await?;
    let key = format!("sha256/{}", "0".repeat(64));
    store.record_blob_erasure(key.clone()).await?;

    board_blob::fail_marker_sync(&root);
    assert_storage_refusal(service.collect_garbage().await, true, OWNER_UNKNOWN)?;
    assert_eq!(store.pending_blob_erasures().await?, vec![key]);

    service.collect_garbage().await?;
    assert_eq!(store.pending_blob_erasures().await?, Vec::<String>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_does_not_recreate_a_vanished_marker() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    *controlled
        .marker_read
        .lock()
        .map_err(|_| "marker read lock failed")? = MarkerRead::Hidden;
    let marker_read = Arc::clone(&controlled.marker_read);
    let admitted: board_daemon::attachments::UploadHook = Arc::new(move || {
        *marker_read
            .lock()
            .unwrap_or_else(|_| panic!("marker read lock failed")) = MarkerRead::Real;
        Box::pin(std::future::ready(()))
    });
    let (_board_home, board, actor, item) =
        Box::pin(setup_with(Arc::new(controlled), Some(admitted), None)).await?;
    local.write_store_id(board.store().store_id()).await?;
    let marker = root.join("store_id");
    let marker_to_remove = marker.clone();
    board_blob::after_marker_parse(&root, move || {
        fs::remove_file(&marker_to_remove)
            .unwrap_or_else(|error| panic!("could not remove the marker: {error}"));
    });

    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    assert!(!marker.exists());
    let row = board.store().get_attachment(upload.attachment.id).await?;
    assert_eq!(row.value, upload.attachment);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pin_failure_refuses_the_deletes_before_the_commit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(local);
    let fail_pin = Arc::clone(&controlled.fail_pin);
    let (_board_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = erase_case_upload(&board, &actor, item, &comment, b"retained blob").await?;

    fail_pin.store(true, Ordering::Release);
    assert_deletes_refused(
        &board,
        &actor,
        item,
        &comment,
        &upload.attachment,
        true,
        OWNER_UNKNOWN,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_internal_failure_answers_retryable_at_every_gate() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let marker_read = Arc::clone(&controlled.marker_read);
    let fail_pin = Arc::clone(&controlled.fail_pin);
    let fail_listing = Arc::clone(&controlled.fail_listing);
    let fail_write = Arc::clone(&controlled.fail_write);
    let pin_budget = Arc::clone(&controlled.pin_budget);
    controlled.internal.store(true, Ordering::Release);
    let (_board_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let marker = root.join("store_id");

    fail_write.store(true, Ordering::Release);
    assert_storage_refusal(service.collect_garbage().await, true, UNAVAILABLE)?;
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert_storage_refusal(upload, true, UNAVAILABLE)?;
    assert!(!marker.exists());
    fail_write.store(false, Ordering::Release);

    let store = board.store();
    let mut body = Cursor::new(b"first blob");
    service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let staged = local.stage(&mut Cursor::new(b"pending blob"), 1024).await?;
    let blob = local.publish(staged).await?;
    let pending = vec![blob.key.to_string()];
    store.record_blob_erasure(blob.key.to_string()).await?;

    for (label, mode, pin, listing) in [
        ("marker read", MarkerRead::Fail, false, false),
        ("root pin", MarkerRead::Real, true, false),
        ("adoption list", MarkerRead::Real, false, true),
    ] {
        *marker_read.lock().map_err(|_| "marker read lock failed")? = mode;
        fail_pin.store(pin, Ordering::Release);
        fail_listing.store(listing, Ordering::Release);
        if listing {
            fs::remove_file(&marker)?;
        }
        if pin {
            assert!(matches!(
                service.erase_pending_blobs().await,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: true,
                    ..
                })
            ));
            assert_eq!(store.pending_blob_erasures().await?, pending);
        }
        assert!(
            matches!(
                service.collect_garbage().await,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: true,
                    ..
                })
            ),
            "collection: {label}"
        );
        let mut body = Cursor::new(b"new upload");
        let upload = service
            .upload(upload_request(item, 10), &actor, None, &mut body)
            .await;
        assert!(
            matches!(
                upload,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: true,
                    ..
                })
            ),
            "upload: {label}"
        );
    }
    fail_listing.store(false, Ordering::Release);
    local.write_store_id(store.store_id()).await?;
    pin_budget.store(1, Ordering::Release);
    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    assert!(
        matches!(
            upload,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        ),
        "upload: second pin"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_publishes_into_the_root_that_it_checked() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let original = temp.path().join("original");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let before_publish = Arc::clone(&controlled.before_publish);
    let (_board_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let store_id = board.store().store_id();
    local.write_store_id(store_id).await?;

    let current_root = root.clone();
    let original_root = original.clone();
    let replace_root = move || -> io::Result<()> {
        fs::rename(&current_root, original_root)?;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&current_root)?;
        builder.create(current_root.join("staging"))?;
        builder.create(current_root.join("sha256"))?;
        fs::write(current_root.join("store_id"), store_id.to_string())
    };
    let hook = move || {
        replace_root().unwrap_or_else(|error| panic!("could not replace the root: {error}"));
    };
    *before_publish
        .0
        .lock()
        .map_err(|_| "publish hook lock failed")? = Some(Box::new(hook));

    let service = board.attachments().ok_or("attachments were not enabled")?;
    let bytes = b"new upload";
    let mut body = Cursor::new(bytes);
    service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let mut shards = tokio::fs::read_dir(root.join("sha256")).await?;
    while let Some(shard) = shards.next_entry().await? {
        let mut files = tokio::fs::read_dir(shard.path()).await?;
        assert!(files.next_entry().await?.is_none());
    }
    let original = LocalBlobStore::open(original).await?;
    assert!(holds_file(&original, bytes).await?);
    Ok(())
}

struct PollFlag(Arc<AtomicBool>);

impl AsyncRead for PollFlag {
    fn poll_read(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        _buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.0.store(true, Ordering::Release);
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_to_an_unproven_root_reads_no_body() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(local);
    let marker_read = Arc::clone(&controlled.marker_read);
    let (_board_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let store_id = board.store().store_id().to_string();
    let other_id = StoreId::new().to_string();
    let marker = root.join("store_id");
    let staging = root.join("staging");
    let polled = Arc::new(AtomicBool::new(false));
    let mut body = PollFlag(Arc::clone(&polled));

    for (contents, mode, retryable) in [
        (&other_id, MarkerRead::Real, false),
        (&store_id, MarkerRead::Fail, true),
    ] {
        tokio::fs::write(&marker, contents).await?;
        *marker_read.lock().map_err(|_| "marker read lock failed")? = mode;
        let upload = service
            .upload(upload_request(item, 1), &actor, None, &mut body)
            .await;
        assert!(
            matches!(
                upload,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: actual,
                    ..
                }) if actual == retryable
            ),
            "marker: {mode:?}"
        );
        assert!(!polled.load(Ordering::Acquire), "marker: {mode:?}");
        let mut files = tokio::fs::read_dir(&staging).await?;
        assert!(files.next_entry().await?.is_none());
    }

    *marker_read.lock().map_err(|_| "marker read lock failed")? = MarkerRead::Real;
    let upload = service
        .upload(upload_request(item, 1), &actor, None, &mut body)
        .await;
    assert!(polled.load(Ordering::Acquire));
    assert!(matches!(
        upload,
        Err(ApiError {
            code: ErrorCode::InvalidRequest,
            message,
            ..
        }) if message == "Content-Length does not match the request body"
    ));
    Ok(())
}

/// Security boundary: an upload that passed its admission before
/// a comment delete must not publish the file again after the delete
/// erased it. The hook holds the upload between its admission and the
/// publication lock while the delete commits and erases the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_admitted_before_a_delete_cannot_publish_the_erased_file_again() -> TestResult {
    const SECRET: &[u8] = b"ghp_LVP08RepublishSecret0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let published = Arc::clone(&controlled.published);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(false));
    let hook: board_daemon::attachments::UploadHook = {
        let (gate, armed) = (Arc::clone(&gate), Arc::clone(&armed));
        Arc::new(move || {
            let (gate, armed) = (Arc::clone(&gate), Arc::clone(&armed));
            Box::pin(async move {
                if armed.swap(false, Ordering::AcqRel) {
                    gate.stop().await;
                }
            })
        })
    };
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup_with(blobs, Some(hook), None)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, SECRET).await?;
    assert_eq!(published.load(Ordering::Acquire), 1);

    // A second upload of the same bytes passes its admission and stops.
    armed.store(true, Ordering::Release);
    let upload = tokio::spawn({
        let (board, actor, comment) = (Arc::clone(&board), actor.clone(), comment.clone());
        async move { erase_case_upload(&board, &actor, item, &comment, SECRET).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":{"comment":comment}}),
    )
    .await?;
    assert!(
        !holds_file(&local, SECRET).await?,
        "the delete erased the file"
    );

    gate.release.notify_one();
    let result = timeout(Duration::from_secs(10), upload).await??;
    assert!(
        matches!(
            &result,
            Err(ApiError {
                code: ErrorCode::Conflict,
                ..
            })
        ),
        "the upload is refused: {result:?}"
    );
    assert!(
        !holds_file(&local, SECRET).await?,
        "the upload published the erased file again"
    );
    assert_eq!(
        published.load(Ordering::Acquire),
        1,
        "the upload checks its admission again under the lock, before it publishes"
    );
    Ok(())
}

/// Security boundary: a file that an upload published before its
/// attachment commit failed has no attachment row; it is recorded and
/// erased at once, not left to the collector. The gate holds the upload
/// right after the publication while a delete of its comment commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_published_before_a_failed_attachment_commit_is_erased() -> TestResult {
    failed_upload_cleanup(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_erase_defers_failed_upload_cleanup_when_admission_closes() -> TestResult {
    failed_upload_cleanup(true).await
}

async fn failed_upload_cleanup(close_admission: bool) -> TestResult {
    const ORPHAN: &[u8] = b"ghp_LVP08OrphanSecret0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore {
        publish_gate: Some(Arc::clone(&gate)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = tokio::spawn({
        let (board, actor, comment) = (Arc::clone(&board), actor.clone(), comment.clone());
        async move { erase_case_upload(&board, &actor, item, &comment, ORPHAN).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    assert!(holds_file(&local, ORPHAN).await?, "the upload published");
    // The delete commits in the store; the upload's commit then fails.
    board
        .store()
        .delete_comment(
            &board_store::WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            comment.parse()?,
        )
        .await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut drain = std::pin::pin!(service.drain());
    if close_admission {
        assert!(futures::poll!(&mut drain).is_pending());
    }
    gate.release.notify_one();
    if close_admission {
        timeout(Duration::from_secs(10), drain).await?;
    }
    let result = timeout(Duration::from_secs(10), upload).await??;
    assert!(result.is_err(), "the attachment commit failed: {result:?}");
    if close_admission {
        assert!(
            holds_file(&local, ORPHAN).await?,
            "cleanup must wait for startup"
        );
        assert_eq!(board.store().pending_blob_erasures().await?.len(), 1);
        return Ok(());
    }
    assert!(
        !holds_file(&local, ORPHAN).await?,
        "the published file of the failed commit stayed"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

/// Security boundary: a delete whose file cannot be erased does
/// not answer success. It answers a retryable `unavailable`, keeps the
/// durable record, and a retry with the same idempotency key erases the
/// file and succeeds. The blob store fails the first delete. An unkeyed
/// item or board delete answers a `unavailable` that is not retryable
/// (R4-D03).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_erase_failure_fails_the_delete_until_a_retry_erases_the_file() -> TestResult {
    const SECRET: &[u8] = b"ghp_LVP08EraseFailure0123456789";
    const ITEM_SECRET: &[u8] = b"ghp_112EraseFailureByNumber0123456";
    const BOARD_SECRET: &[u8] = b"ghp_112EraseFailureBySlug012345678";
    const UNKEYED_ITEM_SECRET: &[u8] = b"ghp_112EraseFailureUnkeyedNumber01";
    const UNKEYED_BOARD_SECRET: &[u8] = b"ghp_112EraseFailureUnkeyedSlug0123";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, SECRET).await?;
    failing.store(1, Ordering::Release);
    let delete = json!({
        "method":"delete_comment",
        "params":{"comment":comment},
        "meta":{"idempotency_key":"erase-failure-1"}
    });
    let first = dispatch(&board, &actor, delete.clone()).await;
    assert!(
        matches!(
            &first,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        ),
        "a failed erase is a retryable failure: {first:?}"
    );
    assert!(holds_file(&local, SECRET).await?);
    assert_eq!(
        board.store().pending_blob_erasures().await?.len(),
        1,
        "the record stays"
    );

    let retried = dispatch(&board, &actor, delete).await?;
    assert_eq!(retried["replayed"], true, "{retried}");
    assert!(
        !holds_file(&local, SECRET).await?,
        "the retry erased the file"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );

    // A keyed retry of an item delete by number, or of a
    // board delete by slug, no longer resolves its reference. It finds the
    // deleted item or board from the delete's own event, and fails while
    // that delete's file stays.
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Deleted by number"}}),
    )
    .await?;
    let by_number = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let number = created["item"]["number"]
        .as_u64()
        .ok_or("item number missing")?;
    let comment = erase_case_comment(&board, &actor, by_number).await?;
    erase_case_upload(&board, &actor, by_number, &comment, ITEM_SECRET).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"create_board","params":{"slug":"erase-failure-board"}}),
    )
    .await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"erase-failure-board","kind":"task","title":"On a deleted board"}}),
    )
    .await?;
    let on_board = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let comment = erase_case_comment(&board, &actor, on_board).await?;
    erase_case_upload(&board, &actor, on_board, &comment, BOARD_SECRET).await?;
    for (delete, secret) in [
        (
            json!({
                "method":"delete_item",
                "params":{"item":format!("attachments-race#{number}")},
                "meta":{"idempotency_key":"erase-failure-by-number"}
            }),
            ITEM_SECRET,
        ),
        (
            json!({
                "method":"delete_board",
                "params":{"board":"erase-failure-board"},
                "meta":{"idempotency_key":"erase-failure-by-slug"}
            }),
            BOARD_SECRET,
        ),
    ] {
        failing.store(u64::MAX, Ordering::Release);
        for attempt in ["first", "keyed retry"] {
            let answer = dispatch(&board, &actor, delete.clone()).await;
            assert!(
                matches!(
                    &answer,
                    Err(ApiError {
                        code: ErrorCode::Unavailable,
                        retryable: true,
                        ..
                    })
                ),
                "{attempt} {}: a failed erase is a retryable failure: {answer:?}",
                delete["method"]
            );
            assert!(holds_file(&local, secret).await?);
            assert_eq!(
                board.store().pending_blob_erasures().await?.len(),
                1,
                "{attempt} {}: the record stays",
                delete["method"]
            );
        }
        failing.store(0, Ordering::Release);
        let retried = dispatch(&board, &actor, delete.clone()).await?;
        assert_eq!(retried["replayed"], true, "{retried}");
        assert!(
            !holds_file(&local, secret).await?,
            "the retry of {} erased the file",
            delete["method"]
        );
        assert_eq!(
            board.store().pending_blob_erasures().await?,
            Vec::<String>::new()
        );
    }

    // R4-D03: an unkeyed item or board delete has no result to replay, and
    // its number or slug resolved again can name another item or board. Its
    // erase failure says that the delete committed and is not retryable.
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Unkeyed by number"}}),
    )
    .await?;
    let unkeyed_item = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let number = created["item"]["number"]
        .as_u64()
        .ok_or("item number missing")?;
    let comment = erase_case_comment(&board, &actor, unkeyed_item).await?;
    erase_case_upload(&board, &actor, unkeyed_item, &comment, UNKEYED_ITEM_SECRET).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"create_board","params":{"slug":"erase-unkeyed-board"}}),
    )
    .await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"erase-unkeyed-board","kind":"task","title":"Unkeyed by slug"}}),
    )
    .await?;
    let on_board = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let comment = erase_case_comment(&board, &actor, on_board).await?;
    erase_case_upload(&board, &actor, on_board, &comment, UNKEYED_BOARD_SECRET).await?;
    failing.store(u64::MAX, Ordering::Release);
    for (delete, secret) in [
        (
            json!({"method":"delete_item","params":{"item":format!("attachments-race#{number}")}}),
            UNKEYED_ITEM_SECRET,
        ),
        (
            json!({"method":"delete_board","params":{"board":"erase-unkeyed-board"}}),
            UNKEYED_BOARD_SECRET,
        ),
    ] {
        let answer = dispatch(&board, &actor, delete.clone()).await;
        assert!(
            matches!(
                &answer,
                Err(ApiError {
                    code: ErrorCode::Unavailable,
                    retryable: false,
                    message,
                    ..
                }) if message.contains("is deleted") && message.contains("do not repeat")
            ),
            "{}: an unkeyed erase failure is not retryable: {answer:?}",
            delete["method"]
        );
        assert!(holds_file(&local, secret).await?);
    }
    failing.store(0, Ordering::Release);
    Ok(())
}

/// R3-D05: a keyed board delete whose ledger lookup
/// missed before the original delete committed resolves its slug again
/// after another board took the slug, and the writer replays it. Its erase
/// check reads the deleted board from the delete's own event, never from
/// the slug: while the deleted board's file stays, the replay fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_replay_after_a_slug_reuse_checks_the_deleted_boards_file() -> TestResult {
    const SECRET: &[u8] = b"ghp_112WriterReplaySlugReuse012345";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let database = temp.path().join("board.db");
    let store: Arc<dyn Store> =
        Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&database)).await??);
    let lock = BlobLock::default();
    let limits = AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?;
    let normal = Board::new(Arc::clone(&store), meta()).with_attachments(
        Arc::clone(&blobs),
        lock.clone(),
        limits,
    );
    let registration = dispatch(
        &normal,
        &ActorRef::LocalAdmin,
        json!({"method":"register_agent","params":{"name":"writer-replay"}}),
    )
    .await?;
    let token = registration["token"]
        .as_str()
        .ok_or("registration omitted token")?;
    let actor = normal.authenticate(token).await?.actor();
    dispatch(
        &normal,
        &actor,
        json!({"method":"create_board","params":{"slug":"reused-slug"}}),
    )
    .await?;
    let created = dispatch(
        &normal,
        &actor,
        json!({"method":"create_item","params":{"board":"reused-slug","kind":"task","title":"On the deleted board"}}),
    )
    .await?;
    let item = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let comment = erase_case_comment(&normal, &actor, item).await?;
    erase_case_upload(&normal, &actor, item, &comment, SECRET).await?;

    let gate = Arc::new(super::retry::GateStore::around(Arc::clone(&store)));
    let raced_board = Board::new(gate.clone(), meta()).with_attachments(blobs, lock, limits);
    failing.store(u64::MAX, Ordering::Release);
    let delete = json!({
        "method":"delete_board",
        "params":{"board":"reused-slug"},
        "meta":{"idempotency_key":"writer-replay"}
    });
    let raced = tokio::spawn({
        let (delete, actor) = (delete.clone(), actor.clone());
        async move { dispatch(&raced_board, &actor, delete).await }
    });
    timeout(Duration::from_secs(5), gate.missed.notified()).await?;
    let first = dispatch(&normal, &actor, delete).await;
    assert!(
        matches!(
            &first,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                ..
            })
        ),
        "the original delete fails its erase: {first:?}"
    );
    dispatch(
        &normal,
        &actor,
        json!({"method":"create_board","params":{"slug":"reused-slug"}}),
    )
    .await?;
    gate.committed.notify_one();
    let replay = timeout(Duration::from_secs(5), raced).await??;
    assert!(
        matches!(
            &replay,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        ),
        "the writer replay checks the deleted board's file: {replay:?}"
    );
    assert!(holds_file(&local, SECRET).await?);
    let kept = dispatch(
        &normal,
        &actor,
        json!({"method":"get_board","params":{"board":"reused-slug"}}),
    )
    .await?;
    assert_eq!(kept["board"]["slug"], "reused-slug");
    Ok(())
}

/// Security boundary: a client that drops a delete request after
/// the commit does not stop the erase. The gate holds the erase inside the
/// blob delete while the test drops the request future.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_delete_request_still_erases_the_file() -> TestResult {
    const SECRET: &[u8] = b"ghp_LVP08DroppedDelete0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore {
        delete_gate: Some(Arc::clone(&gate)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    });
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, SECRET).await?;
    let request = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move {
            dispatch(
                &board,
                &actor,
                json!({"method":"delete_comment","params":{"comment":comment}}),
            )
            .await
        }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    // The request future goes away after the commit, during the erase.
    request.abort();
    let _ = request.await;
    gate.release.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while holds_file(&local, SECRET).await? {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dropped request stopped the erase"
        );
        sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// Liveness: a pending erasure of another comment whose file keeps
/// failing never blocks a delete. The blob store keeps failing comment A's
/// file; the delete of comment B, whose file erases, answers success and
/// leaves A's record pending. A keyed retry of A's delete still answers the
/// retryable failure while A's own file fails, and succeeds once it erases.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_keeps_failing_never_blocks_another_comments_delete() -> TestResult {
    const FIRST: &[u8] = b"ghp_LVP08KeepsFailing0123456789";
    const SECOND: &[u8] = b"ghp_LVP08ErasesFine0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let (failing, failing_keys) = (
        Arc::clone(&controlled.failing_deletes),
        Arc::clone(&controlled.failing_keys),
    );
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let retryable = |result: &Result<Value, ApiError>| {
        matches!(
            result,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        )
    };

    // Comment A's delete commits, and its file fails to erase.
    let first = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &first, FIRST).await?;
    failing.store(u64::MAX, Ordering::Release);
    let delete_first = json!({
        "method":"delete_comment",
        "params":{"comment":first},
        "meta":{"idempotency_key":"keeps-failing-first"}
    });
    let answer = dispatch(&board, &actor, delete_first.clone()).await;
    assert!(retryable(&answer), "A's own erase failed: {answer:?}");
    let pending = board.store().pending_blob_erasures().await?;
    assert_eq!(pending.len(), 1);
    failing.store(0, Ordering::Release);
    failing_keys
        .lock()
        .map_err(|_| "failing keys poisoned")?
        .clone_from(&pending);

    // Comment B's delete answers success while A's file keeps failing.
    let second = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &second, SECOND).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":{"comment":second}}),
    )
    .await
    .map_err(|error| format!("another comment's failing file blocked the delete: {error:?}"))?;
    assert!(!holds_file(&local, SECOND).await?, "B's file is erased");
    assert!(holds_file(&local, FIRST).await?, "A's file still fails");
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        pending,
        "A's record stays pending"
    );

    // A keyed retry of A's delete runs its own erasure again.
    let answer = dispatch(&board, &actor, delete_first.clone()).await;
    assert!(retryable(&answer), "A's file still fails: {answer:?}");
    failing_keys
        .lock()
        .map_err(|_| "failing keys poisoned")?
        .clear();
    let retried = dispatch(&board, &actor, delete_first).await?;
    assert_eq!(retried["replayed"], true, "{retried}");
    assert!(
        !holds_file(&local, FIRST).await?,
        "the retry erased A's file"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

/// R2-D03: a keyed delete's replay read again (`Board::replay_stored`, after
/// a delete began while a transport prepared the replay) only reads its
/// stored result: it never runs the attachment-erasure pass, which the
/// request already ran. A failed erase leaves its record and the file, and
/// the read again keeps both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_read_again_runs_no_erasure_pass() -> TestResult {
    const SECRET: &[u8] = b"ghp_R2D03ReadAgainSecret012345678";
    const KEY: &str = "read-again-erase";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, SECRET).await?;
    failing.store(1, Ordering::Release);
    let delete = json!({
        "method":"delete_comment",
        "params":{"comment":comment},
        "meta":{"idempotency_key":KEY}
    });
    let failed = dispatch(&board, &actor, delete.clone()).await;
    assert!(failed.is_err(), "the erase did not fail");
    assert!(holds_file(&local, SECRET).await?);

    let request = serde_json::from_value::<Request>(delete)?;
    let stored = board
        .store()
        .lookup_idempotency(
            actor.id().ok_or("actor id")?,
            &IdempotencyKey::parse(KEY)?,
            "delete_comment",
            &request.fingerprint(),
            Timestamp::now(),
        )
        .await?
        .ok_or("no stored result")?;
    let first = json!({ "cursor": stored.cursor });
    let again = board
        .replay_stored(request, &actor, None, &first, Some(stored.row()))
        .await?;
    assert!(again["replayed"] == true, "the read again is not a replay");
    assert!(
        holds_file(&local, SECRET).await?,
        "the read again ran the erasure pass"
    );
    assert_eq!(board.store().pending_blob_erasures().await?.len(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_delete_replay_requires_a_grant_to_finish_pending_erasure() -> TestResult {
    const CONTENT: &[u8] = b"pending attachment";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let (_home, board, _, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let board = Arc::into_inner(board)
        .ok_or("shared fixture board")?
        .with_hosted_read_scope(true);
    let admin = ActorRef::LocalAdmin;
    let register = json!({"method":"register_agent","params":{"name":"file-author"}});
    let registration = dispatch(&board, &admin, register).await?;
    let token = registration["token"].as_str().ok_or("missing token")?;
    let author = board.authenticate(token).await?.actor();
    let membership = |method: &str| {
        let params = json!({"board":"attachments-race","agent":"file-author"});
        dispatch(&board, &admin, json!({"method":method,"params":params}))
    };
    membership("add_member").await?;
    let comment = erase_case_comment(&board, &author, item).await?;
    erase_case_upload(&board, &author, item, &comment, CONTENT).await?;
    let delete = json!({"method":"delete_comment","params":{"comment":comment},
        "meta":{"idempotency_key":"erase-comment"}});
    let retry = || {
        timeout(
            Duration::from_secs(10),
            dispatch(&board, &author, delete.clone()),
        )
    };
    failing.store(1, Ordering::Release);
    assert_eq!(retry().await?.unwrap_err().code, ErrorCode::Unavailable);
    let pending = board.store().pending_blob_erasures().await?;
    assert_eq!(pending.len(), 1);
    membership("remove_member").await?;
    assert_eq!(retry().await?.unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(board.store().pending_blob_erasures().await?, pending);
    assert!(holds_file(&local, CONTENT).await?);
    membership("add_member").await?;
    assert_eq!(retry().await??["replayed"], true);
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    assert!(!holds_file(&local, CONTENT).await?);
    Ok(())
}

/// R2-D04: a keyed mutation's ledger row expires, and another request with
/// the same key replaces it, while the first request's replay is read
/// again. The read again answers the read-first `unavailable`
/// (`retryable: false`, `details.read_first`), not a key-reuse conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_read_again_after_its_key_is_reused_reads_first() -> TestResult {
    const KEY: &str = "reused-key";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore::plain(local));
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let keyed = |body: &str| {
        json!({
            "method":"add_comment",
            "params":{"item":item,"body":body},
            "meta":{"idempotency_key":KEY}
        })
    };
    let first = dispatch(&board, &actor, keyed("first")).await?;
    let request = serde_json::from_value::<Request>(keyed("first"))?;
    let row = board
        .store()
        .lookup_idempotency(
            actor.id().ok_or("actor id")?,
            &IdempotencyKey::parse(KEY)?,
            "add_comment",
            &request.fingerprint(),
            Timestamp::now(),
        )
        .await?
        .ok_or("no stored result")?
        .row();

    // Past the retention, the writer prunes the row, and another request
    // takes the key.
    let later = Timestamp(
        Timestamp::now()
            .0
            .saturating_add(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)
            .saturating_add(3_600_000),
    );
    let other = serde_json::from_value::<Request>(keyed("other"))?;
    board
        .store()
        .add_comment(
            &board_store::WriteCtx {
                actor: actor.clone(),
                now: later,
                idempotency: Some(board_store::Idempotency {
                    key: IdempotencyKey::parse(KEY)?,
                    method: "add_comment".to_owned(),
                    fingerprint: other.fingerprint(),
                }),
                surface: None,
                client_session: None,
            },
            item,
            board_core::CommentBody::parse("other")?,
            board_core::CommentKind::Comment,
            None,
            board_core::input::Precondition::default(),
        )
        .await?;

    let again = board
        .replay_stored(request, &actor, None, &first, Some(row))
        .await;
    assert!(
        matches!(
            &again,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: false,
                message,
                details: Some(details),
            }) if message.contains("read the current state")
                && details["read_first"] == true
        ),
        "a replaced row is not the read-first answer (ok: {})",
        again.is_ok()
    );
    Ok(())
}

/// A cancelled collection or erase keeps the exclusive blob lock until its
/// queued unlink finishes. An upload of the same digest waits for it, and its
/// blob is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_collection_keeps_exclusive_lock_until_queued_unlink_finishes() -> TestResult {
    async fn run_case(bytes: &'static [u8], use_erase_pass: bool) -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("attachments");
        let local = Arc::new(LocalBlobStore::open(&root).await?);
        let mut old_body = Cursor::new(bytes.to_vec());
        let old_stage = local.stage(&mut old_body, 1024).await?;
        let old_blob = local.publish(old_stage).await?;
        let shard_dir = root.join("sha256").join(&old_blob.sha256[..2]);
        let syncs_before = board_blob::directory_syncs(&shard_dir);

        let admitted = Arc::new(Notify::new());
        let admitted_hook: board_daemon::attachments::UploadHook = {
            let admitted = Arc::clone(&admitted);
            Arc::new(move || {
                let admitted = Arc::clone(&admitted);
                Box::pin(async move {
                    admitted.notify_one();
                })
            })
        };
        let lock = BlobLock::default();
        let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
        let (_board_home, board, actor, item, _) = Box::pin(setup_with_lock(
            blobs,
            lock.clone(),
            Some(admitted_hook),
            None,
        ))
        .await?;
        let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
        local.write_store_id(board.store().store_id()).await?;
        service.set_collection_grace_for_testing(Duration::ZERO);
        if use_erase_pass {
            board
                .store()
                .record_blob_erasure(old_blob.key.to_string())
                .await?;
        }

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        board_blob::after_leaf_check(&old_blob.sha256, move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });

        let collector_service = Arc::clone(&service);
        let collector = tokio::spawn(async move {
            if use_erase_pass {
                let _ = collector_service.erase_pending_blobs().await;
            } else {
                let _ = collector_service.collect_garbage().await;
            }
        });
        let wait = Duration::from_secs(15);
        timeout(wait, entered_rx)
            .await
            .map_err(|_| "timed out waiting for queued unlink")??;

        // Cancel the collection/erase future while the blocking unlink is paused.
        collector.abort();
        let _ = collector.await;

        // Directly verify the exclusive blob lock and shutdown drain stay blocked
        // after cancellation until the queued unlink completes.
        let lock_still_held =
            futures::FutureExt::now_or_never(std::pin::pin!(lock.shared())).is_none();
        let drain_still_blocked =
            futures::FutureExt::now_or_never(std::pin::pin!(service.drain())).is_none();

        let upload_service = Arc::clone(&service);
        let upload_actor = actor.clone();
        let upload_size = u64::try_from(bytes.len())?;
        let mut upload = tokio::spawn(async move {
            let mut body = Cursor::new(bytes.to_vec());
            upload_service
                .upload(
                    upload_request(item, upload_size),
                    &upload_actor,
                    None,
                    &mut body,
                )
                .await
        });
        timeout(wait, admitted.notified())
            .await
            .map_err(|_| "timed out waiting for upload admission")?;

        // Release the paused unlink after the upload is admitted.
        let finished_early = if lock_still_held {
            tokio::task::yield_now().await;
            None
        } else {
            Some(
                timeout(wait, &mut upload)
                    .await
                    .map_err(|_| "timed out waiting for unguarded upload")???,
            )
        };
        let _ = release_tx.send(());

        let deadline = tokio::time::Instant::now() + wait;
        while board_blob::directory_syncs(&shard_dir) <= syncs_before {
            assert!(
                tokio::time::Instant::now() < deadline,
                "queued unlink did not complete"
            );
            sleep(Duration::from_millis(5)).await;
        }

        let uploaded = match finished_early {
            Some(uploaded) => uploaded,
            None => timeout(wait, upload)
                .await
                .map_err(|_| "timed out waiting for guarded upload")???,
        };
        assert_eq!(uploaded.attachment.size, upload_size);
        let stat = local.stat(&old_blob.key).await.map_err(|error| {
            format!("published blob did not survive cancelled unlink (use_erase_pass={use_erase_pass}): {error}")
        })?;
        assert_eq!(stat.size, upload_size);
        assert!(
            lock_still_held,
            "exclusive blob lock was released while queued unlink was still running (use_erase_pass={use_erase_pass})"
        );
        assert!(
            drain_still_blocked,
            "attachment drain did not wait for queued unlink after cancellation (use_erase_pass={use_erase_pass})"
        );
        service.drain().await;
        Ok(())
    }

    run_case(b"cancelled-collector-page-unlink-blob", false).await?;
    run_case(b"cancelled-erase-pass-unlink-blob", true).await?;
    Ok(())
}

/// Concurrency guard: shutdown drain waits for a spawned request-triggered
/// erase even while paused prior to its first exclusive blob-lock poll.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_drain_waits_for_spawned_erase_prior_to_lock_acquisition() -> TestResult {
    const BYTES: &[u8] = b"spawned-erase-drain-pending-blob";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, BYTES).await?;

    let (entered, release) = board_daemon::test_support::hold_next_erase_start(&board);
    let request = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move {
            dispatch(
                &board,
                &actor,
                json!({"method":"delete_comment","params":{"comment":comment}}),
            )
            .await
        }
    });
    let wait = Duration::from_secs(15);
    timeout(wait, entered)
        .await
        .map_err(|_| "timed out waiting for spawned erase start")??;

    // Detach the caller request while the spawned erase pauses prior to taking the lock.
    request.abort();
    let _ = request.await;

    let drain_blocked_immediately =
        futures::FutureExt::now_or_never(std::pin::pin!(service.drain())).is_none();
    let drain = tokio::spawn({
        let service = Arc::clone(&service);
        async move {
            service.drain().await;
        }
    });
    tokio::task::yield_now().await;
    let drain_stayed_pending = !drain.is_finished();

    let _ = release.send(());
    timeout(wait, drain)
        .await
        .map_err(|_| "timed out waiting for attachment drain")??;

    assert!(
        drain_blocked_immediately && drain_stayed_pending,
        "shutdown drain returned while a spawned erase had not acquired the blob lock"
    );
    assert!(
        !holds_file(&local, BYTES).await?,
        "spawned erase did not remove the blob prior to drain completion"
    );
    assert!(
        board.store().pending_blob_erasures().await?.is_empty(),
        "pending blob erasure remained after drain completion"
    );
    Ok(())
}

/// Concurrency guard: once shutdown drain closes erase admission, a late
/// delete with a pending erasure commits without starting a blob unlink and
/// leaves its erasure record pending for the next daemon startup pass, and a
/// late delete with no pending erasure of its own (a plain comment or a
/// completed keyed replay) succeeds while that record is pending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_delete_after_shutdown_drain_skips_unlink_and_keeps_erasure_pending() -> TestResult {
    const BYTES: &[u8] = b"late-delete-after-shutdown-drain-blob";
    const COMPLETED_BYTES: &[u8] = b"completed-before-shutdown-drain-blob";
    const COMPLETED_KEY: &str = "late-delete-completed-replay";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let plain_comment = erase_case_comment(&board, &actor, item).await?;
    let completed_comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &completed_comment, COMPLETED_BYTES).await?;
    let completed_request = json!({
        "method": "delete_comment",
        "params": {"comment": completed_comment},
        "meta": {"idempotency_key": COMPLETED_KEY}
    });
    dispatch(&board, &actor, completed_request.clone()).await?;
    assert!(
        !holds_file(&local, COMPLETED_BYTES).await?,
        "pre-drain keyed delete did not erase its blob"
    );
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, BYTES).await?;

    service.drain().await;

    let answer = dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":{"comment":comment}}),
    )
    .await;
    assert!(
        matches!(
            &answer,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        ),
        "late delete after drain must report pending erasure: {answer:?}"
    );

    let plain_answer = dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":{"comment":plain_comment}}),
    )
    .await;
    assert!(
        plain_answer.is_ok(),
        "late delete without attachments must succeed after drain while another erasure is pending: {plain_answer:?}"
    );

    let replay_answer = dispatch(&board, &actor, completed_request).await;
    assert!(
        replay_answer.is_ok(),
        "keyed replay with finished erasure must succeed after drain while another erasure is pending: {replay_answer:?}"
    );

    assert!(
        holds_file(&local, BYTES).await?,
        "late delete after drain unlinked the blob"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?.len(),
        1,
        "late delete after drain did not leave the erasure record pending"
    );
    Ok(())
}

/// A failed WAL sync keeps the file and its erasure record.
/// The next sweep erases both after the sync succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_unlinks_a_freed_file_only_after_its_record_is_on_disk() -> TestResult {
    const FILE: &[u8] = b"a file whose erasure record goes to disk first";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
    let (_board_home, board, actor, item, sqlite) =
        Box::pin(setup_parts(blobs, None, None)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let uploaded = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);

    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    let deleted = dispatch(
        &board,
        &actor,
        json!({
            "method":"delete_attachment",
            "params":{"attachment":uploaded.attachment.id},
            "meta":{"idempotency_key":"durable-sweep-1"}
        }),
    )
    .await;
    assert!(deleted.is_err(), "the delete answered success: {deleted:?}");
    assert!(holds_file(&local, FILE).await?, "the delete kept the file");
    let swept = service.erase_pending_blobs().await;
    assert!(
        holds_file(&local, FILE).await?,
        "a sweep kept the file while its erasure record is not on disk: {swept:?}"
    );

    board_store_sqlite::test_support::fail_wal_sync(&sqlite, false);
    service.erase_pending_blobs().await?;
    assert!(
        !holds_file(&local, FILE).await?,
        "the next sweep erased the file"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

/// The sweep syncs the reference check before it unlinks the file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_unlinks_only_keys_whose_check_a_sync_covers() -> TestResult {
    const FILE: &[u8] = b"a file whose key is used again before the sweep";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (gate, armed) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
    let controlled = ControlledBlobStore {
        marker_gate: Some((Arc::clone(&gate), Arc::clone(&armed))),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item, sqlite) =
        Box::pin(setup_parts(blobs, None, None)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let delete = |id: board_core::AttachmentId, key: &str| {
        json!({
            "method":"delete_attachment",
            "params":{"attachment":id},
            "meta":{"idempotency_key":key}
        })
    };

    // Record the key for erasure and add a new reference to it.
    let first_comment = erase_case_comment(&board, &actor, item).await?;
    let first = erase_case_upload(&board, &actor, item, &first_comment, FILE).await?;
    failing.store(1, Ordering::Release);
    let failed = dispatch(&board, &actor, delete(first.attachment.id, "reuse-1")).await;
    assert!(failed.is_err(), "the first erase fails: {failed:?}");
    let key = board.store().pending_blob_erasures().await?;
    assert_eq!(key.len(), 1, "one pending record");
    let second_comment = erase_case_comment(&board, &actor, item).await?;
    let second = erase_case_upload(&board, &actor, item, &second_comment, FILE).await?;

    // Keep the file until a sync covers the reference check.
    armed.store(true, Ordering::Release);
    let sweep = tokio::spawn({
        let service = Arc::clone(&service);
        async move { service.erase_pending_blobs().await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    let removal = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        let request = delete(second.attachment.id, "reuse-2");
        async move { dispatch(&board, &actor, request).await }
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !board
        .store()
        .attachment_keys_referenced(&key)
        .await?
        .is_empty()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the second delete did not commit"
        );
        sleep(Duration::from_millis(5)).await;
    }
    gate.release.notify_one();
    let swept = timeout(Duration::from_secs(10), sweep).await?;
    let removed = timeout(Duration::from_secs(10), removal).await??;
    assert!(
        holds_file(&local, FILE).await?,
        "the file stays until a sync covers the removal: {swept:?} {removed:?}"
    );

    board_store_sqlite::test_support::fail_wal_sync(&sqlite, false);
    service.erase_pending_blobs().await?;
    assert!(
        !holds_file(&local, FILE).await?,
        "a later sweep erases the file"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_records_read_stops_the_collector_even_if_the_owner_returns() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let marker_read = Arc::clone(&controlled.marker_read);
    let (_board_home, board, _, _, sqlite) =
        Box::pin(setup_parts(Arc::new(controlled), None, None)).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let marker = root.join("store_id");
    fs::write(&marker, sqlite.store_id().to_string())?;
    let staged = local
        .stage(&mut Cursor::new(b"a recorded file"), 1024)
        .await?;
    let recorded = local.publish(staged).await?;
    sqlite.record_blob_erasure(recorded.key.to_string()).await?;
    let staged = local.stage(&mut Cursor::new(b"an orphan"), 1024).await?;
    let blob = local.publish(staged).await?;
    service.set_collection_grace_for_testing(Duration::ZERO);
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    *marker_read.lock().map_err(|_| "marker read lock failed")? =
        MarkerRead::ForeignThenReal(StoreId::new());

    assert_storage_refusal(service.collect_garbage().await, false, ANOTHER)?;
    assert_eq!(local.stat(&blob.key).await?.size, blob.size);
    Ok(())
}

/// The collector leaves recorded files to the sweep. It also keeps orphan
/// files if the sweep cannot sync the WAL.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collector_pass_keeps_a_recorded_file_when_its_sweep_fails() -> TestResult {
    const FILE: &[u8] = b"a recorded file that the collector also sees";
    const ORPHAN: &[u8] = b"an orphan without an erasure record";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item, sqlite) =
        Box::pin(setup_parts(blobs, None, None)).await?;
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    failing.store(1, Ordering::Release);
    let failed = dispatch(
        &board,
        &actor,
        json!({
            "method":"delete_attachment",
            "params":{"attachment":file.attachment.id},
            "meta":{"idempotency_key":"collector-1"}
        }),
    )
    .await;
    assert!(failed.is_err(), "the erase fails: {failed:?}");
    assert!(
        holds_file(&local, FILE).await?,
        "the failed erase kept the file"
    );

    let staged = local.stage(&mut Cursor::new(ORPHAN), 1024).await?;
    local.publish(staged).await?;
    service.set_collection_grace_for_testing(Duration::ZERO);
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    let pass = service.collect_garbage().await;
    assert!(
        holds_file(&local, FILE).await?,
        "a pass whose sweep fails keeps the recorded file: {pass:?}"
    );
    assert!(
        holds_file(&local, ORPHAN).await?,
        "a pass whose sweep fails keeps the orphan: {pass:?}"
    );

    board_store_sqlite::test_support::fail_wal_sync(&sqlite, false);
    let key = format!("sha256/{}", file.attachment.sha256);
    failing.store(1, Ordering::Release);
    assert_eq!(service.collect_garbage().await?.deleted, 1);
    assert!(!holds_file(&local, ORPHAN).await?);
    assert!(holds_file(&local, FILE).await?);
    assert_eq!(sqlite.pending_blob_erasures().await?, vec![key]);

    service.collect_garbage().await?;
    assert!(
        !holds_file(&local, FILE).await?,
        "the next pass erases the file"
    );
    assert_eq!(sqlite.pending_blob_erasures().await?, Vec::<String>::new());
    Ok(())
}

/// Pauses the next call at `gate` when `armed` is set.
fn armed_hook(gate: &Arc<Gate>, armed: &Arc<AtomicBool>) -> board_daemon::attachments::UploadHook {
    let (gate, armed) = (Arc::clone(gate), Arc::clone(armed));
    Arc::new(move || {
        let (gate, armed) = (Arc::clone(&gate), Arc::clone(&armed));
        Box::pin(async move {
            if armed.swap(false, Ordering::AcqRel) {
                gate.stop().await;
            }
        })
    })
}

/// The writer stops just after a delete commits. The answer about that
/// delete keeps its warning, and a read-first answer stays not retryable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_stop_keeps_the_answers_about_a_committed_delete() -> TestResult {
    for read_first in [false, true] {
        let temp = tempfile::tempdir()?;
        let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
        let controlled = ControlledBlobStore::plain(local);
        let failing = Arc::clone(&controlled.failing_deletes);
        let commit = Arc::new(Gate::default());
        let armed = Arc::new(AtomicBool::new(false));
        let hook = armed_hook(&commit, &armed);
        let (_home, board, actor, item, sqlite) =
            Box::pin(setup_parts(Arc::new(controlled), None, Some(hook))).await?;
        let comment = erase_case_comment(&board, &actor, item).await?;
        let request = if read_first {
            board_daemon::test_support::fail_next_ledger_read(&board);
            json!({"method":"delete_comment","params":{"comment":comment},
                "meta":{"idempotency_key":"stopped-writer"}})
        } else {
            erase_case_upload(&board, &actor, item, &comment, b"file of a failed erase").await?;
            failing.store(1, Ordering::Release);
            json!({"method":"delete_item","params":{"item":item}})
        };
        armed.store(true, Ordering::Release);
        let release = ReleaseGate(&commit);
        let pending = tokio::spawn({
            let (board, actor) = (Arc::clone(&board), actor.clone());
            async move { dispatch(&board, &actor, request).await }
        });
        timeout(Duration::from_secs(10), commit.entered.notified()).await?;
        test_support::set_commit_fault(&sqlite, CommitFault::OpenTransaction);
        let next = json!({"method":"create_board","params":{"slug":"next"}});
        assert!(dispatch(&board, &actor, next).await.is_err());
        drop(release);
        let answer = timeout(Duration::from_secs(10), pending).await??;
        let error = answer.err().ok_or("expected an error")?;
        assert!(!error.retryable, "read first: {read_first}");
        if read_first {
            let expected = board_daemon::board::stored_result_gone();
            assert_eq!(error.message, expected.message);
        } else {
            assert!(error.message.starts_with("the item is deleted, but "));
            let warning = "do not repeat the delete without an idempotency key";
            assert!(error.message.contains(warning));
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_erase_drain_waits_for_an_admitted_delete_at_commit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let hook = armed_hook(&gate, &Arc::new(AtomicBool::new(true)));
    let (_home, board, actor, item) = Box::pin(setup_with(local.clone(), None, Some(hook))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let bytes = b"admitted attachment delete";
    let upload = erase_case_upload(&board, &actor, item, &comment, bytes).await?;
    let request =
        json!({"method":"delete_attachment","params":{"attachment":upload.attachment.id}});
    let delete = tokio::spawn({
        let board = Arc::clone(&board);
        async move { dispatch(&board, &actor, request).await }
    });
    let wait = Duration::from_secs(10);
    timeout(wait, gate.entered.notified()).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut drain = std::pin::pin!(service.drain());
    let pending = futures::poll!(&mut drain).is_pending();
    gate.release.notify_one();
    assert!(pending, "the drain must count the admitted delete");
    timeout(wait, drain).await?;
    assert!(!holds_file(&local, bytes).await?);
    assert_eq!(board.store().pending_blob_erasures().await?.len(), 0);
    timeout(wait, delete).await???;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_erase_failure_rejects_an_unkeyed_retry() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(local);
    let failing = Arc::clone(&controlled.failing_deletes);
    let (_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = erase_case_upload(&board, &actor, item, &comment, b"unkeyed delete").await?;
    let request =
        json!({"method":"delete_attachment","params":{"attachment":upload.attachment.id}});
    failing.store(1, Ordering::Release);
    let error = dispatch(&board, &actor, request.clone())
        .await
        .err()
        .ok_or("expected an erase failure")?;
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(!error.retryable, "a repeat cannot erase the file");
    assert!(error.message.contains("collector"));
    assert_eq!(board.store().pending_blob_erasures().await?.len(), 1);
    let repeat = dispatch(&board, &actor, request)
        .await
        .err()
        .ok_or("expected a missing attachment")?;
    assert_eq!(repeat.code, ErrorCode::NotFound);
    Ok(())
}

/// A standalone delete erases an unused file before it answers.
/// It keeps files that other attachments use. If the erase fails, a keyed
/// retry can finish it. Startup erases files for records left by a stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standalone_attachment_delete_erases_its_exclusive_file() -> TestResult {
    const SECRET: &[u8] = b"exclusive attachment bytes";
    const SHARED: &[u8] = b"a file that two comments share";
    const ON_ITEM: &[u8] = b"attachment bytes on the item";
    const LATER: &[u8] = b"attachment bytes to erase at startup";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let other = erase_case_comment(&board, &actor, item).await?;
    let secret = erase_case_upload(&board, &actor, item, &comment, SECRET).await?;
    let shared = erase_case_upload(&board, &actor, item, &comment, SHARED).await?;
    erase_case_upload(&board, &actor, item, &other, SHARED).await?;
    let delete = |id: board_core::AttachmentId, key: &str| {
        json!({
            "method":"delete_attachment",
            "params":{"attachment":id},
            "meta":{"idempotency_key":key}
        })
    };

    // A failed erase keeps its record and returns a retryable error.
    failing.store(1, Ordering::Release);
    let first = dispatch(&board, &actor, delete(secret.attachment.id, "attach-rm-1")).await;
    assert!(
        matches!(
            &first,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        ),
        "a failed erase is a retryable failure: {first:?}"
    );
    assert!(holds_file(&local, SECRET).await?);
    assert_eq!(board.store().pending_blob_erasures().await?.len(), 1);
    // A keyed retry erases the file and replays the result.
    let retried = dispatch(&board, &actor, delete(secret.attachment.id, "attach-rm-1")).await?;
    assert_eq!(retried["replayed"], true, "{retried}");
    assert!(
        !holds_file(&local, SECRET).await?,
        "the retry erased the file"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );

    // The delete keeps the shared file and creates no record.
    dispatch(&board, &actor, delete(shared.attachment.id, "attach-rm-2")).await?;
    assert!(holds_file(&local, SHARED).await?, "the shared file stays");
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );

    // A delete also erases an attachment on an item with no comment.
    let mut request = upload_request(item, u64::try_from(ON_ITEM.len())?);
    request.name = "on-item.bin".to_owned();
    let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
    let on_item = service
        .upload(request, &actor, None, &mut Cursor::new(ON_ITEM.to_vec()))
        .await?;
    dispatch(&board, &actor, delete(on_item.attachment.id, "attach-rm-3")).await?;
    assert!(
        !holds_file(&local, ON_ITEM).await?,
        "the delete erased the item's file"
    );

    // Commit the delete without running the erase.
    let later = erase_case_upload(&board, &actor, item, &comment, LATER).await?;
    board
        .store()
        .delete_attachment(
            &board_store::WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
                client_session: None,
            },
            later.attachment.id,
            None,
        )
        .await?;
    assert!(
        holds_file(&local, LATER).await?,
        "the store does no file I/O"
    );
    // Start the collector. Only its startup pass can run before the deadline.
    let restarted = Board::new(Arc::clone(board.store()), meta()).with_attachments(
        Arc::clone(&local) as Arc<dyn BlobStore>,
        BlobLock::default(),
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    let collector = restarted.start_attachment_collector();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while holds_file(&local, LATER).await?
        || !board.store().pending_blob_erasures().await?.is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the next daemon's start did not erase the interrupted delete's file"
        );
        sleep(Duration::from_millis(20)).await;
    }
    restarted.request_shutdown();
    timeout(Duration::from_secs(10), collector).await??;

    // The later comment delete succeeds and leaves no record.
    dispatch(
        &board,
        &actor,
        json!({"method":"delete_comment","params":{"comment":comment}}),
    )
    .await?;
    assert!(
        holds_file(&local, SHARED).await?,
        "the other comment's file"
    );
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_answers_non_retryable_when_the_owner_refuses_the_erase() -> TestResult {
    assert_delete_owner_refusal(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_lookup_does_not_hide_the_owner_refusal() -> TestResult {
    assert_delete_owner_refusal(true).await
}

async fn assert_delete_owner_refusal(fail_lookup: bool) -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(true));
    let (_board_home, board, actor, item, sqlite) = Box::pin(setup_parts(
        local.clone(),
        None,
        Some(armed_hook(&gate, &armed)),
    ))
    .await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"an attachment");
    let uploaded = service
        .upload(upload_request(item, 13), &actor, None, &mut body)
        .await?;
    let id = uploaded.attachment.id;
    let pending = tokio::spawn({
        let board = Arc::clone(&board);
        async move {
            dispatch(
                &board,
                &actor,
                json!({"method":"delete_attachment","params":{"attachment":id}}),
            )
            .await
        }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    let write = fs::write(root.join("store_id"), StoreId::new().to_string());
    if fail_lookup {
        board_store_sqlite::test_support::fail_next_delete_blob_erasures(&sqlite, true);
    }
    gate.release.notify_one();
    write?;

    let answer = timeout(Duration::from_secs(10), pending).await??;
    assert_storage_refusal(
        answer,
        false,
        &format!("the attachment is deleted, but its file erase was refused: {ANOTHER}"),
    )?;
    let store = board.store();
    assert!(matches!(
        store.get_attachment(id).await,
        Err(board_store::StoreError::NotFound { what: "attachment" })
    ));
    let key = format!("sha256/{}", uploaded.attachment.sha256).parse::<BlobKey>()?;
    assert_eq!(local.stat(&key).await?.size, uploaded.attachment.size);
    assert_eq!(store.pending_blob_erasures().await?, vec![key.to_string()]);
    assert_eq!(
        store
            .delete_blob_erasures(board_store::ErasureSource::Attachment(id))
            .await?,
        vec![key.to_string()]
    );
    Ok(())
}

async fn create_delete_target(board: &Board, actor: &ActorRef) -> TestResult<ItemId> {
    let created = dispatch(
        board,
        actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Delete target"}}),
    )
    .await?;
    Ok(serde_json::from_value(created["item"]["id"].clone())?)
}

async fn delete_target(board: &Board, actor: &ActorRef, item: ItemId) -> Result<Value, ApiError> {
    dispatch(
        board,
        actor,
        json!({"method":"delete_item","params":{"item":item}}),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_delete_gate_holds_four_and_bounds_the_wait_of_the_rest() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let hook: board_daemon::attachments::UploadHook = Arc::new({
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        move || {
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            Box::pin(async move {
                entered.add_permits(1);
                if let Ok(permit) = release.acquire().await {
                    permit.forget();
                }
            })
        }
    });
    let (_board_home, board, actor, ninth) = Box::pin(setup_with(local, None, Some(hook))).await?;
    let mut items = Vec::new();
    for _ in 0..8 {
        items.push(create_delete_target(&board, &actor).await?);
    }
    let mut pending = JoinSet::new();
    for item in items {
        let (board, actor) = (Arc::clone(&board), actor.clone());
        pending.spawn(async move { (item, delete_target(&board, &actor, item).await) });
    }

    let wait = Duration::from_secs(10);
    timeout(wait, entered.acquire_many(4)).await??.forget();
    let answered = timeout(Duration::from_millis(200), pending.join_next()).await;
    assert!(answered.is_err(), "a delete must wait for a permit");
    assert_eq!(entered.available_permits(), 0);

    let brief = Duration::from_millis(100);
    let short = board.as_ref().clone().with_delete_wait_for_testing(brief);
    let started = std::time::Instant::now();
    let answer = delete_target(&short, &actor, ninth).await;
    assert!(started.elapsed() >= brief);
    assert_storage_refusal(answer, true, DELETE_BUSY)?;
    assert_eq!(board.store().get_item(ninth).await?.value.card.id, ninth);

    release.add_permits(8);
    while let Some(answer) = timeout(wait, pending.join_next()).await? {
        answer?.1?;
    }
    release.add_permits(1);
    timeout(wait, delete_target(&board, &actor, ninth)).await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_delete_request_keeps_its_permit_until_the_task_ends() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(true));
    let (_board_home, board, actor, first) =
        Box::pin(setup_with(local, None, Some(armed_hook(&gate, &armed)))).await?;
    let board = board.as_ref().clone().with_delete_workers_for_testing(1);
    let board = Arc::new(board.with_delete_wait_for_testing(Duration::from_millis(100)));
    let second = create_delete_target(&board, &actor).await?;
    let third = create_delete_target(&board, &actor).await?;
    let pending = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move { delete_target(&board, &actor, first).await }
    });
    let wait = Duration::from_secs(10);
    timeout(wait, gate.entered.notified()).await?;
    pending.abort();
    assert!(matches!(pending.await, Err(error) if error.is_cancelled()));

    let answer = timeout(wait, delete_target(&board, &actor, second)).await?;
    assert_storage_refusal(answer, true, DELETE_BUSY)?;
    assert_eq!(board.store().get_item(second).await?.value.card.id, second);

    gate.release.notify_one();
    timeout(wait, async {
        loop {
            match delete_target(&board, &actor, third).await {
                Err(error)
                    if error.code == ErrorCode::Unavailable
                        && error.retryable
                        && error.message == DELETE_BUSY =>
                {
                    sleep(Duration::from_millis(20)).await;
                }
                answer => return answer,
            }
        }
    })
    .await??;
    Ok(())
}

/// A dropped request does not stop the erase after the delete commits.
/// The hook pauses each kind of delete between commit and erase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_dropped_after_its_commit_still_erases_the_file() -> TestResult {
    const COMMENT_FILE: &[u8] = b"file for a dropped comment delete";
    const ITEM_FILE: &[u8] = b"file for a dropped item delete";
    const BOARD_FILE: &[u8] = b"file for a dropped board delete";
    const ATTACHMENT_FILE: &[u8] = b"file for a dropped attachment delete";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore::plain(Arc::clone(&local)));
    let (gate, armed) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
    let (_board_home, board, actor, item) =
        Box::pin(setup_with(blobs, None, Some(armed_hook(&gate, &armed)))).await?;

    // Give each delete target a file that only it uses.
    let comment = erase_case_comment(&board, &actor, item).await?;
    erase_case_upload(&board, &actor, item, &comment, COMMENT_FILE).await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Dropped"}}),
    )
    .await?;
    let doomed = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let on_doomed = erase_case_comment(&board, &actor, doomed).await?;
    erase_case_upload(&board, &actor, doomed, &on_doomed, ITEM_FILE).await?;
    dispatch(
        &board,
        &actor,
        json!({"method":"create_board","params":{"slug":"dropped-board"}}),
    )
    .await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"dropped-board","kind":"task","title":"On it"}}),
    )
    .await?;
    let on_board = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    let board_comment = erase_case_comment(&board, &actor, on_board).await?;
    erase_case_upload(&board, &actor, on_board, &board_comment, BOARD_FILE).await?;
    let holder = erase_case_comment(&board, &actor, item).await?;
    let attachment = erase_case_upload(&board, &actor, item, &holder, ATTACHMENT_FILE).await?;

    for (request, file) in [
        (
            json!({"method":"delete_comment","params":{"comment":comment}}),
            COMMENT_FILE,
        ),
        (
            json!({"method":"delete_item","params":{"item":doomed}}),
            ITEM_FILE,
        ),
        (
            json!({"method":"delete_board","params":{"board":"dropped-board"}}),
            BOARD_FILE,
        ),
        (
            json!({"method":"delete_attachment","params":{"attachment":attachment.attachment.id}}),
            ATTACHMENT_FILE,
        ),
    ] {
        let method = request["method"].clone();
        armed.store(true, Ordering::Release);
        let pending = tokio::spawn({
            let (board, actor) = (Arc::clone(&board), actor.clone());
            async move { dispatch(&board, &actor, request).await }
        });
        timeout(Duration::from_secs(10), gate.entered.notified()).await?;
        // Drop the request after the commit and before the erase.
        pending.abort();
        let _ = pending.await;
        gate.release.notify_one();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while holds_file(&local, file).await?
            || !board.store().pending_blob_erasures().await?.is_empty()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{method}: the dropped request skipped the erase"
            );
            sleep(Duration::from_millis(20)).await;
        }
    }
    Ok(())
}

/// Runs one statement on the daemon's database while a delete waits.
async fn rewrite_delete_ledger(
    home: &TempDir,
    sql: String,
    parameter: Option<String>,
) -> TestResult {
    let path = home.path().join("board.db");
    let changed = tokio::task::spawn_blocking(move || {
        let connection = rusqlite::Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(10))?;
        match parameter {
            None => connection.execute(&sql, []),
            Some(value) => connection.execute(&sql, [value]),
        }
    })
    .await??;
    assert_eq!(changed, 1);
    Ok(())
}

/// Checks a read-first answer after a finished erase.
async fn assert_read_first_after_erase(
    result: Result<Value, ApiError>,
    local: &LocalBlobStore,
    board: &Board,
    file: &[u8],
) -> TestResult {
    let error = result.err().ok_or("the answer is not read-first")?;
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(!error.retryable);
    assert_eq!(
        error.details.ok_or("read-first details missing")?["read_first"],
        true
    );
    assert!(!holds_file(local, file).await?);
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyed_delete_answers_only_its_own_ledger_row() -> TestResult {
    let fingerprint = format!(
        "UPDATE idempotency SET fingerprint='{}' WHERE key='own-row'",
        "0".repeat(64)
    );
    for (sql, other_cursor) in [
        (
            "UPDATE idempotency SET cursor=?1 WHERE key='own-row'".to_owned(),
            true,
        ),
        (
            "UPDATE idempotency SET created_at=created_at-1 WHERE key='own-row'".to_owned(),
            false,
        ),
        (
            "UPDATE idempotency SET created_at=created_at+60000 WHERE key='own-row'".to_owned(),
            false,
        ),
        (fingerprint.clone(), false),
        (
            "DELETE FROM idempotency WHERE key='own-row'".to_owned(),
            false,
        ),
    ] {
        Box::pin(delete_against_a_replaced_row(sql, other_cursor, true)).await?;
    }
    Box::pin(delete_against_a_replaced_row(fingerprint, false, false)).await
}

/// Rewrites the ledger row of a keyed attachment delete while its erase
/// waits. With `replay`, the delete is a keyed replay after a failed erase.
async fn delete_against_a_replaced_row(
    sql: String,
    other_cursor: bool,
    replay: bool,
) -> TestResult {
    const FILE: &[u8] = b"file with a replaced ledger row";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(false));
    let controlled = ControlledBlobStore {
        delete_gate: Some(Arc::clone(&gate)),
        delete_once: Some(Arc::clone(&armed)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let failing = Arc::clone(&controlled.failing_deletes);
    let (home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let request = json!({
        "method":"delete_attachment", "params":{"attachment":file.attachment.id},
        "meta":{"idempotency_key":"own-row"}
    });
    if replay {
        failing.store(1, Ordering::Release);
        let error = dispatch(&board, &actor, request.clone())
            .await
            .err()
            .ok_or("the first erase did not fail")?;
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert!(error.retryable);
    }
    let release = ReleaseGate(&gate);
    armed.store(true, Ordering::Release);
    let pending = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    let cursor = if other_cursor {
        let later = dispatch(
            &board,
            &actor,
            json!({"method":"add_comment","params":{"item":item,"body":"A later write"}}),
        )
        .await?;
        Some(later["cursor"].as_str().ok_or("cursor missing")?.to_owned())
    } else {
        None
    };
    rewrite_delete_ledger(&home, sql, cursor).await?;
    drop(release);
    let result = timeout(Duration::from_secs(10), pending).await??;
    assert_read_first_after_erase(result, &local, &board, FILE).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_concurrent_keyed_delete_answers_the_row_that_won() -> TestResult {
    const FILE: &[u8] = b"file for two concurrent deletes";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(false));
    let controlled = ControlledBlobStore {
        marker_gate: Some((Arc::clone(&gate), Arc::clone(&armed))),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let (_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let request = json!({
        "method":"delete_attachment", "params":{"attachment":file.attachment.id},
        "meta":{"idempotency_key":"winning-delete"}
    });
    let release = ReleaseGate(&gate);
    armed.store(true, Ordering::Release);
    let first = tokio::spawn({
        let (board, actor, request) = (Arc::clone(&board), actor.clone(), request.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    // The winner writes its row at a later time than the first request's.
    let entered_at = Timestamp::now();
    timeout(Duration::from_secs(10), async {
        while Timestamp::now() <= entered_at {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    let winner = dispatch(&board, &actor, request).await?;
    assert_eq!(winner["replayed"], false);
    drop(release);
    let replay = timeout(Duration::from_secs(10), first).await???;
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["cursor"], winner["cursor"]);
    assert_eq!(replay["attachment"], winner["attachment"]);
    assert!(!holds_file(&local, FILE).await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyed_parent_deletes_read_the_ledger_after_the_erase() -> TestResult {
    for method in ["delete_comment", "delete_item", "delete_board"] {
        for replay in [false, true] {
            Box::pin(keyed_parent_delete_reads_the_ledger(method, replay)).await?;
        }
    }
    Ok(())
}

/// Rewrites the result in the ledger row of a keyed parent delete between
/// its commit and its erase. With `replay`, another request with the key
/// commits first and this one is a writer replay.
async fn keyed_parent_delete_reads_the_ledger(method: &str, replay: bool) -> TestResult {
    const FILE: &[u8] = b"file whose parent delete reads its result again";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let marker = Arc::new(Gate::default());
    let marker_armed = Arc::new(AtomicBool::new(false));
    let commit = Arc::new(Gate::default());
    let commit_armed = Arc::new(AtomicBool::new(false));
    let controlled = ControlledBlobStore {
        marker_gate: Some((Arc::clone(&marker), Arc::clone(&marker_armed))),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let hook = armed_hook(&commit, &commit_armed);
    let (home, board, actor, item) =
        Box::pin(setup_with(Arc::new(controlled), None, Some(hook))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let params = match method {
        "delete_comment" => json!({"comment":comment}),
        "delete_item" => json!({"item":item}),
        _ => json!({"board":file.attachment.board_id}),
    };
    let request =
        json!({"method":method,"params":params,"meta":{"idempotency_key":"parent-erase"}});
    let release_marker = ReleaseGate(&marker);
    let release_commit = ReleaseGate(&commit);
    marker_armed.store(replay, Ordering::Release);
    commit_armed.store(!replay, Ordering::Release);
    let pending = tokio::spawn({
        let (board, actor, request) = (Arc::clone(&board), actor.clone(), request.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    if replay {
        timeout(Duration::from_secs(10), marker.entered.notified()).await?;
        let winner = dispatch(&board, &actor, request).await?;
        assert_eq!(winner["replayed"], false);
        commit_armed.store(true, Ordering::Release);
    }
    drop(release_marker);
    timeout(Duration::from_secs(10), commit.entered.notified()).await?;
    let (result, field) = if method == "delete_comment" {
        ("json_set(result,'$.comment_count',7)", "comment_count")
    } else {
        ("'7'", "deleted")
    };
    let sql = format!("UPDATE idempotency SET result={result} WHERE key='parent-erase'");
    rewrite_delete_ledger(&home, sql, None).await?;
    drop(release_commit);
    let answer = timeout(Duration::from_secs(10), pending).await???;
    assert_eq!(answer["replayed"], replay, "{method}");
    assert_eq!(answer[field], 7, "{method}");
    assert!(!holds_file(&local, FILE).await?);
    Ok(())
}

/// A keyed attachment delete that misses the ledger, waits while another
/// request with the key commits, and then replays from the writer.
/// `gate` changes how the store reads the ledger afterwards. With
/// `replace`, another fingerprint replaces the row before the second read.
async fn writer_replay_case(
    file: &'static [u8],
    key: &str,
    gate: impl FnOnce(super::retry::GateStore) -> super::retry::GateStore,
    replace: bool,
) -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (home, board, actor, item) = Box::pin(setup(Arc::clone(&blobs))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let upload = erase_case_upload(&board, &actor, item, &comment, file).await?;
    let gate = Arc::new(gate(super::retry::GateStore::around(Arc::clone(
        board.store(),
    ))));
    let raced = Board::new(gate.clone(), meta()).with_attachments(
        blobs,
        BlobLock::default(),
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    let request = json!({
        "method":"delete_attachment", "params":{"attachment":upload.attachment.id},
        "meta":{"idempotency_key":key}
    });
    let pending = tokio::spawn({
        let (actor, request) = (actor.clone(), request.clone());
        async move { dispatch(&raced, &actor, request).await }
    });
    timeout(Duration::from_secs(10), gate.missed.notified()).await?;
    failing.store(1, Ordering::Release);
    let first = dispatch(&board, &actor, request)
        .await
        .err()
        .ok_or("the first erase did not fail")?;
    assert_eq!(first.code, ErrorCode::Unavailable);
    assert!(first.retryable);
    gate.committed.notify_one();
    if replace {
        timeout(Duration::from_secs(10), gate.missed.notified()).await?;
        let sql = format!("UPDATE idempotency SET fingerprint=?1 WHERE key='{key}'");
        rewrite_delete_ledger(&home, sql, Some("0".repeat(64))).await?;
        gate.committed.notify_one();
    }
    let result = timeout(Duration::from_secs(10), pending).await??;
    assert_read_first_after_erase(result, &local, &board, file).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_writer_replay_finishes_the_erase_when_its_ledger_row_is_replaced() -> TestResult {
    let file = b"file with a replaced writer result";
    writer_replay_case(
        file,
        "writer-replacement",
        super::retry::GateStore::pause_second_lookup,
        true,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_ledger_read_answers_read_first_after_the_erase() -> TestResult {
    // Lookup 1 reads the write time of the writer replay's row; lookup 2
    // reads the row again after the erase.
    for lookup in [1, 2] {
        let file = b"file with a failed ledger read";
        writer_replay_case(
            file,
            "failed-ledger-read",
            |gate| gate.fail_lookup(lookup),
            false,
        )
        .await?;
    }
    Ok(())
}

/// Checks that `reply` names attachment `id` with the placeholder metadata.
fn assert_deleted_file_metadata(reply: &Value, id: board_core::AttachmentId) {
    let attachment = &reply["attachment"];
    assert_eq!(attachment["id"], id.to_string());
    assert_eq!(attachment["name"], "deleted-attachment");
    assert_eq!(attachment["content_type"], "application/octet-stream");
    assert_eq!(attachment["sha256"], "0".repeat(64));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_delete_during_the_erase_wait_redacts_the_attachment_answer() -> TestResult {
    const FILE: &[u8] = b"file removed before its parent";
    for (keyed, on_comment) in [(false, false), (false, true), (true, false), (true, true)] {
        let temp = tempfile::tempdir()?;
        let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
        let gate = Arc::new(Gate::default());
        let armed = Arc::new(AtomicBool::new(false));
        let hook = armed_hook(&gate, &armed);
        let (_home, board, actor, item) =
            Box::pin(setup_with(local.clone(), None, Some(hook))).await?;
        let mut upload = upload_request(item, u64::try_from(FILE.len())?);
        upload.name = "report.txt".into();
        upload.content_type = Some("text/plain".into());
        let parent = if on_comment {
            let comment = erase_case_comment(&board, &actor, item).await?;
            upload.comment = Some(comment.parse()?);
            json!({"method":"delete_comment","params":{"comment":comment}})
        } else {
            json!({"method":"delete_item","params":{"item":item}})
        };
        let file = board
            .attachments()
            .ok_or("attachments were not enabled")?
            .upload(upload, &actor, None, &mut Cursor::new(FILE.to_vec()))
            .await?;
        let id = file.attachment.id;
        let mut remove = json!({"method":"delete_attachment","params":{"attachment":id}});
        if keyed {
            remove["meta"] = json!({"idempotency_key":"removed-file"});
        }
        let release = ReleaseGate(&gate);
        armed.store(true, Ordering::Release);
        let pending = tokio::spawn({
            let (board, actor) = (Arc::clone(&board), actor.clone());
            async move { dispatch(&board, &actor, remove).await }
        });
        timeout(Duration::from_secs(10), gate.entered.notified()).await?;
        dispatch(&board, &actor, parent).await?;
        drop(release);
        let reply = timeout(Duration::from_secs(10), pending).await???;
        assert_eq!(reply["replayed"], false);
        assert_deleted_file_metadata(&reply, id);
        assert!(!holds_file(&local, FILE).await?);
    }

    // A keyed replay after a failed erase, with the item deleted while the
    // replay's erase waits.
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let armed = Arc::new(AtomicBool::new(false));
    let controlled = ControlledBlobStore {
        delete_gate: Some(Arc::clone(&gate)),
        delete_once: Some(Arc::clone(&armed)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let failing = Arc::clone(&controlled.failing_deletes);
    let (_home, board, actor, item) = Box::pin(setup(Arc::new(controlled))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let id = file.attachment.id;
    let remove = json!({
        "method":"delete_attachment", "params":{"attachment":id},
        "meta":{"idempotency_key":"removed-file"}
    });
    failing.store(1, Ordering::Release);
    assert!(dispatch(&board, &actor, remove.clone()).await.is_err());
    let release = ReleaseGate(&gate);
    armed.store(true, Ordering::Release);
    let pending = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move { dispatch(&board, &actor, remove).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    let ctx = board_store::WriteCtx {
        actor: actor.clone(),
        now: Timestamp::now(),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    let precondition = board_core::input::Precondition::default();
    board
        .store()
        .delete_item(&ctx, item, false, false, precondition)
        .await?;
    drop(release);
    let reply = timeout(Duration::from_secs(10), pending).await???;
    assert_eq!(reply["replayed"], true);
    assert_deleted_file_metadata(&reply, id);
    assert!(!holds_file(&local, FILE).await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_parent_read_answers_the_committed_delete_without_metadata() -> TestResult {
    const FILE: &[u8] = b"file whose parent read fails";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
    let (_home, board, actor, item) = Box::pin(setup(Arc::clone(&blobs))).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let gate = super::retry::GateStore::around(Arc::clone(board.store())).fail_parent_read();
    let raced = Board::new(Arc::new(gate), meta()).with_attachments(
        blobs,
        BlobLock::default(),
        AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?,
    );
    let id = file.attachment.id;
    let request = json!({"method":"delete_attachment","params":{"attachment":id}});
    let error = dispatch(&raced, &actor, request)
        .await
        .err()
        .ok_or("a failed parent read did not fail the answer")?;
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(!error.retryable);
    assert!(
        error.message.starts_with("the attachment is deleted"),
        "{}",
        error.message
    );
    assert_eq!(error.details, None);
    assert!(!error.message.contains("same.bin"));
    assert!(board.store().get_attachment(id).await.is_err());
    assert!(!holds_file(&local, FILE).await?);
    Ok(())
}

/// A transport's read again of a keyed replay answers only the ledger row
/// that the first answer came from. A row at the same cursor with another
/// write time and result, or a failed read, answers `read_first`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_read_again_checks_the_ledger_row_identity() -> TestResult {
    for fail in [false, true] {
        let temp = tempfile::tempdir()?;
        let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
        let (home, board, actor, item) = Box::pin(setup(local)).await?;
        let comment = erase_case_comment(&board, &actor, item).await?;
        let delete = json!({
            "method":"delete_comment", "params":{"comment":comment},
            "meta":{"idempotency_key":"same-cursor"}
        });
        let first = dispatch(&board, &actor, delete.clone()).await?;
        let request = serde_json::from_value::<Request>(delete)?;
        let row = board
            .store()
            .lookup_idempotency(
                actor.id().ok_or("actor id")?,
                &IdempotencyKey::parse("same-cursor")?,
                "delete_comment",
                &request.fingerprint(),
                Timestamp::now(),
            )
            .await?
            .map(|stored| stored.row());
        if fail {
            board_daemon::test_support::fail_next_ledger_read(&board);
        } else {
            let sql = "UPDATE idempotency SET created_at=created_at+1, \
                result=json_set(result,'$.comment_count',7) WHERE key='same-cursor'";
            rewrite_delete_ledger(&home, sql.to_owned(), None).await?;
        }
        let again = board
            .replay_stored(request, &actor, None, &first, row)
            .await;
        let error = again.err().ok_or("the read again is not read-first")?;
        assert_eq!(error.code, ErrorCode::Unavailable, "fail {fail}");
        assert!(!error.retryable, "fail {fail}");
        let details = error.details.ok_or("read-first details missing")?;
        assert_eq!(details["read_first"], true, "fail {fail}");
    }
    Ok(())
}

/// An unmarked root with an unreadable shard `00`, a blob in a later shard
/// and a stray entry in shard `ff`: upload, collection and a standalone
/// delete refuse with the non-retryable answer and keep the files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stray_entry_after_a_blob_and_an_unreadable_shard_blocks_adoption() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("attachments");
    let local = Arc::new(LocalBlobStore::open(&root).await?);
    let (_board_home, board, actor, item) = Box::pin(setup(local.clone())).await?;
    let service = board.attachments().ok_or("attachments were not enabled")?;
    let mut body = Cursor::new(b"first blob");
    let uploaded = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await?;
    let blob_shard = uploaded.attachment.sha256.to_string()[..2].to_owned();
    assert!(blob_shard.as_str() > "00" && blob_shard.as_str() < "ff");
    fs::remove_file(root.join("store_id"))?;
    fs::create_dir(root.join("sha256/ff"))?;
    fs::write(root.join("sha256/ff/stray"), b"not a blob")?;
    let unreadable = root.join("sha256/00");
    fs::DirBuilder::new().mode(0o000).create(&unreadable)?;

    let mut body = Cursor::new(b"new upload");
    let upload = service
        .upload(upload_request(item, 10), &actor, None, &mut body)
        .await;
    let collection = service.collect_garbage().await;
    let id = uploaded.attachment.id;
    let delete = json!({"method":"delete_attachment","params":{"attachment":id}});
    let delete = dispatch(&board, &actor, delete).await;
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700))?;
    assert_storage_refusal(upload, false, UNADOPTED)?;
    assert_storage_refusal(collection, false, UNADOPTED)?;
    assert_storage_refusal(delete, false, UNADOPTED)?;
    assert!(!root.join("store_id").exists());
    assert_eq!(fs::read(root.join("sha256/ff/stray"))?, b"not a blob");
    assert_eq!(board.store().get_attachment(id).await?.value.id, id);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_hands_if_board_to_store_on_move_after_admit() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let gate = Arc::new(Gate::default());
    let blobs = Arc::new(ControlledBlobStore {
        publish_before_gate: Some((Arc::clone(&gate), Arc::new(AtomicBool::new(true)))),
        ..ControlledBlobStore::plain(local)
    });
    let (_home, board, actor, item, _) = Box::pin(setup_parts(blobs, None, None)).await?;
    let call = |m, p| dispatch(&board, &actor, json!({"method":m,"params":p}));
    let b_id = |v: Value| v["board"]["id"].as_str().map(str::to_owned).ok_or("board");
    let src: board_core::BoardId =
        b_id(call("get_board", json!({"board":"attachments-race"})).await?)?.parse()?;
    let dst = b_id(
        call(
            "create_board",
            json!({"slug":"moved-dst","name":"Moved Dst"}),
        )
        .await?,
    )?;
    let req = UploadRequest {
        if_board: Some(src),
        ..upload_request(item, 4)
    };
    let svc = board.attachments().ok_or("att")?;
    let mut body = Cursor::new(b"data");
    let mv = json!({"item":item,"to_board":"moved-dst"});
    let (res, moved) = tokio::join!(svc.upload(req, &actor, None, &mut body), async {
        timeout(Duration::from_secs(10), gate.entered.notified()).await?;
        call("move_item_board", mv).await?;
        gate.release.notify_one();
        TestResult::Ok(())
    });
    moved?;
    let err = res.err().ok_or("expected board_mismatch")?;
    assert_eq!(err.code, ErrorCode::Conflict);
    let details = err.details.ok_or("details")?;
    assert_eq!(details["reason"], "board_mismatch");
    assert_eq!(details["board"], dst);
    assert_eq!(details["board_name"], "Moved Dst");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upload_text_token_concurrency_limit_split_and_expired() -> TestResult {
    let temp = tempfile::tempdir()?;
    let blobs: Arc<dyn BlobStore> =
        Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (_home, normal, actor, item) = setup(Arc::clone(&blobs)).await?;
    let store = normal.store();
    let gate = Arc::new(super::retry::GateStore::around(Arc::clone(store)));
    let limits = AttachmentLimits::new(1024 * 1024, 4 * 1024 * 1024)?;
    let board =
        Board::new(gate.clone(), meta()).with_attachments(blobs, BlobLock::default(), limits);
    let svc = board.attachments().ok_or("att")?;
    let put = |name: &str, len: usize| UploadRequest {
        name: name.to_owned(),
        content_type: Some("text/plain".to_owned()),
        ..upload_request(item, len as u64)
    };
    let dur = Duration::from_secs(2);

    gate.hold_next_token_lookup(true);
    let look = format!("bat_{}\n", "a".repeat(52));
    let mut b1 = Cursor::new(look.as_bytes());
    let mut b2 = Cursor::new(b"ok\n".as_slice());
    let (r1, r2) = tokio::join!(
        svc.upload(put("a.txt", look.len()), &actor, None, &mut b1),
        async {
            timeout(Duration::from_secs(5), gate.missed.notified()).await?;
            let fast = timeout(dur, svc.upload(put("b.txt", 3), &actor, None, &mut b2)).await;
            gate.committed.notify_one();
            TestResult::Ok(fast)
        }
    );
    r1?;
    r2??.map_err(|e| e.message)?;

    let (b32, pad) = (b"abcdefghijklmnopqrstuvwxyz234567", "a".repeat(50));
    let mut over = String::new();
    for i in 0..1001 {
        let (a, b) = (b32[i / 32] as char, b32[i % 32] as char);
        let _ = std::fmt::Write::write_fmt(&mut over, format_args!("bat_{a}{b}{pad}\n"));
    }
    gate.hold_next_token_lookup(true);
    let mut b_over = Cursor::new(over.as_bytes());
    let err = timeout(
        dur,
        svc.upload(put("over.txt", over.len()), &actor, None, &mut b_over),
    )
    .await?
    .err()
    .ok_or("expected refusal")?;
    assert!(gate.hold_next_token_lookup(false), "called store");
    assert_eq!(err.code, ErrorCode::InvalidRequest);
    assert!(err.message.contains("1000"), "{}", err.message);
    assert_eq!(err.details.ok_or("details")?["line"], 1001);

    let ctx = board_store::WriteCtx {
        actor: ActorRef::LocalAdmin,
        now: Timestamp(1),
        idempotency: None,
        surface: None,
        client_session: None,
    };
    for (name, ttl, ch, want_err) in [
        ("live-tok", None, "f", true),
        ("exp-tok", Some(60), "e", false),
    ] {
        let tok = format!("bat_{}", ch.repeat(52));
        let digest = board_core::TokenDigest::new(
            <sha2::Sha256 as sha2::Digest>::digest(tok.as_bytes()).into(),
        );
        let new_agent = serde_json::from_value(json!({"name":name,"ttl_secs":ttl,"kind":"agent"}))?;
        store.register_agent(&ctx, new_agent, digest).await?;
        let (p1, p2) = tok.as_bytes().split_at(10);
        let mut split = tokio::io::AsyncReadExt::chain(Cursor::new(p1), Cursor::new(p2));
        let res = svc
            .upload(put(name, tok.len()), &actor, None, &mut split)
            .await;
        assert_eq!(res.is_err(), want_err, "{name}");
    }
    Ok(())
}
