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
use board_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::Notify,
    time::{sleep, timeout},
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OWNER_UNKNOWN: &str = "attachment storage owner is unknown; retry later";
const ANOTHER: &str = "attachment storage belongs to another database; see the daemon log";
const UNAVAILABLE: &str = "attachment storage is unavailable";
const UNINSPECTABLE: &str = "attachment storage could not be inspected; retry later";
const UNADOPTED: &str =
    "attachment storage has files but no owner record; see the daemon log and the restore guide";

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
    publish_gate: Option<Arc<Gate>>,
    before_publish: Arc<BeforePublish>,
    copy_gate: Option<Arc<Gate>>,
    space: Option<Arc<SpaceScript>>,
    /// Stops each delete before it runs.
    delete_gate: Option<Arc<Gate>>,
    /// With `delete_gate`: stop only the next delete after this is set.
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
            publish_gate: None,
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
        self.inner.stage(body, max_bytes).await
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
                MarkerRead::HiddenOnce => std::mem::replace(&mut *mode, MarkerRead::Real),
                MarkerRead::AbsentThenIo => std::mem::replace(&mut *mode, MarkerRead::Fail),
                mode => mode,
            }
        };
        match mode {
            MarkerRead::Real => self.inner.confirm_marker(expected).await,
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
        let mode = *self
            .marker_read
            .lock()
            .map_err(|_| BlobError::Internal("marker read lock failed".to_owned()))?;
        match mode {
            MarkerRead::Real | MarkerRead::HiddenOnce => self.inner.read_store_id().await,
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
        let blob = self.inner.publish(staged).await?;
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

/// [`setup`], with a hook that each upload awaits after its admission, and
/// one that each delete awaits after its store write commits.
async fn setup_with(
    blobs: Arc<dyn BlobStore>,
    admitted: Option<board_daemon::attachments::UploadHook>,
    deleted: Option<board_daemon::attachments::UploadHook>,
) -> TestResult<(TempDir, Arc<Board>, ActorRef, ItemId)> {
    let (temp, board, actor, item, _) = Box::pin(setup_parts(blobs, admitted, deleted)).await?;
    Ok((temp, board, actor, item))
}

/// [`setup_with`], and the SQLite store, for its test-support switches.
async fn setup_parts(
    blobs: Arc<dyn BlobStore>,
    admitted: Option<board_daemon::attachments::UploadHook>,
    deleted: Option<board_daemon::attachments::UploadHook>,
) -> TestResult<(TempDir, Arc<Board>, ActorRef, ItemId, Arc<SqliteStore>)> {
    let temp = tempfile::tempdir()?;
    let database = temp.path().join("board.db");
    let store = Arc::new(tokio::task::spawn_blocking(move || SqliteStore::open(&database)).await??);
    let store_trait: Arc<dyn Store> = Arc::clone(&store) as Arc<dyn Store>;
    let mut board = Board::new(store_trait, meta()).with_attachments(
        blobs,
        BlobLock::default(),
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
    }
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
    // The delete commits, and its erase waits for the backup's shared lock:
    // the backup still copies the snapshot's file.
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
    // The delete erased the file after the backup; the collector has none.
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
    let (_board_home, board, _, _) = Box::pin(setup(local.clone())).await?;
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
    fs::remove_file(&marker)?;
    let attachment = store.get_attachment(attachment).await?.value;
    assert_deletes_refused(
        &board,
        &actor,
        item,
        &comment,
        &attachment,
        false,
        UNADOPTED,
    )
    .await?;
    assert!(!marker.exists());
    assert!(holds_file(&local, b"retained blob").await?);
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
        assert_storage_refusal(service.check_blob_root_owner().await, retryable, message)?;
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
    assert_storage_refusal(service.check_blob_root_owner().await, false, ANOTHER)?;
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
            },
            comment.parse()?,
        )
        .await?;
    gate.release.notify_one();
    let result = timeout(Duration::from_secs(10), upload).await??;
    assert!(result.is_err(), "the attachment commit failed: {result:?}");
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

/// Security boundary: an item or board delete answers for
/// the pending erasure of a file that an earlier `attach rm` of its comment
/// or item could not erase. The delete answers a retryable `unavailable`
/// while that file stays, and a keyed retry erases it and succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_delete_answers_for_an_earlier_failed_attachment_erase() -> TestResult {
    const FILE: &[u8] = b"ghp_119ParentOfFailedErase0123456789";
    for (parent, on_comment) in [("item", true), ("board", true), ("board", false)] {
        let case = format!("{parent} delete, file on a comment: {on_comment}");
        let temp = tempfile::tempdir()?;
        let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
        let controlled = ControlledBlobStore::plain(Arc::clone(&local));
        let failing_keys = Arc::clone(&controlled.failing_keys);
        let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
        let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
        let mut request = upload_request(item, u64::try_from(FILE.len())?);
        if on_comment {
            request.comment = Some(erase_case_comment(&board, &actor, item).await?.parse()?);
        }
        let service = Arc::clone(board.attachments().ok_or("attachments were not enabled")?);
        let file = service
            .upload(request, &actor, None, &mut Cursor::new(FILE.to_vec()))
            .await?;
        failing_keys
            .lock()
            .map_err(|_| "failing keys poisoned")?
            .push(format!("sha256/{}", file.attachment.sha256));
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
        let removed = dispatch(
            &board,
            &actor,
            json!({"method":"delete_attachment","params":{"attachment":file.attachment.id}}),
        )
        .await;
        assert!(retryable(&removed), "{case}: {removed:?}");

        let delete = if parent == "item" {
            json!({"method":"delete_item","params":{"item":item},"meta":{"idempotency_key":"parent"}})
        } else {
            json!({"method":"delete_board","params":{"board":"attachments-race"},"meta":{"idempotency_key":"parent"}})
        };
        let answer = dispatch(&board, &actor, delete.clone()).await;
        assert!(retryable(&answer), "{case}: the file stays: {answer:?}");
        assert!(holds_file(&local, FILE).await?, "{case}");
        assert_eq!(
            board.store().pending_blob_erasures().await?.len(),
            1,
            "{case}"
        );

        failing_keys
            .lock()
            .map_err(|_| "failing keys poisoned")?
            .clear();
        let retried = dispatch(&board, &actor, delete).await?;
        assert_eq!(retried["replayed"], true, "{case}: {retried}");
        assert!(
            !holds_file(&local, FILE).await?,
            "{case}: the retry erased the file"
        );
        assert_eq!(
            board.store().pending_blob_erasures().await?,
            Vec::<String>::new(),
            "{case}"
        );
    }
    Ok(())
}

