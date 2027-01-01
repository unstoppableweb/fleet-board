//! Attachment admission, blob publication, collection and snapshot backup.

use std::{
    collections::{HashMap, HashSet},
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant, SystemTime},
};

use crate::map_store_error;
use board_blob::{
    BlobError, BlobKey, BlobLock, BlobObject, BlobStore, ExclusiveGuard, Marker, PinnedBlobRoot,
    sniff,
};
use board_core::{
    AgentId, AgentLookup, AgentState, Attachment, AttachmentName, BlobDigest, CommentId,
    ConflictReason, ContentType, Cursor, IdempotencyKey, ItemId, ItemRef, Sha256Hex, StoreId,
    Timestamp, TokenDigest,
};
use board_protocol::{ApiError, ErrorCode, rpc::BackupResult};
use board_store::{
    BlobErasure, Idempotency, NewAttachment, Store, StoredResult, WriteCtx, commit_note::CommitNote,
};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use tokio::{
    io::AsyncRead,
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

const MAX_PARALLEL_UPLOADS: usize = 4;
const MAX_PARALLEL_UPLOADS_PER_AGENT: usize = 2;
const MAX_TEXT_TOKEN_CANDIDATES: usize = 1_000;
const TEXT_TOKEN_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
const UPLOAD_ADMISSION_WAIT: Duration = Duration::from_secs(10);
/// An upload whose body makes no progress for this long gives up its staging
/// slot: four stalled uploads must not block uploads on every board.
const UPLOAD_IDLE: Duration = Duration::from_secs(30);
/// The longest one upload may stage for, however slowly its body arrives.
const UPLOAD_DEADLINE: Duration = Duration::from_mins(15);
const UPLOAD_RATE_WINDOW: Duration = Duration::from_secs(60);
const MIN_UPLOAD_BYTES_PER_SECOND: u64 = 64 * 1024;
const COLLECT_PAGE_SIZE: u32 = 500;
const COLLECT_PAGE_SIZE_USIZE: usize = 500;
const COLLECTION_GRACE: Duration = Duration::from_mins(10);
const COLLECTION_WAKE_AFTER_BYTES: u64 = 1 << 30;
/// The free-space reserve's floor and cap: 5 % of the volume, at least
/// 1 GiB and at most 10 GiB (ARCHITECTURE §3, "Attachments").
const FREE_SPACE_RESERVE_MIN_BYTES: u64 = 1 << 30;
const FREE_SPACE_RESERVE_MAX_BYTES: u64 = 10 << 30;
/// Free-space samples an upload takes before giving up while reservations
/// keep being released under it.
const RESERVE_SAMPLE_ATTEMPTS: usize = 8;

/// File and per-board limits advertised by this daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachmentLimits {
    /// Maximum bytes in one uploaded file.
    pub max_bytes: u64,
    /// Maximum sum of attachment row sizes on one board.
    pub quota_bytes: u64,
    /// Maximum sum of attachment row sizes across every board.
    pub total_quota_bytes: u64,
}

impl AttachmentLimits {
    /// Builds limits with the default daemon-wide quota.
    pub fn new(max_bytes: u64, quota_bytes: u64) -> Result<Self, String> {
        Self::with_total_bytes(
            max_bytes,
            quota_bytes,
            board_core::limits::ATTACHMENT_TOTAL_BYTES_DEFAULT,
        )
    }

    /// Builds limits with an explicit daemon-wide quota.
    pub fn with_total_bytes(
        max_bytes: u64,
        quota_bytes: u64,
        total_quota_bytes: u64,
    ) -> Result<Self, String> {
        if !(board_core::limits::ATTACHMENT_MAX_BYTES_MIN
            ..=board_core::limits::ATTACHMENT_MAX_BYTES_MAX)
            .contains(&max_bytes)
        {
            return Err(format!(
                "attachment max bytes must be between {} and {}",
                board_core::limits::ATTACHMENT_MAX_BYTES_MIN,
                board_core::limits::ATTACHMENT_MAX_BYTES_MAX
            ));
        }
        if quota_bytes < max_bytes {
            return Err("attachment quota bytes must be at least the max bytes".to_owned());
        }
        if total_quota_bytes < quota_bytes {
            return Err("attachment total bytes must be at least the board quota".to_owned());
        }
        Ok(Self {
            max_bytes,
            quota_bytes,
            total_quota_bytes,
        })
    }
}

/// Parsed metadata for an HTTP attachment upload.
#[derive(Debug, Clone)]
pub struct UploadRequest {
    /// Task or project reference supplied by the HTTP header.
    pub item: ItemRef,
    /// Optional comment attachment target.
    pub comment: Option<CommentId>,
    /// Raw name with optional folders. The upload and its fingerprint use
    /// the same sanitised name.
    pub name: String,
    /// Optional declared MIME type from the request header.
    pub content_type: Option<String>,
    /// Optional HTTP body length.
    pub content_length: Option<u64>,
    /// Optional idempotency key.
    pub idempotency_key: Option<IdempotencyKey>,
    /// Optional owner guard; an inner `None` requires an unowned item.
    pub if_owner: Option<Option<AgentLookup>>,
    /// Optional expected board id (`X-Board-If-Board`).
    pub if_board: Option<board_core::BoardId>,
}

impl UploadRequest {
    pub fn validate_name(&self) -> Result<(), ApiError> {
        if board_core::secret::holds_attachment_token(&self.name) {
            return Err(crate::board::token_refused(
                "attachment.add",
                "attachment.name",
            ));
        }
        Ok(())
    }
}

/// Successful attachment upload metadata and event cursor.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachmentUploaded {
    /// Stored attachment metadata.
    pub attachment: Attachment,
    /// Cursor at the committed write or replay.
    pub cursor: Cursor,
    /// Whether the idempotency ledger returned an earlier result.
    pub replayed: bool,
}

/// Counts from one garbage collection pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CollectionStats {
    /// Number of blob keys examined.
    pub scanned: u64,
    /// Number of unreferenced blobs removed.
    pub deleted: u64,
}

/// The daemon's attachment service. Concrete blob backends stay in `boardd`.
#[derive(Debug)]
pub struct AttachmentService {
    store: Arc<dyn Store>,
    blobs: Arc<dyn BlobStore>,
    lock: BlobLock,
    limits: AttachmentLimits,
    uploads: Arc<Semaphore>,
    agent_uploads: Arc<Mutex<HashMap<AgentId, Weak<Semaphore>>>>,
    quota_admission: Arc<Semaphore>,
    deleted_since_pass: AtomicU64,
    collection_wake: Arc<Notify>,
    collector_pending: Mutex<HashMap<String, Instant>>,
    collector_running: AtomicBool,
    collection_grace_millis: AtomicU64,
    /// Bytes reserved by uploads that are staging or not yet published, so
    /// concurrent uploads can't all spend the same free space.
    staging_reserved: Arc<Mutex<Reservations>>,
    /// Count and admission state of spawned request-triggered erases.
    active_erases: Arc<tokio::sync::watch::Sender<EraseState>>,
    /// A test's hold on an upload after its admission and before it takes
    /// the publication lock; `None` in production.
    admitted_hook: Option<HookSlot>,
    #[cfg(feature = "test-support")]
    cleanup_hook: Mutex<Option<HookSlot>>,
}

/// Holds an [`UploadHook`]. Debug output shows only the hook name.
#[derive(Clone)]
pub(crate) struct HookSlot(pub(crate) UploadHook);

impl std::fmt::Debug for HookSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("UploadHook")
    }
}

/// A test hook that an upload awaits at one point (see
/// `Board::with_upload_admitted_hook`).
pub type UploadHook =
    Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync + 'static>;

/// What one pass over the pending blob erasures did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EraseReport {
    /// Files deleted now.
    pub erased: u64,
    /// Files that the blob store could not delete: their records stay.
    pub failed: u64,
}

pub(crate) enum ErasePassError {
    Owner(ApiError),
    OwnerAfterRecords(ApiError),
    Records(ApiError),
    Other(ApiError),
}

impl AttachmentService {
    /// Creates an attachment service over backend-neutral traits.
    pub fn new(
        store: Arc<dyn Store>,
        blobs: Arc<dyn BlobStore>,
        lock: BlobLock,
        limits: AttachmentLimits,
    ) -> Self {
        Self {
            store,
            blobs,
            lock,
            limits,
            uploads: Arc::new(Semaphore::new(MAX_PARALLEL_UPLOADS)),
            agent_uploads: Arc::new(Mutex::new(HashMap::new())),
            quota_admission: Arc::new(Semaphore::new(1)),
            deleted_since_pass: AtomicU64::new(0),
            collection_wake: Arc::new(Notify::new()),
            collector_pending: Mutex::new(HashMap::new()),
            collector_running: AtomicBool::new(false),
            collection_grace_millis: AtomicU64::new(
                u64::try_from(COLLECTION_GRACE.as_millis()).unwrap_or(u64::MAX),
            ),
            staging_reserved: Arc::new(Mutex::new(Reservations::default())),
            active_erases: Arc::new(tokio::sync::watch::channel(EraseState::default()).0),
            admitted_hook: None,
            #[cfg(feature = "test-support")]
            cleanup_hook: Mutex::default(),
        }
    }

