//! Backend-neutral checks for the [`BlobStore`](crate::BlobStore) contract.

use std::{path::PathBuf, sync::Arc, time::Duration};

use board_core::StoreId;
use sha2::Digest as _;
use tokio::{io::AsyncReadExt, sync::oneshot};

use crate::{
    BlobError, BlobKey, BlobRef, BlobStore, DeleteOutcome, Generation, PublishOutcome, Staged,
};

/// Verifies content, size, and digest across a publish/get round trip.
pub async fn round_trip_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let content = b"board blob conformance round trip";
    let mut body = content.as_slice();
    let staged = store.stage(&mut body, 1024).await?;
    assert_eq!(staged.size(), content.len() as u64);
    assert_eq!(staged.head(), content);
    assert_eq!(
        staged.sha256(),
        "17573c63aef910cb2eeef4be060c09e67582b3eede10c812265f56fa2da79185"
    );
    let reference = store.publish(staged).await?;
    assert_eq!(reference.size, content.len() as u64);
    assert_eq!(
        reference.key.as_str(),
        "sha256/17573c63aef910cb2eeef4be060c09e67582b3eede10c812265f56fa2da79185"
    );
    assert_eq!(
        reference.sha256,
        "17573c63aef910cb2eeef4be060c09e67582b3eede10c812265f56fa2da79185"
    );
    assert_eq!(store.stat(&reference.key).await?.size, content.len() as u64);

    let mut object = store.get(&reference.key).await?;
    let mut actual = Vec::new();
    object
        .reader
        .read_to_end(&mut actual)
        .await
        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
    assert_eq!(actual, content);
    Ok(())
}

/// Verifies publishing identical content twice leaves one listed object.
pub async fn dedup_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let content = b"deduplicate this blob";
    let mut first_body = content.as_slice();
    let first = store.stage(&mut first_body, 1024).await?;
    let first = store.publish(first).await?;
    let mut second_body = content.as_slice();
    let second = store.stage(&mut second_body, 1024).await?;
    let second = store.publish(second).await?;
    assert_eq!(first.key, second.key);
    assert_eq!(store.list(None, 10).await?, vec![first.key]);
    Ok(())
}

/// Verifies that create-only publish reuses a matching object and generation.
pub async fn create_only_publish_contract(store: &dyn BlobStore) -> Result<(), BlobError> {
    let bytes = b"create only";
    let (blob, generation) = publish_created(store, bytes).await?;
    let (stat, observed_generation) = store.stat_generation(&blob.key).await?;
    assert_eq!(observed_generation, generation);
    assert_eq!(stat.size, bytes.len() as u64);
    assert_eq!(
        store.publish_new(stage_bytes(store, bytes).await?).await?,
        PublishOutcome::Existed { blob, generation }
    );
    Ok(())
}

/// Verifies that two empty workspaces on one backend do not share objects.
pub async fn workspace_isolation_contract(
    first: &dyn BlobStore,
    second: &dyn BlobStore,
) -> Result<(), BlobError> {
    let bytes = b"same content in two workspaces";
    let (blob, first_generation) = publish_created(first, bytes).await?;
    let key = &blob.key;
    assert_eq!(second.stat_generation(key).await, Err(BlobError::NotFound));
    assert!(matches!(second.get(key).await, Err(BlobError::NotFound)));
    assert_eq!(
        second.delete_if_generation(key, first_generation).await?,
        DeleteOutcome::Gone
    );

    let (second_blob, second_generation) = publish_created(second, bytes).await?;
    assert_eq!(second_blob, blob);
    assert_eq!(second.stat_generation(key).await?.1, second_generation);
    assert_eq!(read_bytes(second, key).await?, bytes);
    assert_eq!(
        second.delete_if_generation(key, second_generation).await?,
        DeleteOutcome::Deleted
    );
    assert_eq!(second.stat_generation(key).await, Err(BlobError::NotFound));
    assert_eq!(first.stat_generation(key).await?.1, first_generation);
    assert_eq!(read_bytes(first, key).await?, bytes);
    Ok(())
}

