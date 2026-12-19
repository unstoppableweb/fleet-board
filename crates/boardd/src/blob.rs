//! Attachment storage in `boardd`: which backend keeps attachment bytes, the
//! options of the hosted backend and the refusals of a bad setting.
//!
//! The options are not secret, and none of them holds a credential. The
//! hosted backend signs each request with the default service account of the
//! GCP metadata server. A loopback emulator needs no signature. Every
//! message here is fixed text. A message names a flag and its variable,
//! never a value, an endpoint, a path or the text of an `io::Error`.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use board_blob::{
    BlobStore, DEFAULT_GCS_ENDPOINT, GcpMetadataTokenProvider, GcsBlobStore, GcsConfig,
    LocalBlobStore, WorkspaceId, validate_bucket,
};
use board_core::StoreId;

use crate::database::Refused;

/// The text of a missing bucket name.
const BUCKET_UNSET: &str = "--gcs-bucket (BOARD_GCS_BUCKET) is required with --blob-store gcs";

/// The text of a bucket name that is not UTF-8 or fails naming rules.
const BUCKET_BAD: &str = "--gcs-bucket (BOARD_GCS_BUCKET) is not a valid bucket name";

/// The text of a missing workspace name.
const WORKSPACE_UNSET: &str =
    "--gcs-workspace (BOARD_GCS_WORKSPACE) is required with --blob-store gcs";

/// The text of a workspace name that does not parse.
const WORKSPACE_BAD: &str =
    "--gcs-workspace (BOARD_GCS_WORKSPACE) must be 1 to 64 ASCII letters, digits, - or _";

/// The text of an endpoint that is not an HTTPS service root or loopback
/// HTTP. It names the variable and never the value.
const ENDPOINT_BAD: &str =
    "--gcs-endpoint (BOARD_GCS_ENDPOINT) must be an HTTPS service root or a loopback HTTP URL";

/// The text of an auth mode that is neither of the two.
const AUTH_BAD: &str = "--gcs-auth (BOARD_GCS_AUTH) must be metadata or none";

/// The text of `--gcs-auth none` with an endpoint that is not loopback HTTP.
const AUTH_NONE_REMOTE: &str = "--gcs-auth none needs a loopback HTTP --gcs-endpoint; use --gcs-auth metadata for Cloud Storage";

/// The text of a staging directory that is not a directory.
const STAGING_BAD: &str =
    "--gcs-staging-dir (BOARD_GCS_STAGING_DIR) must name an existing directory";

/// The text of a store that has no attachments, started with `--blob-store
/// gcs`.
const NO_ATTACHMENTS: &str =
    "the selected store does not support attachments; omit --blob-store gcs";

/// The text of a metadata credential client that did not start.
const CREDENTIAL_FAULT: &str = "could not set up the blob storage credential; run boardd with a GCP service account, or use --gcs-auth none with a loopback emulator";

/// The text when `--gcs-auth metadata` is paired with a loopback HTTP
/// endpoint. A bearer token must not travel in cleartext.
const AUTH_METADATA_HTTP: &str =
    "--gcs-auth metadata requires HTTPS; use --gcs-auth none for a loopback emulator";

/// The text when the workspace marker belongs to a different store.
const WORKSPACE_OWNER_BAD: &str = "the blob workspace belongs to a different store; \
     check --gcs-workspace (BOARD_GCS_WORKSPACE)";

/// The text when the workspace marker could not be read or parsed.
const WORKSPACE_MARKER_UNREADABLE: &str = "the blob workspace marker could not be read; \
     check --gcs-workspace (BOARD_GCS_WORKSPACE)";

/// The values of `--blob-store`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum BlobStoreArg {
    /// Files under `$BOARD_HOME/attachments`.
    Local,
    /// One workspace in a Google Cloud Storage bucket.
    Gcs,
}

/// The values of `--gcs-auth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GcsAuthArg {
    /// The default service account of the GCP metadata server.
    Metadata,
    /// No signature: a loopback HTTP emulator only.
    None,
}

impl GcsAuthArg {
    /// The mode of the raw value (`metadata` when none is set), or the exit 2
    /// refusal of a value that names neither mode.
    fn parse(raw: Option<&OsStr>) -> Result<Self, Refused> {
        match raw.map(OsStr::to_str) {
            None | Some(Some("metadata")) => Ok(Self::Metadata),
            Some(Some("none")) => Ok(Self::None),
            Some(_) => Err(refused(AUTH_BAD)),
        }
    }
}