    pub(crate) fn set_admitted_hook(&mut self, hook: UploadHook) {
        self.admitted_hook = Some(HookSlot(hook));
    }

    /// Pauses failed-upload cleanup after it releases the publication lock.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn set_cleanup_hook_for_testing(&self, hook: UploadHook) {
        if let Ok(mut slot) = self.cleanup_hook.lock() {
            *slot = Some(HookSlot(hook));
        }
    }

    /// Returns the active limits for the handshake manifest.
    pub fn limits(&self) -> AttachmentLimits {
        self.limits
    }

    /// Waits until deleted bytes or low free space requests an early collection pass.
    pub async fn wait_for_collection(&self) {
        self.collection_wake.notified().await;
    }

    /// Tracks one spawned request-triggered erase until its guard drops.
    /// Returns `None` once shutdown drain has closed erase admission.
    pub(crate) fn track_erase(&self) -> Option<EraseGuard> {
        let mut admitted = false;
        self.active_erases.send_modify(|state| {
            if !state.closed {
                state.active = state.active.saturating_add(1);
                admitted = true;
            }
        });
        admitted.then(|| EraseGuard {
            active: Arc::clone(&self.active_erases),
        })
    }

    /// Closes request-triggered erase admission, waits for every tracked erase,
    /// and waits for any in-flight backup, guarded blob unlink or erasure update.
    pub async fn drain(&self) {
        self.active_erases.send_modify(|state| state.closed = true);
        let mut active = self.active_erases.subscribe();
        let _ = active.wait_for(|state| state.active == 0).await;
        let _ = self.lock.exclusive().await;
    }

    /// Sets a short collection grace period for integration tests.
    #[doc(hidden)]
    pub fn set_collection_grace_for_testing(&self, grace: Duration) {
        let milliseconds = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX);
        self.collection_grace_millis
            .store(milliseconds, Ordering::Release);
    }

    /// Streams a request into the blob store after read-only admission checks.
    pub async fn upload(
        self: &Arc<Self>,
        request: UploadRequest,
        actor: &board_core::ActorRef,
        surface: Option<board_core::Surface>,
        body: &mut (dyn AsyncRead + Send + Unpin),
    ) -> Result<AttachmentUploaded, ApiError> {
        self.upload_with_session(request, actor, surface, None, body, |_| ())
            .await
    }

    /// [`Self::upload`] with the request's reported caller session. It calls
    /// `reserve` with the item that the request's reference resolves to,
    /// before it reads a body byte. The upload goes to that item.
    pub async fn upload_with_session(
        self: &Arc<Self>,
        request: UploadRequest,
        actor: &board_core::ActorRef,
        surface: Option<board_core::Surface>,
        client_session: Option<String>,
        body: &mut (dyn AsyncRead + Send + Unpin),
        reserve: impl FnOnce(ItemId) + Send,
    ) -> Result<AttachmentUploaded, ApiError> {
        if let board_core::ActorRef::Agent { agent, .. } = actor
            && self.store.admin_grants_only()
        {
            let target =
                board_store::write_scope::Target::Item(request.item.clone(), request.comment);
            board_store::write_scope::run(
                agent.id,
                "attachment.add",
                target,
                self.upload_inner(request, actor, surface, client_session, body, reserve),
            )
            .await
        } else {
            self.upload_inner(request, actor, surface, client_session, body, reserve)
                .await
        }
    }

    async fn upload_inner(
        self: &Arc<Self>,
        request: UploadRequest,
        actor: &board_core::ActorRef,
        surface: Option<board_core::Surface>,
        client_session: Option<String>,
        body: &mut (dyn AsyncRead + Send + Unpin),
        reserve: impl FnOnce(ItemId) + Send,
    ) -> Result<AttachmentUploaded, ApiError> {
        let uploader = actor
            .id()
            .ok_or_else(|| ApiError::unauthorized("an agent token is required to upload"))?;
        let declared_type = parse_declared_type(request.content_type.as_deref())?;
        request.validate_name()?;
        let refused = if request
            .idempotency_key
            .as_ref()
            .is_some_and(|key| board_core::holds_token(key.as_str()))
        {
            Some("idempotency_key")
        } else if request
            .content_type
            .as_deref()
            .is_some_and(board_core::holds_token)
        {
            Some("content_type")
        } else {
            None
        };
        if let Some(field) = refused {
            return Err(crate::board::token_refused("attachment.add", field));
        }
        let stored = AttachmentName::sanitize(&request.name);
        let item = self
            .store
            .resolve_item(&request.item)
            .await
            .map_err(map_store_error)?;
        reserve(item);
        // A keyed retry of an upload that already committed must replay even
        // where admission would now refuse it: the quota already counts its
        // own bytes, or the owner changed, or the uploader left the board.
        // Its fingerprint needs the bytes, so a key the ledger holds skips
        // admission; staging (with the cap) and the ledger lookup below
        // decide between a replay and `idempotency_key_reused`, and a row
        // that expired meanwhile still meets `add_attachment`'s checks.
        let known_key = match &request.idempotency_key {
            Some(key) => self.key_in_ledger(uploader, key).await?,
            None => false,
        };
        if request
            .content_length
            .is_some_and(|length| length > self.limits.max_bytes)
        {
            return Err(too_large(self.limits.max_bytes));
        }
        let if_owner = self.resolve_owner_guard(request.if_owner.as_ref()).await?;
        if !known_key {
            self.admit(
                item,
                &request,
                uploader,
                if_owner,
                request.content_length.unwrap_or(0),
            )
            .await?;
        }

        let agent_permit = self.agent_upload_permit(uploader)?;
        let upload_permit = self.upload_permit().await?;
        // Reserve the most this body can stage (its `Content-Length`, else
        // the file cap) against free space less every other upload's
        // reservation, before reading a byte; released when the upload ends.
        let space_reservation = self
            .reserve_space(request.content_length.unwrap_or(self.limits.max_bytes))
            .await?;
        if !known_key {
            self.precheck_owner().await?;
        }
        // The slot is held only while the body keeps arriving: a stall or the
        // overall deadline cancels staging, whose guard removes the partial
        // file, and returning releases the slot.
        let mut body = IdleReader::new(body, UPLOAD_IDLE, UPLOAD_RATE_WINDOW);
        let staged = match timeout(
            UPLOAD_DEADLINE,
            self.blobs.stage(&mut body, self.limits.max_bytes),
        )
        .await
        {
            Ok(Ok(staged)) => staged,
            Ok(Err(BlobError::TooLarge { .. })) => return Err(too_large(self.limits.max_bytes)),
            Ok(Err(error)) => return Err(map_blob_error(&error)),
            Err(_) => {
                return Err(ApiError::unavailable(
                    "the upload body took too long to arrive",
                    true,
                ));
            }
        };
        if request
            .content_length
            .is_some_and(|expected| expected != staged.size())
        {
            self.blobs.discard(staged).await;
            return Err(ApiError::invalid_request(
                "Content-Length does not match the request body",
            ));
        }

        let stored_type = match sniffed_type(staged.head(), declared_type.as_ref()) {
            Ok(stored_type) => stored_type,
            Err(error) => {
                self.blobs.discard(staged).await;
                return Err(error);
            }
        };
        let Ok(sha256) = Sha256Hex::parse(staged.sha256()) else {
            self.blobs.discard(staged).await;
            return Err(ApiError::internal("computed attachment digest was invalid"));
        };
        let size = staged.size();
        let idempotency = request.idempotency_key.clone().map(|key| Idempotency {
            key,
            method: "attachment.add".to_owned(),
            fingerprint: board_store::attachment_add_fingerprint(
                item,
                request.comment,
                &stored,
                declared_type.as_ref(),
                &sha256,
                size,
            ),
        });
        let sanitized_session =
            client_session.and_then(|value| board_core::parse_client_session(&value));
        let now = Timestamp::now();
        let ctx = WriteCtx {
            actor: actor.clone(),
            now,
            idempotency,
            surface,
            client_session: sanitized_session,
        };
        let token_check = self
            .check_text_tokens(staged.head(), &body.scanner, now)
            .await;
        let quota_permit = Arc::clone(&self.quota_admission)
            .acquire_owned()
            .await
            .map_err(|_| ApiError::internal("attachment admission gate closed"))?;
        if let Some(identity) = &ctx.idempotency {
            let mut lookup = self.lookup_upload(uploader, &ctx).await;
            if let Err(board_store::StoreError::Conflict(ConflictReason::IdempotencyKeyReused)) =
                lookup
            {
                let path = board_store::attachment_add_v2_fingerprint(
                    item,
                    request.comment,
                    &AttachmentName::replay_path(&request.name),
                    declared_type.as_ref(),
                    &sha256,
                    size,
                );
                let flat = board_store::legacy_attachment_add_fingerprint(
                    item,
                    request.comment,
                    &request.name,
                    declared_type.as_ref(),
                    &sha256,
                    size,
                );
                let mut replay = ctx.clone();
                for fingerprint in [path, flat] {
                    replay.idempotency = Some(Idempotency {
                        fingerprint,
                        ..identity.clone()
                    });
                    match self.lookup_upload(uploader, &replay).await {
                        Err(board_store::StoreError::Conflict(
                            ConflictReason::IdempotencyKeyReused,
                        )) => {}
                        Ok(None) => break,
                        result => {
                            lookup = result;
                            break;
                        }
                    }
                }
            }
            match lookup {
                Ok(Some(stored)) => {
                    self.blobs.discard(staged).await;
                    return replayed_upload(stored);
                }
                Ok(None) => {}
                Err(error) => {
                    self.blobs.discard(staged).await;
                    return Err(map_store_error(error));
                }
            }
        }

        if let Err(error) = self
            .admit(item, &request, uploader, if_owner, staged.size())
            .await
        {
            self.blobs.discard(staged).await;
            return Err(error);
        }
        match token_check {
            Ok(None) => {}
            Ok(Some((line, too_many))) => {
                self.blobs.discard(staged).await;
                return Err(refuse_text_token(line, too_many));
            }
            Err(error) => {
                self.blobs.discard(staged).await;
                return Err(error);
            }
        }

        if let Some(HookSlot(hook)) = &self.admitted_hook {
            hook().await;
        }
        let Ok(blob_guard) = timeout(Duration::from_secs(30), self.lock.shared()).await else {
            self.blobs.discard(staged).await;
            return Err(ApiError::unavailable(
                "attachment storage is busy; retry the upload",
                true,
            ));
        };
        // Admitted again under the publication lock: a comment
        // delete may have committed and erased this file since the first
        // admission. The lock keeps its erase out until this upload ends.
        if let Err(error) = self
            .admit(item, &request, uploader, if_owner, staged.size())
            .await
        {
            drop(blob_guard);
            self.blobs.discard(staged).await;
            return Err(error);
        }
        // The staged bytes are already on disk and reserved: only check that
        // the reserve itself still holds (something else may have filled the
        // volume), and that the blob store belongs to this database.
        let checked = match self.ensure_free_space(0).await {
            Ok(()) => self.ensure_store_id_recorded().await,
            Err(error) => Err(error),
        };
        let pinned = match checked {
            Ok(pinned) => pinned,
            Err(error) => {
                drop(blob_guard);
                self.blobs.discard(staged).await;
                return Err(error);
            }
        };
        let store = Arc::clone(&self.store);
        let limits = self.limits;
        let comment = request.comment;
        let if_board = request.if_board;
        let service = Arc::clone(self);
        // A spawned task is outside the caller's commit note scope: the
        // write records its commit in a scope of its own, which goes back
        // with the result.
        let scope = board_store::write_scope::capture();
        // The task sees the caller's cancellation when this has no owner.
        let caller = Arc::new(());
        let waiting = Arc::downgrade(&caller);
        // One task publishes the file, writes the row and erases the file
        // after a failed write. It holds the publication lock until the
        // write finishes, also when the caller is cancelled.
        let task = tokio::spawn(async move {
            let blob = match pinned.publish(staged).await {
                Ok(blob) => blob,
                Err(error) => {
                    return (Err(map_blob_error(&error)), CommitNote::default());
                }
            };
            let key = blob.key.to_string();
            let (result, note) = match Sha256Hex::parse(&blob.sha256) {
                Err(_) => (
                    Err(ApiError::internal(
                        "published attachment digest was invalid",
                    )),
                    CommitNote::default(),
                ),
                Ok(_) if waiting.strong_count() == 0 => (
                    Err(ApiError::unavailable("the upload was cancelled", true)),
                    CommitNote::default(),
                ),
                Ok(digest) => {
                    let new = NewAttachment {
                        item,
                        comment,
                        blob: BlobDigest {
                            key: key.clone(),
                            size: blob.size,
                            sha256: digest,
                        },
                        name: stored,
                        content_type: stored_type,
                        quota_bytes: limits.quota_bytes,
                        total_quota_bytes: limits.total_quota_bytes,
                        if_owner,
                        if_board,
                    };
                    let write =
                        board_store::write_scope::resume(scope, store.add_attachment(&ctx, new));
                    let (result, note) = board_store::commit_note::scope(write).await;
                    let result = result.map_err(|error| match error {
                        board_store::StoreError::WriteOutcomeUnknown => {
                            ApiError::write_outcome_unknown(ctx.idempotency.is_some())
                        }
                        error => map_store_error(error),
                    });
                    let result = result
                        .map_err(|error| crate::board::write_error(store.as_ref(), &ctx, error));
                    (result, note)
                }
            };
            if result.is_err()
                && let Err(error) = store.record_blob_erasure(key).await
            {
                // The collector still removes an unused file later.
                tracing::warn!(
                    error_class = crate::store_error_class(&error),
                    "attachment.erase.record_failed"
                );
            }
            let cleanup = result.as_ref().err().and_then(|_| service.track_erase());
            // Release the shared lock before the erase takes the exclusive lock.
            drop(blob_guard);
            drop(quota_permit);
            drop(upload_permit);
            drop(agent_permit);
            drop(space_reservation);
            if let Some(_guard) = cleanup {
                #[cfg(feature = "test-support")]
                {
                    let hook = service
                        .cleanup_hook
                        .lock()
                        .ok()
                        .and_then(|mut slot| slot.take());
                    if let Some(HookSlot(hook)) = hook {
                        hook().await;
                    }
                }
                // Erase the published file unless another attachment uses it.
                match service.erase_pending_blobs().await {
                    Ok(report) if report.failed == 0 => {}
                    Ok(_) => tracing::warn!("attachment.erase.incomplete"),
                    Err(error) => {
                        tracing::warn!(error_class = ?error.code, "attachment.erase.failed");
                    }
                }
            }
            (result, note)
        });
        let joined = task.await;
        drop(caller);
        let (written, note) =
            joined.map_err(|_| ApiError::internal("attachment commit task failed"))?;
        // An attachment add raises no redaction generation.
        if let Some(generation) = note.expected() {
            board_store::commit_note::record(generation, false);
        }
        let written = written?;
        Ok(AttachmentUploaded {
            attachment: written.value,
            cursor: written.cursor,
            replayed: written.replayed,
        })
    }

    /// Opens stored content after the daemon checks access to the attachment.
    pub(crate) async fn download(
        &self,
        attachment: Attachment,
        key: &str,
    ) -> Result<(Attachment, BlobObject), ApiError> {
        let id = attachment.id;
        let key = key
            .parse::<BlobKey>()
            .map_err(|_| ApiError::internal("stored attachment blob key was invalid"))?;
        let object = match self.blobs.get(&key).await {
            Ok(object) if object.size == attachment.size => object,
            Ok(_) => {
                tracing::error!(attachment = %id, "attachment.blob.missing_or_mismatched");
                return Err(ApiError::unavailable(
                    "attachment content is unavailable",
                    false,
                ));
            }
            Err(BlobError::NotFound) => {
                tracing::error!(attachment = %id, "attachment.blob.missing_or_mismatched");
                return Err(ApiError::unavailable(
                    "attachment content is unavailable",
                    false,
                ));
            }
            Err(error) => {
                tracing::error!(attachment = %id, error = %blob_error_kind(&error), "attachment.blob.read_failed");
                return Err(map_blob_error(&error));
            }
        };
        Ok((attachment, object))
    }

    /// Counts bytes that a delete released (an attachment delete, or a
    /// comment delete that removed attachments) toward an early collection
    /// pass.
    pub(crate) fn note_released(&self, bytes: u64) {
        let released = self
            .deleted_since_pass
            .fetch_add(bytes, Ordering::AcqRel)
            .saturating_add(bytes);
        if released >= COLLECTION_WAKE_AFTER_BYTES {
            self.collection_wake.notify_one();
        }
    }

    /// Checks the marker before a delete changes the database.
    /// A root without a marker refuses only a `standalone` attachment delete
    /// when it holds files. Another delete commits, and the erase pass keeps
    /// its records.
    pub async fn check_blob_root_owner(&self, standalone: bool) -> Result<(), ApiError> {
        let pinned = self.blobs.pin_root().await.map_err(|error| {
            tracing::error!(error = %blob_error_kind(&error), "attachment.delete_gate.pin_failed");
            refuse(OwnerProof::Io, Gate::Delete)
        })?;
        match prove_owner(&pinned, self.store.store_id()).await {
            OwnerProof::Same => Ok(()),
            OwnerProof::Absent if !standalone => Ok(()),
            OwnerProof::Absent => self
                .check_unmarked_root(&pinned, Gate::Delete)
                .await
                .map(|_| ()),
            proof => Err(refuse(proof, Gate::Delete)),
        }
    }

    /// Erases unused files with records from a delete or a failed upload.
    /// It holds the exclusive blob lock while it checks references and erases files.
    /// It makes the record and reference check durable before each unlink.
    /// It keeps the record if it cannot erase the file.
    /// If the file is in use, the store removes the record only while that
    /// use exists. See [`Store::finish_blob_erasures`].
    /// The daemon runs this pass before it answers a delete or a failed upload.
    /// It also runs this pass at startup and at the start of each collector pass.
    /// Logs carry the error kind, not the blob key.
    pub async fn erase_pending_blobs(&self) -> Result<EraseReport, ApiError> {
        self.erase_pass().await.map_err(|error| match error {
            ErasePassError::Owner(error)
            | ErasePassError::OwnerAfterRecords(error)
            | ErasePassError::Records(error)
            | ErasePassError::Other(error) => error,
        })
    }

    pub(crate) async fn erase_pass(&self) -> Result<EraseReport, ErasePassError> {
        let mut guard = self.lock.exclusive().await;
        let records = match self.store.checked_blob_erasures_with_generation().await {
            Ok(records) => records,
            Err(error) => {
                if let Ok(pinned) = self.blobs.pin_root().await {
                    let proof = prove_owner(&pinned, self.store.store_id()).await;
                    if matches!(proof, OwnerProof::Other | OwnerProof::AgedEmpty) {
                        return Err(ErasePassError::OwnerAfterRecords(refuse(
                            proof,
                            Gate::Erase,
                        )));
                    }
                }
                return Err(ErasePassError::Records(map_store_error(error)));
            }
        };
        let mut report = EraseReport::default();
        if records.is_empty() {
            return Ok(report);
        }
        let pinned = self
            .blobs
            .pin_root()
            .await
            .map_err(|_| ErasePassError::Other(gate_unavailable()))?;
        match prove_owner(&pinned, self.store.store_id()).await {
            OwnerProof::Same => {}
            OwnerProof::Absent => {
                let proof = self
                    .check_unmarked_root(&pinned, Gate::Erase)
                    .await
                    .map_err(ErasePassError::Owner)?;
                if !matches!(proof, OwnerProof::Same) {
                    return Err(ErasePassError::Owner(refuse(proof, Gate::Erase)));
                }
            }
            proof => return Err(ErasePassError::Owner(refuse(proof, Gate::Erase))),
        }
        let mut done = Vec::with_capacity(records.len());
        for (key, in_use, generation) in records {
            if in_use {
                done.push(BlobErasure::InUse(key));
                continue;
            }
            let Ok(blob) = key.parse::<BlobKey>() else {
                // The record stays for an operator to inspect.
                report.failed = report.failed.saturating_add(1);
                tracing::error!("attachment.erase.invalid_key");
                continue;
            };
            let delete_root = Arc::clone(&pinned);
            let (deleted, next_guard) =
                run_guarded(guard, async move { delete_root.delete(&blob).await })
                    .await
                    .map_err(|_| {
                        ErasePassError::Other(ApiError::internal("attachment erase task failed"))
                    })?;
            guard = next_guard;
            let erased = match generation {
                Some(generation) => BlobErasure::ErasedAt { key, generation },
                None => BlobErasure::Erased(key),
            };
            match deleted {
                Ok(()) => {
                    report.erased = report.erased.saturating_add(1);
                    done.push(erased);
                }
                Err(BlobError::NotFound) => done.push(erased),
                Err(error) => {
                    report.failed = report.failed.saturating_add(1);
                    tracing::error!(
                        error = %blob_error_kind(&error),
                        "attachment.erase.delete_failed"
                    );
                }
            }
        }
        let store = Arc::clone(&self.store);
        let (finished, _guard) = run_guarded(guard, async move {
            let result = store.finish_blob_erasures(done).await;
            drop(store);
            result
        })
        .await
        .map_err(|_| ErasePassError::Other(ApiError::internal("attachment erase task failed")))?;
        finished.map_err(|error| ErasePassError::Other(map_store_error(error)))?;
        Ok(report)
    }

    pub async fn collect_garbage(&self) -> Result<CollectionStats, ApiError> {
        let mut kept_refusal = None;
        match self.erase_pass().await {
            Ok(report) if report.failed > 0 => {
                tracing::warn!(failed = report.failed, "attachment.erase.incomplete");
            }
            Ok(_) => {}
            Err(ErasePassError::Owner(error)) => {
                tracing::warn!(error_class = ?error.code, "attachment.erase.failed");
                kept_refusal = Some(error);
            }
            Err(ErasePassError::OwnerAfterRecords(error)) => {
                tracing::warn!(error_class = ?error.code, "attachment.erase.failed");
                return Err(error);
            }
            Err(ErasePassError::Records(error)) => {
                tracing::warn!(error_class = ?error.code, "attachment.erase.failed");
                return Ok(CollectionStats::default());
            }
            Err(ErasePassError::Other(error)) => {
                tracing::warn!(error_class = ?error.code, "attachment.erase.failed");
            }
        }
        if self
            .collector_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return kept_refusal.map_or(Ok(CollectionStats::default()), Err);
        }
        let _pass = CollectorPass(&self.collector_running);
        self.deleted_since_pass.swap(0, Ordering::AcqRel);
        let pinned = self
            .blobs
            .pin_root()
            .await
            .map_err(|_| gate_unavailable())?;
        match prove_owner(&pinned, self.store.store_id()).await {
            OwnerProof::Same => {}
            OwnerProof::Absent => self.adopt_root(&pinned, Gate::Collection).await?,
            proof => return Err(refuse(proof, Gate::Collection)),
        }

        let mut stats = CollectionStats::default();
        let mut seen = HashSet::new();
        let mut after = None;
        // Log the failure count and the last error kind once per pass.
        // Do not log the blob key.
        let (mut stat_failed, mut delete_failed) = ((0_u64, ""), (0_u64, ""));
        loop {
            let mut page_guard = self.lock.exclusive().await;
            let keys = pinned
                .list(after.as_ref(), COLLECT_PAGE_SIZE)
                .await
                .map_err(|error| map_blob_error(&error))?;
            if keys.is_empty() {
                break;
            }
            let strings = keys.iter().map(ToString::to_string).collect::<Vec<_>>();
            let referenced = self
                .store
                .attachment_keys_referenced(&strings)
                .await
                .map_err(map_store_error)?;
            // Skip keys with erasure records. Only the sweep can erase them.
            let recorded = self
                .store
                .recorded_blob_erasures(&strings)
                .await
                .map_err(map_store_error)?;
            let mut eligible = Vec::new();
            let grace = self.collection_grace();
            for key in &keys {
                stats.scanned = stats.scanned.saturating_add(1);
                let key_string = key.to_string();
                seen.insert(key_string.clone());
                if referenced.contains(key.as_str()) || recorded.contains(&key_string) {
                    self.forget_pending(&key_string)?;
                    continue;
                }

                let first_unreferenced = {
                    let mut pending = self
                        .collector_pending
                        .lock()
                        .map_err(|_| ApiError::internal("attachment collector state poisoned"))?;
                    *pending
                        .entry(key_string.clone())
                        .or_insert_with(Instant::now)
                };
                if first_unreferenced.elapsed() < grace {
                    continue;
                }
                let stat = match pinned.stat(key).await {
                    Ok(stat) => stat,
                    Err(BlobError::NotFound) => {
                        self.forget_pending(&key_string)?;
                        continue;
                    }
                    Err(error) => {
                        stat_failed = (stat_failed.0.saturating_add(1), blob_error_kind(&error));
                        continue;
                    }
                };
                let old_enough = stat.modified.is_some_and(|modified| {
                    SystemTime::now()
                        .duration_since(modified)
                        .is_ok_and(|age| age >= grace)
                });
                if old_enough {
                    eligible.push(key.clone());
                }
            }

            if !eligible.is_empty() {
                let delete_root = Arc::clone(&pinned);
                let ((batch_result, eligible), next_guard) = run_guarded(page_guard, async move {
                    let result = delete_root.delete_many(&eligible).await;
                    (result, eligible)
                })
                .await
                .map_err(|_| ApiError::internal("attachment collection task failed"))?;
                page_guard = next_guard;
                match batch_result {
                    Ok(deleted) => {
                        stats.deleted = stats.deleted.saturating_add(deleted);
                        for key in &eligible {
                            self.forget_pending(&key.to_string())?;
                        }
                    }
                    Err(error) => {
                        tracing::error!(
                            error = %blob_error_kind(&error),
                            "attachment.collector.batch_delete_failed"
                        );
                        for key in eligible {
                            let delete_root = Arc::clone(&pinned);
                            let ((result, key), next_guard) = run_guarded(page_guard, async move {
                                let result = delete_root.delete(&key).await;
                                (result, key)
                            })
                            .await
                            .map_err(|_| ApiError::internal("attachment collection task failed"))?;
                            page_guard = next_guard;
                            match result {
                                Ok(()) => {
                                    stats.deleted = stats.deleted.saturating_add(1);
                                    self.forget_pending(&key.to_string())?;
                                }
                                Err(BlobError::NotFound) => {
                                    self.forget_pending(&key.to_string())?;
                                }
                                Err(error) => {
                                    delete_failed = (
                                        delete_failed.0.saturating_add(1),
                                        blob_error_kind(&error),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            drop(page_guard);
            after = keys.last().cloned();
            if keys.len() < COLLECT_PAGE_SIZE_USIZE {
                break;
            }
        }
        self.collector_pending
            .lock()
            .map_err(|_| ApiError::internal("attachment collector state poisoned"))?
            .retain(|key, _| seen.contains(key));
        if stat_failed.0 > 0 {
            tracing::error!(
                failed = stat_failed.0,
                error = stat_failed.1,
                "attachment.collector.stat_failed"
            );
        }
        if delete_failed.0 > 0 {
            tracing::error!(
                failed = delete_failed.0,
                error = delete_failed.1,
                "attachment.collector.delete_failed"
            );
        }
        tracing::info!(
            scanned = stats.scanned,
            deleted = stats.deleted,
            "attachment.collector.finished"
        );
        kept_refusal.map_or(Ok(stats), Err)
    }

    fn collection_grace(&self) -> Duration {
        Duration::from_millis(self.collection_grace_millis.load(Ordering::Acquire))
    }

    fn forget_pending(&self, key: &str) -> Result<(), ApiError> {
        self.collector_pending
            .lock()
            .map_err(|_| ApiError::internal("attachment collector state poisoned"))?
            .remove(key);
        Ok(())
    }

    /// Writes a database-and-blob snapshot to a new or empty destination.
    pub async fn backup(self: &Arc<Self>, dir: &Path) -> Result<BackupResult, ApiError> {
        if !dir.is_absolute() {
            return Err(ApiError::invalid_request(
                "backup directory must be an absolute path",
            ));
        }
        if dir.to_str().is_none() {
            return Err(ApiError::invalid_request(
                "backup directory path must be valid UTF-8",
            ));
        }
        // Normalised (a trailing `/` or `.` dropped) so the partial copy is a
        // sibling of the destination, never a directory inside it.
        let destination: PathBuf = dir.components().collect();
        let partial = partial_path(&destination).ok_or_else(|| {
            ApiError::invalid_request("backup directory must name a directory, not `/` or `..`")
        })?;
        let guard = self.lock.shared().await;
        let service = Arc::clone(self);
        // Keep the backup and its lock alive after a client disconnects.
        tokio::spawn(async move {
            let _guard = guard;
            service.write_backup(destination, partial).await
        })
        .await
        .map_err(|_| ApiError::internal("backup task failed"))?
    }

    async fn write_backup(
        &self,
        destination: PathBuf,
        partial: PathBuf,
    ) -> Result<BackupResult, ApiError> {
        let partial_for_create = partial.clone();
        let destination_for_check = destination.clone();
        tokio::task::spawn_blocking(move || {
            prepare_backup_directory(&destination_for_check, &partial_for_create)
        })
        .await
        .map_err(|error| ApiError::internal(format!("backup setup task failed: {error}")))??;
        let mut cleanup = PartialDirectory::new(partial.clone());

        let result = self.backup_into_partial(&partial).await;
        match result {
            Ok(backup) => {
                let final_for_rename = destination.clone();
                let partial_for_rename = partial.clone();
                tokio::task::spawn_blocking(move || {
                    finalize_backup_directory(&final_for_rename, &partial_for_rename)
                })
                .await
                .map_err(|error| {
                    ApiError::internal(format!("backup finalize task failed: {error}"))
                })??;
                cleanup.disarm();
                Ok(BackupResult {
                    dir: destination.to_str().map(str::to_owned).ok_or_else(|| {
                        ApiError::invalid_request("backup directory path must be valid UTF-8")
                    })?,
                    attachments: backup.0,
                    bytes: backup.1,
                })
            }
            Err(error) => {
                cleanup.remove_now().await;
                Err(error)
            }
        }
    }

    async fn backup_into_partial(&self, partial: &Path) -> Result<(u64, u64), ApiError> {
        let database = partial.join("board.db");
        let blobs = self
            .store
            .backup(&database)
            .await
            .map_err(map_store_error)?;
        let attachment_root = partial.join("attachments");
        let create_root = attachment_root.clone();
        tokio::task::spawn_blocking(move || create_private_directory(&create_root))
            .await
            .map_err(|error| ApiError::internal(format!("backup directory task failed: {error}")))?
            .map_err(|_| ApiError::internal("could not create backup attachments directory"))?;
        let count = u64::try_from(blobs.len())
            .map_err(|_| ApiError::internal("backup attachment count overflow"))?;
        let mut bytes = 0_u64;
        for blob in blobs {
            let key = blob
                .key
                .parse::<BlobKey>()
                .map_err(|_| ApiError::internal("backup blob key was invalid"))?;
            let copied = match self.blobs.copy_to_dir(&key, &attachment_root).await {
                Ok(copied) => copied,
                Err(BlobError::NotFound) => {
                    // Do not log the blob key.
                    tracing::error!(error = "not_found", "attachment.backup.blob_missing");
                    return Err(ApiError::unavailable(
                        "backup attachment content is unavailable",
                        false,
                    ));
                }
                Err(error) => return Err(map_blob_error(&error)),
            };
            if copied != blob.size {
                return Err(ApiError::unavailable(
                    "backup attachment size did not match its snapshot",
                    true,
                ));
            }
            bytes = bytes
                .checked_add(copied)
                .ok_or_else(|| ApiError::internal("backup byte count overflow"))?;
        }
        // The backup's blobs carry the snapshot's database identity (the same
        // `store_id` as this store), so a restore that pairs them with
        // another `board.db` keeps the collector's mismatch refusal.
        let marker = attachment_root.join("store_id");
        let store_id = self.store.store_id().to_string();
        tokio::task::spawn_blocking(move || write_private_file(&marker, store_id.as_bytes()))
            .await
            .map_err(|error| ApiError::internal(format!("backup marker task failed: {error}")))?
            .map_err(|_| ApiError::internal("could not record the backup's store id"))?;
        Ok((count, bytes))
    }

    /// Admission before any byte is read: membership, the comment's item,
    /// the owner guard and quota headroom, from one store read.
    #[expect(
        clippy::option_option,
        reason = "matches the Store's tri-state if_owner precondition"
    )]
    async fn admit(
        &self,
        item: ItemId,
        request: &UploadRequest,
        uploader: AgentId,
        if_owner: Option<Option<AgentId>>,
        requested_bytes: u64,
    ) -> Result<(), ApiError> {
        let admission = self
            .store
            .attachment_admission(item, request.comment, uploader)
            .await
            .map_err(map_store_error)?;
        let board = admission.card.board_id;
        if !admission.member {
            if board_store::write_scope::agent().is_some() {
                return Err(ApiError::not_found("item not found"));
            }
            return Err(ApiError::conflict(ConflictReason::NotAMember { board }));
        }
        if !admission.comment_on_item {
            if board_store::write_scope::agent().is_some() {
                return Err(ApiError::not_found("item not found"));
            }
            return Err(ApiError::invalid_request("comment must belong to the item"));
        }
        if admission.comment_deleted {
            return Err(ApiError::conflict(ConflictReason::CommentDeleted));
        }
        if request.if_board.is_some_and(|b| b != board) {
            return Err(ApiError::conflict(ConflictReason::BoardMismatch {
                board,
                board_name: Some(admission.board_name),
            }));
        }
        if let Some(expected) = if_owner
            && admission.card.owner.as_ref().map(|owner| owner.id) != expected
        {
            return Err(ApiError::conflict(ConflictReason::OwnerMismatch {
                owner: admission.card.owner,
            }));
        }
        let used = admission.used_bytes;
        if used > self.limits.quota_bytes
            || requested_bytes > self.limits.quota_bytes.saturating_sub(used)
        {
            return Err(ApiError::conflict(ConflictReason::QuotaExceeded {
                used,
                limit: self.limits.quota_bytes,
            }));
        }
        let total_used = admission.total_used_bytes;
        if total_used > self.limits.total_quota_bytes
            || requested_bytes > self.limits.total_quota_bytes.saturating_sub(total_used)
        {
            return Err(ApiError::conflict(ConflictReason::StorageFull {
                used: board_store::write_scope::agent()
                    .is_none()
                    .then_some(total_used),
                limit: self.limits.total_quota_bytes,
            }));
        }
        Ok(())
    }

    async fn lookup_upload(
        &self,
        uploader: AgentId,
        ctx: &WriteCtx,
    ) -> Result<Option<StoredResult>, board_store::StoreError> {
        let Some(identity) = &ctx.idempotency else {
            return Ok(None);
        };
        if board_store::write_scope::agent().is_some() {
            self.store.lookup_scoped_idempotency(ctx).await
        } else {
            self.store
                .lookup_idempotency(
                    uploader,
                    &identity.key,
                    &identity.method,
                    &identity.fingerprint,
                    ctx.now,
                )
                .await
        }
    }

    /// Whether the ledger holds a live `attachment.add` row under this agent's key.
    async fn key_in_ledger(&self, agent: AgentId, key: &IdempotencyKey) -> Result<bool, ApiError> {
        self.store
            .idempotency_method(agent, key, Timestamp::now())
            .await
            .map(|method| method.as_deref() == Some("attachment.add"))
            .map_err(map_store_error)
    }

    fn agent_upload_permit(&self, agent: AgentId) -> Result<AgentUploadPermit, ApiError> {
        let mut uploads = self
            .agent_uploads
            .lock()
            .map_err(|_| ApiError::internal("attachment upload map poisoned"))?;
        uploads.retain(|_, semaphore| semaphore.strong_count() > 0);
        let semaphore = uploads
            .get(&agent)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let semaphore = Arc::new(Semaphore::new(MAX_PARALLEL_UPLOADS_PER_AGENT));
                uploads.insert(agent, Arc::downgrade(&semaphore));
                semaphore
            });
        let permit = Arc::clone(&semaphore)
            .try_acquire_owned()
            .map_err(|_| ApiError::rate_limited("this agent already has two active uploads"))?;
        Ok(AgentUploadPermit {
            agent,
            semaphore,
            permit: Some(permit),
            uploads: Arc::clone(&self.agent_uploads),
        })
    }

    /// Reserves `bytes` of free space for one upload: the volume must keep
    /// the reserve after this and every other in-flight reservation.
    async fn reserve_space(&self, bytes: u64) -> Result<SpaceReservation, ApiError> {
        // Free space is sampled before the reservation lock is taken. A
        // reservation released meanwhile has published bytes the sample may
        // not show while it no longer counts them, so the sample is taken
        // again until no release happened in between.
        for _ in 0..RESERVE_SAMPLE_ATTEMPTS {
            let releases_before = self
                .staging_reserved
                .lock()
                .map_err(|_| ApiError::internal("attachment space reservations poisoned"))?
                .releases;
            let space = self
                .blobs
                .space()
                .await
                .map_err(|error| map_blob_error(&error))?;
            let mut reservations = self
                .staging_reserved
                .lock()
                .map_err(|_| ApiError::internal("attachment space reservations poisoned"))?;
            if reservations.releases != releases_before {
                continue;
            }
            if let Some(space) = space {
                let reserve = free_space_reserve(space.total_bytes);
                let required = reserve
                    .checked_add(reservations.bytes)
                    .and_then(|required| required.checked_add(bytes));
                if required.is_none_or(|required| space.available_bytes < required) {
                    drop(reservations);
                    self.collection_wake.notify_one();
                    return Err(low_free_space(space.available_bytes, required, reserve));
                }
            }
            reservations.bytes = reservations.bytes.saturating_add(bytes);
            return Ok(SpaceReservation {
                bytes,
                reserved: Arc::clone(&self.staging_reserved),
            });
        }
        Err(ApiError::unavailable(
            "attachment storage is busy; retry the upload",
            true,
        ))
    }

    async fn precheck_owner(&self) -> Result<(), ApiError> {
        let pinned = self
            .blobs
            .pin_root()
            .await
            .map_err(|_| gate_unavailable())?;
        match prove_owner(&pinned, self.store.store_id()).await {
            OwnerProof::Same | OwnerProof::Absent => Ok(()),
            proof => Err(refuse(proof, Gate::UploadCheck)),
        }
    }

    /// Makes sure the blob store records this database's `store_id` before
    /// the daemon publishes a blob. This adopts a fresh root (no id, no blobs).
    /// Only the marker proves the owner. This refuses an upload if the root
    /// holds any blob and has no id, or if it has another database's id.
    async fn ensure_store_id_recorded(&self) -> Result<Arc<dyn PinnedBlobRoot>, ApiError> {
        let pinned = self
            .blobs
            .pin_root()
            .await
            .map_err(|_| gate_unavailable())?;
        match prove_owner(&pinned, self.store.store_id()).await {
            OwnerProof::Same => {}
            OwnerProof::Absent => self.adopt_root(&pinned, Gate::UploadAdopt).await?,
            proof => return Err(refuse(proof, Gate::UploadAdopt)),
        }
        Ok(pinned)
    }

    async fn adopt_root(&self, pin: &Arc<dyn PinnedBlobRoot>, path: Gate) -> Result<(), ApiError> {
        let store_id = self.store.store_id();
        if matches!(self.check_unmarked_root(pin, path).await?, OwnerProof::Same) {
            return Ok(());
        }
        pin.install_marker(store_id)
            .await
            .map_err(|_| gate_unavailable())?;
        match prove_owner(pin, store_id).await {
            OwnerProof::Same => Ok(()),
            proof => Err(refuse(proof, path)),
        }
    }

    async fn check_unmarked_root(
        &self,
        pin: &Arc<dyn PinnedBlobRoot>,
        path: Gate,
    ) -> Result<OwnerProof, ApiError> {
        // The inspection reads every group: a page ends at a group with
        // keys, and a later group can hold an entry that is not a blob.
        // It ends at the first page with such an entry: the refusal is
        // certain.
        let (mut keys, mut unexpected, mut skipped) = (0_u64, 0_u64, false);
        let mut after = None;
        loop {
            let page = pin
                .list_group(after.as_ref())
                .await
                .map_err(|_| gate_unavailable())?;
            keys = keys.saturating_add(page.keys.len() as u64);
            unexpected = unexpected.saturating_add(page.unexpected);
            skipped |= page.skipped;
            let Some(last) = page.keys.last().filter(|_| unexpected == 0) else {
                break;
            };
            after = Some(last.clone());
        }
        // An entry that is not a blob refuses at once. Blob keys beside a
        // part that cannot be read give the retryable answer.
        if skipped && unexpected == 0 {
            return Err(ApiError::unavailable(
                "attachment storage could not be inspected; retry later",
                true,
            ));
        }
        if keys > 0 || unexpected > 0 {
            let count = unexpected.saturating_add(keys);
            return refuse_adoption(pin, self.store.store_id(), path, count)
                .await
                .map(|()| OwnerProof::Same);
        }
        Ok(OwnerProof::Absent)
    }

    async fn ensure_free_space(&self, requested_bytes: u64) -> Result<(), ApiError> {
        let Some(space) = self
            .blobs
            .space()
            .await
            .map_err(|error| map_blob_error(&error))?
        else {
            return Ok(());
        };
        let reserve = free_space_reserve(space.total_bytes);
        let required = reserve.checked_add(requested_bytes);
        if required.is_none_or(|required| space.available_bytes < required) {
            self.collection_wake.notify_one();
            return Err(low_free_space(space.available_bytes, required, reserve));
        }
        Ok(())
    }

    async fn check_text_tokens(
        &self,
        head: &[u8],
        scanner: &FileTokenScanner,
        now: Timestamp,
    ) -> Result<Option<(u64, bool)>, ApiError> {
        let ty = sniff::content_type(head, None);
        if !ty.starts_with("text/") && ty != "application/json" {
            return Ok(None);
        }
        if let Some(line) = scanner.overflow {
            return Ok(Some((line, true)));
        }
        timeout(TEXT_TOKEN_CHECK_TIMEOUT, async {
            for &(line, digest) in &scanner.found {
                let hit = self
                    .store
                    .agent_by_token(&digest)
                    .await
                    .map_err(map_store_error)?;
                if hit.is_some_and(|a| {
                    a.state == AgentState::Active && a.expires_at.is_none_or(|t| t > now)
                }) {
                    return Ok(Some((line, false)));
                }
            }
            Ok(None)
        })
        .await
        .map_err(|_| {
            ApiError::unavailable("attachment token check timed out; retry the upload", true)
        })?
    }

    async fn upload_permit(&self) -> Result<OwnedSemaphorePermit, ApiError> {
        match timeout(
            UPLOAD_ADMISSION_WAIT,
            Arc::clone(&self.uploads).acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) | Err(_) => Err(ApiError::unavailable(
                "attachment upload capacity is unavailable; retry later",
                true,
            )),
        }
    }

    async fn resolve_owner_guard(
        &self,
        guard: Option<&Option<AgentLookup>>,
    ) -> Result<Option<Option<AgentId>>, ApiError> {
        let Some(guard) = guard else {
            return Ok(None);
        };
        let Some(lookup) = guard else {
            return Ok(Some(None));
        };
        self.store
            .get_agent(lookup)
            .await
            .map(|agent| Some(Some(agent.id)))
            .map_err(map_store_error)
    }
}