/// Verifies a retry after the backend writes the object but reports a timeout.
/// The harness must inject that fault for the first publish in an empty workspace.
pub async fn uncertain_publish_contract(store: &dyn BlobStore) -> Result<(), BlobError> {
    let bytes = b"publish before timeout";
    let blob = publish_with_timeout(store, bytes).await?;
    let before = store.stat_generation(&blob.key).await?;
    assert_eq!(before.0.size, blob.size);
    assert_eq!(
        store.publish_new(stage_bytes(store, bytes).await?).await?,
        PublishOutcome::Existed {
            blob: blob.clone(),
            generation: before.1,
        }
    );
    assert_eq!(store.stat_generation(&blob.key).await?, before);
    assert_eq!(read_bytes(store, &blob.key).await?, bytes);
    assert_eq!(store.list(None, 2).await?, [blob.key]);
    Ok(())
}

/// Reads one object's bytes and generation from a fixture's storage, outside
/// the store under test.
pub type RawProbe<'a> = dyn Fn(&BlobKey) -> Option<(Vec<u8>, Generation)> + Sync + 'a;

/// Verifies that a retry detects different bytes under the same content key.
/// The harness must substitute different bytes of the same size on the first
/// write in an empty workspace, then inject a timeout for that publish.
///
/// `raw` reads the stored bytes and generation from the fixture's storage,
/// outside the store. A backend may check integrity in `get`, so the contract
/// does not read the corrupt bytes through the store.
pub async fn corrupt_retry_contract(
    store: &dyn BlobStore,
    bytes: &[u8],
    raw: &RawProbe<'_>,
) -> Result<(), BlobError> {
    let blob = publish_with_timeout(store, bytes).await?;
    let Some(before) = raw(&blob.key) else {
        panic!("the injected write did not store an object");
    };
    assert_eq!(before.0.len(), bytes.len());
    assert_ne!(before.0, bytes);
    assert!(matches!(
        store.publish_new(stage_bytes(store, bytes).await?).await,
        Err(BlobError::Corrupt(_))
    ));
    assert_eq!(raw(&blob.key), Some(before));
    Ok(())
}

/// Verifies that a stale delete cannot remove a replacement object.
pub async fn stale_generation_delete_contract(store: &dyn BlobStore) -> Result<(), BlobError> {
    let bytes = b"republish after deletion";
    let (first_blob, first_generation) = publish_created(store, bytes).await?;
    let key = &first_blob.key;
    assert_eq!(
        store.delete_if_generation(key, first_generation).await?,
        DeleteOutcome::Deleted
    );
    assert_eq!(
        store.delete_if_generation(key, first_generation).await?,
        DeleteOutcome::Gone
    );
    let (second_blob, second_generation) = publish_created(store, bytes).await?;
    assert_eq!(second_blob, first_blob);
    assert_ne!(second_generation, first_generation);
    assert_eq!(
        store.delete_if_generation(key, first_generation).await?,
        DeleteOutcome::GenerationChanged
    );
    assert_eq!(store.stat_generation(key).await?.1, second_generation);
    assert_eq!(read_bytes(store, key).await?, bytes);
    Ok(())
}

/// Verifies that an in-flight delete cannot remove a concurrent replacement.
///
/// The harness must give both handles the same empty workspace. The deleting
/// handle must signal `observed` after it sees the matching generation but
/// before it submits the atomic mutation. It must then wait for `resume`.
pub async fn concurrent_replacement_delete_contract(
    deleting: &dyn BlobStore,
    replacing: &dyn BlobStore,
    observed: oneshot::Receiver<()>,
    resume: oneshot::Sender<()>,
) -> Result<(), BlobError> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let bytes = b"replacement during a fenced delete";
        let (original, generation) = publish_created(deleting, bytes).await?;
        let key = &original.key;
        let delete = deleting.delete_if_generation(key, generation);
        tokio::pin!(delete);
        tokio::select! {
            result = &mut delete => panic!("delete finished before the pause: {result:?}"),
            observation = observed => assert!(observation.is_ok(), "delete did not signal the pause"),
        }

        assert_eq!(
            replacing.delete_if_generation(key, generation).await?,
            DeleteOutcome::Deleted
        );
        let (replacement, replacement_generation) = publish_created(replacing, bytes).await?;
        assert_eq!(replacement, original);
        assert_ne!(replacement_generation, generation);

        assert!(resume.send(()).is_ok(), "delete did not wait for resume");
        assert_eq!(delete.await?, DeleteOutcome::GenerationChanged);
        assert_eq!(replacing.stat_generation(key).await?.1, replacement_generation);
        assert_eq!(read_bytes(replacing, key).await?, bytes);
        Ok(())
    })
    .await
    .map_err(|_| BlobError::Internal("concurrent delete contract timed out".to_owned()))?
}

