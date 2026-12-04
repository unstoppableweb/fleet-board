use std::{
    collections::BTreeSet,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read as _, Write as _},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use board_core::StoreId;
use nix::{
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat},
    sys::stat::Mode,
    unistd::{UnlinkatFlags, linkat, unlinkat},
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use url::Url;

use crate::{
    BlobError, BlobKey, BlobObject, BlobReader, BlobRef, BlobSpace, BlobStat, BlobStore, Staged,
    model::{copy_destination, copy_to_dir_streaming},
};

/// Filesystem-backed attachment storage rooted at the attachments directory.
#[derive(Debug)]
pub struct LocalBlobStore {
    root: PathBuf,
    publish_lock: Arc<Mutex<()>>,
}

impl LocalBlobStore {
    /// Opens or initializes the local blob root and clears interrupted stages.
    pub async fn open(root: impl AsRef<Path>) -> Result<Self, BlobError> {
        let root = root.as_ref().to_path_buf();
        let init_root = root.clone();
        tokio::task::spawn_blocking(move || initialize_root(&init_root))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))??;
        Ok(Self {
            root,
            publish_lock: Arc::new(Mutex::new(())),
        })
    }
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn stage(
        &self,
        body: &mut (dyn AsyncRead + Send + Unpin),
        max_bytes: u64,
    ) -> Result<Staged, BlobError> {
        let root = self.root.clone();
        let (file, cleanup) = tokio::task::spawn_blocking(move || create_stage_file(&root))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))??;
        let mut file = tokio::fs::File::from_std(file);
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        let mut head = Vec::with_capacity(512);
        let mut buffer = [0_u8; 8 * 1024];

        loop {
            let remaining = max_bytes.saturating_sub(size);
            let read_limit = remaining.saturating_add(1).min(buffer.len() as u64);
            let read_size = usize::try_from(read_limit).map_err(|_| {
                BlobError::Internal("stream read limit did not fit usize".to_owned())
            })?;
            let read = body
                .read(&mut buffer[..read_size])
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            if read == 0 {
                break;
            }
            let read_u64 = read as u64;
            let Some(next_size) = size.checked_add(read_u64) else {
                return Err(BlobError::TooLarge { limit: max_bytes });
            };
            if next_size > max_bytes {
                return Err(BlobError::TooLarge { limit: max_bytes });
            }
            file.write_all(&buffer[..read])
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            hasher.update(&buffer[..read]);
            let head_remaining = 512 - head.len();
            head.extend_from_slice(&buffer[..read.min(head_remaining)]);
            size = next_size;
        }

        file.sync_all()
            .await
            .map_err(|error| BlobError::Unavailable(error.to_string()))?;
        drop(file);
        let sha256 = lower_hex(&hasher.finalize());
        let staged = Staged::new(size, sha256, head, cleanup);
        Ok(staged)
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        let (size, sha256, cleanup) = staged.into_backend::<LocalStage>()?;
        let key = BlobKey::from_sha256_hex(&sha256)?;
        let root = self.root.clone();
        let lock = Arc::clone(&self.publish_lock);
        // The mutex is acquired inside the blocking closure so no lock guard
        // crosses an await point.
        tokio::task::spawn_blocking(move || {
            let _guard = lock
                .lock()
                .map_err(|_| BlobError::Internal("publish lock poisoned".to_owned()))?;
            publish_blocking(&root, key, size, sha256, *cleanup)
        })
        .await
        .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn discard(&self, staged: Staged) {
        drop(staged);
    }

    async fn get(&self, key: &BlobKey) -> Result<BlobObject, BlobError> {
        let root = self.root.clone();
        let key = key.clone();
        let (file, size) = tokio::task::spawn_blocking(move || open_object(&root, &key))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))??;
        Ok(BlobObject {
            size,
            reader: Box::pin(tokio::fs::File::from_std(file)) as BlobReader,
        })
    }

    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
        let root = self.root.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || {
            let (file, size) = open_object(&root, &key)?;
            let modified = file.metadata().map_err(map_io)?.modified().ok();
            Ok(BlobStat { size, modified })
        })
        .await
        .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        let root = self.root.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || delete_blocking(&root, &key))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        let root = self.root.clone();
        let keys = keys.to_vec();
        tokio::task::spawn_blocking(move || delete_many_blocking(&root, &keys))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError> {
        let root = self.root.clone();
        let after = after.cloned();
        tokio::task::spawn_blocking(move || list_blocking(&root, after.as_ref(), limit))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn space(&self) -> Result<Option<BlobSpace>, BlobError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            ensure_existing_private_dir(&root)?;
            let stats = nix::sys::statvfs::statvfs(&root)
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            // The block counts are `u32` on macOS and `u64` on Linux.
            #[allow(
                clippy::useless_conversion,
                reason = "fsblkcnt_t and c_ulong are u64 on Linux but narrower on macOS"
            )]
            let (blocks, available, fragment_size) = (
                u64::from(stats.blocks()),
                u64::from(stats.blocks_available()),
                u64::from(stats.fragment_size()),
            );
            Ok(Some(BlobSpace {
                available_bytes: available.saturating_mul(fragment_size),
                total_bytes: blocks.saturating_mul(fragment_size),
            }))
        })
        .await
        .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || read_store_id_at(&open_marker_root(&root)?))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || write_store_id_at(&open_marker_root(&root)?, id))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn copy_to_dir(&self, key: &BlobKey, dest_root: &Path) -> Result<u64, BlobError> {
        let root = self.root.clone();
        let owned_key = key.clone();
        let owned_dest_root = dest_root.to_path_buf();
        let linked =
            tokio::task::spawn_blocking(move || try_hard_link(&root, &owned_key, &owned_dest_root))
                .await
                .map_err(|error| BlobError::Internal(error.to_string()))??;
        match linked {
            HardLink::Copied(size) => Ok(size),
            // Boxed: the streaming copy's buffer makes a large future.
            HardLink::Unsupported => Box::pin(copy_to_dir_streaming(self, key, dest_root)).await,
        }
    }

    async fn presign_get(&self, _key: &BlobKey, _ttl: Duration) -> Result<Option<Url>, BlobError> {
        Ok(None)
    }
}