/// The options of the hosted blob backend. They are raw text. Only a start
/// with `--blob-store gcs` reads and checks them: a bad value does not stop
/// a start with local attachments.
#[derive(Debug, clap::Args)]
pub(crate) struct BlobArgs {
    /// The bucket (`--blob-store gcs` only). It needs soft delete, versioning
    /// and retention off, and enforced public access prevention.
    #[arg(
        long = "gcs-bucket",
        env = "BOARD_GCS_BUCKET",
        hide_env_values = true,
        value_name = "NAME",
        value_parser = clap::value_parser!(OsString)
    )]
    bucket: Option<OsString>,
    /// The workspace prefix inside the bucket: 1 to 64 ASCII letters, digits,
    /// `-` or `_` (`--blob-store gcs` only).
    #[arg(
        long = "gcs-workspace",
        env = "BOARD_GCS_WORKSPACE",
        hide_env_values = true,
        value_name = "ID",
        value_parser = clap::value_parser!(OsString)
    )]
    workspace: Option<OsString>,
    /// The service root (default: the public Cloud Storage endpoint): HTTPS,
    /// or HTTP on a loopback address for an emulator (`--blob-store gcs`
    /// only).
    #[arg(
        long = "gcs-endpoint",
        env = "BOARD_GCS_ENDPOINT",
        hide_env_values = true,
        value_name = "URL",
        value_parser = clap::value_parser!(OsString)
    )]
    endpoint: Option<OsString>,
    /// Request signing: `metadata` (the default) uses the GCP metadata
    /// server; `none` sends no credential and needs a loopback HTTP
    /// endpoint (`--blob-store gcs` only).
    #[arg(
        long = "gcs-auth",
        env = "BOARD_GCS_AUTH",
        hide_env_values = true,
        value_name = "MODE",
        value_parser = clap::value_parser!(OsString)
    )]
    auth: Option<OsString>,
    /// An existing directory for the private files that hold an upload before
    /// it goes to the bucket (default: the system temporary directory;
    /// `--blob-store gcs` only).
    #[arg(
        long = "gcs-staging-dir",
        env = "BOARD_GCS_STAGING_DIR",
        hide_env_values = true,
        value_name = "PATH"
    )]
    staging_dir: Option<PathBuf>,
}

impl BlobArgs {
    /// Whether any option is set. Presence only: no value is read.
    fn any_set(&self) -> bool {
        self.bucket.is_some()
            || self.workspace.is_some()
            || self.endpoint.is_some()
            || self.auth.is_some()
            || self.staging_dir.is_some()
    }

    /// The settings of the hosted backend, or the exit 2 refusal of the first
    /// one that is missing or bad.
    fn gcs(&self) -> Result<GcsStart, Refused> {
        let bucket = required(self.bucket.as_deref(), BUCKET_UNSET, BUCKET_BAD)?;
        // Validate bucket naming before the run directory is locked so a
        // bad name exits 2 and creates no files.
        validate_bucket(bucket).map_err(|_| refused(BUCKET_BAD))?;
        let workspace = required(self.workspace.as_deref(), WORKSPACE_UNSET, WORKSPACE_BAD)?
            .parse::<WorkspaceId>()
            .map_err(|_| refused(WORKSPACE_BAD))?;
        let endpoint = match self.endpoint.as_deref().map(OsStr::to_str) {
            None => DEFAULT_GCS_ENDPOINT,
            Some(Some(text)) => text,
            Some(None) => return Err(refused(ENDPOINT_BAD)),
        };
        let mut config = GcsConfig::from_endpoint_str(endpoint, bucket, workspace)
            .map_err(|_| refused(ENDPOINT_BAD))?;
        let auth = GcsAuthArg::parse(self.auth.as_deref())?;
        // A request with no signature may go only to a literal-IP loopback
        // emulator, the same rule as `--database-sslmode disable`.
        if auth == GcsAuthArg::None && !config.is_loopback_http() {
            return Err(refused(AUTH_NONE_REMOTE));
        }
        // A bearer token must not travel in cleartext to a loopback emulator.
        if auth == GcsAuthArg::Metadata && config.is_loopback_http() {
            return Err(refused(AUTH_METADATA_HTTP));
        }
        if let Some(dir) = &self.staging_dir {
            if !dir.is_dir() {
                return Err(refused(STAGING_BAD));
            }
            config = config.with_staging_dir(dir);
        }
        Ok(GcsStart { config, auth })
    }
}