async fn stage_bytes(store: &dyn BlobStore, bytes: &[u8]) -> Result<Staged, BlobError> {
    let mut body = bytes;
    store.stage(&mut body, bytes.len() as u64).await
}

async fn publish_created(
    store: &dyn BlobStore,
    bytes: &[u8],
) -> Result<(BlobRef, Generation), BlobError> {
    let outcome = store.publish_new(stage_bytes(store, bytes).await?).await?;
    let PublishOutcome::Created { blob, generation } = outcome else {
        panic!("expected create-only publish to create an object, got {outcome:?}");
    };
    Ok((blob, generation))
}

async fn publish_with_timeout(store: &dyn BlobStore, bytes: &[u8]) -> Result<BlobRef, BlobError> {
    let staged = stage_bytes(store, bytes).await?;
    let blob = BlobRef {
        key: BlobKey::from_sha256_hex(staged.sha256())?,
        size: staged.size(),
        sha256: staged.sha256().to_owned(),
    };
    assert!(matches!(
        store.publish_new(staged).await,
        Err(BlobError::Unavailable(_))
    ));
    Ok(blob)
}

async fn read_bytes(store: &dyn BlobStore, key: &BlobKey) -> Result<Vec<u8>, BlobError> {
    let mut bytes = Vec::new();
    store
        .get(key)
        .await?
        .reader
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
mod generations {
    use std::{collections::BTreeMap, fmt, io::Cursor, sync::Mutex};

    use async_trait::async_trait;
    use sha2::Sha256;
    use tokio::io::AsyncRead;

    use super::*;
    use crate::{BlobObject, BlobStat, WorkspaceId, model::lower_hex};

    #[derive(Default)]
    struct MemoryBackend(BTreeMap<WorkspaceId, Arc<Mutex<Workspace>>>);

    impl MemoryBackend {
        fn open(&mut self, id: &str) -> MemoryStore {
            let id: WorkspaceId = id.parse().expect("valid test workspace identifier");
            let workspace = Arc::clone(self.0.entry(id.clone()).or_default());
            MemoryStore {
                id,
                workspace,
                delete_pause: Mutex::new(None),
            }
        }
    }

    struct MemoryStore {
        id: WorkspaceId,
        workspace: Arc<Mutex<Workspace>>,
        delete_pause: Mutex<Option<DeletePause>>,
    }

    struct DeletePause {
        observed: oneshot::Sender<()>,
        resume: oneshot::Receiver<()>,
    }

    impl fmt::Debug for MemoryStore {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("MemoryStore")
                .field("id", &self.id)
                .finish_non_exhaustive()
        }
    }

    #[derive(Default)]
    struct Workspace {
        objects: BTreeMap<BlobKey, (Vec<u8>, Generation)>,
        publish_count: u64,
        next_fault: Option<PublishFault>,
    }

    enum PublishFault {
        Timeout,
        CorruptThenTimeout(&'static [u8]),
    }

    #[async_trait]
    impl BlobStore for MemoryStore {
        async fn stage(
            &self,
            body: &mut (dyn AsyncRead + Send + Unpin),
            max_bytes: u64,
        ) -> Result<Staged, BlobError> {
            let mut bytes = Vec::new();
            body.take(max_bytes.saturating_add(1))
                .read_to_end(&mut bytes)
                .await
                .map_err(|error| BlobError::Unavailable(error.to_string()))?;
            let size = bytes.len() as u64;
            if size > max_bytes {
                return Err(BlobError::TooLarge { limit: max_bytes });
            }
            let sha256 = lower_hex(&Sha256::digest(&bytes));
            let head = bytes[..bytes.len().min(512)].to_vec();
            Ok(Staged::new(size, sha256, head, (self.id.clone(), bytes)))
        }

        async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
            match self.publish_new(staged).await? {
                PublishOutcome::Created { blob, .. } | PublishOutcome::Existed { blob, .. } => {
                    Ok(blob)
                }
            }
        }

        async fn publish_new(&self, staged: Staged) -> Result<PublishOutcome, BlobError> {
            let (size, sha256, staged) = staged.into_backend::<(WorkspaceId, Vec<u8>)>()?;
            let (id, mut bytes) = *staged;
            if id != self.id
                || size != bytes.len() as u64
                || sha256 != lower_hex(&Sha256::digest(&bytes))
            {
                return Err(BlobError::Corrupt("invalid staged blob".to_owned()));
            }
            let blob = BlobRef {
                key: BlobKey::from_sha256_hex(&sha256)?,
                size,
                sha256,
            };
            let mut workspace = self.workspace.lock().expect("workspace lock");
            if let Some((stored, generation)) = workspace.objects.get(&blob.key) {
                if *stored != bytes {
                    return Err(BlobError::Corrupt("existing bytes do not match".to_owned()));
                }
                return Ok(PublishOutcome::Existed {
                    blob,
                    generation: *generation,
                });
            }
            workspace.publish_count = workspace
                .publish_count
                .checked_add(1)
                .expect("generation overflow");
            let generation = Generation::new(u64::MAX - workspace.publish_count);
            let fault = workspace.next_fault.take();
            if let Some(PublishFault::CorruptThenTimeout(corrupt)) = fault {
                bytes = corrupt.to_vec();
            }
            workspace
                .objects
                .insert(blob.key.clone(), (bytes, generation));
            if fault.is_some() {
                return Err(BlobError::Unavailable(
                    "injected timeout after write".to_owned(),
                ));
            }
            Ok(PublishOutcome::Created { blob, generation })
        }

        async fn discard(&self, _staged: Staged) {}

        async fn get(&self, key: &BlobKey) -> Result<BlobObject, BlobError> {
            let workspace = self.workspace.lock().expect("workspace lock");
            let (bytes, _) = workspace.objects.get(key).ok_or(BlobError::NotFound)?;
            Ok(BlobObject {
                size: bytes.len() as u64,
                reader: Box::pin(Cursor::new(bytes.clone())),
            })
        }

        async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
            self.stat_generation(key).await.map(|(stat, _)| stat)
        }

        async fn stat_generation(
            &self,
            key: &BlobKey,
        ) -> Result<(BlobStat, Generation), BlobError> {
            let workspace = self.workspace.lock().expect("workspace lock");
            let (bytes, generation) = workspace.objects.get(key).ok_or(BlobError::NotFound)?;
            Ok((
                BlobStat {
                    size: bytes.len() as u64,
                    modified: None,
                },
                *generation,
            ))
        }

        async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
            self.workspace
                .lock()
                .expect("workspace lock")
                .objects
                .remove(key);
            Ok(())
        }

        async fn delete_if_generation(
            &self,
            key: &BlobKey,
            generation: Generation,
        ) -> Result<DeleteOutcome, BlobError> {
            let pause = self.delete_pause.lock().expect("pause lock").take();
            if let Some(pause) = pause {
                let (_, observed) = self.stat_generation(key).await?;
                assert_eq!(observed, generation);
                pause.observed.send(()).expect("signal delete observation");
                pause.resume.await.expect("resume delete");
            }
            let mut workspace = self.workspace.lock().expect("workspace lock");
            let Some((_, current)) = workspace.objects.get(key) else {
                return Ok(DeleteOutcome::Gone);
            };
            if *current != generation {
                return Ok(DeleteOutcome::GenerationChanged);
            }
            workspace.objects.remove(key);
            Ok(DeleteOutcome::Deleted)
        }

        async fn list(
            &self,
            after: Option<&BlobKey>,
            limit: u32,
        ) -> Result<Vec<BlobKey>, BlobError> {
            Ok(self
                .workspace
                .lock()
                .expect("workspace lock")
                .objects
                .keys()
                .filter(|key| after.is_none_or(|cursor| *key > cursor))
                .take(limit as usize)
                .cloned()
                .collect())
        }

        async fn presign_get(
            &self,
            _key: &BlobKey,
            _ttl: Duration,
        ) -> Result<Option<url::Url>, BlobError> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn create_only_publish() -> Result<(), BlobError> {
        create_only_publish_contract(&MemoryBackend::default().open("first")).await
    }

    #[tokio::test]
    async fn workspace_isolation() -> Result<(), BlobError> {
        let mut backend = MemoryBackend::default();
        workspace_isolation_contract(&backend.open("first"), &backend.open("second")).await
    }

    #[tokio::test]
    async fn retry_after_publish_timeout() -> Result<(), BlobError> {
        let store = MemoryBackend::default().open("first");
        store.workspace.lock().expect("workspace lock").next_fault = Some(PublishFault::Timeout);
        uncertain_publish_contract(&store).await
    }

    #[tokio::test]
    async fn retry_detects_corrupt_bytes() -> Result<(), BlobError> {
        let store = MemoryBackend::default().open("first");
        store.workspace.lock().expect("workspace lock").next_fault =
            Some(PublishFault::CorruptThenTimeout(b"mismatch"));
        let raw = |key: &BlobKey| {
            let workspace = store.workspace.lock().expect("workspace lock");
            workspace.objects.get(key).cloned()
        };
        corrupt_retry_contract(&store, b"expected", &raw).await
    }

    #[tokio::test]
    async fn stale_generation_delete() -> Result<(), BlobError> {
        stale_generation_delete_contract(&MemoryBackend::default().open("first")).await
    }

    #[tokio::test]
    async fn concurrent_replacement_delete() -> Result<(), BlobError> {
        let mut backend = MemoryBackend::default();
        let deleting = backend.open("first");
        let replacing = backend.open("first");
        let (observed, wait_for_observation) = oneshot::channel();
        let (resume, wait_for_resume) = oneshot::channel();
        *deleting.delete_pause.lock().expect("pause lock") = Some(DeletePause {
            observed,
            resume: wait_for_resume,
        });
        concurrent_replacement_delete_contract(&deleting, &replacing, wait_for_observation, resume)
            .await
    }
}