struct AgentUploadPermit {
    agent: AgentId,
    semaphore: Arc<Semaphore>,
    permit: Option<OwnedSemaphorePermit>,
    uploads: Arc<Mutex<HashMap<AgentId, Weak<Semaphore>>>>,
}

/// Free space promised to uploads in flight, and how many promises have
/// been given back (a sample taken across a release is stale).
#[derive(Debug, Default)]
struct Reservations {
    bytes: u64,
    releases: u64,
}

/// One upload's share of free space, given back when the upload ends.
struct SpaceReservation {
    bytes: u64,
    reserved: Arc<Mutex<Reservations>>,
}

impl Drop for SpaceReservation {
    fn drop(&mut self) {
        if let Ok(mut reservations) = self.reserved.lock() {
            reservations.bytes = reservations.bytes.saturating_sub(self.bytes);
            reservations.releases = reservations.releases.wrapping_add(1);
        }
    }
}

#[derive(Debug, Default)]
struct EraseState {
    active: usize,
    closed: bool,
}

/// Decrements the active request-triggered erase count when dropped.
pub(crate) struct EraseGuard {
    active: Arc<tokio::sync::watch::Sender<EraseState>>,
}

impl Drop for EraseGuard {
    fn drop(&mut self) {
        self.active
            .send_modify(|state| state.active = state.active.saturating_sub(1));
    }
}

