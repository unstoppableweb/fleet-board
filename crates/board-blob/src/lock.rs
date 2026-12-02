use std::sync::Arc;

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Coordinates blob publication with collection and backup.
///
/// An upload holds [`SharedGuard`] from `publish` until its attachment row
/// commits or fails. The collector holds [`ExclusiveGuard`] while it lists
/// blobs, asks the store which keys remain referenced, and deletes the rest.
/// A backup holds a shared guard for its whole run.
#[derive(Clone, Debug, Default)]
pub struct BlobLock {
    inner: Arc<RwLock<()>>,
}

impl BlobLock {
    /// Acquires a shared guard for publication or backup.
    pub async fn shared(&self) -> SharedGuard {
        SharedGuard {
            _guard: self.inner.clone().read_owned().await,
        }
    }

    /// Acquires an exclusive guard for collection.
    pub async fn exclusive(&self) -> ExclusiveGuard {
        ExclusiveGuard {
            _guard: self.inner.clone().write_owned().await,
        }
    }
}

/// An owned shared blob lock guard.
#[derive(Debug)]
pub struct SharedGuard {
    _guard: OwnedRwLockReadGuard<()>,
}

/// An owned exclusive blob lock guard.
#[derive(Debug)]
pub struct ExclusiveGuard {
    _guard: OwnedRwLockWriteGuard<()>,
}