#[derive(Debug)]
struct LocalStage {
    path: PathBuf,
}

impl Drop for LocalStage {
    fn drop(&mut self) {
        // Synchronous unlink is intentional: this guard also runs when an
        // async stage future is cancelled and cannot await Tokio filesystem IO.
        let _ = fs::remove_file(&self.path);
    }
}

enum HardLink {
    Copied(u64),
    Unsupported,
}

fn initialize_root(root: &Path) -> Result<(), BlobError> {
    ensure_private_dir(root)?;
    let staging = root.join("staging");
    let objects = root.join("sha256");
    ensure_private_dir(&staging)?;
    ensure_private_dir(&objects)?;
    clear_staging(&staging)
}

fn ensure_private_dir(path: &Path) -> Result<(), BlobError> {
    ensure_private_dir_with_created(path).map(|_| ())
}

fn ensure_private_dir_with_created(path: &Path) -> Result<bool, BlobError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => verify_private_dir(path, &metadata).map(|()| false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            match builder.create(path) {
                Ok(()) => {
                    let metadata = fs::symlink_metadata(path).map_err(map_io)?;
                    verify_private_dir(path, &metadata)?;
                    Ok(true)
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(path).map_err(map_io)?;
                    verify_private_dir(path, &metadata).map(|()| false)
                }
                Err(error) => Err(map_io(error)),
            }
        }
        Err(error) => Err(map_io(error)),
    }
}

fn verify_private_dir(path: &Path, metadata: &fs::Metadata) -> Result<(), BlobError> {
    if !metadata.file_type().is_dir() {
        return Err(BlobError::Corrupt(format!(
            "{} is not a real directory",
            path.display()
        )));
    }
    if metadata.uid() != nix::unistd::geteuid().as_raw() {
        return Err(BlobError::Corrupt(format!(
            "{} has the wrong owner",
            path.display()
        )));
    }
    Ok(())
}

fn clear_staging(staging: &Path) -> Result<(), BlobError> {
    let entries = fs::read_dir(staging).map_err(map_io)?;
    for entry in entries {
        let entry = entry.map_err(map_io)?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(map_io)?;
        if metadata.file_type().is_dir() {
            fs::remove_dir_all(path).map_err(map_io)?;
        } else {
            fs::remove_file(path).map_err(map_io)?;
        }
    }
    Ok(())
}

fn create_stage_file(root: &Path) -> Result<(File, LocalStage), BlobError> {
    ensure_private_dir(root)?;
    let staging = root.join("staging");
    ensure_private_dir(&staging)?;
    for _ in 0..16 {
        let id: [u8; 16] = rand::random();
        let path = staging.join(lower_hex(&id));
        let mut options = OpenOptions::new();
        options.write(true).read(true).create_new(true).mode(0o600);
        match options.open(&path) {
            Ok(file) => return Ok((file, LocalStage { path })),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(map_io(error)),
        }
    }
    Err(BlobError::Unavailable(
        "could not allocate a staging file".to_owned(),
    ))
}

