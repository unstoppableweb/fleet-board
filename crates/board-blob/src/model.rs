use std::{any::Any, fmt, pin::Pin, str::FromStr, sync::Arc, time::Duration};

use async_trait::async_trait;
use board_core::StoreId;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use url::Url;

/// Failures shared by all blob storage backends.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum BlobError {
    /// The requested blob does not exist.
    #[error("blob not found")]
    NotFound,
    /// The input exceeded the caller's byte limit.
    #[error("blob exceeds the {limit} byte limit")]
    TooLarge { limit: u64 },
    /// The backend is temporarily unavailable.
    #[error("blob storage is unavailable: {0}")]
    Unavailable(String),
    /// Stored data or the backend's on-disk structure is invalid.
    #[error("blob storage is corrupt: {0}")]
    Corrupt(String),
    /// An internal backend operation failed.
    #[error("internal blob storage error: {0}")]
    Internal(String),
}

/// An opaque SHA-256 content key in the canonical `sha256/<hex>` form.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlobKey(String);

impl BlobKey {
    /// Returns the canonical key string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn from_sha256_hex(hex: &str) -> Result<Self, BlobError> {
        let key = format!("sha256/{hex}");
        key.parse()
            .map_err(|_| BlobError::Internal("computed SHA-256 key was invalid".to_owned()))
    }

    pub(crate) fn digest_hex(&self) -> &str {
        // BlobKey's private constructor and parser enforce this prefix.
        &self.0[7..]
    }

    fn is_lower_hex(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }
}

impl FromStr for BlobKey {
    type Err = BlobError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let Some(digest) = value.strip_prefix("sha256/") else {
            return Err(BlobError::Corrupt("invalid blob key".to_owned()));
        };
        if !Self::is_lower_hex(digest) {
            return Err(BlobError::Corrupt("invalid blob key".to_owned()));
        }
        Ok(Self(value.to_owned()))
    }
}

impl TryFrom<&str> for BlobKey {
    type Error = BlobError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl fmt::Display for BlobKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Serialize for BlobKey {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for BlobKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(de::Error::custom)
    }
}

/// A workspace identifier that can safely form one object prefix segment.
///
/// It contains 1 to 64 ASCII letters, digits, hyphens, or underscores.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkspaceId(String);

impl WorkspaceId {
    /// Returns the validated identifier.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for WorkspaceId {
    type Err = BlobError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || value.len() > 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(BlobError::Corrupt(
                "invalid workspace identifier".to_owned(),
            ));
        }
        Ok(Self(value.to_owned()))
    }
}

impl TryFrom<&str> for WorkspaceId {
    type Error = BlobError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A backend-issued version of a blob at one key in one workspace.
///
/// Use equality only for the same key in the same workspace. The numeric
/// value does not indicate which generation is newer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Generation(u64);

impl Generation {
    /// Wraps the numeric generation from the backend or from stored metadata.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the numeric value for persistence or a backend precondition.
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Generation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Metadata returned when a staged body is published.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    /// The opaque content-addressed key.
    pub key: BlobKey,
    /// The exact number of stored bytes.
    pub size: u64,
    /// The lowercase hexadecimal SHA-256 digest.
    pub sha256: String,
}

/// Result of a create-only publish in one workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The backend created a new object and assigned its generation.
    Created {
        blob: BlobRef,
        generation: Generation,
    },
    /// The backend found matching bytes and kept their generation.
    Existed {
        blob: BlobRef,
        generation: Generation,
    },
}

/// Result of a generation-fenced delete in one workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// The backend deleted the matching generation.
    Deleted,
    /// No object existed at the key.
    Gone,
    /// The backend found a different generation and left it intact.
    GenerationChanged,
}

/// Size and modification metadata returned by [`BlobStore::stat`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobStat {
    /// The exact number of stored bytes.
    pub size: u64,
    /// The object's last modification time, when the backend provides it.
    pub modified: Option<std::time::SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlobPage {
    pub keys: Vec<BlobKey>,
    pub skipped: bool,
    /// Number of entries that do not match the blob layout.
    pub unexpected: u64,
}

/// Available and total capacity reported by a blob backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobSpace {
    /// Bytes available to the current process.
    pub available_bytes: u64,
    /// Total bytes in the backing filesystem or storage allocation.
    pub total_bytes: u64,
}

/// A reader for a stored blob.
pub type BlobReader = Pin<Box<dyn AsyncRead + Send>>;

