use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read as _, Write as _},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
#[cfg(feature = "conformance")]
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use board_core::StoreId;
use nix::{
    dir::Dir,
    errno::Errno,
    fcntl::{AtFlags, OFlag, openat, renameat},
    sys::stat::{Mode, SFlag, fstatat, mkdirat},
    unistd::{UnlinkatFlags, linkat, unlinkat},
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use url::Url;

use crate::{
    BlobError, BlobKey, BlobObject, BlobPage, BlobReader, BlobRef, BlobSpace, BlobStat, BlobStore,
    Marker, PinnedBlobRoot, Staged,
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
    async fn pin_root(&self) -> Result<Arc<dyn PinnedBlobRoot>, BlobError> {
        let root = self.root.clone();
        let directory = tokio::task::spawn_blocking(move || open_required_root(&root))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))??;
        Ok(Arc::new(LocalPinnedRoot {
            directory: Arc::new(directory),
            publish_lock: Arc::clone(&self.publish_lock),
        }))
    }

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

        file.sync_all().await.map_err(sync_failed)?;
        drop(file);
        let sha256 = lower_hex(&hasher.finalize());
        let staged = Staged::new(size, sha256, head, cleanup);
        Ok(staged)
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        let root = self.root.clone();
        let lock = Arc::clone(&self.publish_lock);
        tokio::task::spawn_blocking(move || {
            ensure_private_dir(&root)?;
            publish_at(&open_root(&root)?, &lock, staged)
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
        tokio::task::spawn_blocking(move || stat_at(&open_root(&root)?, &key))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        let root = self.root.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || match open_root(&root) {
            Ok(root) => delete_at(&root, &key),
            Err(BlobError::NotFound) => Ok(()),
            Err(error) => Err(error),
        })
        .await
        .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        let root = self.root.clone();
        let keys = keys.to_vec();
        tokio::task::spawn_blocking(move || match open_root(&root) {
            Ok(root) => delete_many_at(&root, &keys),
            Err(BlobError::NotFound) => Ok(0),
            Err(error) => Err(error),
        })
        .await
        .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError> {
        let root = self.root.clone();
        let after = after.cloned();
        tokio::task::spawn_blocking(move || match open_root(&root) {
            Ok(root) => list_page_at(&root, after.as_ref(), limit).map(|page| page.keys),
            Err(BlobError::NotFound) => Ok(Vec::new()),
            Err(error) => Err(error),
        })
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
        tokio::task::spawn_blocking(move || read_store_id_at(&open_required_root(&root)?))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || write_store_id_at(&open_required_root(&root)?, id))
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
struct LocalPinnedRoot {
    directory: Arc<File>,
    publish_lock: Arc<Mutex<()>>,
}

impl LocalPinnedRoot {
    async fn run<ResultType: Send + 'static>(
        &self,
        operation: impl FnOnce(&File) -> Result<ResultType, BlobError> + Send + 'static,
    ) -> Result<ResultType, BlobError> {
        let directory = Arc::clone(&self.directory);
        tokio::task::spawn_blocking(move || operation(&directory))
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))?
    }
}

#[async_trait]
impl PinnedBlobRoot for LocalPinnedRoot {
    async fn confirm_marker(&self, expected: StoreId) -> Result<Marker, BlobError> {
        self.run(move |root| confirm_marker_at(root, expected))
            .await
    }

    async fn install_marker(&self, id: StoreId) -> Result<(), BlobError> {
        self.run(move |root| install_marker_at(root, id)).await
    }

    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        self.run(read_store_id_at).await
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        self.run(move |root| write_store_id_at(root, id)).await
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        let key = key.clone();
        self.run(move |root| delete_at(root, &key)).await
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        let keys = keys.to_vec();
        self.run(move |root| delete_many_at(root, &keys)).await
    }

    async fn list_page(&self, after: Option<&BlobKey>, limit: u32) -> Result<BlobPage, BlobError> {
        let after = after.cloned();
        self.run(move |root| list_page_at(root, after.as_ref(), limit))
            .await
    }

    async fn list_group(&self, after: Option<&BlobKey>) -> Result<BlobPage, BlobError> {
        let after = after.cloned();
        self.run(move |root| list_group_at(root, after.as_ref()))
            .await
    }

    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
        let key = key.clone();
        self.run(move |root| stat_at(root, &key)).await
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        let lock = Arc::clone(&self.publish_lock);
        self.run(move |root| publish_at(root, &lock, staged)).await
    }
}