/// Data deletion: every unlink of a freed file comes after a durable sync
/// that covers its erasure record. While the WAL sync fails, the delete
/// does not answer success, no sweep unlinks the file, and the record
/// stays; once the sync succeeds, the next sweep erases the file and its
/// record.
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

/// Data deletion: a delete whose file erase cannot be made durable answers
/// `unavailable`. For an unkeyed item delete that answer is not retryable;
/// a keyed item delete stays retryable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unkeyed_item_delete_whose_erase_is_not_durable_is_not_retryable() -> TestResult {
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::clone(&local) as Arc<dyn BlobStore>;
    let (_board_home, board, actor, item, sqlite) =
        Box::pin(setup_parts(blobs, None, None)).await?;
    let created = dispatch(
        &board,
        &actor,
        json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":"Keyed target"}}),
    )
    .await?;
    let keyed_item = serde_json::from_value::<ItemId>(created["item"]["id"].clone())?;
    for (target, bytes) in [
        (item, b"the unkeyed item's file".as_slice()),
        (keyed_item, b"the keyed item's file".as_slice()),
    ] {
        let comment = erase_case_comment(&board, &actor, target).await?;
        erase_case_upload(&board, &actor, target, &comment, bytes).await?;
    }

    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    let unkeyed = dispatch(
        &board,
        &actor,
        json!({"method":"delete_item","params":{"item":item}}),
    )
    .await;
    assert!(
        matches!(
            &unkeyed,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: false,
                ..
            })
        ),
        "an unkeyed item delete answers a non-retryable unavailable: {unkeyed:?}"
    );
    let keyed = dispatch(
        &board,
        &actor,
        json!({
            "method":"delete_item",
            "params":{"item":keyed_item},
            "meta":{"idempotency_key":"durable-item-1"}
        }),
    )
    .await;
    assert!(
        matches!(
            &keyed,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable: true,
                ..
            })
        ),
        "a keyed item delete answers a retryable unavailable: {keyed:?}"
    );
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, false);
    Ok(())
}