const STORE_ID_MARKER: &str = "store_id";
const STORE_ID_MAX_BYTES: usize = 128;

fn open_marker_root(root: &Path) -> Result<File, BlobError> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(root)
        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
    verify_private_dir(root, &directory.metadata().map_err(map_io)?)?;
    Ok(directory)
}

fn read_store_id_at(root: &File) -> Result<Option<StoreId>, BlobError> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match openat(root, STORE_ID_MARKER, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(map_object_open_io(error.into())),
    };
    if !file.metadata().map_err(map_io)?.is_file() {
        return Err(BlobError::Corrupt(
            "store_id is not a regular file".to_owned(),
        ));
    }
    read_marker_contents(file).map(Some)
}

pub(crate) fn read_marker_contents(reader: impl io::Read) -> Result<StoreId, BlobError> {
    let mut contents = Vec::with_capacity(STORE_ID_MAX_BYTES + 1);
    reader
        .take((STORE_ID_MAX_BYTES + 1) as u64)
        .read_to_end(&mut contents)
        .map_err(map_io)?;
    if contents.len() > STORE_ID_MAX_BYTES {
        return Err(BlobError::TooLarge {
            limit: STORE_ID_MAX_BYTES as u64,
        });
    }
    let id = std::str::from_utf8(&contents)
        .map_err(|_| BlobError::Corrupt("store_id is not UTF-8".to_owned()))?;
    id.parse()
        .map_err(|_| BlobError::Corrupt("store_id is not a canonical id".to_owned()))
}

fn write_store_id_at(root: &File, id: StoreId) -> Result<(), BlobError> {
    let recorded = match read_store_id_at(root)? {
        None => {
            if install_store_id(root, id)? {
                Some(id)
            } else {
                read_store_id_at(root)?
            }
        }
        recorded => recorded,
    };
    if recorded != Some(id) {
        return Err(BlobError::Corrupt("store_id does not match".to_owned()));
    }
    root.sync_all().map_err(map_io)
}

pub(crate) fn install_store_id(root: &File, id: StoreId) -> Result<bool, BlobError> {
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
    for _ in 0..16 {
        let random: [u8; 16] = rand::random();
        let name = format!(".store_id.{}", lower_hex(&random));
        let mut file = match openat(root, name.as_str(), flags, Mode::S_IRUSR | Mode::S_IWUSR) {
            Ok(fd) => File::from(fd),
            Err(Errno::EEXIST) => continue,
            Err(error) => return Err(map_io(error.into())),
        };
        let installed = file
            .write_all(id.to_string().as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(map_io)
            .and_then(|()| {
                match linkat(root, name.as_str(), root, STORE_ID_MARKER, AtFlags::empty()) {
                    Ok(()) => Ok(true),
                    Err(Errno::EEXIST) => Ok(false),
                    Err(error) => Err(map_io(error.into())),
                }
            });
        let cleanup = unlinkat(root, name.as_str(), UnlinkatFlags::NoRemoveDir);
        let installed = installed?;
        cleanup.map_err(|error| map_io(error.into()))?;
        return Ok(installed);
    }
    Err(BlobError::Unavailable(
        "could not allocate a temporary marker file".to_owned(),
    ))
}

fn publish_blocking(
    root: &Path,
    key: BlobKey,
    size: u64,
    sha256: String,
    staged: LocalStage,
) -> Result<BlobRef, BlobError> {
    ensure_private_dir(root)?;
    let objects = root.join("sha256");
    ensure_private_dir(&objects)?;
    let shard = objects.join(&key.digest_hex()[..2]);
    if ensure_private_dir_with_created(&shard)? {
        sync_directory(&objects)?;
    }
    let destination = shard.join(key.digest_hex());
    fs::rename(&staged.path, &destination).map_err(map_io)?;
    sync_directory(&shard)?;
    drop(staged);
    Ok(BlobRef { key, size, sha256 })
}

fn open_object(root: &Path, key: &BlobKey) -> Result<(File, u64), BlobError> {
    ensure_existing_private_dir(root)?;
    let objects = root.join("sha256");
    ensure_existing_private_dir(&objects)?;
    let shard = objects.join(&key.digest_hex()[..2]);
    ensure_existing_private_dir(&shard)?;
    let path = shard.join(key.digest_hex());
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC);
    let file = options.open(&path).map_err(map_object_open_io)?;
    let metadata = file.metadata().map_err(map_io)?;
    if !metadata.is_file() {
        return Err(BlobError::Corrupt(
            "blob object is not a regular file".to_owned(),
        ));
    }
    Ok((file, metadata.len()))
}