struct CollectorPass<'a>(&'a AtomicBool);

impl Drop for CollectorPass<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Drop for AgentUploadPermit {
    fn drop(&mut self) {
        drop(self.permit.take());
        if let Ok(mut uploads) = self.uploads.lock() {
            // Recheck while holding the map lock: a concurrent upload may
            // have upgraded this entry's weak reference since the guard was
            // released, and removing it would let a third upload create a
            // second semaphore for the same agent.
            if Arc::strong_count(&self.semaphore) == 1 {
                uploads.remove(&self.agent);
            }
        }
    }
}

/// Runs one guarded unlink or erasure update in a spawned task. The task holds
/// `guard` until the operation completes, also when the caller's future is
/// cancelled.
async fn run_guarded<T, Fut>(
    guard: ExclusiveGuard,
    operation: Fut,
) -> Result<(T, ExclusiveGuard), tokio::task::JoinError>
where
    T: Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
{
    tokio::spawn(async move {
        let result = operation.await;
        (result, guard)
    })
    .await
}

fn replayed_upload(stored: StoredResult) -> Result<AttachmentUploaded, ApiError> {
    let attachment = serde_json::from_value(stored.value)
        .map_err(|_| ApiError::internal("stored attachment result was invalid"))?;
    Ok(AttachmentUploaded {
        attachment,
        cursor: stored.cursor,
        replayed: true,
    })
}