/// Verifies exceeding the stream cap leaves no published object.
pub async fn cap_mid_stream_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let content = b"too many bytes";
    let mut body = content.as_slice();
    assert!(matches!(
        store.stage(&mut body, 4).await,
        Err(BlobError::TooLarge { limit: 4 })
    ));
    assert_eq!(store.list(None, 10).await?, Vec::<BlobKey>::new());
    Ok(())
}

/// Verifies concurrent uploads of one body converge to one content key.
pub async fn concurrent_publish_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let mut joins = Vec::new();
    for _ in 0..8 {
        let store = Arc::clone(&store);
        joins.push(tokio::spawn(async move {
            let content = b"same bytes in eight concurrent uploads";
            let mut body = content.as_slice();
            let staged = store.stage(&mut body, 1024).await?;
            store.publish(staged).await
        }));
    }
    let mut keys = Vec::new();
    for join in joins {
        let reference = join
            .await
            .map_err(|error| BlobError::Internal(error.to_string()))??;
        keys.push(reference.key);
    }
    assert!(keys.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(store.list(None, 10).await?.len(), 1);
    Ok(())
}

/// Verifies explicit discard removes staged data.
pub async fn discard_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let mut body = b"discard me".as_slice();
    let staged = store.stage(&mut body, 1024).await?;
    store.discard(staged).await;
    assert_eq!(store.list(None, 10).await?, Vec::<BlobKey>::new());
    Ok(())
}