#[derive(Debug)]
struct LocalStage {
    directory: File,
    name: String,
}

impl Drop for LocalStage {
    fn drop(&mut self) {
        // Synchronous unlink is intentional: this guard also runs when an
        // async stage future is cancelled and cannot await Tokio filesystem IO.
        let _ = unlinkat(
            &self.directory,
            self.name.as_str(),
            UnlinkatFlags::NoRemoveDir,
        );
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
    let (directory, _) = ensure_dir_at(&open_root(root)?, "staging")?;
    let flags = OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
    for _ in 0..16 {
        let id: [u8; 16] = rand::random();
        let name = lower_hex(&id);
        match openat(
            &directory,
            name.as_str(),
            flags,
            Mode::S_IRUSR | Mode::S_IWUSR,
        ) {
            Ok(fd) => return Ok((File::from(fd), LocalStage { directory, name })),
            Err(Errno::EEXIST) => {}
            Err(error) => return Err(map_io(error.into())),
        }
    }
    Err(BlobError::Unavailable(
        "could not allocate a staging file".to_owned(),
    ))
}

const STORE_ID_MARKER: &str = "store_id";
const STORE_ID_MAX_BYTES: usize = 128;

fn open_root(root: &Path) -> Result<File, BlobError> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW | nix::libc::O_CLOEXEC)
        .open(root)
        .map_err(map_directory_open)?;
    verify_private_dir(root, &directory.metadata().map_err(map_io)?)?;
    Ok(directory)
}

fn open_required_root(root: &Path) -> Result<File, BlobError> {
    open_root(root).map_err(|error| match error {
        BlobError::NotFound => BlobError::Unavailable("blob root cannot be opened".to_owned()),
        other => other,
    })
}

fn open_dir_at(parent: &File, name: &str) -> Result<File, BlobError> {
    open_dir_at_with(parent, name, map_directory_open)
}

fn open_dir_at_with(
    parent: &File,
    name: &str,
    map_open_error: impl FnOnce(io::Error) -> BlobError,
) -> Result<File, BlobError> {
    let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let directory = File::from(
        openat(parent, name, flags, Mode::empty()).map_err(|error| map_open_error(error.into()))?,
    );
    verify_private_dir(Path::new(name), &directory.metadata().map_err(map_io)?)?;
    Ok(directory)
}

fn ensure_dir_at(parent: &File, name: &str) -> Result<(File, bool), BlobError> {
    match open_dir_at(parent, name) {
        Ok(directory) => return Ok((directory, false)),
        Err(BlobError::NotFound) => {}
        Err(error) => return Err(error),
    }
    let created = match mkdirat(parent, name, Mode::S_IRWXU) {
        Ok(()) => true,
        Err(Errno::EEXIST) => false,
        Err(error) => return Err(map_io(error.into())),
    };
    Ok((open_dir_at(parent, name)?, created))
}

const EMPTY_MARKER_GRACE: Duration = Duration::from_secs(30);

fn open_marker_at(root: &File) -> Result<Option<(File, fs::Metadata)>, BlobError> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match openat(root, STORE_ID_MARKER, flags, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::ENOENT) => return Ok(None),
        Err(error) => return Err(map_object_open_io(error.into())),
    };
    let metadata = file.metadata().map_err(map_io)?;
    if !metadata.is_file() {
        return Err(BlobError::Corrupt(
            "store_id is not a regular file".to_owned(),
        ));
    }
    Ok(Some((file, metadata)))
}

fn marker_is_fresh(metadata: &fs::Metadata) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_none_or(|age| age < EMPTY_MARKER_GRACE)
}

fn read_store_id_at(root: &File) -> Result<Option<StoreId>, BlobError> {
    let Some((file, metadata)) = open_marker_at(root)? else {
        return Ok(None);
    };
    if metadata.len() == 0 && !marker_is_fresh(&metadata) {
        return Err(BlobError::Corrupt("store_id is empty".to_owned()));
    }
    read_marker_contents(file)?
        .ok_or_else(|| BlobError::Unavailable("marker is empty".to_owned()))
        .map(Some)
}

fn confirm_marker_at(root: &File, expected: StoreId) -> Result<Marker, BlobError> {
    let Some((file, metadata)) = open_marker_at(root)? else {
        return Ok(Marker::Absent);
    };
    let Some(id) = read_marker_contents(&file)? else {
        return Ok(Marker::Empty {
            fresh: marker_is_fresh(&metadata),
        });
    };
    if id != expected {
        return Ok(Marker::Present(id));
    }
    #[cfg(feature = "conformance")]
    run_marker_parse_hook(root);
    sync_marker(root, &file)?;
    root.sync_all().map_err(sync_failed)?;
    Ok(Marker::Present(id))
}

