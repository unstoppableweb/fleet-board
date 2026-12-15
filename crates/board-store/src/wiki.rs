//! Records shared by the backend-neutral wiki operations.

use crate::StoreError;

/// Earlier content retained for an authorized history read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiRevision {
    /// Revision it had when it was current.
    pub revision: u64,
    /// Exact Markdown at that revision.
    pub markdown: String,
}

pub(crate) fn unavailable() -> StoreError {
    StoreError::Unavailable("wiki pages are not supported by this store".into())
}