/// Data deletion: an unlink follows a durable sync that covers the
/// reference check it relies on.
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

    // Arrange: a pending record and a new use of the same key.
    let first_comment = erase_case_comment(&board, &actor, item).await?;
    let first = erase_case_upload(&board, &actor, item, &first_comment, FILE).await?;
    failing.store(1, Ordering::Release);
    let failed = dispatch(&board, &actor, delete(first.attachment.id, "reuse-1")).await;
    assert!(failed.is_err(), "the first erase fails: {failed:?}");
    let key = board.store().pending_blob_erasures().await?;
    assert_eq!(key.len(), 1, "one pending record");
    let second_comment = erase_case_comment(&board, &actor, item).await?;
    let second = erase_case_upload(&board, &actor, item, &second_comment, FILE).await?;

    // Assert: no unlink until a sync covers the check.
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

/// Data deletion: the collector never unlinks a file that has an erasure
/// record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collector_pass_keeps_a_recorded_file_when_its_sweep_fails() -> TestResult {
    const FILE: &[u8] = b"a recorded file that the collector also sees";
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

    service.set_collection_grace_for_testing(Duration::ZERO);
    board_store_sqlite::test_support::fail_wal_sync(&sqlite, true);
    let pass = service.collect_garbage().await;
    assert!(
        holds_file(&local, FILE).await?,
        "a pass whose sweep fails keeps the recorded file: {pass:?}"
    );

    board_store_sqlite::test_support::fail_wal_sync(&sqlite, false);
    service.collect_garbage().await?;
    assert!(
        !holds_file(&local, FILE).await?,
        "the next pass erases the file"
    );
    Ok(())
}

/// A hook that holds the next call at `gate` once `armed` is set.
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

/// Security boundary: a standalone attachment delete
/// erases the file whose last use it removes before it answers, with the
/// comment-delete rules, and keeps a file that another attachment uses. A
/// failed erase answers a retryable `unavailable` and keeps the record; a
/// keyed retry erases the file. A delete whose erase did not run leaves a
/// durable record that the next daemon completes, and the later comment
/// delete answers success with no record left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_standalone_attachment_delete_erases_its_exclusive_file() -> TestResult {
    const SECRET: &[u8] = b"ghp_119StandaloneSecret0123456789";
    const SHARED: &[u8] = b"a file that two comments share";
    const ON_ITEM: &[u8] = b"ghp_119ItemAttachment0123456789";
    const LATER: &[u8] = b"ghp_119InterruptedAttach012345678";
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

    // The erase fails: a retryable failure, and the record stays.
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

    // A file that another attachment uses stays, with no record.
    dispatch(&board, &actor, delete(shared.attachment.id, "attach-rm-2")).await?;
    assert!(holds_file(&local, SHARED).await?, "the shared file stays");
    assert_eq!(
        board.store().pending_blob_erasures().await?,
        Vec::<String>::new()
    );

    // An attachment on the item itself (no comment) goes before the answer.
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

    // An interrupted delete: the store commits, no erase runs. The next
    // daemon completes the erase from the durable record.
    let later = erase_case_upload(&board, &actor, item, &comment, LATER).await?;
    board
        .store()
        .delete_attachment(
            &board_store::WriteCtx {
                actor: actor.clone(),
                now: Timestamp::now(),
                idempotency: None,
                surface: None,
            },
            later.attachment.id,
            None,
        )
        .await?;
    assert!(
        holds_file(&local, LATER).await?,
        "the store does no file I/O"
    );
    // The next daemon starts its collector as `boardd` does; the
    // first periodic pass is ten minutes away, so only the start pass can
    // erase the file here.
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

    // The later comment delete answers success, and no record stays.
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

