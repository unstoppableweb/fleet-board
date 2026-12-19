//! Storage abstraction for fleet-board attachments.
//!
//! Blob keys are opaque content-addressed identifiers; callers should pass
//! them to [`BlobStore`] and never turn them into filesystem paths. The local
//! filesystem backend is the first implementation. It reports `statvfs`
//! capacity, records a canonical identity without replacing a `store_id` file,
//! skips and logs unexpected entries while listing, replaces existing objects
//! on publish, and fsyncs each touched shard once during bulk deletion. Copies
//! are checked against their content key. Other backends may omit optional
//! capacity and store-identity support. The hosted backend, [`GcsBlobStore`],
//! stores each workspace's objects under a workspace prefix in one bucket
//! through the Google Cloud Storage JSON API. [`BlobStore::presign_get`] is
//! reserved for signed download URLs.

mod gcs;
mod local;
mod lock;
mod model;
pub mod sniff;

#[cfg(feature = "conformance")]
pub mod conformance;
#[cfg(feature = "conformance")]
pub use gcs::{fixture_crc32c, fixture_gcs_staged_file};
#[cfg(feature = "conformance")]
pub use local::{
    after_leaf_check, after_marker_parse, directory_syncs, fail_directory_sync, fail_marker_sync,
    fail_next_shard_open, last_directory_sync, links_unsupported, shard_reads, short_marker_write,
    sync_clock,
};

pub use gcs::{
    BearerCredential, BearerTokenProvider, DEFAULT_GCS_ENDPOINT, GcpMetadataTokenProvider,
    GcsBlobStore, GcsConfig, StaticToken, validate_bucket,
};
pub use local::LocalBlobStore;
pub use lock::{BlobLock, ExclusiveGuard, SharedGuard};
pub use model::{
    BlobError, BlobKey, BlobObject, BlobPage, BlobReader, BlobRef, BlobSpace, BlobStat, BlobStore,
    DeleteOutcome, Generation, Marker, PinnedBlobRoot, PublishOutcome, Staged, WorkspaceId,
};