fn parse_declared_type(raw: Option<&str>) -> Result<Option<ContentType>, ApiError> {
    raw.map(|raw| {
        let essence = raw.split(';').next().unwrap_or_default().trim();
        let normalized = essence.to_ascii_lowercase();
        ContentType::parse(&normalized)
            .map_err(|_| ApiError::malformed_request(Some("Content-Type")))
    })
    .transpose()
}

fn sniffed_type(head: &[u8], declared: Option<&ContentType>) -> Result<ContentType, ApiError> {
    let sniffed = sniff::content_type(head, declared.map(ContentType::as_str));
    let essence = sniffed.split(';').next().unwrap_or_default().trim();
    ContentType::parse(&essence.to_ascii_lowercase())
        .map_err(|_| ApiError::internal("sniffed attachment content type was invalid"))
}

/// The bytes kept free on the attachments volume (which also holds
/// `board.db`): 5 % of the volume, at least 1 GiB, and at most 10 GiB. A
/// plain 5 % would hold back hundreds of GiB on a multi-terabyte disk and
/// refuse uploads long before the board itself could run short.
const fn free_space_reserve(total_bytes: u64) -> u64 {
    let proportional = total_bytes / 20;
    if proportional < FREE_SPACE_RESERVE_MIN_BYTES {
        FREE_SPACE_RESERVE_MIN_BYTES
    } else if proportional > FREE_SPACE_RESERVE_MAX_BYTES {
        FREE_SPACE_RESERVE_MAX_BYTES
    } else {
        proportional
    }
}