pub(crate) fn read_marker_contents(reader: impl io::Read) -> Result<Option<StoreId>, BlobError> {
    let mut contents = Vec::with_capacity(STORE_ID_MAX_BYTES + 1);
    reader
        .take((STORE_ID_MAX_BYTES + 1) as u64)
        .read_to_end(&mut contents)
        .map_err(map_io)?;
    if contents.is_empty() {
        return Ok(None);
    }
    if contents.len() > STORE_ID_MAX_BYTES {
        return Err(BlobError::TooLarge {
            limit: STORE_ID_MAX_BYTES as u64,
        });
    }
    let id = std::str::from_utf8(&contents)
        .map_err(|_| BlobError::Corrupt("store_id is not UTF-8".to_owned()))?;
    id.parse()
        .map(Some)
        .map_err(|_| BlobError::Corrupt("store_id is not a canonical id".to_owned()))
}

fn install_marker_at(root: &File, id: StoreId) -> Result<(), BlobError> {
    install_store_id(root, id).map(|_| ())
}

fn write_store_id_at(root: &File, id: StoreId) -> Result<(), BlobError> {
    let marker = match confirm_marker_at(root, id)? {
        Marker::Absent => {
            install_marker_at(root, id)?;
            confirm_marker_at(root, id)?
        }
        marker => marker,
    };
    match marker {
        Marker::Present(recorded) if recorded == id => Ok(()),
        Marker::Empty { fresh: true } => Err(BlobError::Unavailable("marker is empty".to_owned())),
        _ => Err(BlobError::Corrupt("store_id does not match".to_owned())),
    }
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
        let written = write_marker(&mut file, id);
        let installed = written.and_then(|()| match link_marker(root, &name) {
            Ok(()) => Ok(true),
            Err(Errno::EEXIST) => Ok(false),
            Err(error) if hard_link_unsupported(&io::Error::from(error)) => {
                install_store_id_direct(root, id, flags)
            }
            Err(error) => Err(map_io(error.into())),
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

fn write_marker(file: &mut File, id: StoreId) -> Result<(), BlobError> {
    file.write_all(id.to_string().as_bytes()).map_err(map_io)?;
    file.sync_all().map_err(sync_failed)
}

fn install_store_id_direct(root: &File, id: StoreId, flags: OFlag) -> Result<bool, BlobError> {
    let mut file = match openat(root, STORE_ID_MARKER, flags, Mode::S_IRUSR | Mode::S_IWUSR) {
        Ok(fd) => File::from(fd),
        Err(Errno::EEXIST) => return Ok(false),
        Err(error) => return Err(map_io(error.into())),
    };
    let bytes = id.to_string();
    let written = match file.write(&bytes.as_bytes()[..marker_write_len(root, bytes.len())]) {
        Ok(written) if written == bytes.len() => Ok(()),
        Ok(_) => Err(BlobError::Unavailable("marker write was short".to_owned())),
        Err(error) => Err(map_io(error)),
    };
    if let Err(error) = written {
        let _ = unlinkat(root, STORE_ID_MARKER, UnlinkatFlags::NoRemoveDir);
        return Err(error);
    }
    sync_marker(root, &file)?;
    Ok(true)
}

fn sync_marker(root: &File, file: &File) -> Result<(), BlobError> {
    let synced = if marker_sync_failure_injected(root) {
        Err(io::Error::other("injected marker sync failure"))
    } else {
        file.sync_all()
    };
    synced.map_err(sync_failed)
}

#[cfg(feature = "conformance")]
fn link_marker(root: &File, name: &str) -> Result<(), Errno> {
    if let Ok(metadata) = root.metadata()
        && let Ok(mut links) = UNSUPPORTED_LINKS.lock()
        && let Entry::Occupied(mut entry) = links.entry((metadata.dev(), metadata.ino()))
    {
        *entry.get_mut() -= 1;
        if *entry.get() == 0 {
            entry.remove();
        }
        return Err(Errno::EOPNOTSUPP);
    }
    linkat(root, name, root, STORE_ID_MARKER, AtFlags::empty())
}

#[cfg(not(feature = "conformance"))]
fn link_marker(root: &File, name: &str) -> Result<(), Errno> {
    linkat(root, name, root, STORE_ID_MARKER, AtFlags::empty())
}

fn publish_at(root: &File, lock: &Mutex<()>, staged: Staged) -> Result<BlobRef, BlobError> {
    let (size, sha256, staged) = staged.into_backend::<LocalStage>()?;
    let key = BlobKey::from_sha256_hex(&sha256)?;
    let _guard = lock
        .lock()
        .map_err(|_| BlobError::Internal("publish lock poisoned".to_owned()))?;
    let (objects, _) = ensure_dir_at(root, "sha256")?;
    let (shard, created) = ensure_dir_at(&objects, &key.digest_hex()[..2])?;
    if created {
        objects.sync_all().map_err(sync_failed)?;
    }
    renameat(
        &staged.directory,
        staged.name.as_str(),
        &shard,
        key.digest_hex(),
    )
    .map_err(|error| map_io(error.into()))?;
    shard.sync_all().map_err(sync_failed)?;
    Ok(BlobRef { key, size, sha256 })
}

fn open_object(root: &Path, key: &BlobKey) -> Result<(File, u64), BlobError> {
    open_object_at(&open_root(root)?, key)
}

fn open_object_at(root: &File, key: &BlobKey) -> Result<(File, u64), BlobError> {
    let objects = open_dir_at(root, "sha256")?;
    let shard = open_dir_at(&objects, &key.digest_hex()[..2])?;
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = File::from(
        openat(&shard, key.digest_hex(), flags, Mode::empty())
            .map_err(|error| map_object_open_io(error.into()))?,
    );
    let metadata = file.metadata().map_err(map_io)?;
    if !metadata.is_file() {
        return Err(BlobError::Corrupt(
            "blob object is not a regular file".to_owned(),
        ));
    }
    Ok((file, metadata.len()))
}

fn stat_at(root: &File, key: &BlobKey) -> Result<BlobStat, BlobError> {
    let (file, size) = open_object_at(root, key)?;
    let modified = file.metadata().map_err(map_io)?.modified().ok();
    Ok(BlobStat { size, modified })
}

fn ensure_existing_private_dir(path: &Path) -> Result<(), BlobError> {
    verify_private_dir(path, &fs::symlink_metadata(path).map_err(map_io)?)
}

fn check_regular_at<Name: nix::NixPath + ?Sized>(
    directory: &File,
    name: &Name,
    map_error: fn(io::Error) -> BlobError,
) -> Result<(), BlobError> {
    let metadata = fstatat(directory, name, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|error| map_error(error.into()))?;
    if SFlag::from_bits_truncate(metadata.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
        return Err(BlobError::Corrupt(
            "blob object is not a regular file".to_owned(),
        ));
    }
    Ok(())
}

fn delete_leaf_at(shard: &File, digest: &str) -> Result<bool, BlobError> {
    match check_regular_at(shard, digest, map_io) {
        Ok(()) => {
            #[cfg(feature = "conformance")]
            {
                let hook = LEAF_CHECK_HOOKS
                    .lock()
                    .ok()
                    .and_then(|mut hooks| hooks.remove(digest));
                if let Some(hook) = hook {
                    hook();
                }
            }
            match unlinkat(shard, digest, UnlinkatFlags::NoRemoveDir) {
                Ok(()) => Ok(true),
                Err(Errno::ENOENT) => Ok(false),
                Err(error) => Err(map_io(error.into())),
            }
        }
        Err(BlobError::NotFound) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(feature = "conformance")]
type LeafCheckHook = Box<dyn FnOnce() + Send>;

#[cfg(feature = "conformance")]
static LEAF_CHECK_HOOKS: LazyLock<Mutex<HashMap<String, LeafCheckHook>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(feature = "conformance")]
/// Registers a hook that runs after the next leaf check for this digest.
pub fn after_leaf_check(digest_hex: &str, hook: impl FnOnce() + Send + 'static) {
    if let Ok(mut hooks) = LEAF_CHECK_HOOKS.lock() {
        hooks.insert(digest_hex.to_owned(), Box::new(hook));
    }
}

#[cfg(feature = "conformance")]
type DirectoryKey = (u64, u64);

#[cfg(feature = "conformance")]
static SHARD_OPEN_FAILURES: LazyLock<Mutex<Vec<(DirectoryKey, String)>>> =
    LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
/// Fails the next listing open of `shard` under this root with an I/O error.
pub fn fail_next_shard_open(path: &Path, shard: &str) {
    if let Ok(metadata) = fs::metadata(path)
        && let Ok(mut failures) = SHARD_OPEN_FAILURES.lock()
    {
        failures.push(((metadata.dev(), metadata.ino()), shard.to_owned()));
    }
}

#[cfg(feature = "conformance")]
fn take_shard_open_failure(root: &File, shard: &str) -> bool {
    let Ok(metadata) = root.metadata() else {
        return false;
    };
    let wanted = ((metadata.dev(), metadata.ino()), shard.to_owned());
    let Ok(mut failures) = SHARD_OPEN_FAILURES.lock() else {
        return false;
    };
    let found = failures.iter().position(|failure| *failure == wanted);
    found.map(|index| failures.remove(index)).is_some()
}

#[cfg(feature = "conformance")]
type MarkerParseHook = Box<dyn FnOnce() + Send>;

#[cfg(feature = "conformance")]
static MARKER_PARSE_HOOKS: LazyLock<Mutex<HashMap<DirectoryKey, MarkerParseHook>>> =
    LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
/// Registers a hook that runs after the next matching marker parse for this root.
pub fn after_marker_parse(path: &Path, hook: impl FnOnce() + Send + 'static) {
    if let Ok(metadata) = fs::metadata(path)
        && let Ok(mut hooks) = MARKER_PARSE_HOOKS.lock()
    {
        hooks.insert((metadata.dev(), metadata.ino()), Box::new(hook));
    }
}

#[cfg(feature = "conformance")]
fn run_marker_parse_hook(root: &File) {
    let hook = root.metadata().ok().and_then(|metadata| {
        MARKER_PARSE_HOOKS
            .lock()
            .ok()?
            .remove(&(metadata.dev(), metadata.ino()))
    });
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(feature = "conformance")]
type DirectorySyncs = HashMap<DirectoryKey, (u64, u64)>;

#[cfg(feature = "conformance")]
static DIRECTORY_SYNCS: LazyLock<Mutex<DirectorySyncs>> = LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
static SHARD_READS: LazyLock<Mutex<HashMap<DirectoryKey, u64>>> = LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
static DIRECTORY_SYNC_FAILURES: LazyLock<Mutex<BTreeSet<DirectoryKey>>> =
    LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
static UNSUPPORTED_LINKS: LazyLock<Mutex<HashMap<DirectoryKey, u32>>> =
    LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
static MARKER_SYNC_FAILURES: LazyLock<Mutex<BTreeSet<DirectoryKey>>> =
    LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
static SHORT_MARKER_WRITES: LazyLock<Mutex<BTreeSet<DirectoryKey>>> = LazyLock::new(Mutex::default);

#[cfg(feature = "conformance")]
static SYNC_CLOCK: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "conformance")]
pub fn fail_directory_sync(path: &Path) {
    if let Ok(metadata) = fs::metadata(path)
        && let Ok(mut failures) = DIRECTORY_SYNC_FAILURES.lock()
    {
        failures.insert((metadata.dev(), metadata.ino()));
    }
}

#[cfg(feature = "conformance")]
pub fn links_unsupported(path: &Path, times: u32) {
    if let Ok(metadata) = fs::metadata(path)
        && let Ok(mut links) = UNSUPPORTED_LINKS.lock()
    {
        let key = (metadata.dev(), metadata.ino());
        if times == 0 {
            links.remove(&key);
        } else {
            links.insert(key, times);
        }
    }
}

#[cfg(feature = "conformance")]
pub fn fail_marker_sync(path: &Path) {
    set_marker_hook(path, &MARKER_SYNC_FAILURES);
}

#[cfg(feature = "conformance")]
pub fn short_marker_write(path: &Path) {
    set_marker_hook(path, &SHORT_MARKER_WRITES);
}

#[cfg(feature = "conformance")]
fn set_marker_hook(path: &Path, entries: &Mutex<BTreeSet<DirectoryKey>>) {
    if let Ok(metadata) = fs::metadata(path)
        && let Ok(mut entries) = entries.lock()
    {
        entries.insert((metadata.dev(), metadata.ino()));
    }
}

#[cfg(feature = "conformance")]
fn take_marker_hook(root: &File, entries: &Mutex<BTreeSet<DirectoryKey>>) -> bool {
    root.metadata().is_ok_and(|metadata| {
        entries
            .lock()
            .is_ok_and(|mut entries| entries.remove(&(metadata.dev(), metadata.ino())))
    })
}

#[cfg(feature = "conformance")]
fn marker_sync_failure_injected(root: &File) -> bool {
    take_marker_hook(root, &MARKER_SYNC_FAILURES)
}

#[cfg(not(feature = "conformance"))]
fn marker_sync_failure_injected(_root: &File) -> bool {
    false
}

#[cfg(feature = "conformance")]
fn marker_write_len(root: &File, len: usize) -> usize {
    if take_marker_hook(root, &SHORT_MARKER_WRITES) {
        len / 2
    } else {
        len
    }
}

#[cfg(not(feature = "conformance"))]
fn marker_write_len(_root: &File, len: usize) -> usize {
    len
}

#[cfg(feature = "conformance")]
/// Returns the number of successful delete directory syncs for the path.
pub fn directory_syncs(path: &Path) -> u64 {
    directory_sync_stats(path).0
}

#[cfg(feature = "conformance")]
/// Returns the number of shard reads for this root.
pub fn shard_reads(path: &Path) -> u64 {
    let Ok(metadata) = fs::metadata(path) else {
        return 0;
    };
    SHARD_READS
        .lock()
        .ok()
        .and_then(|counts| counts.get(&(metadata.dev(), metadata.ino())).copied())
        .unwrap_or_default()
}

#[cfg(feature = "conformance")]
pub fn sync_clock() -> u64 {
    SYNC_CLOCK.load(Ordering::Relaxed)
}

#[cfg(feature = "conformance")]
pub fn last_directory_sync(path: &Path) -> u64 {
    directory_sync_stats(path).1
}

#[cfg(feature = "conformance")]
fn directory_sync_stats(path: &Path) -> (u64, u64) {
    let Ok(metadata) = fs::metadata(path) else {
        return (0, 0);
    };
    DIRECTORY_SYNCS
        .lock()
        .ok()
        .and_then(|counts| counts.get(&(metadata.dev(), metadata.ino())).copied())
        .unwrap_or_default()
}

#[cfg(feature = "conformance")]
fn sync_failure_injected(directory: &File) -> bool {
    directory.metadata().is_ok_and(|metadata| {
        DIRECTORY_SYNC_FAILURES
            .lock()
            .is_ok_and(|mut failures| failures.remove(&(metadata.dev(), metadata.ino())))
    })
}

#[cfg(not(feature = "conformance"))]
fn sync_failure_injected(_directory: &File) -> bool {
    false
}

fn sync_directory(directory: &File) -> Result<(), BlobError> {
    let synced = if sync_failure_injected(directory) {
        Err(io::ErrorKind::NotFound.into())
    } else {
        directory.sync_all()
    };
    synced.map_err(sync_failed)?;
    #[cfg(feature = "conformance")]
    if let Ok(metadata) = directory.metadata()
        && let Ok(mut counts) = DIRECTORY_SYNCS.lock()
    {
        let (count, last) = counts.entry((metadata.dev(), metadata.ino())).or_default();
        *count += 1;
        *last = SYNC_CLOCK.fetch_add(1, Ordering::Relaxed) + 1;
    }
    Ok(())
}

fn sync_levels(levels: &[&File]) -> Result<(), BlobError> {
    let mut first_error = None;
    for directory in levels {
        if let Err(error) = sync_directory(directory) {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn delete_at(root: &File, key: &BlobKey) -> Result<(), BlobError> {
    let objects = match open_dir_at(root, "sha256") {
        Ok(objects) => objects,
        Err(BlobError::NotFound) => return sync_directory(root),
        Err(error) => return Err(error),
    };
    let shard = match open_dir_at(&objects, &key.digest_hex()[..2]) {
        Ok(shard) => shard,
        Err(BlobError::NotFound) => return sync_levels(&[&objects, root]),
        Err(error) => return Err(error),
    };
    if delete_leaf_at(&shard, key.digest_hex())? {
        sync_directory(&shard)
    } else {
        sync_levels(&[&shard, &objects, root])
    }
}

fn delete_many_at(root: &File, keys: &[BlobKey]) -> Result<u64, BlobError> {
    let objects = match open_dir_at(root, "sha256") {
        Ok(objects) => objects,
        Err(BlobError::NotFound) => {
            sync_directory(root)?;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    let mut groups = BTreeMap::<&str, Vec<&str>>::new();
    for key in keys {
        groups
            .entry(&key.digest_hex()[..2])
            .or_default()
            .push(key.digest_hex());
    }
    let mut removed = 0_u64;
    let mut first_error = None;
    let mut absent_level = false;
    for (name, digests) in groups {
        let shard = match open_dir_at(&objects, name) {
            Ok(shard) => shard,
            Err(BlobError::NotFound) => {
                absent_level = true;
                continue;
            }
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        let mut needs_sync = false;
        for digest in digests {
            match delete_leaf_at(&shard, digest) {
                Ok(was_removed) => {
                    removed = removed.saturating_add(u64::from(was_removed));
                    needs_sync = true;
                    absent_level |= !was_removed;
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if needs_sync && let Err(error) = sync_directory(&shard) {
            first_error.get_or_insert(error);
        }
    }
    if absent_level && let Err(error) = sync_levels(&[&objects, root]) {
        first_error.get_or_insert(error);
    }
    first_error.map_or(Ok(removed), Err)
}

fn list_page_at(root: &File, after: Option<&BlobKey>, limit: u32) -> Result<BlobPage, BlobError> {
    let objects = match open_dir_at(root, "sha256") {
        Ok(objects) => objects,
        Err(BlobError::NotFound) => return Ok(BlobPage::default()),
        Err(error) => return Err(error),
    };
    let first_shard = after.map(|key| &key.digest_hex()[..2]);
    let keep = |name: &str| first_shard.is_none_or(|first| name >= first);
    let limit = limit as usize;
    let mut keys = BTreeSet::new();
    let mut skipped = false;
    let mut unexpected = 0;
    for name in list_shards_at(&objects, keep, &mut unexpected)? {
        if keys.len() >= limit {
            break;
        }
        let shard = match open_dir_at_with(&objects, &name, map_listing_directory_open) {
            Ok(shard) => shard,
            Err(BlobError::Corrupt(message)) if message == SHARD_NOT_ACCESSIBLE => {
                tracing::warn!("blob.list.shard_not_accessible");
                skipped = true;
                continue;
            }
            Err(error @ (BlobError::NotFound | BlobError::Corrupt(_))) => {
                warn_unexpected_entry();
                skipped |= matches!(error, BlobError::Corrupt(_));
                if matches!(error, BlobError::Corrupt(message) if message == INVALID_BLOB_DIRECTORY)
                {
                    unexpected += 1;
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        skipped |= list_shard_at(&shard, &name, after, &mut keys, &mut unexpected)?;
    }
    Ok(BlobPage {
        keys: keys.into_iter().take(limit).collect(),
        skipped,
        unexpected,
    })
}

fn list_group_at(root: &File, after: Option<&BlobKey>) -> Result<BlobPage, BlobError> {
    let objects = match open_dir_at(root, "sha256") {
        Ok(objects) => objects,
        Err(BlobError::NotFound) => return Ok(BlobPage::default()),
        Err(error) => return Err(error),
    };
    let first_shard = after.map(|key| &key.digest_hex()[..2]);
    let keep = |name: &str| first_shard.is_none_or(|first| name > first);
    let mut page = BlobPage::default();
    let mut top = 0;
    let shards = list_shards_at(&objects, keep, &mut top)?;
    if after.is_none() {
        page.unexpected = top;
    }
    for name in shards {
        let opened = open_dir_at_with(&objects, &name, map_listing_directory_open);
        #[cfg(feature = "conformance")]
        let opened = if take_shard_open_failure(root, &name) {
            Err(map_io(io::Error::other("injected shard open failure")))
        } else {
            opened
        };
        let shard = match opened {
            Ok(shard) => shard,
            Err(BlobError::Corrupt(message)) if message == SHARD_NOT_ACCESSIBLE => {
                tracing::warn!("blob.list.shard_not_accessible");
                page.skipped = true;
                continue;
            }
            Err(BlobError::Corrupt(message)) if message == INVALID_BLOB_DIRECTORY => {
                warn_unexpected_entry();
                page.unexpected += 1;
                continue;
            }
            Err(BlobError::Corrupt(_)) => {
                warn_unexpected_entry();
                page.skipped = true;
                continue;
            }
            Err(BlobError::NotFound) => continue,
            Err(_) => {
                tracing::warn!("blob.list.shard_not_readable");
                page.skipped = true;
                continue;
            }
        };
        #[cfg(feature = "conformance")]
        if let Ok(metadata) = root.metadata()
            && let Ok(mut counts) = SHARD_READS.lock()
        {
            *counts.entry((metadata.dev(), metadata.ino())).or_default() += 1;
        }
        let mut keys = BTreeSet::new();
        page.skipped |= list_shard_at(&shard, &name, None, &mut keys, &mut page.unexpected)?;
        if !keys.is_empty() {
            page.keys = keys.into_iter().collect();
            break;
        }
    }
    Ok(page)
}

fn list_shards_at(
    objects: &File,
    keep: impl Fn(&str) -> bool,
    unexpected: &mut u64,
) -> Result<BTreeSet<String>, BlobError> {
    let mut stream = Dir::from_fd(objects.try_clone().map_err(map_io)?.into())
        .map_err(|error| map_io(error.into()))?;
    let mut shards = BTreeSet::new();
    for entry in stream.iter() {
        let entry = entry.map_err(|error| map_io(error.into()))?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        match name.to_str() {
            Ok(name) if name.len() == 2 && is_lower_hex(name) => {
                if keep(name) {
                    shards.insert(name.to_owned());
                }
            }
            _ => {
                warn_unexpected_entry();
                *unexpected += 1;
            }
        }
    }
    Ok(shards)
}

fn list_shard_at(
    shard: &File,
    name: &str,
    after: Option<&BlobKey>,
    keys: &mut BTreeSet<BlobKey>,
    unexpected: &mut u64,
) -> Result<bool, BlobError> {
    let stream = shard
        .try_clone()
        .ok()
        .and_then(|shard| Dir::from_fd(shard.into()).ok());
    let Some(mut stream) = stream else {
        tracing::warn!("blob.list.shard_not_readable");
        return Ok(true);
    };
    let mut skipped = false;
    for entry in stream.iter() {
        let Ok(entry) = entry else {
            tracing::warn!("blob.list.shard_not_readable");
            skipped = true;
            break;
        };
        let leaf = entry.file_name();
        if matches!(leaf.to_bytes(), b"." | b"..") {
            continue;
        }
        let Some(digest) = leaf.to_str().ok().filter(|digest| {
            digest.len() == 64 && digest.starts_with(name) && is_lower_hex(digest)
        }) else {
            warn_unexpected_entry();
            *unexpected += 1;
            continue;
        };
        match check_regular_at(shard, leaf, map_listing_leaf_check) {
            Ok(()) => {
                let key = BlobKey::from_sha256_hex(digest)?;
                if after.is_none_or(|after| key > *after) {
                    keys.insert(key);
                }
            }
            Err(BlobError::Corrupt(message)) if message == SHARD_NOT_ACCESSIBLE => {
                tracing::warn!("blob.list.shard_not_accessible");
                skipped = true;
            }
            Err(BlobError::NotFound) => warn_unexpected_entry(),
            Err(BlobError::Corrupt(_)) => {
                warn_unexpected_entry();
                *unexpected += 1;
            }
            Err(_) => {
                warn_unexpected_entry();
                skipped = true;
            }
        }
    }
    Ok(skipped)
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

fn warn_unexpected_entry() {
    tracing::warn!("blob.list.unexpected_entry");
}

fn hard_link_unsupported(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::Unsupported
        || error.kind() == io::ErrorKind::PermissionDenied
        || error.raw_os_error().is_some_and(|code| {
            code == nix::libc::EXDEV || code == nix::libc::EOPNOTSUPP || code == nix::libc::ENOSYS
        })
}

const INVALID_BLOB_DIRECTORY: &str = "blob directory is not valid";

fn map_directory_open(error: io::Error) -> BlobError {
    match error.raw_os_error() {
        Some(nix::libc::ENOTDIR | nix::libc::ELOOP) => {
            BlobError::Corrupt(INVALID_BLOB_DIRECTORY.to_owned())
        }
        _ => map_io(error),
    }
}

const SHARD_NOT_ACCESSIBLE: &str = "blob shard is not accessible";

fn map_listing_directory_open(error: io::Error) -> BlobError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        BlobError::Corrupt(SHARD_NOT_ACCESSIBLE.to_owned())
    } else {
        map_directory_open(error)
    }
}

fn map_listing_leaf_check(error: io::Error) -> BlobError {
    if error.kind() == io::ErrorKind::PermissionDenied {
        BlobError::Corrupt(SHARD_NOT_ACCESSIBLE.to_owned())
    } else {
        map_io(error)
    }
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

#[expect(
    clippy::needless_pass_by_value,
    reason = "consumes I/O errors at the backend-neutral error boundary"
)]
fn sync_failed(error: io::Error) -> BlobError {
    BlobError::Unavailable(error.to_string())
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