/// A non-empty UTF-8 value, or the exit 2 refusal of its absence or of bytes
/// that are not UTF-8.
fn required<'a>(
    raw: Option<&'a OsStr>,
    unset: &'static str,
    bad: &'static str,
) -> Result<&'a str, Refused> {
    match raw.map(OsStr::to_str) {
        None | Some(Some("")) => Err(refused(unset)),
        Some(Some(text)) => Ok(text),
        Some(None) => Err(refused(bad)),
    }
}

/// A refused start: exit 2 and the fixed text.
fn refused(text: &str) -> Refused {
    Refused {
        code: 2,
        text: text.to_owned(),
    }
}

/// The attachment backend of a start.
#[derive(Debug)]
pub(crate) enum Blobs {
    Local,
    Gcs(GcsStart),
}

/// The checked settings of a start with `--blob-store gcs`.
#[derive(Debug)]
pub(crate) struct GcsStart {
    config: GcsConfig,
    auth: GcsAuthArg,
}

/// The backend of this start. A start with `--blob-store gcs` reads and
/// checks its options here, before the run directory is locked: a refusal
/// leaves no file and no lock. The options are raw text before this call: a
/// start with local attachments never reads them.
pub(crate) fn backend(store: BlobStoreArg, args: &BlobArgs) -> Result<Blobs, Refused> {
    match store {
        BlobStoreArg::Local => {
            if args.any_set() {
                tracing::warn!("daemon.gcs_options_ignored: --blob-store is local");
            }
            Ok(Blobs::Local)
        }
        BlobStoreArg::Gcs => args.gcs().map(Blobs::Gcs),
    }
}

/// Opens the attachment store, or returns `None` for a store that has no
/// attachments (no directory and no collector). `--blob-store gcs` with such
/// a store is a refusal, never a silent local fallback. The hosted backend
/// checks the bucket and verifies workspace ownership here: a refusal ends
/// the start before the listeners bind and before discovery is published.
/// `--blob-store gcs` never creates `$BOARD_HOME/attachments`.
pub(crate) async fn open(
    blobs: Blobs,
    home: &Path,
    has_blobs: bool,
    expected_store_id: StoreId,
) -> Result<Option<Arc<dyn BlobStore>>> {
    match (blobs, has_blobs) {
        (Blobs::Gcs(_), false) => Err(refused(NO_ATTACHMENTS).into()),
        (Blobs::Local, false) => Ok(None),
        (Blobs::Local, true) => {
            let store = LocalBlobStore::open(home.join("attachments")).await?;
            Ok(Some(Arc::new(store)))
        }
        (Blobs::Gcs(start), true) => Ok(Some(start.open(expected_store_id).await?)),
    }
}

impl GcsStart {
    /// Opens the bucket and verifies workspace ownership. The text of a
    /// refusal is fixed and holds no endpoint, bucket response or credential.
    async fn open(self, expected_store_id: StoreId) -> Result<Arc<dyn BlobStore>, Refused> {
        let Self { config, auth } = self;
        let config = match auth {
            GcsAuthArg::Metadata => {
                let provider = GcpMetadataTokenProvider::new().await.map_err(|_| Refused {
                    code: 1,
                    text: CREDENTIAL_FAULT.to_owned(),
                })?;
                config.with_token_provider(Arc::new(provider))
            }
            GcsAuthArg::None => config,
        };
        let store = GcsBlobStore::open(config).await.map_err(|error| Refused {
            code: 1,
            text: format!("could not open blob storage: {error}"),
        })?;
        // Check whether the workspace is already owned by another store. An
        // absent marker is accepted (the first write claims the workspace).
        // A marker that fails to read, or one that holds a different id,
        // ends the start before listeners bind.
        let pinned = store.pin_root().await.map_err(|_| Refused {
            code: 1,
            text: WORKSPACE_MARKER_UNREADABLE.to_owned(),
        })?;
        match pinned.read_store_id().await {
            Ok(None) => {}
            Ok(Some(found)) if found == expected_store_id => {}
            Ok(Some(_)) => {
                return Err(Refused {
                    code: 1,
                    text: WORKSPACE_OWNER_BAD.to_owned(),
                });
            }
            Err(_) => {
                return Err(Refused {
                    code: 1,
                    text: WORKSPACE_MARKER_UNREADABLE.to_owned(),
                });
            }
        }
        Ok(Arc::new(store))
    }
}
