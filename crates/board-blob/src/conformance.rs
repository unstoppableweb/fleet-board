//! Backend-neutral checks for the [`BlobStore`](crate::BlobStore) contract.

use std::{path::PathBuf, sync::Arc};

use board_core::StoreId;
use sha2::Digest as _;
use tokio::io::AsyncReadExt;

use crate::{BlobError, BlobKey, BlobStore};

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