/// Verifies missing objects are reported consistently by `get` and `stat`.
pub async fn missing_key_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let key: BlobKey = format!("sha256/{}", "a".repeat(64))
        .parse()
        .map_err(|_| BlobError::Internal("test blob key was invalid".to_owned()))?;
    assert!(matches!(store.get(&key).await, Err(BlobError::NotFound)));
    assert!(matches!(store.stat(&key).await, Err(BlobError::NotFound)));
    Ok(())
}

/// Verifies deletion is idempotent.
pub async fn idempotent_delete_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let mut body = b"delete me".as_slice();
    let staged = store.stage(&mut body, 1024).await?;
    let reference = store.publish(staged).await?;
    store.delete(&reference.key).await?;
    store.delete(&reference.key).await?;
    assert!(matches!(
        store.stat(&reference.key).await,
        Err(BlobError::NotFound)
    ));
    Ok(())
}

/// Verifies bulk deletion counts only existing objects and tolerates missing keys.
pub async fn delete_many_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let mut first_body = b"bulk delete first".as_slice();
    let first = store
        .publish(store.stage(&mut first_body, 1024).await?)
        .await?;
    let mut second_body = b"bulk delete second".as_slice();
    let second = store
        .publish(store.stage(&mut second_body, 1024).await?)
        .await?;
    let missing: BlobKey = format!("sha256/{}", "f".repeat(64))
        .parse()
        .map_err(|_| BlobError::Internal("test blob key was invalid".to_owned()))?;

    assert_eq!(
        store
            .delete_many(&[
                first.key.clone(),
                second.key.clone(),
                first.key.clone(),
                missing,
            ])
            .await?,
        2
    );
    assert!(matches!(
        store.stat(&first.key).await,
        Err(BlobError::NotFound)
    ));
    assert!(matches!(
        store.stat(&second.key).await,
        Err(BlobError::NotFound)
    ));
    Ok(())
}