/// The retryable refusal when an upload would eat into the reserve, with
/// the numbers an operator needs (bytes only, no paths).
fn low_free_space(
    available_bytes: u64,
    required_bytes: Option<u64>,
    reserve_bytes: u64,
) -> ApiError {
    let required = required_bytes.map_or_else(
        || "more than u64::MAX".to_owned(),
        |bytes| bytes.to_string(),
    );
    ApiError::unavailable(
        format!(
            "attachment storage is low on free space: {available_bytes} bytes free, {required} bytes required (including a {reserve_bytes}-byte reserve); retry later"
        ),
        true,
    )
}

fn too_large(limit: u64) -> ApiError {
    ApiError::with_details(
        ErrorCode::InvalidRequest,
        "attachment exceeds the configured per-file limit",
        Some(json!({ "reason": "too_large", "limit": limit })),
        false,
    )
}

fn map_blob_error(error: &BlobError) -> ApiError {
    match error {
        BlobError::NotFound => ApiError::unavailable("attachment content is unavailable", true),
        BlobError::TooLarge { limit } => too_large(*limit),
        BlobError::Unavailable(_) => {
            ApiError::unavailable("attachment storage is unavailable", true)
        }
        BlobError::Corrupt(_) => ApiError::unavailable("attachment storage is unavailable", true),
        BlobError::Internal(_) => ApiError::internal("attachment storage failed"),
    }
}