fn ensure_existing_private_dir(path: &Path) -> Result<(), BlobError> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            BlobError::NotFound
        } else {
            map_io(error)
        }
    })?;
    verify_private_dir(path, &metadata)
}

fn delete_blocking(root: &Path, key: &BlobKey) -> Result<(), BlobError> {
    ensure_existing_private_dir(root).or_else(|error| match error {
        BlobError::NotFound => Ok(()),
        other => Err(other),
    })?;
    let objects = root.join("sha256");
    ensure_existing_private_dir(&objects).or_else(|error| match error {
        BlobError::NotFound => Ok(()),
        other => Err(other),
    })?;
    let shard = objects.join(&key.digest_hex()[..2]);
    ensure_existing_private_dir(&shard).or_else(|error| match error {
        BlobError::NotFound => Ok(()),
        other => Err(other),
    })?;
    let path = shard.join(key.digest_hex());
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            fs::remove_file(path).map_err(map_io)?;
            sync_directory(&shard)
        }
        Ok(_) => Err(BlobError::Corrupt(
            "blob object is not a regular file".to_owned(),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(map_io(error)),
    }
}

fn delete_many_blocking(root: &Path, keys: &[BlobKey]) -> Result<u64, BlobError> {
    let objects = root.join("sha256");
    for directory in [root, objects.as_path()] {
        match ensure_existing_private_dir(directory) {
            Ok(()) => {}
            Err(BlobError::NotFound) => return Ok(0),
            Err(error) => return Err(error),
        }
    }

    let mut touched_shards = BTreeSet::new();
    let mut removed = 0_u64;
    let mut first_error = None;
    for key in keys {
        let shard = objects.join(&key.digest_hex()[..2]);
        match ensure_existing_private_dir(&shard) {
            Ok(()) => {}
            Err(BlobError::NotFound) => continue,
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
                continue;
            }
        }
        let path = shard.join(key.digest_hex());
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => match fs::remove_file(&path) {
                Ok(()) => {
                    removed = removed.saturating_add(1);
                    touched_shards.insert(shard);
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(map_io(error));
                    }
                }
            },
            Ok(_) => {
                if first_error.is_none() {
                    first_error = Some(BlobError::Corrupt(
                        "blob object is not a regular file".to_owned(),
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(map_io(error));
                }
            }
        }
    }

    for shard in touched_shards {
        if let Err(error) = sync_directory(&shard)
            && first_error.is_none()
        {
            first_error = Some(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(removed),
    }
}

fn list_blocking(
    root: &Path,
    after: Option<&BlobKey>,
    limit: u32,
) -> Result<Vec<BlobKey>, BlobError> {
    match ensure_existing_private_dir(root) {
        Ok(()) => {}
        Err(BlobError::NotFound) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let objects = root.join("sha256");
    match ensure_existing_private_dir(&objects) {
        Ok(()) => {}
        Err(BlobError::NotFound) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }

    // Shards are visited in key order, skipping those before `after`, and the
    // walk stops once a whole shard has filled the page, so a page reads
    // only the shards it returns from rather than the whole tree.
    let mut shards = BTreeSet::new();
    for shard_entry in fs::read_dir(&objects).map_err(map_io)? {
        let shard_entry = shard_entry.map_err(map_io)?;
        let shard_path = shard_entry.path();
        let shard_name = shard_entry.file_name();
        let Some(shard) = shard_name.to_str() else {
            warn_unexpected_entry(&shard_path);
            continue;
        };
        if shard.len() != 2 || !is_lower_hex(shard) {
            warn_unexpected_entry(&shard_path);
            continue;
        }
        let shard_metadata = match fs::symlink_metadata(&shard_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                warn_unexpected_entry(&shard_path);
                continue;
            }
            Err(error) => return Err(map_io(error)),
        };
        if !shard_metadata.file_type().is_dir()
            || shard_metadata.uid() != nix::unistd::geteuid().as_raw()
        {
            warn_unexpected_entry(&shard_path);
            continue;
        }
        shards.insert(shard.to_owned());
    }
    let first_shard = after.map(|after| after.digest_hex()[..2].to_owned());
    let limit = limit as usize;
    let mut keys = BTreeSet::new();
    for shard in shards {
        if first_shard
            .as_deref()
            .is_some_and(|first| shard.as_str() < first)
        {
            continue;
        }
        if keys.len() >= limit {
            break;
        }
        let shard_path = objects.join(&shard);
        let shard_meta = match fs::symlink_metadata(&shard_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                warn_unexpected_entry(&shard_path);
                continue;
            }
            Err(error) => return Err(map_io(error)),
        };
        if !shard_meta.file_type().is_dir() || shard_meta.uid() != nix::unistd::geteuid().as_raw() {
            warn_unexpected_entry(&shard_path);
            continue;
        }
        for object_entry in fs::read_dir(&shard_path).map_err(map_io)? {
            let object_entry = object_entry.map_err(map_io)?;
            let object_path = object_entry.path();
            let object_meta = match fs::symlink_metadata(&object_path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    warn_unexpected_entry(&object_path);
                    continue;
                }
                Err(error) => return Err(map_io(error)),
            };
            if !object_meta.file_type().is_file() {
                warn_unexpected_entry(&object_path);
                continue;
            }
            let object_name = object_entry.file_name();
            let Some(digest) = object_name.to_str() else {
                warn_unexpected_entry(&object_path);
                continue;
            };
            if digest.len() != 64 || !is_lower_hex(digest) || !digest.starts_with(&shard) {
                warn_unexpected_entry(&object_path);
                continue;
            }
            let Ok(key) = BlobKey::from_sha256_hex(digest) else {
                warn_unexpected_entry(&object_path);
                continue;
            };
            if after.is_none_or(|after| key > *after) {
                keys.insert(key);
            }
        }
    }
    Ok(keys.into_iter().take(limit).collect())
}

