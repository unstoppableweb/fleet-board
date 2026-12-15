#![cfg(feature = "conformance")]

use std::sync::Arc;

use async_trait::async_trait;
use board_blob::{BlobError, BlobKey, BlobStore, Generation, LocalBlobStore};
use tokio::io::AsyncRead;

board_blob::conformance_tests!(|| async {
    let directory = tempfile::tempdir().expect("temporary blob directory");
    let store = LocalBlobStore::open(directory.path())
        .await
        .expect("open temporary blob store");
    let store: Arc<dyn BlobStore> = Arc::new(store);
    (store, directory)
});

#[tokio::test]
async fn local_store_refuses_generation_operations() -> Result<(), BlobError> {
    let directory = tempfile::tempdir().map_err(|error| BlobError::Internal(error.to_string()))?;
    let store = LocalBlobStore::open(directory.path()).await?;
    let mut body = b"local blob contents".as_slice();
    let staged = store.stage(&mut body, 1024).await?;
    let key: BlobKey = format!("sha256/{}", staged.sha256()).parse()?;
    assert!(matches!(
        store.publish_new(staged).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(store.stat(&key).await, Err(BlobError::NotFound));

    let mut body = b"local blob contents".as_slice();
    let reference = store.publish(store.stage(&mut body, 1024).await?).await?;
    assert_eq!(reference.key, key);
    assert!(matches!(
        store.stat_generation(&key).await,
        Err(BlobError::Unavailable(_))
    ));
    assert!(matches!(
        store.delete_if_generation(&key, Generation::new(1)).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(store.stat(&key).await?.size, reference.size);
    Ok(())
}

#[derive(Debug)]
struct DefaultCopyStore(LocalBlobStore);

#[async_trait]
impl BlobStore for DefaultCopyStore {
    async fn stage(
        &self,
        body: &mut (dyn AsyncRead + Send + Unpin),
        max_bytes: u64,
    ) -> Result<board_blob::Staged, board_blob::BlobError> {
        self.0.stage(body, max_bytes).await
    }

    async fn publish(
        &self,
        staged: board_blob::Staged,
    ) -> Result<board_blob::BlobRef, board_blob::BlobError> {
        self.0.publish(staged).await
    }

    async fn discard(&self, staged: board_blob::Staged) {
        self.0.discard(staged).await;
    }

    async fn get(
        &self,
        key: &board_blob::BlobKey,
    ) -> Result<board_blob::BlobObject, board_blob::BlobError> {
        self.0.get(key).await
    }

    async fn stat(
        &self,
        key: &board_blob::BlobKey,
    ) -> Result<board_blob::BlobStat, board_blob::BlobError> {
        self.0.stat(key).await
    }

    async fn delete(&self, key: &board_blob::BlobKey) -> Result<(), board_blob::BlobError> {
        self.0.delete(key).await
    }

    async fn list(
        &self,
        after: Option<&board_blob::BlobKey>,
        limit: u32,
    ) -> Result<Vec<board_blob::BlobKey>, board_blob::BlobError> {
        self.0.list(after, limit).await
    }

    async fn presign_get(
        &self,
        key: &board_blob::BlobKey,
        ttl: std::time::Duration,
    ) -> Result<Option<url::Url>, board_blob::BlobError> {
        self.0.presign_get(key, ttl).await
    }
}

#[tokio::test]
async fn default_copy_to_dir_streams_the_object() -> Result<(), Box<dyn std::error::Error>> {
    let store_directory = tempfile::tempdir()?;
    let backend = LocalBlobStore::open(store_directory.path()).await?;
    let store = DefaultCopyStore(backend);
    let content = b"default streaming backup copy";
    let mut body = content.as_slice();
    let reference = store.publish(store.stage(&mut body, 1024).await?).await?;

    let destination = tempfile::tempdir()?;
    let copied = store
        .copy_to_dir(&reference.key, destination.path())
        .await?;
    assert_eq!(copied, content.len() as u64);
    let digest = &reference.key.as_str()[7..];
    let copied_path = destination
        .path()
        .join("sha256")
        .join(&digest[..2])
        .join(digest);
    assert_eq!(tokio::fs::read(copied_path).await?, content);
    Ok(())
}

#[tokio::test]
async fn default_copy_to_dir_rejects_same_size_corruption() -> Result<(), Box<dyn std::error::Error>>
{
    let store_directory = tempfile::tempdir()?;
    let backend = LocalBlobStore::open(store_directory.path()).await?;
    let store = DefaultCopyStore(backend);
    let content = b"default copy integrity check";
    let mut body = content.as_slice();
    let reference = store.publish(store.stage(&mut body, 1024).await?).await?;
    let source = store_directory
        .path()
        .join("sha256")
        .join(&reference.key.as_str()[7..9])
        .join(&reference.key.as_str()[7..]);
    let mut damaged = content.to_vec();
    damaged[0] ^= 1;
    std::fs::write(source, damaged)?;

    let destination = tempfile::tempdir()?;
    assert!(matches!(
        store.copy_to_dir(&reference.key, destination.path()).await,
        Err(board_blob::BlobError::Corrupt(_))
    ));
    let copied_path = destination
        .path()
        .join("sha256")
        .join(&reference.key.as_str()[7..9])
        .join(&reference.key.as_str()[7..]);
    assert!(!copied_path.exists());
    Ok(())
}