fn gate_unavailable() -> ApiError {
    ApiError::unavailable("attachment storage is unavailable", true)
}

#[derive(Clone, Copy, Debug)]
enum OwnerProof {
    Same,
    Absent,
    Other,
    FreshEmpty,
    AgedEmpty,
    Io,
}

async fn prove_owner(pin: &Arc<dyn PinnedBlobRoot>, store_id: StoreId) -> OwnerProof {
    match pin.confirm_marker(store_id).await {
        Ok(Marker::Present(recorded)) if recorded == store_id => OwnerProof::Same,
        Ok(Marker::Present(_)) | Err(BlobError::Corrupt(_) | BlobError::TooLarge { .. }) => {
            OwnerProof::Other
        }
        Ok(Marker::Absent) => OwnerProof::Absent,
        Ok(Marker::Empty { fresh: true }) => OwnerProof::FreshEmpty,
        Ok(Marker::Empty { fresh: false }) => OwnerProof::AgedEmpty,
        Err(_) => OwnerProof::Io,
    }
}

#[derive(Clone, Copy)]
enum Gate {
    Delete,
    Erase,
    Collection,
    UploadCheck,
    UploadAdopt,
}

async fn refuse_adoption(
    pin: &Arc<dyn PinnedBlobRoot>,
    store_id: StoreId,
    path: Gate,
    count: u64,
) -> Result<(), ApiError> {
    const HINT: &str = "the blob root has no marker and holds entries; \
        restore the marker only if every file is known to belong to this database; \
        otherwise move the blob files and every other entry of the object directory \
        (a file, a folder or a link that is not a blob) out without marking them; \
        see the restore guide. \
        Restore attachments/store_id from the backup copy only if every file in \
        attachments/ belongs to this database.";
    const REFUSAL: &str = "attachment storage has files but no owner record; see the daemon log and the restore guide";

    match prove_owner(pin, store_id).await {
        OwnerProof::Same => return Ok(()),
        OwnerProof::Absent => {}
        proof => return Err(refuse(proof, path)),
    }
    match path {
        Gate::Collection => {
            tracing::error!(
                count,
                hint = HINT,
                "attachment.collector.blobs_without_attachment_rows"
            );
        }
        Gate::UploadAdopt => {
            tracing::error!(count, hint = HINT, "attachment.upload.unadopted_blob_store");
        }
        Gate::Delete => {
            tracing::error!(count, hint = HINT, "attachment.delete.unadopted_blob_store");
        }
        Gate::Erase => {
            tracing::error!(count, hint = HINT, "attachment.erase.unadopted_blob_store");
        }
        Gate::UploadCheck => {}
    }
    Err(ApiError::unavailable(REFUSAL, false))
}

fn refuse(proof: OwnerProof, path: Gate) -> ApiError {
    match (proof, path) {
        (_, Gate::Erase) => tracing::error!(class = ?proof, "attachment.erase.owner_unknown"),
        (OwnerProof::Other, Gate::Collection) => {
            tracing::error!(class = ?proof, "attachment.collector.store_id_mismatch");
        }
        (OwnerProof::Other, Gate::UploadCheck | Gate::UploadAdopt) => {
            tracing::error!(class = ?proof, "attachment.upload.store_id_mismatch");
        }
        (_, Gate::Collection) => {
            tracing::error!(class = ?proof, "attachment.collector.owner_unknown");
        }
        (_, Gate::UploadCheck | Gate::UploadAdopt) => {
            tracing::error!(class = ?proof, "attachment.upload.owner_unknown");
        }
        (_, Gate::Delete) => {}
    }
    match (proof, path) {
        (OwnerProof::Other | OwnerProof::AgedEmpty, _) => ApiError::unavailable(
            "attachment storage belongs to another database; see the daemon log",
            false,
        ),
        (OwnerProof::Same | OwnerProof::Absent | OwnerProof::FreshEmpty, _)
        | (OwnerProof::Io, Gate::Delete | Gate::Erase) => {
            ApiError::unavailable("attachment storage owner is unknown; retry later", true)
        }
        (OwnerProof::Io, Gate::Collection | Gate::UploadCheck | Gate::UploadAdopt) => {
            gate_unavailable()
        }
    }
}

fn blob_error_kind(error: &BlobError) -> &'static str {
    match error {
        BlobError::NotFound => "not_found",
        BlobError::TooLarge { .. } => "too_large",
        BlobError::Unavailable(_) => "unavailable",
        BlobError::Corrupt(_) => "corrupt",
        BlobError::Internal(_) => "internal",
    }
}

/// `<dir>.partial`, beside `<dir>`: none for a path without a final name
/// (`/`, or one ending in `..`).
fn partial_path(destination: &Path) -> Option<PathBuf> {
    let mut name = destination.file_name()?.to_os_string();
    name.push(".partial");
    Some(destination.with_file_name(name))
}