fn try_hard_link(root: &Path, key: &BlobKey, dest_root: &Path) -> Result<HardLink, BlobError> {
    let (source, size) = open_object(root, key)?;
    drop(source);
    ensure_private_dir(dest_root)?;
    let objects_dir = dest_root.join("sha256");
    ensure_private_dir(&objects_dir)?;
    let destination = copy_destination(key, dest_root);
    let parent = destination
        .parent()
        .ok_or_else(|| BlobError::Internal("copy destination had no parent".to_owned()))?;
    ensure_private_dir(parent)?;
    match fs::hard_link(object_path(root, key), &destination) {
        Ok(()) => match verify_copy_sha256(&destination, key, size) {
            Ok(()) => Ok(HardLink::Copied(size)),
            Err(error) => {
                let _ = fs::remove_file(&destination);
                Err(error)
            }
        },
        Err(error) if hard_link_unsupported(&error) => Ok(HardLink::Unsupported),
        Err(error) => Err(map_io(error)),
    }
}

fn object_path(root: &Path, key: &BlobKey) -> PathBuf {
    root.join("sha256")
        .join(&key.digest_hex()[..2])
        .join(key.digest_hex())
}

fn verify_copy_sha256(path: &Path, key: &BlobKey, expected_size: u64) -> Result<(), BlobError> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC);
    let file = options.open(path).map_err(map_object_open_io)?;
    let metadata = file.metadata().map_err(map_io)?;
    if !metadata.is_file() {
        return Err(BlobError::Corrupt(
            "blob object is not a regular file".to_owned(),
        ));
    }
    if metadata.len() != expected_size {
        return Err(BlobError::Corrupt(
            "copied blob size did not match metadata".to_owned(),
        ));
    }
    let mut file = file;
    let mut hasher = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(map_io)?;
        if read == 0 {
            break;
        }
        size = size.saturating_add(read as u64);
        hasher.update(&buffer[..read]);
    }
    if size != expected_size || lower_hex(&hasher.finalize()) != key.digest_hex() {
        return Err(BlobError::Corrupt(
            "copied blob SHA-256 did not match its key".to_owned(),
        ));
    }
    Ok(())
}

fn warn_unexpected_entry(path: &Path) {
    tracing::warn!(entry = %path.display(), "blob.list.unexpected_entry");
}

fn hard_link_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || error.kind() == io::ErrorKind::PermissionDenied
        || error.raw_os_error().is_some_and(|code| {
            code == nix::libc::EXDEV || code == nix::libc::EOPNOTSUPP || code == nix::libc::ENOSYS
        })
}

fn sync_directory(path: &Path) -> Result<(), BlobError> {
    File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(map_io)
}

fn map_object_open_io(error: io::Error) -> BlobError {
    if error.kind() == io::ErrorKind::NotFound {
        BlobError::NotFound
    } else if error.raw_os_error() == Some(nix::libc::ELOOP) {
        BlobError::Corrupt("refused a symbolic link".to_owned())
    } else {
        map_io(error)
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "consumes I/O errors at the backend-neutral error boundary"
)]
fn map_io(error: io::Error) -> BlobError {
    if error.kind() == io::ErrorKind::NotFound {
        BlobError::NotFound
    } else {
        BlobError::Unavailable(error.to_string())
    }
}

fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