/// Security boundary: a client that drops a delete
/// request after the writer commits and before the erase starts does not
/// skip the erase: the write and the erase run in one detached task. The
/// hook holds each comment, item, board and attachment delete right after
/// its commit while the test drops the request future.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delete_dropped_after_its_commit_still_erases_the_file() -> TestResult {
    const COMMENT_FILE: &[u8] = b"ghp_119DroppedComment0123456789";
    const ITEM_FILE: &[u8] = b"ghp_119DroppedItem0123456789";
    const BOARD_FILE: &[u8] = b"ghp_119DroppedBoard0123456789";
    const ATTACHMENT_FILE: &[u8] = b"ghp_119DroppedAttachment0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blobs: Arc<dyn BlobStore> = Arc::new(ControlledBlobStore::plain(Arc::clone(&local)));
    let (gate, armed) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
    let (_board_home, board, actor, item) =
        Box::pin(setup_with(blobs, None, Some(armed_hook(&gate, &armed)))).await?;

    // One target per delete kind, each with a file that only it uses.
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
        // The writer committed; the request future goes away before the
        // erase starts.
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

/// An attachment delete answers only for the file
/// that it removed itself. The erase of one attachment's file keeps
/// failing; the delete of another attachment of the same comment, and its
/// keyed replay, still answer success, and that file is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attachment_delete_never_answers_for_a_siblings_failed_erase() -> TestResult {
    const FAILING: &[u8] = b"ghp_119SiblingKeepsFailing0123456789";
    const OWN: &[u8] = b"ghp_119SiblingOwnFile0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let controlled = ControlledBlobStore::plain(Arc::clone(&local));
    let failing_keys = Arc::clone(&controlled.failing_keys);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let failing = erase_case_upload(&board, &actor, item, &comment, FAILING).await?;
    let own = erase_case_upload(&board, &actor, item, &comment, OWN).await?;
    failing_keys
        .lock()
        .map_err(|_| "failing keys poisoned")?
        .push(format!("sha256/{}", failing.attachment.sha256));

    let first = dispatch(
        &board,
        &actor,
        json!({"method":"delete_attachment","params":{"attachment":failing.attachment.id}}),
    )
    .await;
    assert!(
        matches!(
            &first,
            Err(ApiError {
                code: ErrorCode::Unavailable,
                ..
            })
        ),
        "the failing file's own delete fails: {first:?}"
    );
    let second = json!({
        "method":"delete_attachment",
        "params":{"attachment":own.attachment.id},
        "meta":{"idempotency_key":"sibling"}
    });
    let answer = dispatch(&board, &actor, second.clone()).await;
    assert!(
        answer.is_ok(),
        "the sibling's failure is not this delete's: {answer:?}"
    );
    assert!(
        !holds_file(&local, OWN).await?,
        "this delete's file is gone"
    );
    let replayed = dispatch(&board, &actor, second).await?;
    assert_eq!(replayed["replayed"], true, "{replayed}");
    assert!(holds_file(&local, FAILING).await?, "the failing file stays");
    assert_eq!(board.store().pending_blob_erasures().await?.len(), 1);
    Ok(())
}

