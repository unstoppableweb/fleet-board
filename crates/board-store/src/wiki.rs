//! Records shared by the backend-neutral wiki operations.

use board_core::{WikiPath, id::WikiPageId};
use serde::{Deserialize, Serialize};

use crate::StoreError;

/// Metadata returned by a wiki write and retained for keyed replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiPageHead {
    /// Stable id, independent of the path.
    pub id: WikiPageId,
    /// Exact path within the page's board vault.
    pub path: WikiPath,
    /// Current revision, starting at one.
    pub revision: u64,
}

/// Current content, disclosed by an authorized wiki read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiPage {
    /// Identity, path and revision at this snapshot.
    pub head: WikiPageHead,
    /// Exact Markdown at the current revision.
    pub markdown: String,
}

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