/// A blob's size and streaming reader.
pub struct BlobObject {
    /// The exact number of stored bytes.
    pub size: u64,
    /// The blob content stream.
    pub reader: BlobReader,
}

impl fmt::Debug for BlobObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BlobObject")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Private staged content that is removed when dropped before publication.
///
/// Only a backend in this crate can construct a staged value. Its opaque
/// backend handle lets later backends keep a private upload/session token
/// without exposing it to callers.
pub struct Staged {
    size: u64,
    sha256: String,
    head: Vec<u8>,
    backend: Box<dyn Any + Send>,
}

impl Staged {
    pub(crate) fn new<T: Any + Send>(size: u64, sha256: String, head: Vec<u8>, backend: T) -> Self {
        Self {
            size,
            sha256,
            head,
            backend: Box::new(backend),
        }
    }

    /// Returns up to the first 512 bytes for content sniffing.
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// Returns the staged byte count.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns the lowercase hexadecimal SHA-256 digest.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    #[cfg(feature = "conformance")]
    pub(crate) fn backend_ref<T: Any>(&self) -> Option<&T> {
        self.backend.downcast_ref()
    }

    pub(crate) fn into_backend<T: Any + Send>(self) -> Result<(u64, String, Box<T>), BlobError> {
        let Self {
            size,
            sha256,
            head: _,
            backend,
        } = self;
        let backend = backend.downcast::<T>().map_err(|_| {
            BlobError::Internal("staged value belongs to another backend".to_owned())
        })?;
        Ok((size, sha256, backend))
    }
}

impl fmt::Debug for Staged {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Staged")
            .field("size", &self.size)
            .field("sha256", &self.sha256)
            .field("head_len", &self.head.len())
            .finish_non_exhaustive()
    }
}

/// The state of a blob root's owner marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    Absent,
    Present(StoreId),
    Empty { fresh: bool },
}

/// Operations bound to one open blob root.
#[async_trait]
pub trait PinnedBlobRoot: Send + Sync + fmt::Debug + 'static {
    /// Reads the marker and syncs it and its root if the ID matches.
    async fn confirm_marker(&self, expected: StoreId) -> Result<Marker, BlobError>;

    /// Creates the marker if absent, without checking its contents.
    async fn install_marker(&self, id: StoreId) -> Result<(), BlobError>;

    /// Reads the canonical store identity from this root.
    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError>;

    /// Records the identity if absent or confirms the same identity.
    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError>;

    /// Deletes a blob in this root. Deleting a missing key succeeds.
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;

    /// Deletes blobs in this root and returns the number removed.
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError>;

    /// Returns a key-sorted page in this root after `after`.
    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError> {
        self.list_page(after, limit).await.map(|page| page.keys)
    }

    async fn list_page(&self, after: Option<&BlobKey>, limit: u32) -> Result<BlobPage, BlobError>;

    /// Returns the keys of the next group after `after`.
    /// A group is a shard where the backend has shards.
    /// The default keeps the page listing's unexpected count.
    async fn list_group(&self, after: Option<&BlobKey>) -> Result<BlobPage, BlobError> {
        self.list_page(after, 500).await
    }

    /// Returns blob metadata in this root without reading its contents.
    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError>;

    /// Makes staged bytes readable in this root under their content key.
    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError>;
}