/// Security boundary: an attachment delete and its
/// keyed replay wait for the erase after the commit. An item delete that
/// commits during that wait redacts the delete's keyed result, so neither
/// answer may carry the attachment's name or SHA-256. The delete hook holds
/// the first delete after its commit; the one-shot blob gate holds the
/// replay inside its erase.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_parent_delete_during_the_erase_wait_redacts_the_attachment_answer() -> TestResult {
    const FIRST: &[u8] = b"ghp_119RedactDuringFirstDelete0123";
    const REPLAY: &[u8] = b"ghp_119RedactDuringKeyedReplay0123";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let blob_gate = Arc::new(Gate::default());
    let blob_armed = Arc::new(AtomicBool::new(false));
    let controlled = ControlledBlobStore {
        delete_gate: Some(Arc::clone(&blob_gate)),
        delete_once: Some(Arc::clone(&blob_armed)),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let failing = Arc::clone(&controlled.failing_deletes);
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (hook_gate, hook_armed) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
    let (_board_home, board, actor, _item) = Box::pin(setup_with(
        blobs,
        None,
        Some(armed_hook(&hook_gate, &hook_armed)),
    ))
    .await?;
    let new_item = |title: &'static str| {
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move {
            let created = dispatch(
                &board,
                &actor,
                json!({"method":"create_item","params":{"board":"attachments-race","kind":"task","title":title}}),
            )
            .await?;
            TestResult::Ok(serde_json::from_value::<ItemId>(
                created["item"]["id"].clone(),
            )?)
        }
    };
    let delete_item = |item: ItemId| {
        let (board, actor) = (Arc::clone(&board), actor.clone());
        tokio::spawn(async move {
            dispatch(
                &board,
                &actor,
                json!({"method":"delete_item","params":{"item":item}}),
            )
            .await
        })
    };
    let shows_removed_metadata =
        |answer: &Value, file: &board_daemon::attachments::AttachmentUploaded| {
            let text = answer.to_string();
            text.contains(file.attachment.name.as_str())
                || text.contains(&file.attachment.sha256.to_string())
        };

    // The first delete: the item delete commits while the attachment
    // delete waits after its own commit, before its erase.
    let first_item = new_item("First").await?;
    let comment = erase_case_comment(&board, &actor, first_item).await?;
    let first = erase_case_upload(&board, &actor, first_item, &comment, FIRST).await?;
    let request = json!({
        "method":"delete_attachment",
        "params":{"attachment":first.attachment.id},
        "meta":{"idempotency_key":"redact-first"}
    });
    hook_armed.store(true, Ordering::Release);
    let pending = tokio::spawn({
        let (board, actor, request) = (Arc::clone(&board), actor.clone(), request.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    timeout(Duration::from_secs(10), hook_gate.entered.notified()).await?;
    timeout(Duration::from_secs(10), delete_item(first_item)).await???;
    hook_gate.release.notify_one();
    let answer = timeout(Duration::from_secs(10), pending).await???;
    assert!(
        !shows_removed_metadata(&answer, &first),
        "first delete: {answer}"
    );
    let replayed = dispatch(&board, &actor, request).await?;
    assert_eq!(replayed["replayed"], true, "{replayed}");
    assert!(
        !shows_removed_metadata(&replayed, &first),
        "keyed replay: {replayed}"
    );

    // The keyed replay: its erase runs again (the first erase failed), and
    // the item delete commits while the blob gate holds that erase.
    let replay_item = new_item("Replay").await?;
    let comment = erase_case_comment(&board, &actor, replay_item).await?;
    let file = erase_case_upload(&board, &actor, replay_item, &comment, REPLAY).await?;
    let request = json!({
        "method":"delete_attachment",
        "params":{"attachment":file.attachment.id},
        "meta":{"idempotency_key":"redact-replay"}
    });
    failing.store(1, Ordering::Release);
    let failed = dispatch(&board, &actor, request.clone()).await;
    assert!(failed.is_err(), "the first erase fails: {failed:?}");
    blob_armed.store(true, Ordering::Release);
    let pending = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    timeout(Duration::from_secs(10), blob_gate.entered.notified()).await?;
    let parent = delete_item(replay_item);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while dispatch(
        &board,
        &actor,
        json!({"method":"get_item","params":{"item":replay_item}}),
    )
    .await
    .is_ok()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the item delete did not commit"
        );
        sleep(Duration::from_millis(20)).await;
    }
    blob_gate.release.notify_one();
    let replayed = timeout(Duration::from_secs(10), pending).await???;
    assert_eq!(replayed["replayed"], true, "{replayed}");
    assert!(
        !shows_removed_metadata(&replayed, &file),
        "keyed replay: {replayed}"
    );
    timeout(Duration::from_secs(10), parent).await???;
    assert!(!holds_file(&local, REPLAY).await?);
    Ok(())
}