/// Verifies persistent store identities on backends that support them.
pub async fn store_id_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let expected = StoreId::new();
    assert_eq!(store.read_store_id().await?, None);
    store.write_store_id(expected).await?;
    if let Some(actual) = store.read_store_id().await? {
        assert_eq!(actual, expected);
        store.write_store_id(expected).await?;
        assert!(store.write_store_id(StoreId::new()).await.is_err());
        assert_eq!(store.read_store_id().await?, Some(expected));
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn default_backend_refuses_pin() {
    use crate::{BlobObject, BlobRef, BlobStat, Staged};

    #[derive(Debug)]
    struct Unpinned;

    #[async_trait::async_trait]
    impl BlobStore for Unpinned {
        async fn stage(
            &self,
            _body: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
            _max_bytes: u64,
        ) -> Result<Staged, BlobError> {
            unreachable!()
        }

        async fn publish(&self, _staged: Staged) -> Result<BlobRef, BlobError> {
            unreachable!()
        }

        async fn discard(&self, _staged: Staged) {
            unreachable!()
        }

        async fn get(&self, _key: &BlobKey) -> Result<BlobObject, BlobError> {
            unreachable!()
        }

        async fn stat(&self, _key: &BlobKey) -> Result<BlobStat, BlobError> {
            unreachable!()
        }

        async fn delete(&self, _key: &BlobKey) -> Result<(), BlobError> {
            unreachable!()
        }

        async fn list(
            &self,
            _after: Option<&BlobKey>,
            _limit: u32,
        ) -> Result<Vec<BlobKey>, BlobError> {
            unreachable!()
        }

        async fn presign_get(
            &self,
            _key: &BlobKey,
            _ttl: std::time::Duration,
        ) -> Result<Option<url::Url>, BlobError> {
            unreachable!()
        }
    }

    assert!(matches!(
        Unpinned.pin_root().await,
        Err(BlobError::Unavailable(_))
    ));
}

#[cfg(test)]
#[test]
fn store_id_refuses_read_errors() {
    use std::io;

    struct Unreadable;

    impl io::Read for Unreadable {
        fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }

    assert!(matches!(
        crate::local::read_marker_contents(Unreadable),
        Err(BlobError::Unavailable(_))
    ));
}

#[cfg(test)]
#[test]
fn store_id_install_keeps_existing_marker() -> std::io::Result<()> {
    use std::fs::{self, File};

    let directory = tempfile::tempdir()?;
    let root = File::open(directory.path())?;
    let marker = directory.path().join("store_id");
    let owner = StoreId::new().to_string();
    fs::write(&marker, &owner)?;

    assert_eq!(
        crate::local::install_store_id(&root, StoreId::new()),
        Ok(false)
    );
    assert_eq!(fs::read(&marker)?, owner.as_bytes());
    Ok(())
}

/// Verifies list pages are ordered and continue strictly after their cursor.
pub async fn listing_pages_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    for content in [
        b"board blob conformance listing a".as_slice(),
        b"board blob conformance listing b".as_slice(),
        b"board blob conformance listing c".as_slice(),
    ] {
        let mut body = content;
        let staged = store.stage(&mut body, 1024).await?;
        store.publish(staged).await?;
    }
    let first = store.list(None, 2).await?;
    assert_eq!(first.len(), 2);
    let second = store.list(first.last(), 2).await?;
    assert_eq!(second.len(), 1);
    assert!(first[1] < second[0]);
    assert_eq!(store.list(second.last(), 2).await?, Vec::new());
    Ok(())
}