/// Backend-neutral interface for storing attachment blobs.
#[async_trait]
pub trait BlobStore: Send + Sync + fmt::Debug + 'static {
    /// Opens a root for operations that must use the same root.
    async fn pin_root(&self) -> Result<Arc<dyn PinnedBlobRoot>, BlobError> {
        Err(BlobError::Unavailable(
            "blob storage does not support an open root".to_owned(),
        ))
    }

    /// Streams a body into a private staging area and computes its digest.
    ///
    /// The operation reads no more than one byte beyond `max_bytes`; when
    /// cancelled or over the limit, its staged data is removed.
    async fn stage(
        &self,
        body: &mut (dyn AsyncRead + Send + Unpin),
        max_bytes: u64,
    ) -> Result<Staged, BlobError>;

    /// Makes staged bytes readable under their content key.
    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError>;

    /// Validates staged bytes and creates an object without replacing existing bytes.
    ///
    /// The handle binds to one workspace. A new object must receive a
    /// generation never used for that key in the workspace. If the key
    /// already exists, verify that its bytes match before returning `Existed`
    /// with the existing generation. Return `Corrupt` on a mismatch and keep
    /// the object.
    /// An `Unavailable` result may mean the write succeeded. The caller can
    /// stage the same bytes again and retry without creating a new generation
    /// while the matching object still exists.
    async fn publish_new(&self, _staged: Staged) -> Result<PublishOutcome, BlobError> {
        Err(BlobError::Unavailable(
            "blob storage does not support create-only publish".to_owned(),
        ))
    }

    /// Removes staged bytes without publishing them.
    async fn discard(&self, staged: Staged);

    /// Opens a blob and returns its size with a streaming reader.
    async fn get(&self, key: &BlobKey) -> Result<BlobObject, BlobError>;

    /// Returns blob metadata without reading its contents.
    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError>;

    /// Returns metadata and generation for the same object in this workspace.
    /// Returns `NotFound` if the key is absent.
    async fn stat_generation(&self, _key: &BlobKey) -> Result<(BlobStat, Generation), BlobError> {
        Err(BlobError::Unavailable(
            "blob storage does not support generation metadata".to_owned(),
        ))
    }

    /// Deletes a blob. Deleting a missing key succeeds.
    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError>;

    /// Deletes an object only if its generation matches in this workspace.
    /// The generation check and deletion must be atomic.
    async fn delete_if_generation(
        &self,
        _key: &BlobKey,
        _generation: Generation,
    ) -> Result<DeleteOutcome, BlobError> {
        Err(BlobError::Unavailable(
            "blob storage does not support generation-fenced delete".to_owned(),
        ))
    }

    /// Deletes several blobs and returns the number that existed and were removed.
    ///
    /// The default implementation checks each key before deleting it. Backends
    /// with an atomic or batched delete operation should override this method.
    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        let mut removed = 0_u64;
        for key in keys {
            match self.stat(key).await {
                Ok(_) => {
                    self.delete(key).await?;
                    removed = removed.saturating_add(1);
                }
                Err(BlobError::NotFound) => self.delete(key).await?,
                Err(error) => return Err(error),
            }
        }
        Ok(removed)
    }

    /// Returns a key-sorted page after `after`.
    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError>;

    /// Returns optional storage capacity information.
    async fn space(&self) -> Result<Option<BlobSpace>, BlobError> {
        Ok(None)
    }

    /// Reads the backend's canonical store identity when supported.
    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        Ok(None)
    }

    /// Records the identity if absent or confirms the same identity when supported.
    async fn write_store_id(&self, _id: StoreId) -> Result<(), BlobError> {
        Ok(())
    }

    /// Copies a blob to `dest_root/sha256/<shard>/<digest>` using streaming.
    ///
    /// A local backend may override this to use a hard link when possible.
    async fn copy_to_dir(
        &self,
        key: &BlobKey,
        dest_root: &std::path::Path,
    ) -> Result<u64, BlobError> {
        copy_to_dir_streaming(self, key, dest_root).await
    }

    /// Returns a signed download URL when the backend supports one.
    async fn presign_get(&self, key: &BlobKey, ttl: Duration) -> Result<Option<Url>, BlobError>;
}

pub(crate) async fn copy_to_dir_streaming<S: BlobStore + ?Sized>(
    store: &S,
    key: &BlobKey,
    dest_root: &std::path::Path,
) -> Result<u64, BlobError> {
    let object = store.get(key).await?;
    let destination = copy_destination(key, dest_root);
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|_| fixed_unavailable("the backup directory could not be created"))?;
    }
    let create_path = destination.clone();
    let (file, mut cleanup) = tokio::task::spawn_blocking(move || {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&create_path).map_err(map_copy_io)?;
        Ok::<_, BlobError>((file, DestinationGuard::new(create_path)))
    })
    .await
    .map_err(|_| BlobError::Internal("the backup copy task failed".to_owned()))??;
    let mut file = tokio::fs::File::from_std(file);
    let mut reader = object.reader;
    let mut copied = 0_u64;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        // Error text stays fixed: an I/O error can carry a path or a body.
        let read = reader.read(&mut buffer).await.map_err(|error| {
            // A backend reports bytes that do not match the blob as invalid data.
            if error.kind() == std::io::ErrorKind::InvalidData {
                BlobError::Corrupt("the blob read returned bytes that do not match".to_owned())
            } else {
                fixed_unavailable("the blob read failed")
            }
        })?;
        if read == 0 {
            break;
        }
        copied = copied.checked_add(read as u64).ok_or_else(|| {
            BlobError::Corrupt("copied blob size exceeded the supported range".to_owned())
        })?;
        file.write_all(&buffer[..read])
            .await
            .map_err(|_| fixed_unavailable("the backup copy write failed"))?;
        hasher.update(&buffer[..read]);
    }
    if copied != object.size {
        return Err(BlobError::Corrupt(
            "copied blob size did not match metadata".to_owned(),
        ));
    }
    if lower_hex(&hasher.finalize()) != key.digest_hex() {
        return Err(BlobError::Corrupt(
            "copied blob SHA-256 did not match its key".to_owned(),
        ));
    }
    file.sync_all()
        .await
        .map_err(|_| fixed_unavailable("the backup copy sync failed"))?;
    cleanup.disarm();
    Ok(copied)
}

pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "consumes I/O errors at the backend-neutral error boundary"
)]
fn map_copy_io(error: std::io::Error) -> BlobError {
    if error.kind() == std::io::ErrorKind::NotFound {
        BlobError::NotFound
    } else {
        fixed_unavailable("the backup copy could not be created")
    }
}

fn fixed_unavailable(message: &str) -> BlobError {
    BlobError::Unavailable(message.to_owned())
}

pub(crate) fn copy_destination(key: &BlobKey, dest_root: &std::path::Path) -> std::path::PathBuf {
    dest_root
        .join("sha256")
        .join(&key.digest_hex()[..2])
        .join(key.digest_hex())
}

struct DestinationGuard(std::path::PathBuf);

impl DestinationGuard {
    fn new(path: std::path::PathBuf) -> Self {
        Self(path)
    }

    fn disarm(&mut self) {
        self.0.clear();
    }
}

impl Drop for DestinationGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    use super::{
        BlobError, BlobKey, BlobObject, BlobRef, BlobStat, BlobStore, Staged, WorkspaceId,
        copy_to_dir_streaming,
    };

    /// A store whose reads fail with the given error kind and a marker text.
    #[derive(Debug)]
    struct Failing(io::ErrorKind);

    impl tokio::io::AsyncRead for Failing {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::new(self.0, "MARKER-7f3a")))
        }
    }

    #[async_trait::async_trait]
    impl BlobStore for Failing {
        async fn get(&self, _: &BlobKey) -> Result<BlobObject, BlobError> {
            let reader = Box::pin(Failing(self.0));
            Ok(BlobObject { size: 1, reader })
        }

        async fn stage(
            &self,
            _: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            _: u64,
        ) -> Result<Staged, BlobError> {
            unreachable!()
        }

        async fn publish(&self, _: Staged) -> Result<BlobRef, BlobError> {
            unreachable!()
        }

        async fn discard(&self, _: Staged) {}

        async fn stat(&self, _: &BlobKey) -> Result<BlobStat, BlobError> {
            unreachable!()
        }

        async fn delete(&self, _: &BlobKey) -> Result<(), BlobError> {
            unreachable!()
        }

        async fn list(&self, _: Option<&BlobKey>, _: u32) -> Result<Vec<BlobKey>, BlobError> {
            unreachable!()
        }

        async fn presign_get(
            &self,
            _: &BlobKey,
            _: std::time::Duration,
        ) -> Result<Option<url::Url>, BlobError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn copy_errors_carry_fixed_text_and_keep_their_class() {
        let key: BlobKey = format!("sha256/{}", "a".repeat(64)).parse().expect("key");
        let directory = tempfile::tempdir().expect("directory");
        // The exact class and fixed text, never the reader's marker text.
        let corrupt =
            BlobError::Corrupt("the blob read returned bytes that do not match".to_owned());
        let unavailable = BlobError::Unavailable("the blob read failed".to_owned());
        for (kind, expected) in [
            (io::ErrorKind::InvalidData, corrupt),
            (io::ErrorKind::Other, unavailable),
        ] {
            let copied = Box::pin(copy_to_dir_streaming(
                &Failing(kind),
                &key,
                directory.path(),
            ))
            .await;
            assert_eq!(copied, Err(expected));
        }
    }

    #[test]
    fn workspace_id_accepts_only_safe_ascii_identifiers() {
        for input in ["Workspace_123-abc", &"x".repeat(64)] {
            let id = WorkspaceId::try_from(input).expect("valid workspace identifier");
            assert_eq!(id.as_str(), input);
            assert_eq!(id.to_string(), input);
        }
        for input in [
            "",
            "a/b",
            "a\\b",
            "a..b",
            ".",
            "a\0b",
            "a\u{7f}b",
            "a\nb",
            "a b",
            " workspace",
            "café",
            &"x".repeat(65),
        ] {
            assert!(input.parse::<WorkspaceId>().is_err(), "accepted {input:?}");
        }
    }
}