/// Idempotency: a keyed delete
/// replay reads its stored result again after the erase only while the
/// ledger row is still the original one. The blob gate holds the replay
/// inside its erase (after its first lookup) while the test replaces the
/// row under the same key, as a new request that reused the key after the
/// row expired would: with another cursor, with the same cursor and a
/// later `created_at`, and with the same cursor and another fingerprint.
/// A row whose `created_at` is later than the replay's own `now` (a clock
/// that went back) fails safe too. Each replay fails closed with no stored
/// result: a retryable `unavailable`, or for the other fingerprint the
/// read-first answer (`retryable: false`, `details.read_first`), never a
/// key-reuse conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyed_replay_answers_only_its_own_ledger_row() -> TestResult {
    let later = board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS + 1;
    let cases = [
        (
            "another cursor",
            "UPDATE idempotency SET cursor=?1 WHERE key='replay-own-row'".to_owned(),
            true,
            false,
        ),
        (
            "the same cursor, written later",
            format!(
                "UPDATE idempotency SET created_at=created_at+{later} WHERE key='replay-own-row'"
            ),
            false,
            false,
        ),
        (
            // A replacement written in the replay's own millisecond, or
            // earlier: no later than the replay's now.
            "the same cursor, another created_at no later than the replay's now",
            "UPDATE idempotency SET created_at=created_at-1 WHERE key='replay-own-row'".to_owned(),
            false,
            false,
        ),
        (
            // Control: a clock that went back.
            "the same cursor, a created_at after the replay's now (clock skew)",
            "UPDATE idempotency SET created_at=created_at+60000 WHERE key='replay-own-row'"
                .to_owned(),
            false,
            false,
        ),
        (
            "the same cursor, another fingerprint",
            format!(
                "UPDATE idempotency SET fingerprint='{}' WHERE key='replay-own-row'",
                "0".repeat(64)
            ),
            false,
            true,
        ),
    ];
    let mut wrong = Vec::new();
    for (case, sql, other_cursor, read_first) in cases {
        let answer = Box::pin(replay_against_a_replaced_row(sql, other_cursor)).await?;
        let failed_closed = match &answer {
            Err(ApiError {
                code: ErrorCode::Unavailable,
                retryable,
                details,
                ..
            }) => {
                let marked = details
                    .as_ref()
                    .is_some_and(|details| details["read_first"] == true);
                *retryable != read_first && marked == read_first
            }
            _ => false,
        };
        if !failed_closed {
            wrong.push(format!("{case}: {answer:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "the replay answers only its own row: {wrong:#?}"
    );
    Ok(())
}

/// Idempotency: two keyed deletes with the same
/// key run at once. The first misses the ledger and stops before its write
/// (the gate on the marker check); the second commits the key
/// and answers. The first then replays that row in the writer: the row is
/// the original one, written after the first request's `now`, and the
/// first answers it (`replayed: true`), not a stored result that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_concurrent_keyed_delete_answers_the_row_that_won() -> TestResult {
    const FILE: &[u8] = b"ghp_119ConcurrentKeyedDelete0123456789";
    let temp = tempfile::tempdir()?;
    let local = Arc::new(LocalBlobStore::open(temp.path().join("attachments")).await?);
    let (gate, armed) = (Arc::new(Gate::default()), Arc::new(AtomicBool::new(false)));
    let controlled = ControlledBlobStore {
        marker_gate: Some((Arc::clone(&gate), Arc::clone(&armed))),
        ..ControlledBlobStore::plain(Arc::clone(&local))
    };
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (_board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let request = json!({
        "method":"delete_attachment",
        "params":{"attachment":file.attachment.id},
        "meta":{"idempotency_key":"concurrent-delete"}
    });

    armed.store(true, Ordering::Release);
    let first = tokio::spawn({
        let (board, actor, request) = (Arc::clone(&board), actor.clone(), request.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    // The second request's `now` is later than the first's.
    let stopped = Timestamp::now();
    while Timestamp::now() <= stopped {
        sleep(Duration::from_millis(1)).await;
    }
    let second = dispatch(&board, &actor, request).await?;
    assert_eq!(second["replayed"], false, "{second}");
    gate.release.notify_one();
    let first = timeout(Duration::from_secs(10), first).await??;
    let first = first.map_err(|error| format!("the first request: {error:?}"))?;
    assert_eq!(first["replayed"], true, "{first}");
    assert_eq!(first["cursor"], second["cursor"]);
    assert!(!holds_file(&local, FILE).await?, "the file is erased");
    Ok(())
}

/// Runs a keyed attachment delete whose erase fails, then its replay, and
/// runs `sql` on the ledger while the replay waits in its erase. With
/// `other_cursor`, `?1` is the cursor of a later write. Returns the
/// replay's answer.
async fn replay_against_a_replaced_row(
    sql: String,
    other_cursor: bool,
) -> TestResult<Result<Value, ApiError>> {
    const FILE: &[u8] = b"ghp_119ReplayOwnLedgerRow0123456789";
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
    let blobs: Arc<dyn BlobStore> = Arc::new(controlled);
    let (board_home, board, actor, item) = Box::pin(setup(blobs)).await?;
    let comment = erase_case_comment(&board, &actor, item).await?;
    let file = erase_case_upload(&board, &actor, item, &comment, FILE).await?;
    let request = json!({
        "method":"delete_attachment",
        "params":{"attachment":file.attachment.id},
        "meta":{"idempotency_key":"replay-own-row"}
    });
    failing.store(1, Ordering::Release);
    let failed = dispatch(&board, &actor, request.clone()).await;
    assert!(failed.is_err(), "the first erase fails: {failed:?}");

    armed.store(true, Ordering::Release);
    let pending = tokio::spawn({
        let (board, actor) = (Arc::clone(&board), actor.clone());
        async move { dispatch(&board, &actor, request).await }
    });
    timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    let later = dispatch(
        &board,
        &actor,
        json!({"method":"add_comment","params":{"item":item,"body":"a later write"}}),
    )
    .await?;
    let cursor = later["cursor"].as_str().ok_or("cursor missing")?.to_owned();
    let database = board_home.path().join("board.db");
    let changed = tokio::task::spawn_blocking(move || {
        let connection = board_store_sqlite::test_support::Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(10))?;
        if other_cursor {
            connection.execute(&sql, [cursor])
        } else {
            connection.execute(&sql, [])
        }
    })
    .await??;
    assert_eq!(changed, 1);
    gate.release.notify_one();
    Ok(timeout(Duration::from_secs(10), pending).await??)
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
    let again = board.replay_stored(request, &actor, None, &first).await?;
    assert!(again["replayed"] == true, "the read again is not a replay");
    assert!(
        holds_file(&local, SECRET).await?,
        "the read again ran the erasure pass"
    );
    assert_eq!(board.store().pending_blob_erasures().await?.len(), 1);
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
            },
            item,
            board_core::CommentBody::parse("other")?,
            board_core::CommentKind::Comment,
            None,
            board_core::input::Precondition::default(),
        )
        .await?;

    let request = serde_json::from_value::<Request>(keyed("first"))?;
    let again = board.replay_stored(request, &actor, None, &first).await;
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