/// Verifies the backup copy layout contains the complete blob bytes.
pub async fn copy_to_dir_contract(store: Arc<dyn BlobStore>) -> Result<(), BlobError> {
    let content = b"backup copy payload";
    let mut body = content.as_slice();
    let staged = store.stage(&mut body, 1024).await?;
    let reference = store.publish(staged).await?;
    let directory = TestDirectory::new()?;
    let copied = store.copy_to_dir(&reference.key, &directory.0).await?;
    assert_eq!(copied, content.len() as u64);
    let digest = reference
        .key
        .as_str()
        .strip_prefix("sha256/")
        .ok_or_else(|| {
            BlobError::Internal("test key did not have the canonical prefix".to_owned())
        })?;
    let destination = directory.0.join("sha256").join(&digest[..2]).join(digest);
    let actual = tokio::fs::read(destination)
        .await
        .map_err(|error| BlobError::Unavailable(error.to_string()))?;
    assert_eq!(actual, content);
    assert_eq!(
        crate::model::lower_hex(&sha2::Sha256::digest(&actual)),
        digest
    );
    Ok(())
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Result<Self, BlobError> {
        for _ in 0..16 {
            let path = std::env::temp_dir().join(format!(
                "board-blob-conformance-{:032x}",
                rand::random::<u128>()
            ));
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(BlobError::Unavailable(error.to_string())),
            }
        }
        Err(BlobError::Unavailable(
            "could not allocate a test directory".to_owned(),
        ))
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Expands the backend-neutral cases into independent multi-thread Tokio tests.
///
/// The factory returns a fresh `Arc<dyn BlobStore>` and a guard kept alive for
/// each case (for example, a `tempfile::TempDir`).
#[macro_export]
macro_rules! conformance_tests {
    ($factory:expr) => {
        mod board_blob_conformance {
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn round_trip_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::round_trip_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn dedup_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::dedup_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn cap_mid_stream_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::cap_mid_stream_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn concurrent_publish_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::concurrent_publish_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn discard_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::discard_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn missing_key_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::missing_key_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn idempotent_delete_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::idempotent_delete_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn delete_many_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::delete_many_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn store_id_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::store_id_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn listing_pages_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::listing_pages_contract(store).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn copy_to_dir_contract() -> Result<(), $crate::BlobError> {
                let factory = $factory;
                let (store, _guard) = factory().await;
                $crate::conformance::copy_to_dir_contract(store).await
            }
        }
    };
}