fn prepare_backup_directory(destination: &Path, partial: &Path) -> Result<(), ApiError> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            if fs::read_dir(destination)
                .map_err(|_| ApiError::invalid_request("backup destination could not be read"))?
                .next()
                .is_some()
            {
                return Err(ApiError::invalid_request(
                    "backup destination must not exist or must be an empty directory",
                ));
            }
        }
        Ok(_) => {
            return Err(ApiError::invalid_request(
                "backup destination must not exist or must be an empty directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(ApiError::invalid_request(
                "backup destination is unavailable",
            ));
        }
    }
    match fs::symlink_metadata(partial) {
        Ok(_) => {
            return Err(ApiError::invalid_request(
                "backup partial directory already exists",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(ApiError::invalid_request(
                "backup partial path is unavailable",
            ));
        }
    }
    create_private_directory(partial)
        .map_err(|_| ApiError::internal("could not create backup directory"))
}

/// Writes a new 0600 file and syncs it.
fn write_private_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn finalize_backup_directory(destination: &Path, partial: &Path) -> Result<(), ApiError> {
    if let Ok(metadata) = fs::symlink_metadata(destination) {
        if !metadata.file_type().is_dir() {
            return Err(ApiError::invalid_request(
                "backup destination must not exist or must be an empty directory",
            ));
        }
        let mut entries = fs::read_dir(destination)
            .map_err(|_| ApiError::internal("could not inspect backup destination"))?;
        if entries.next().is_some() {
            return Err(ApiError::invalid_request(
                "backup destination must not exist or must be an empty directory",
            ));
        }
        fs::remove_dir(destination)
            .map_err(|_| ApiError::internal("could not replace empty backup destination"))?;
    }
    fs::rename(partial, destination)
        .map_err(|_| ApiError::internal("could not publish backup directory"))
}

struct PartialDirectory {
    path: Option<PathBuf>,
}

impl PartialDirectory {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }

    async fn remove_now(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || fs::remove_dir_all(path)).await;
    }
}

impl Drop for PartialDirectory {
    fn drop(&mut self) {
        if let Some(path) = self.path.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || {
                let _ = fs::remove_dir_all(path);
            });
        }
    }
}

fn refuse_text_token(line: u64, too_many: bool) -> ApiError {
    tracing::warn!(
        method = "attachment.add",
        field = "file",
        line,
        "write.token_refused"
    );
    let msg = if too_many {
        format!(
            "Line {line} exceeds the limit of {MAX_TEXT_TOKEN_CANDIDATES} distinct \
             token-like strings. Remove them and upload again."
        )
    } else {
        format!("Line {line} holds an agent token. Remove the token and upload again.")
    };
    let d =
        json!({"reason": "token_in_text", "field": "file", "kind": "agent_token", "line": line});
    ApiError::with_details(ErrorCode::InvalidRequest, msg, Some(d), false)
}

#[derive(Default)]
struct FileTokenScanner {
    line: u64,
    tail: Vec<u8>,
    seen: HashSet<TokenDigest>,
    found: Vec<(u64, TokenDigest)>,
    overflow: Option<u64>,
}

impl FileTokenScanner {
    fn push(&mut self, chunk: &[u8]) {
        for (i, part) in chunk.split(|&b| b == b'\n').enumerate() {
            if i > 0 {
                self.line += 1;
                self.tail.clear();
            }
            if self.overflow.is_some() {
                continue;
            }
            self.tail.extend_from_slice(part);
            for w in self.tail.windows(56) {
                let is_b32 = |b: &u8| matches!(b.to_ascii_lowercase(), b'a'..=b'z' | b'2'..=b'7');
                if w[..4].eq_ignore_ascii_case(b"bat_") && w[4..].iter().all(is_b32) {
                    let lower = std::array::from_fn::<_, 56, _>(|k| w[k].to_ascii_lowercase());
                    let digest = TokenDigest::new(Sha256::digest(lower).into());
                    if self.seen.insert(digest) {
                        if self.found.len() == MAX_TEXT_TOKEN_CANDIDATES {
                            self.overflow = Some(self.line + 1);
                            break;
                        }
                        self.found.push((self.line + 1, digest));
                    }
                }
            }
            self.tail.drain(..self.tail.len().saturating_sub(55));
        }
    }
}

/// A request body with an idle timeout and minimum average transfer rate.
/// A client that stops or trickles bytes cannot hold a staging slot.
struct IdleReader<'a> {
    inner: &'a mut (dyn AsyncRead + Send + Unpin),
    idle: Duration,
    rate_window: Duration,
    started: tokio::time::Instant,
    bytes_read: u64,
    stall: Pin<Box<tokio::time::Sleep>>,
    scanner: FileTokenScanner,
}

impl<'a> IdleReader<'a> {
    fn new(
        inner: &'a mut (dyn AsyncRead + Send + Unpin),
        idle: Duration,
        rate_window: Duration,
    ) -> Self {
        Self {
            inner,
            idle,
            rate_window,
            started: tokio::time::Instant::now(),
            bytes_read: 0,
            stall: Box::pin(tokio::time::sleep(idle)),
            scanner: FileTokenScanner::default(),
        }
    }
}

impl AsyncRead for IdleReader<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        match Pin::new(&mut *this.inner).poll_read(context, buffer) {
            Poll::Ready(result) => {
                if result.is_ok() {
                    this.scanner.push(&buffer.filled()[before..]);
                    let read = buffer.filled().len().saturating_sub(before);
                    this.bytes_read = this
                        .bytes_read
                        .saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
                    let elapsed = this.started.elapsed();
                    if elapsed >= this.rate_window {
                        let required = u128::from(MIN_UPLOAD_BYTES_PER_SECOND)
                            .saturating_mul(elapsed.as_nanos())
                            / 1_000_000_000;
                        if u128::from(this.bytes_read) < required {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "the upload body arrived too slowly",
                            )));
                        }
                    }
                }
                let deadline = tokio::time::Instant::now() + this.idle;
                this.stall.as_mut().reset(deadline);
                Poll::Ready(result)
            }
            Poll::Pending => match this.stall.as_mut().poll(context) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the upload body stalled",
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };

    use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

    use super::{
        FREE_SPACE_RESERVE_MAX_BYTES, FREE_SPACE_RESERVE_MIN_BYTES, IdleReader, free_space_reserve,
        low_free_space,
    };

    const GIB: u64 = 1 << 30;

    /// The free-space reserve is 5 % of the volume between a 1 GiB floor and
    /// a 10 GiB cap, so a multi-terabyte disk with ample room still takes
    /// uploads (the 3.6 TiB pilot volume refused them at 168 GiB free).
    #[test]
    fn the_free_space_reserve_is_five_percent_between_its_floor_and_cap() {
        // The floor: a small volume keeps 1 GiB, more than its 5 %.
        assert_eq!(free_space_reserve(0), FREE_SPACE_RESERVE_MIN_BYTES);
        assert_eq!(free_space_reserve(8 * GIB), GIB);
        // In between: 5 % of the volume.
        assert_eq!(free_space_reserve(100 * GIB), 5 * GIB);
        assert_eq!(free_space_reserve(200 * GIB), 10 * GIB);
        // The cap: a large volume keeps 10 GiB, not 5 %.
        assert_eq!(
            free_space_reserve(3_686 * GIB),
            FREE_SPACE_RESERVE_MAX_BYTES
        );
        assert_eq!(free_space_reserve(u64::MAX), 10 * GIB);
        // The pilot's volume: 168 GiB free is far above the reserve.
        assert!(168 * GIB > free_space_reserve(3_686 * GIB));
        // The refusal names the free and required bytes, and no path.
        let refusal = low_free_space(GIB, Some(2 * GIB + 7), 2 * GIB).message;
        assert!(refusal.contains("1073741824 bytes free"), "{refusal}");
        assert!(refusal.contains("2147483655 bytes required"), "{refusal}");
        assert!(refusal.contains("2147483648-byte reserve"), "{refusal}");
        assert!(!refusal.contains('/'), "{refusal}");
    }

    /// A body whose sender has gone quiet: it never yields a byte.
    struct Stalled;

    impl AsyncRead for Stalled {
        fn poll_read(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            _buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    /// A stalled upload body gives up its staging slot after the idle time;
    /// one that keeps arriving, however slowly, is never cut short.
    #[tokio::test]
    async fn a_stalled_upload_body_times_out_and_a_moving_one_does_not() {
        let mut stalled = Stalled;
        let mut reader = IdleReader::new(
            &mut stalled,
            Duration::from_millis(50),
            Duration::from_secs(60),
        );
        let mut buffer = [0_u8; 8];
        let error = tokio::time::timeout(Duration::from_secs(5), reader.read(&mut buffer))
            .await
            .expect("the idle timeout fires before the test's own")
            .expect_err("a stalled body fails");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);

        // Fifteen chunks 20 ms apart take longer than the 200 ms idle time in
        // total, but each arrives well within it (room for a loaded runner).
        let (mut sender, mut receiver) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            for _ in 0..15 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                tokio::io::AsyncWriteExt::write_all(&mut sender, b"part").await?;
            }
            Ok::<_, io::Error>(())
        });
        let mut reader = IdleReader::new(
            &mut receiver,
            Duration::from_millis(200),
            Duration::from_secs(60),
        );
        let mut received = Vec::new();
        reader
            .read_to_end(&mut received)
            .await
            .expect("a moving body is read to the end");
        assert_eq!(received, b"part".repeat(15));
        writer.await.expect("writer task").expect("writer");
    }
}
