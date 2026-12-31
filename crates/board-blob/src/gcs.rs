//! A hosted object-storage backend for the Google Cloud Storage JSON API.
//!
//! Each handle binds to one bucket and one workspace. Object names are
//! `<workspace>/sha256/<hex>`; both parts are validated types, so a name
//! cannot leave its workspace prefix. Create-only publish sends
//! `ifGenerationMatch=0`, and every delete is fenced on a generation, so the
//! service applies both checks atomically. `open` refuses a bucket that
//! keeps or holds deleted objects (soft delete, versioning, a retention policy
//! or a default event-based hold), so a delete is permanent. It also refuses a
//! bucket without enforced public access prevention and uniform bucket-level
//! access, so objects stay private with no object ACLs. Each JSON request
//! names its `fields`, and each reply must match a strict type: an unknown
//! field, a `null`, a missing required field or an array where an object
//! belongs is `Unavailable`. Create a production bucket with soft delete off:
//! turned off later, it blocks deletes for up to 90 days. The backend
//! logs nothing, and its errors carry fixed text only: never the bearer
//! token, a URL, a response body or the text of an I/O error.

#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
#[cfg(windows)]
use std::os::windows::fs::FileExt;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    fs::File as StdFile,
    io,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures::{Stream, TryStreamExt, pin_mut, stream};
use reqwest::{
    Client, ClientBuilder, Method, RequestBuilder, Response, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, DATE},
};
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeOwned, IgnoredAny, Visitor},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{Mutex, watch},
};
use tokio_util::io::StreamReader;
use url::{Host, Url};

use crate::{
    BlobError, BlobKey, BlobObject, BlobPage, BlobRef, BlobStat, BlobStore, DeleteOutcome,
    Generation, Marker, PinnedBlobRoot, PublishOutcome, Staged, WorkspaceId, model::lower_hex,
};
use board_core::StoreId;

struct GcsCore {
    client: Client,
    config: GcsConfig,
}

/// A [`BlobStore`] for one workspace in a Google Cloud Storage bucket.
pub struct GcsBlobStore {
    core: Arc<GcsCore>,
}

struct GcsPinnedRoot {
    core: Arc<GcsCore>,
}

impl fmt::Debug for GcsPinnedRoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GcsPinnedRoot")
            .field("bucket", &self.core.config.bucket)
            .field("workspace", &self.core.config.workspace)
            .finish_non_exhaustive()
    }
}

type StagingCleanup = std::sync::Mutex<Vec<PathBuf>>;
/// A test-only replacement for the unlink of a named staging file.
type StagingUnlink = Option<fn(&Path) -> io::Result<()>>;

impl Drop for GcsBlobStore {
    fn drop(&mut self) {
        sweep_staging(&self.core.config.cleanup);
    }
}

/// The public Cloud Storage service root, the default endpoint of a hosted
/// deployment.
pub const DEFAULT_GCS_ENDPOINT: &str = "https://storage.googleapis.com";

/// Configuration for one workspace in a Cloud Storage bucket.
#[must_use]
pub struct GcsConfig {
    endpoint: Url,
    bucket: String,
    workspace: WorkspaceId,
    tokens: Option<Arc<dyn BearerTokenProvider>>,
    staging_dir: Option<PathBuf>,
    cleanup: Arc<StagingCleanup>,
    #[cfg(feature = "conformance")]
    unlink: StagingUnlink,
}

impl GcsConfig {
    /// Uses an unsigned service endpoint, for example a loopback emulator.
    pub fn without_auth(endpoint: Url, bucket: impl Into<String>, workspace: WorkspaceId) -> Self {
        Self {
            endpoint,
            bucket: bucket.into(),
            workspace,
            tokens: None,
            staging_dir: None,
            cleanup: Arc::default(),
            #[cfg(feature = "conformance")]
            unlink: None,
        }
    }

    /// Parses `endpoint` and builds an unsigned configuration for it, so a
    /// caller needs no URL type. The endpoint must pass the checks of
    /// [`GcsBlobStore::open`]: an HTTPS service root or loopback HTTP, with no
    /// credentials, query or fragment.
    ///
    /// # Errors
    ///
    /// Returns `Internal` with fixed text for an endpoint that does not parse
    /// or does not pass those checks. The text never holds the endpoint.
    pub fn from_endpoint_str(
        endpoint: &str,
        bucket: impl Into<String>,
        workspace: WorkspaceId,
    ) -> Result<Self, BlobError> {
        let endpoint = Url::parse(endpoint).map_err(|_| invalid_endpoint())?;
        validate_endpoint(&endpoint)?;
        Ok(Self::without_auth(endpoint, bucket, workspace))
    }

    /// Whether the endpoint uses plain HTTP to a loopback host.
    #[must_use]
    pub fn is_loopback_http(&self) -> bool {
        self.endpoint.scheme() == "http" && loopback_host(&self.endpoint)
    }

    /// Uses the provider to authorize requests to this endpoint.
    pub fn with_token_provider(mut self, provider: Arc<dyn BearerTokenProvider>) -> Self {
        self.tokens = Some(provider);
        self
    }

    /// Stages files in an existing directory. The default is the system
    /// temporary directory.
    pub fn with_staging_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.staging_dir = Some(path.into());
        self
    }

    /// Uses a fixture call to unlink named staging files.
    #[cfg(feature = "conformance")]
    #[doc(hidden)]
    pub fn with_staging_unlink(mut self, unlink: fn(&Path) -> io::Result<()>) -> Self {
        self.unlink = Some(unlink);
        self
    }
}

impl fmt::Debug for GcsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcsConfig").finish_non_exhaustive()
    }
}

/// A bearer value and its generation within a provider.
#[derive(PartialEq, Eq)]
pub struct BearerCredential {
    /// The value sent in the authorization header.
    pub token: Arc<str>,
    /// The generation attached to requests that use this value.
    pub generation: u64,
}

impl fmt::Debug for BearerCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BearerCredential")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Supplies bearer credentials for Cloud Storage requests.
#[async_trait]
pub trait BearerTokenProvider: Send + Sync {
    /// Returns a current credential. After a 401, `rejected` identifies
    /// the generation that receives the rejection.
    async fn token(&self, rejected: Option<u64>) -> Result<BearerCredential, BlobError>;

    /// Records a rejection for a generation without starting a refresh.
    async fn invalidate(&self, _rejected: u64) {}
}

/// A fixed bearer credential for fixtures. A rejection ends its use.
pub struct StaticToken(Arc<str>, AtomicBool);

impl StaticToken {
    pub fn new(token: impl Into<Arc<str>>) -> Self {
        Self(token.into(), AtomicBool::new(false))
    }
}

impl fmt::Debug for StaticToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticToken").finish_non_exhaustive()
    }
}

#[async_trait]
impl BearerTokenProvider for StaticToken {
    async fn token(&self, rejected: Option<u64>) -> Result<BearerCredential, BlobError> {
        if rejected.is_some() {
            self.1.store(true, Ordering::Release);
        }
        if self.1.load(Ordering::Acquire) {
            return Err(unavailable("the static credential was rejected"));
        }
        Ok(BearerCredential {
            token: Arc::clone(&self.0),
            generation: 0,
        })
    }

    async fn invalidate(&self, _: u64) {
        self.1.store(true, Ordering::Release);
    }
}

const METADATA_TOKEN_PATH: &str = "computeMetadata/v1/instance/service-accounts/default/token";
const METADATA_FLAVOR: &str = "metadata-flavor";
const MAX_TOKEN_REPLY: usize = 8 * 1024;
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_secs(30);
const TOKEN_FAILURE_COOLDOWN: Duration = Duration::from_secs(1);
const MAX_TOKEN_GENERATIONS: usize = 128;
/// The most refreshes that one caller waits for.
const MAX_REFRESH_WAITS: usize = 3;

/// Refreshes credentials for the instance's default GCP service account.
#[derive(Clone)]
pub struct GcpMetadataTokenProvider {
    client: Client,
    endpoint: Url,
    cached: Arc<Mutex<TokenCache>>,
    clock: MetadataClock,
}

#[derive(Clone)]
enum MetadataClock {
    System,
    #[cfg(feature = "conformance")]
    Fixture(Arc<dyn Fn() -> Instant + Send + Sync>),
}

impl MetadataClock {
    fn time(&self) -> Instant {
        match self {
            Self::System => Instant::now(),
            #[cfg(feature = "conformance")]
            Self::Fixture(clock) => clock(),
        }
    }
}

impl fmt::Debug for GcpMetadataTokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GcpMetadataTokenProvider")
            .finish_non_exhaustive()
    }
}

struct CachedToken {
    token: Arc<str>,
    digest: [u8; 32],
    refresh_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct TokenCache {
    generation: u64,
    current: Option<CachedToken>,
    retry_at: Option<Instant>,
    issued: HashMap<u64, [u8; 32]>,
    rejected: HashSet<[u8; 32]>,
    refresh: Option<watch::Receiver<Option<&'static str>>>,
}

impl TokenCache {
    fn reject(&mut self, generation: u64) -> bool {
        let Some(&digest) = self.issued.get(&generation) else {
            return false;
        };
        if self.rejected.contains(&digest) {
            return false;
        }
        if self.rejected.len() < MAX_TOKEN_GENERATIONS {
            self.rejected.insert(digest);
        }
        if self
            .current
            .as_ref()
            .is_some_and(|token| token.digest == digest)
        {
            self.current = None;
            return true;
        }
        false
    }

    fn install(&mut self, token: CachedToken, at: Instant) -> Result<(), &'static str> {
        if token.expires_at <= at {
            return Err("the metadata server sent an invalid token lifetime");
        }
        if self.rejected.contains(&token.digest) {
            return Err("the metadata server returned a rejected token");
        }
        if self.rejected.len() == MAX_TOKEN_GENERATIONS {
            return Err("the metadata credential cache is full");
        }
        if self
            .current
            .as_ref()
            .is_none_or(|current| current.token != token.token)
        {
            if self.issued.len() == MAX_TOKEN_GENERATIONS
                && let Some(oldest) = self.issued.keys().min().copied()
            {
                self.issued.remove(&oldest);
            }
            self.generation = self
                .generation
                .checked_add(1)
                .ok_or("the metadata credential generations are exhausted")?;
            self.issued.insert(self.generation, token.digest);
        }
        self.current = Some(token);
        Ok(())
    }

    /// Clears a refresh whose task ended without a result.
    fn clear_dead_refresh(&mut self, at: Instant) {
        if let Some(refresh) = &self.refresh
            && refresh.has_changed().is_err()
        {
            self.refresh = None;
            self.retry_at = at.checked_add(TOKEN_FAILURE_COOLDOWN);
        }
    }

    fn credential(&self, current: &CachedToken) -> BearerCredential {
        BearerCredential {
            token: Arc::clone(&current.token),
            generation: self.generation,
        }
    }

    fn valid_at(&self, now: Instant) -> Option<&CachedToken> {
        self.current.as_ref().filter(|token| now < token.expires_at)
    }
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    expires_in: u64,
    token_type: String,
}

impl GcpMetadataTokenProvider {
    /// Uses the link-local GCP metadata server.
    pub async fn new() -> Result<Self, BlobError> {
        let base = Url::parse("http://169.254.169.254/")
            .map_err(|_| unavailable("invalid metadata server endpoint"))?;
        Self::from_base(&base).await
    }

    /// Uses a loopback metadata-server emulator.
    pub async fn for_emulator(base: &Url) -> Result<Self, BlobError> {
        validate_endpoint(base)?;
        if !loopback_host(base) {
            return Err(unavailable(
                "the metadata emulator must use a loopback host",
            ));
        }
        Self::from_base(base).await
    }

    async fn from_base(base: &Url) -> Result<Self, BlobError> {
        let endpoint = base
            .join(METADATA_TOKEN_PATH)
            .map_err(|_| unavailable("invalid metadata server endpoint"))?;
        let client = build_client(|builder| {
            builder
                .connect_timeout(Duration::from_secs(1))
                .timeout(METADATA_REQUEST_TIMEOUT)
        })
        .await?;
        Ok(Self {
            client,
            endpoint,
            cached: Arc::default(),
            clock: MetadataClock::System,
        })
    }

    /// Uses a fixture clock for credential lifetimes and cooldowns.
    #[cfg(feature = "conformance")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_clock(mut self, clock: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        self.clock = MetadataClock::Fixture(Arc::new(clock));
        self
    }

    /// Returns a completion future for the active fixture refresh.
    #[cfg(feature = "conformance")]
    #[doc(hidden)]
    pub async fn fixture_refresh_completion(&self) -> Option<impl Future<Output = ()>> {
        let mut refresh = self.cached.lock().await.refresh.clone()?;
        Some(async move {
            let _ = refresh.changed().await;
        })
    }

    async fn fetch(&self) -> Result<CachedToken, &'static str> {
        let response = self
            .client
            .get(self.endpoint.clone())
            .header(METADATA_FLAVOR, "Google")
            .send()
            .await
            .map_err(|_| "the metadata token request failed")?;
        let mut flavors = response.headers().get_all(METADATA_FLAVOR).iter();
        if response.status() != StatusCode::OK
            || !matches!((flavors.next(), flavors.next()), (Some(value), None) if value == "Google")
        {
            return Err("the metadata server refused the token request");
        }
        let body = bounded_body(response, MAX_TOKEN_REPLY)
            .await
            .map_err(|_| "the metadata token response could not be read")?;
        let received = self.clock.time();
        let Obj(reply) = serde_json::from_slice::<Obj<TokenReply>>(&body)
            .map_err(|_| "the metadata server sent an invalid token reply")?;
        let token = reply.access_token.trim_end_matches('=');
        if !reply.token_type.eq_ignore_ascii_case("Bearer")
            || token.is_empty()
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte))
        {
            return Err("the metadata server sent an invalid token");
        }
        let lifetime = Duration::from_secs(reply.expires_in);
        let expires_at = received
            .checked_add(lifetime)
            .filter(|_| !lifetime.is_zero())
            .ok_or("the metadata server sent an invalid token lifetime")?;
        let refresh_at = expires_at
            .checked_sub(TOKEN_REFRESH_MARGIN.min(lifetime / 2))
            .ok_or("the metadata server sent an invalid token lifetime")?;
        Ok(CachedToken {
            digest: Sha256::digest(reply.access_token.as_bytes()).into(),
            token: Arc::from(reply.access_token),
            refresh_at,
            expires_at,
        })
    }

    fn start_refresh(&self, cache: &mut TokenCache) -> watch::Receiver<Option<&'static str>> {
        let (complete, pending) = watch::channel(None);
        cache.refresh = Some(pending.clone());
        let provider = self.clone();
        tokio::spawn(async move {
            let result = provider.fetch().await;
            let mut cache = provider.cached.lock().await;
            let at = provider.clock.time();
            let failure = result.and_then(|token| cache.install(token, at)).err();
            cache.retry_at = failure.and_then(|_| at.checked_add(TOKEN_FAILURE_COOLDOWN));
            cache.refresh = None;
            complete.send_replace(failure);
        });
        pending
    }
}

#[async_trait]
impl BearerTokenProvider for GcpMetadataTokenProvider {
    async fn token(&self, rejected: Option<u64>) -> Result<BearerCredential, BlobError> {
        let mut refresh = {
            let mut cache = self.cached.lock().await;
            let at = self.clock.time();
            cache.clear_dead_refresh(at);
            if let Some(rejected) = rejected {
                cache.reject(rejected);
            }
            let cooling = cache.retry_at.is_some_and(|retry_at| at < retry_at);
            if let Some(current) = cache.valid_at(at) {
                let credential = cache.credential(current);
                if rejected.is_none()
                    && at >= current.refresh_at
                    && !cooling
                    && cache.refresh.is_none()
                {
                    self.start_refresh(&mut cache);
                }
                return Ok(credential);
            }
            if let Some(refresh) = &cache.refresh {
                refresh.clone()
            } else if cooling {
                return Err(unavailable("the metadata token refresh is in cooldown"));
            } else {
                self.start_refresh(&mut cache)
            }
        };
        for _ in 0..MAX_REFRESH_WAITS {
            let _ = refresh.changed().await;
            let mut cache = self.cached.lock().await;
            cache.clear_dead_refresh(self.clock.time());
            if let Some(current) = cache.valid_at(self.clock.time()) {
                return Ok(cache.credential(current));
            }
            match &cache.refresh {
                Some(next) if !next.same_channel(&refresh) => refresh = next.clone(),
                _ => break,
            }
        }
        Err(unavailable(
            refresh
                .borrow()
                .unwrap_or("the metadata credential is unavailable"),
        ))
    }

    async fn invalidate(&self, rejected: u64) {
        let mut cache = self.cached.lock().await;
        let at = self.clock.time();
        if cache.reject(rejected) {
            cache.retry_at = at.checked_add(TOKEN_FAILURE_COOLDOWN);
        }
    }
}

const STAGING_CHUNK: usize = 256 * 1024;
#[cfg(unix)]
const STAGING_MODE: u32 = 0o600;

struct GcsStaged {
    endpoint: Url,
    bucket: String,
    workspace: WorkspaceId,
    file: Arc<StdFile>,
}

/// The most listing pages that one post-delete check reads.
const MAX_PAGES: usize = 1000;
/// The longest soft delete retention that Cloud Storage allows.
const MAX_SOFT_DELETE_NANOS: u128 = 90 * 86_400 * 1_000_000_000;
/// The largest JSON reply and the largest error body that the backend reads.
const MAX_REPLY: usize = 4 << 20;
const MAX_ERROR: usize = 64 << 10;
/// The bucket fields that `BucketReply` accepts. The nested selections keep
/// out fields such as `lockedTime` that the strict types do not allow.
const BUCKET_FIELDS: &str = "timeCreated,defaultEventBasedHold,versioning/enabled,\
    iamConfiguration(publicAccessPrevention,uniformBucketLevelAccess/enabled),\
    softDeletePolicy(retentionDurationSeconds,effectiveTime),\
    retentionPolicy(retentionPeriod,isLocked)";

/// Bucket settings. An omitted optional setting is off; a `null` fails.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BucketReply {
    time_created: String,
    iam_configuration: Obj<Iam>,
    #[serde(default, deserialize_with = "present")]
    soft_delete_policy: Option<Obj<SoftDelete>>,
    #[serde(default, deserialize_with = "present")]
    retention_policy: Option<Obj<RetentionPolicy>>,
    #[serde(default, deserialize_with = "present")]
    versioning: Option<Obj<Switch>>,
    #[serde(default, deserialize_with = "present")]
    default_event_based_hold: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Iam {
    public_access_prevention: String,
    uniform_bucket_level_access: Obj<Switch>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Switch {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SoftDelete {
    #[serde(deserialize_with = "count")]
    retention_duration_seconds: u64,
    effective_time: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RetentionPolicy {
    #[serde(deserialize_with = "count")]
    retention_period: u64,
    #[serde(default, deserialize_with = "present")]
    is_locked: Option<bool>,
}

/// Object metadata for `fields=name,generation,size,updated`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectMeta {
    name: String,
    #[serde(deserialize_with = "generation")]
    generation: Generation,
    #[serde(deserialize_with = "decimal")]
    size: u64,
    #[serde(deserialize_with = "modification_time")]
    updated: SystemTime,
}

/// An upload reply for `fields=name,generation,size,crc32c`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadReply {
    name: String,
    #[serde(deserialize_with = "generation")]
    generation: Generation,
    #[serde(deserialize_with = "decimal")]
    size: u64,
    crc32c: String,
}

/// One listing page; `items` and `nextPageToken` may be omitted, never `null`.
#[derive(Deserialize)]
#[serde(
    deny_unknown_fields,
    rename_all = "camelCase",
    bound = "T: Deserialize<'de>"
)]
struct Page<T> {
    #[serde(default, deserialize_with = "present")]
    items: Option<Vec<Obj<T>>>,
    #[serde(default, deserialize_with = "present")]
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListedObject {
    name: String,
    #[serde(rename = "updated", deserialize_with = "modification_time")]
    _updated: SystemTime,
}

/// An item of the `versions=true` listing.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Version {
    name: String,
    #[serde(deserialize_with = "generation")]
    generation: Generation,
    /// Set on a noncurrent version that versioning keeps.
    #[serde(default, deserialize_with = "present")]
    time_deleted: Option<String>,
}

/// A Cloud Storage error reply; only `code` and the reasons are used.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorReply {
    error: Obj<ErrorBody>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorBody {
    code: u16,
    errors: Vec<Obj<ErrorEntry>>,
    #[serde(default, deserialize_with = "present", rename = "message")]
    _message: Option<String>,
    #[serde(default, deserialize_with = "present", rename = "status")]
    _status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorEntry {
    reason: String,
    #[serde(default, deserialize_with = "present", rename = "domain")]
    _domain: Option<String>,
    #[serde(default, deserialize_with = "present", rename = "message")]
    _message: Option<String>,
    #[serde(default, deserialize_with = "present", rename = "locationType")]
    _location_type: Option<String>,
    #[serde(default, deserialize_with = "present", rename = "location")]
    _location: Option<String>,
}

/// A JSON object read into `T`; an array or any other form fails.
struct Obj<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Obj<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        T::deserialize(ObjectOnly(input)).map(Obj)
    }
}

impl<T> std::ops::Deref for Obj<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// Reads a struct only from a JSON object. A derived struct otherwise also
/// accepts a positional array.
struct ObjectOnly<D>(D);

impl<'de, D: Deserializer<'de>> Deserializer<'de> for ObjectOnly<D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        self.0.deserialize_any(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_map(visitor)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
        byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
        enum identifier ignored_any
    }
}

/// Follows listing page tokens: at most `MAX_PAGES` pages, and a token seen
/// before means that the listing makes no progress. It keeps a SHA-256 of
/// each token, so its memory stays fixed whatever the token size.
#[derive(Default)]
struct Pages {
    seen: HashSet<[u8; 32]>,
}

impl Pages {
    /// Returns the token of the next page, or `None` after the last page.
    fn follow(&mut self, next: Option<String>) -> Result<Option<String>, BlobError> {
        let Some(token) = next else {
            return Ok(None);
        };
        if self.seen.len() + 1 >= MAX_PAGES {
            return Err(unavailable("the listing has too many pages"));
        }
        if !self.seen.insert(Sha256::digest(token.as_bytes()).into()) {
            return Err(unavailable("the listing repeated a page token"));
        }
        Ok(Some(token))
    }
}

impl GcsBlobStore {
    /// Opens a workspace handle and checks the bucket's privacy and erasure
    /// settings. The service endpoint uses HTTPS or loopback HTTP.
    pub async fn open(config: GcsConfig) -> Result<Self, BlobError> {
        validate_endpoint(&config.endpoint)?;
        validate_bucket(&config.bucket)?;
        let client = build_client(|builder| {
            builder
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(60))
        })
        .await?;
        let core = Arc::new(GcsCore { client, config });
        core.check_permanent_erasure().await?;
        Ok(Self { core })
    }
}

const STORE_ID_MAX_BYTES: usize = 128;

impl GcsCore {
    fn marker_name(&self) -> String {
        format!("{}/store_id", self.config.workspace)
    }

    async fn read_marker(&self) -> Result<Marker, BlobError> {
        let name = self.marker_name();
        let mut url = self.url(&["storage", "v1", "b", &self.config.bucket, "o", &name]);
        url.query_pairs_mut().append_pair("alt", "media");
        let mut response = self.send(Method::GET, url).await?;
        match response.status() {
            StatusCode::NOT_FOUND => return Ok(Marker::Absent),
            StatusCode::OK => {}
            status => return Err(retryable(status_error(status))),
        }
        let mut bytes = Vec::with_capacity(STORE_ID_MAX_BYTES + 1);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| unavailable("blob storage store_id read failed"))?
        {
            if bytes.len().saturating_add(chunk.len()) > STORE_ID_MAX_BYTES {
                return Err(BlobError::Corrupt(
                    "store_id marker is too large".to_owned(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let Some(id) = crate::local::read_marker_contents(bytes.as_slice())? else {
            return Err(BlobError::Corrupt("store_id is empty".to_owned()));
        };
        Ok(Marker::Present(id))
    }

    async fn install_marker(&self, id: StoreId) -> Result<(), BlobError> {
        let name = self.marker_name();
        let payload = id.to_string().into_bytes();
        let size = payload.len() as u64;
        let crc32c = crc32c_base64(!crc32c_update(!0_u32, &payload));
        let mut url = self.url(&["upload", "storage", "v1", "b", &self.config.bucket, "o"]);
        url.query_pairs_mut()
            .append_pair("uploadType", "media")
            .append_pair("name", &name)
            .append_pair("ifGenerationMatch", "0")
            .append_pair("fields", "name,generation,size,crc32c");
        let (response, ()) = self
            .send_with(|| {
                let (url, payload, crc32c) = (url.clone(), payload.clone(), crc32c.clone());
                async move {
                    self.check_permanent_erasure().await.map_err(retryable)?;
                    let request = self
                        .client
                        .post(url)
                        .header(CONTENT_TYPE, "text/plain")
                        .header(CONTENT_LENGTH, size)
                        .header("x-goog-hash", format!("crc32c={crc32c}"))
                        .body(payload);
                    Ok((request, ()))
                }
            })
            .await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::PRECONDITION_FAILED => return Ok(()),
            status => return Err(retryable(status_error(status))),
        }
        let reply: UploadReply = parse(response).await?;
        if reply.name != name || reply.size != size || reply.crc32c != crc32c {
            return Err(unavailable(
                "the store_id upload reply does not match the marker bytes",
            ));
        }
        self.check_permanent_erasure().await.map_err(retryable)?;
        Ok(())
    }

    async fn read_store_id_inner(&self) -> Result<Option<StoreId>, BlobError> {
        match self.read_marker().await? {
            Marker::Absent => Ok(None),
            Marker::Present(id) => Ok(Some(id)),
            Marker::Empty { .. } => Err(BlobError::Corrupt("store_id is empty".to_owned())),
        }
    }

    async fn write_store_id_inner(&self, id: StoreId) -> Result<(), BlobError> {
        self.install_marker(id).await?;
        match self.read_marker().await? {
            Marker::Present(found) if found == id => Ok(()),
            Marker::Present(_) => Err(BlobError::Corrupt(
                "blob store belongs to another store".to_owned(),
            )),
            _ => Err(unavailable("blob storage store_id could not be confirmed")),
        }
    }

    async fn publish_new_inner(&self, staged: Staged) -> Result<PublishOutcome, BlobError> {
        let (size, sha256, staged) = staged.into_backend::<GcsStaged>()?;
        let GcsStaged {
            endpoint,
            bucket,
            workspace,
            file,
        } = *staged;
        // The staged bytes belong to one endpoint, bucket and workspace.
        if endpoint != self.config.endpoint
            || bucket != self.config.bucket
            || workspace != self.config.workspace
        {
            return Err(BlobError::Corrupt("invalid staged blob".to_owned()));
        }
        let blob = BlobRef {
            key: BlobKey::from_sha256_hex(&sha256)?,
            size,
            sha256,
        };
        let name = self.object_name(&blob.key);
        let mut url = self.url(&["upload", "storage", "v1", "b", &self.config.bucket, "o"]);
        url.query_pairs_mut()
            .append_pair("uploadType", "media")
            .append_pair("name", &name)
            .append_pair("ifGenerationMatch", "0")
            .append_pair("fields", "name,generation,size,crc32c");
        let (response, (yielded, crc32c)) = self
            .send_with(|| {
                let (file, blob, url) = (Arc::clone(&file), &blob, url.clone());
                async move {
                    let crc32c = verify_stage(Arc::clone(&file), blob).await?;
                    self.check_permanent_erasure().await.map_err(retryable)?;
                    let yielded = Arc::new(AtomicU64::new(0));
                    let chunks = staged_chunks(file, size).inspect_ok({
                        let yielded = Arc::clone(&yielded);
                        move |chunk| {
                            yielded.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        }
                    });
                    let request = self
                        .client
                        .post(url)
                        .header(CONTENT_TYPE, "application/octet-stream")
                        .header(CONTENT_LENGTH, size)
                        .header("x-goog-hash", format!("crc32c={crc32c}"))
                        .body(reqwest::Body::wrap_stream(chunks));
                    Ok((request, (yielded, crc32c)))
                }
            })
            .await?;
        // An upload has no bucket-settings precondition, so each path checks
        // the settings again after the request. A failure leaves the object
        // for the store's reconciliation: another caller may already use it.
        match response.status() {
            StatusCode::OK => {}
            // The object exists: reuse it only if its bytes match.
            StatusCode::PRECONDITION_FAILED => {
                let generation = self.verify_existing(&blob).await?;
                self.check_permanent_erasure().await.map_err(retryable)?;
                return Ok(PublishOutcome::Existed { blob, generation });
            }
            status => return Err(retryable(status_error(status))),
        }
        if yielded.load(Ordering::Relaxed) != size {
            return Err(unavailable(
                "the upload stream did not yield the staged size",
            ));
        }
        let reply: UploadReply = parse(response).await?;
        if reply.name != name || reply.size != size || reply.crc32c != crc32c {
            return Err(unavailable(
                "the upload reply does not match the staged bytes",
            ));
        }
        self.check_permanent_erasure().await.map_err(retryable)?;
        Ok(PublishOutcome::Created {
            blob,
            generation: reply.generation,
        })
    }

    async fn stat_generation_inner(
        &self,
        key: &BlobKey,
    ) -> Result<(BlobStat, Generation), BlobError> {
        let mut url = self.object_url(key);
        url.query_pairs_mut()
            .append_pair("fields", "name,generation,size,updated");
        let response = self.send(Method::GET, url).await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Err(BlobError::NotFound),
            status => return Err(retryable(status_error(status))),
        }
        let reply: ObjectMeta = parse(response).await?;
        if reply.name != self.object_name(key) {
            return Err(unavailable("blob storage sent invalid object metadata"));
        }
        let stat = BlobStat {
            size: reply.size,
            modified: Some(reply.updated),
        };
        Ok((stat, reply.generation))
    }

    async fn delete_many_inner(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        // A key listed twice is erased once: a second pass would delete a
        // replacement made after the first.
        let mut seen = HashSet::new();
        let mut removed = 0_u64;
        for key in keys.iter().filter(|key| seen.insert(*key)) {
            if self.erase(key).await? == DeleteOutcome::Deleted {
                removed += 1;
            }
        }
        Ok(removed)
    }

    async fn list_page_inner(
        &self,
        after: Option<&BlobKey>,
        limit: u32,
    ) -> Result<BlobPage, BlobError> {
        let workspace_prefix = format!("{}/", self.config.workspace);
        let prefix = format!("{workspace_prefix}sha256/");
        let start = after.map(|key| self.object_name(key));
        let mut keys: Vec<BlobKey> = Vec::new();
        let mut unexpected = 0_u64;
        let (mut pages, mut page_token) = (Pages::default(), None::<String>);
        let max_results = limit.saturating_add(1).to_string();
        let mut query = vec![
            ("prefix", prefix.as_str()),
            ("maxResults", max_results.as_str()),
            ("fields", "nextPageToken,items(name,updated)"),
        ];
        if let Some(start) = &start {
            query.push(("startOffset", start.as_str()));
        }
        // The service may return a short page before the end; follow its token.
        while keys.len() < limit as usize {
            let (items, next) = self
                .list_page::<ListedObject>(&query, page_token.as_deref())
                .await?;
            // `startOffset` is inclusive; unexpected names are counted and skipped.
            for item in &items {
                match item
                    .name
                    .strip_prefix(&workspace_prefix)
                    .and_then(|rest| rest.parse::<BlobKey>().ok())
                {
                    Some(key) if after.is_none_or(|after| &key > after) => keys.push(key),
                    Some(_) => {}
                    None => unexpected = unexpected.saturating_add(1),
                }
            }
            page_token = pages.follow(next)?;
            if page_token.is_none() {
                break;
            }
        }
        keys.truncate(limit as usize);
        Ok(BlobPage {
            keys,
            skipped: false,
            unexpected,
        })
    }

    /// Reads the bucket settings and refuses a bucket that keeps or holds
    /// deleted bytes, or that is not private (see `bucket_settings`).
    async fn check_permanent_erasure(&self) -> Result<bool, BlobError> {
        let mut url = self.url(&["storage", "v1", "b", &self.config.bucket]);
        url.query_pairs_mut().append_pair("fields", BUCKET_FIELDS);
        let response = self.send(Method::GET, url).await?;
        if response.status() != StatusCode::OK {
            return Err(status_error(response.status()));
        }
        // The service's own time, never the local clock, bounds the proof.
        let mut dates = response.headers().get_all(DATE).iter();
        let now = match (dates.next(), dates.next()) {
            (Some(date), None) => date.to_str().ok().and_then(http_date_nanos),
            _ => None,
        }
        .ok_or_else(|| unavailable("blob storage did not report one valid time"))?;
        bucket_settings(&parse(response).await?, now)
    }

    fn object_name(&self, key: &BlobKey) -> String {
        format!("{}/{key}", self.config.workspace)
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.config.endpoint.clone();
        // `open` refuses an endpoint that cannot be a base. Each segment is
        // percent-encoded, `/` included.
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    fn object_url(&self, key: &BlobKey) -> Url {
        let name = self.object_name(key);
        self.url(&["storage", "v1", "b", &self.config.bucket, "o", &name])
    }

    async fn send(&self, method: Method, url: Url) -> Result<Response, BlobError> {
        let (response, ()) = self
            .send_with(|| {
                std::future::ready(Ok((self.client.request(method.clone(), url.clone()), ())))
            })
            .await?;
        Ok(response)
    }

    async fn send_with<F, T: Send>(
        &self,
        make_request: impl Fn() -> F + Send,
    ) -> Result<(Response, T), BlobError>
    where
        F: Future<Output = Result<(RequestBuilder, T), BlobError>> + Send,
    {
        let (request, attempt) = make_request().await?;
        let Some(provider) = &self.config.tokens else {
            return Ok((request.send().await.map_err(transport)?, attempt));
        };
        let token_error = |_| unavailable("the blob storage credential is unavailable");
        let token = provider.token(None).await.map_err(token_error)?;
        let response = request
            .bearer_auth(&*token.token)
            .send()
            .await
            .map_err(transport)?;
        if response.status() != StatusCode::UNAUTHORIZED {
            return Ok((response, attempt));
        }
        let replacement = provider
            .token(Some(token.generation))
            .await
            .map_err(token_error)?;
        if token.token == replacement.token {
            return Ok((response, attempt));
        }
        let (request, retry) = make_request().await?;
        let current = provider.token(None).await.map_err(token_error)?;
        if token.token == current.token {
            return Ok((response, attempt));
        }
        drop(response);
        let response = request
            .bearer_auth(&*current.token)
            .send()
            .await
            .map_err(transport)?;
        if response.status() == StatusCode::UNAUTHORIZED {
            provider.invalidate(current.generation).await;
        }
        Ok((response, retry))
    }

    /// Requests one page of the bucket's object listing.
    async fn list_response(
        &self,
        query: &[(&str, &str)],
        page_token: Option<&str>,
    ) -> Result<Response, BlobError> {
        let mut url = self.url(&["storage", "v1", "b", &self.config.bucket, "o"]);
        {
            let mut pairs = url.query_pairs_mut();
            pairs.extend_pairs(query);
            if let Some(token) = page_token {
                pairs.append_pair("pageToken", token);
            }
        }
        self.send(Method::GET, url).await
    }

    /// Reads one listing page: its items and the token of the next page.
    async fn list_page<T: DeserializeOwned>(
        &self,
        query: &[(&str, &str)],
        page_token: Option<&str>,
    ) -> Result<(Vec<T>, Option<String>), BlobError> {
        page_of(self.list_response(query, page_token).await?).await
    }

    /// After a delete, confirms that the bucket keeps no deleted copy of the
    /// key: the settings are still off, no noncurrent version of the name and
    /// no soft-deleted object under it exists, and `generation` is not listed.
    /// A newer live generation is not a copy. A failure is `Unavailable`, so
    /// the caller keeps its erasure record.
    async fn check_erased(
        &self,
        key: &BlobKey,
        generation: Option<Generation>,
    ) -> Result<(), BlobError> {
        let proven_clear = self.check_permanent_erasure().await.map_err(retryable)?;
        let name = self.object_name(key);
        let kept = || unavailable("the bucket still keeps a deleted copy of the blob");
        let fields = "nextPageToken,items(name,generation,timeDeleted)";
        let query = [
            ("prefix", name.as_str()),
            ("versions", "true"),
            ("fields", fields),
        ];
        let (mut pages, mut token) = (Pages::default(), None::<String>);
        loop {
            let (items, next) = self.list_page::<Version>(&query, token.as_deref()).await?;
            // Every item must be well formed, before the name is compared.
            for item in &items {
                let deleted = item.time_deleted.as_deref();
                if item.name.is_empty() || deleted.is_some_and(|time| unix_nanos(time).is_none()) {
                    return Err(unavailable("blob storage sent an invalid version"));
                }
                if item.name == name && (deleted.is_some() || generation == Some(item.generation)) {
                    return Err(kept());
                }
            }
            token = pages.follow(next)?;
            if token.is_none() {
                break;
            }
        }
        let query = [
            ("prefix", name.as_str()),
            ("softDeleted", "true"),
            ("fields", "nextPageToken,items(name,generation)"),
        ];
        let (mut pages, mut token) = (Pages::default(), None::<String>);
        loop {
            let response = self.list_response(&query, token.as_deref()).await?;
            // A bucket without a soft delete policy refuses this listing.
            // That proves no kept copy only if soft delete was off long
            // enough for any earlier copy to expire.
            if token.is_none() && response.status() == StatusCode::BAD_REQUEST {
                if proven_clear
                    && soft_delete_policy_required(&bounded_body(response, MAX_ERROR).await?)
                {
                    return Ok(());
                }
                return Err(unavailable("blob storage refused the soft-deleted listing"));
            }
            // Any soft-deleted object under the name, also a longer name, fails.
            let (items, next) = page_of::<IgnoredAny>(response).await?;
            if !items.is_empty() {
                return Err(kept());
            }
            token = pages.follow(next)?;
            if token.is_none() {
                return Ok(());
            }
        }
    }

    async fn delete_if_generation_inner(
        &self,
        key: &BlobKey,
        generation: Generation,
    ) -> Result<DeleteOutcome, BlobError> {
        // No delete goes out for a generation that no object can have.
        if generation.get() == 0 {
            return Err(BlobError::Internal(
                "blob generation 0 is invalid".to_owned(),
            ));
        }
        let mut url = self.object_url(key);
        url.query_pairs_mut()
            .append_pair("ifGenerationMatch", &generation.to_string());
        let response = self.send(Method::DELETE, url).await?;
        let outcome = match response.status() {
            StatusCode::NO_CONTENT => DeleteOutcome::Deleted,
            StatusCode::NOT_FOUND => DeleteOutcome::Gone,
            // A newer generation is live; the requested one must still be gone.
            StatusCode::PRECONDITION_FAILED => DeleteOutcome::GenerationChanged,
            // A hold, a retention lock or an auth failure keeps the record.
            status => return Err(retryable(status_error(status))),
        };
        self.check_erased(key, Some(generation)).await?;
        Ok(outcome)
    }

    /// Deletes the live generation of `key` with a fence, then proves
    /// erasure; a missing key is proven erased too.
    async fn erase(&self, key: &BlobKey) -> Result<DeleteOutcome, BlobError> {
        match self.stat_generation_inner(key).await {
            Ok((_, generation)) => match self.delete_if_generation_inner(key, generation).await? {
                DeleteOutcome::GenerationChanged => {
                    Err(unavailable("blob generation changed during delete"))
                }
                outcome => Ok(outcome),
            },
            Err(BlobError::NotFound) => {
                self.check_erased(key, None).await?;
                Ok(DeleteOutcome::Gone)
            }
            Err(error) => Err(error),
        }
    }

    /// Opens the media of `key` and checks it against the metadata of the
    /// same generation: a full 200 reply with no `Content-Range`, and a
    /// `Content-Length`, when sent, equal to the metadata size.
    async fn media(&self, key: &BlobKey) -> Result<(Response, u64, Generation), BlobError> {
        let mut url = self.object_url(key);
        url.query_pairs_mut().append_pair("alt", "media");
        let response = self.send(Method::GET, url).await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Err(BlobError::NotFound),
            status => return Err(retryable(status_error(status))),
        }
        let mut values = response.headers().get_all("x-goog-generation").iter();
        let generation = match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok().and_then(parse_generation),
            _ => None,
        }
        .ok_or_else(|| unavailable("blob storage did not report one generation"))?;
        let (stat, current) = self.stat_generation_inner(key).await?;
        if current != generation
            || response.headers().contains_key(CONTENT_RANGE)
            || response
                .content_length()
                .is_some_and(|length| length != stat.size)
        {
            return Err(unavailable("blob storage sent a partial or changed blob"));
        }
        Ok((response, stat.size, generation))
    }

    /// Reads the object at `blob.key` and returns its generation if its bytes
    /// match `blob`. Never changes the object.
    async fn verify_existing(&self, blob: &BlobRef) -> Result<Generation, BlobError> {
        let (mut response, size, generation) = match self.media(&blob.key).await {
            Err(BlobError::NotFound) => {
                return Err(unavailable("the existing blob was removed during publish"));
            }
            media => media?,
        };
        let mut hasher = Sha256::new();
        let mut read = 0_u64;
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            read = read.saturating_add(chunk.len() as u64);
            if read > blob.size {
                break;
            }
            hasher.update(&chunk);
        }
        if size != blob.size || read != blob.size || lower_hex(&hasher.finalize()) != blob.sha256 {
            return Err(BlobError::Corrupt(
                "an existing blob does not match its content key".to_owned(),
            ));
        }
        Ok(generation)
    }
}

impl fmt::Debug for GcsBlobStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GcsBlobStore")
            .field("bucket", &self.core.config.bucket)
            .field("workspace", &self.core.config.workspace)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl PinnedBlobRoot for GcsPinnedRoot {
    async fn confirm_marker(&self, _expected: StoreId) -> Result<Marker, BlobError> {
        self.core.read_marker().await
    }

    async fn install_marker(&self, id: StoreId) -> Result<(), BlobError> {
        self.core.install_marker(id).await
    }

    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        self.core.read_store_id_inner().await
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        self.core.write_store_id_inner(id).await
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.core.erase(key).await.map(|_| ())
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        self.core.delete_many_inner(keys).await
    }

    async fn list_page(&self, after: Option<&BlobKey>, limit: u32) -> Result<BlobPage, BlobError> {
        self.core.list_page_inner(after, limit).await
    }

    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
        self.core
            .stat_generation_inner(key)
            .await
            .map(|(stat, _)| stat)
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        match self.core.publish_new_inner(staged).await? {
            PublishOutcome::Created { blob, .. } | PublishOutcome::Existed { blob, .. } => Ok(blob),
        }
    }
}

#[async_trait]
impl BlobStore for GcsBlobStore {
    async fn pin_root(&self) -> Result<Arc<dyn PinnedBlobRoot>, BlobError> {
        Ok(Arc::new(GcsPinnedRoot {
            core: Arc::clone(&self.core),
        }))
    }

    async fn stage(
        &self,
        body: &mut (dyn AsyncRead + Send + Unpin),
        max_bytes: u64,
    ) -> Result<Staged, BlobError> {
        let directory = self.core.config.staging_dir.clone();
        #[cfg(feature = "conformance")]
        let unlink = self.core.config.unlink;
        #[cfg(not(feature = "conformance"))]
        let unlink = None;
        let cleanup = Arc::clone(&self.core.config.cleanup);
        let file = tokio::task::spawn_blocking(move || {
            sweep_staging(&cleanup);
            let directory = directory.unwrap_or_else(tempfile::env::temp_dir);
            let file = open_staging_file(&directory, unlink, &cleanup)
                .map_err(|_| unavailable("blob staging file creation failed"))?;
            #[cfg(unix)]
            prepare_staging_file(&file)?;
            Ok::<_, BlobError>(file)
        })
        .await
        .map_err(|_| unavailable("blob staging task failed"))??;
        #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
        let _ = tests::STAGING_FILE.try_with(|slot| slot.set(file.try_clone().ok()));
        let mut file = File::from_std(file);
        let mut reader = body.take(max_bytes.saturating_add(1));
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        let mut head = Vec::with_capacity(512);
        let mut buffer = vec![0; STAGING_CHUNK];
        loop {
            let read = reader
                .read(&mut buffer)
                .await
                .map_err(|_| unavailable("blob staging read failed"))?;
            if read == 0 {
                break;
            }
            size = size
                .checked_add(read as u64)
                .filter(|size| *size <= max_bytes)
                .ok_or(BlobError::TooLarge { limit: max_bytes })?;
            let chunk = &buffer[..read];
            file.write_all(chunk)
                .await
                .map_err(|_| unavailable("blob staging write failed"))?;
            hasher.update(chunk);
            head.extend_from_slice(&chunk[..read.min(512 - head.len())]);
        }
        file.flush()
            .await
            .map_err(|_| unavailable("blob staging write failed"))?;
        let sha256 = lower_hex(&hasher.finalize());
        let staged = GcsStaged {
            endpoint: self.core.config.endpoint.clone(),
            bucket: self.core.config.bucket.clone(),
            workspace: self.core.config.workspace.clone(),
            file: Arc::new(file.into_std().await),
        };
        Ok(Staged::new(size, sha256, head, staged))
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        match self.core.publish_new_inner(staged).await? {
            PublishOutcome::Created { blob, .. } | PublishOutcome::Existed { blob, .. } => Ok(blob),
        }
    }

    async fn publish_new(&self, staged: Staged) -> Result<PublishOutcome, BlobError> {
        self.core.publish_new_inner(staged).await
    }

    async fn discard(&self, staged: Staged) {
        drop(staged);
    }

    async fn get(&self, key: &BlobKey) -> Result<BlobObject, BlobError> {
        let (response, size, _) = self.core.media(key).await?;
        // A body shorter or longer than `size` ends the read with an error.
        let chunks = stream::unfold(
            (Some(response), 0_u64),
            move |(response, read)| async move {
                let mut response = response?;
                let (item, read) = match response.chunk().await {
                    Ok(Some(chunk)) => {
                        let read = read.saturating_add(chunk.len() as u64);
                        (
                            if read > size {
                                Err(size_mismatch())
                            } else {
                                Ok(chunk)
                            },
                            read,
                        )
                    }
                    Ok(None) if read == size => return None,
                    Ok(None) => (Err(size_mismatch()), read),
                    Err(_) => (Err(io::Error::other("blob storage body read failed")), read),
                };
                let next = item.is_ok().then_some(response);
                Some((item, (next, read)))
            },
        );
        Ok(BlobObject {
            size,
            reader: Box::pin(StreamReader::new(chunks)),
        })
    }

    async fn stat(&self, key: &BlobKey) -> Result<BlobStat, BlobError> {
        self.core
            .stat_generation_inner(key)
            .await
            .map(|(stat, _)| stat)
    }

    async fn stat_generation(&self, key: &BlobKey) -> Result<(BlobStat, Generation), BlobError> {
        self.core.stat_generation_inner(key).await
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        self.core.erase(key).await.map(|_| ())
    }

    async fn delete_if_generation(
        &self,
        key: &BlobKey,
        generation: Generation,
    ) -> Result<DeleteOutcome, BlobError> {
        self.core.delete_if_generation_inner(key, generation).await
    }

    async fn delete_many(&self, keys: &[BlobKey]) -> Result<u64, BlobError> {
        self.core.delete_many_inner(keys).await
    }

    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError> {
        self.core
            .list_page_inner(after, limit)
            .await
            .map(|page| page.keys)
    }

    async fn read_store_id(&self) -> Result<Option<StoreId>, BlobError> {
        self.core.read_store_id_inner().await
    }

    async fn write_store_id(&self, id: StoreId) -> Result<(), BlobError> {
        self.core.write_store_id_inner(id).await
    }

    async fn presign_get(&self, _key: &BlobKey, _ttl: Duration) -> Result<Option<Url>, BlobError> {
        Ok(None)
    }
}

/// Checks the Cloud Storage bucket name rules: 3 to 63 characters, or up to
/// 222 with dots and at most 63 between dots; a letter or digit at each end;
/// not an IPv4 address; no `goog` prefix and no `google` or `g00gle`.
pub fn validate_bucket(name: &str) -> Result<(), BlobError> {
    let max = if name.contains('.') { 222 } else { 63 };
    let valid = (3..=max).contains(&name.len())
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_.".contains(&byte)
        })
        && name.split('.').all(|part| (1..=63).contains(&part.len()))
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name.ends_with(|last: char| last.is_ascii_alphanumeric())
        && name.parse::<Ipv4Addr>().is_err()
        && !name.starts_with("goog")
        && !name.contains("google")
        && !name.contains("g00gle");
    if valid {
        Ok(())
    } else {
        Err(BlobError::Internal(
            "invalid blob storage bucket name".to_owned(),
        ))
    }
}

async fn build_client(
    configure: impl FnOnce(ClientBuilder) -> ClientBuilder + Send + 'static,
) -> Result<Client, BlobError> {
    // TLS trust initialization can perform blocking OS I/O.
    let result = tokio::task::spawn_blocking(move || {
        configure(
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none()),
        )
        .build()
    })
    .await;
    let setup_failed = || BlobError::Internal("blob storage client setup failed".to_owned());
    result
        .map_err(|_| setup_failed())?
        .map_err(|_| setup_failed())
}

fn loopback_host(endpoint: &Url) -> bool {
    match endpoint.host() {
        Some(Host::Ipv4(address)) => IpAddr::V4(address).is_loopback(),
        Some(Host::Ipv6(address)) => IpAddr::V6(address).is_loopback(),
        Some(Host::Domain(_)) | None => false,
    }
}

/// Accepts an HTTPS service root or loopback HTTP, with no credentials, query
/// or fragment.
fn validate_endpoint(endpoint: &Url) -> Result<(), BlobError> {
    if !(endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback_host(endpoint)))
        || endpoint.cannot_be_a_base()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
    {
        return Err(invalid_endpoint());
    }
    Ok(())
}

/// The refusal of an endpoint. Its text never holds the endpoint.
fn invalid_endpoint() -> BlobError {
    BlobError::Internal("blob storage endpoint must be an HTTPS service root".to_owned())
}

/// Reads an optional field that may be omitted but is never `null`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(input).map(Some)
}

/// Reads a decimal string such as a generation or a size.
fn decimal<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    let text = String::deserialize(input)?;
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(de::Error::custom("not a decimal string"));
    }
    text.parse().map_err(de::Error::custom)
}

/// Reads a generation (see `parse_generation`).
fn generation<'de, D: Deserializer<'de>>(input: D) -> Result<Generation, D::Error> {
    parse_generation(&String::deserialize(input)?)
        .ok_or_else(|| de::Error::custom("not a generation"))
}

/// The one generation parser: decimal digits only, no sign, greater than 0.
fn parse_generation(text: &str) -> Option<Generation> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let value: u64 = digits.then(|| text.parse().ok()).flatten()?;
    (value > 0).then_some(Generation::new(value))
}

/// Reads a count that Cloud Storage sends as a decimal string or a number.
fn count<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    match Value::deserialize(input)? {
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| de::Error::custom("not a count")),
        value => decimal(value).map_err(de::Error::custom),
    }
}

fn unavailable(message: &str) -> BlobError {
    BlobError::Unavailable(message.to_owned())
}

/// Reads a JSON reply into a strict type; any other form is `Unavailable`.
async fn parse<T: DeserializeOwned>(response: Response) -> Result<T, BlobError> {
    let body = bounded_body(response, MAX_REPLY).await?;
    serde_json::from_slice::<Obj<T>>(&body)
        .map(|reply| reply.0)
        .map_err(|_| unavailable("blob storage sent an invalid reply"))
}

/// Reads a 200 listing page. An empty page token is invalid.
async fn page_of<T: DeserializeOwned>(
    response: Response,
) -> Result<(Vec<T>, Option<String>), BlobError> {
    if response.status() != StatusCode::OK {
        return Err(retryable(status_error(response.status())));
    }
    let page: Page<T> = parse(response).await?;
    if page.next_page_token.as_deref() == Some("") {
        return Err(unavailable("blob storage sent an empty page token"));
    }
    let items = page.items.unwrap_or_default();
    Ok((
        items.into_iter().map(|item| item.0).collect(),
        page.next_page_token,
    ))
}

fn size_mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the blob size did not match its metadata",
    )
}

fn retryable(error: BlobError) -> BlobError {
    match error {
        BlobError::Internal(message) => BlobError::Unavailable(message),
        error => error,
    }
}

/// Reads a body of at most `limit` bytes. The body is never logged or shown.
async fn bounded_body(mut response: Response, limit: usize) -> Result<Vec<u8>, BlobError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > limit {
            return Err(unavailable("blob storage sent a body over the limit"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Recognizes the Cloud Storage error for a soft-deleted listing on a bucket
/// without a soft delete policy: code 400 with exactly one error, of reason
/// `SoftDeletePolicyRequired`, in the strict error form.
fn soft_delete_policy_required(body: &[u8]) -> bool {
    serde_json::from_slice::<Obj<ErrorReply>>(body).is_ok_and(|reply| {
        reply.error.code == 400
            && matches!(&reply.error.errors[..], [entry] if entry.reason == "SoftDeletePolicyRequired")
    })
}

/// Refuses a bucket that keeps or holds deleted objects, or that is not
/// private. Returns whether soft delete is proven off for any object that
/// the bucket can still hold: the policy is present with a zero duration, and
/// it took effect no later than the bucket's creation or more than 90 days
/// (the longest retention) before `now`, the service time in nanoseconds
/// since 1970. `now` has whole seconds, so it is a lower bound; a time a
/// second or more after it is in the future and fails.
fn bucket_settings(bucket: &BucketReply, now: u128) -> Result<bool, BlobError> {
    let time = |text: &str| {
        unix_nanos(text)
            .filter(|time| *time < now + 1_000_000_000)
            .ok_or_else(|| unavailable("blob storage sent an invalid or future bucket time"))
    };
    let created = time(&bucket.time_created)?;
    let refuse = |message: &str| {
        Err(BlobError::Internal(format!(
            "the blob storage bucket {message}"
        )))
    };
    if bucket
        .soft_delete_policy
        .as_ref()
        .is_some_and(|policy| policy.retention_duration_seconds != 0)
        || bucket
            .retention_policy
            .as_ref()
            .is_some_and(|policy| policy.retention_period != 0 || policy.is_locked == Some(true))
        || bucket
            .versioning
            .as_ref()
            .is_some_and(|versioning| versioning.enabled)
        || bucket.default_event_based_hold == Some(true)
    {
        return refuse(
            "keeps deleted objects; turn off soft delete, versioning, the retention \
             policy and the default event-based hold",
        );
    }
    let iam = &bucket.iam_configuration;
    if iam.public_access_prevention != "enforced" || !iam.uniform_bucket_level_access.enabled {
        return refuse("must enforce public access prevention and uniform bucket-level access");
    }
    let Some(policy) = &bucket.soft_delete_policy else {
        return Ok(false);
    };
    let effective = time(&policy.effective_time)?;
    Ok(effective <= created || now.saturating_sub(effective) > MAX_SOFT_DELETE_NANOS)
}

/// Parses an IMF-fixdate HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`) as
/// nanoseconds: whole seconds only, and a weekday that matches the date.
fn http_date_nanos(text: &str) -> Option<u128> {
    let (weekday, date) = text.split_once(", ")?;
    let parts: Vec<&str> = date.split(' ').collect();
    let [day, month, year, time, "GMT"] = parts[..] else {
        return None;
    };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = months.iter().position(|name| *name == month)? + 1;
    if time.len() != 8 {
        return None;
    }
    let nanos = unix_nanos(&format!("{year}-{month:02}-{day}T{time}Z"))?;
    // 1 January 1970 was a Thursday.
    let weekdays = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let day_of_week = usize::try_from(nanos / 86_400_000_000_000 % 7).ok()?;
    (weekdays[day_of_week] == weekday).then_some(nanos)
}

/// Parses an RFC 3339 time (`YYYY-MM-DDTHH:MM:SS`, an optional fraction of 1
/// to 9 digits, and `Z` or an offset `+HH:MM` or `-HH:MM`) from 1970 UTC on
/// as nanoseconds, checking the calendar.
fn unix_nanos(text: &str) -> Option<u128> {
    let number = |part: &str, length: usize| {
        let digits = part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| part.parse::<u64>().ok()).flatten()
    };
    let (text, offset) = if let Some(text) = text.strip_suffix('Z') {
        (text, 0_i128)
    } else {
        let (text, zone) = text.split_at_checked(text.len().checked_sub(6)?)?;
        let sign = match zone.as_bytes() {
            [b'+', .., b':', _, _] => 1,
            [b'-', .., b':', _, _] => -1,
            _ => return None,
        };
        let (hours, minutes) = (number(zone.get(1..3)?, 2)?, number(zone.get(4..)?, 2)?);
        if hours > 23 || minutes > 59 {
            return None;
        }
        (text, sign * i128::from(hours * 3_600 + minutes * 60))
    };
    let (date, time) = text.split_once('T')?;
    let (time, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let (mut date, mut time) = (date.splitn(3, '-'), time.splitn(3, ':'));
    let (year, month, day) = (
        number(date.next()?, 4)?,
        number(date.next()?, 2)?,
        number(date.next()?, 2)?,
    );
    let (hour, minute, second) = (
        number(time.next()?, 2)?,
        number(time.next()?, 2)?,
        number(time.next()?, 2)?,
    );
    if !(1..=12).contains(&month) || !(1..=9).contains(&fraction.len()) {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || year < 1970
        || day == 0
        || day > month_days[usize::try_from(month - 1).ok()?]
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    // Days from the civil date, with the year starting in March.
    let (year, month) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era_day = year % 400 * 365 + year % 400 / 4 - year % 400 / 100;
    let days = year / 400 * 146_097 + era_day + (153 * month + 2) / 5 + day - 1 - 719_468;
    let nanos: u128 = format!("{fraction:0<9}").parse().ok()?;
    let local = i128::from(days * 86_400 + hour * 3_600 + minute * 60 + second);
    Some(u128::try_from(local - offset).ok()? * 1_000_000_000 + nanos)
}

fn modification_time<'de, D: Deserializer<'de>>(input: D) -> Result<SystemTime, D::Error> {
    let text = String::deserialize(input)?;
    let time = unix_nanos(&text).and_then(|nanos| {
        let seconds = u64::try_from(nanos / 1_000_000_000).ok()?;
        let subsecond = u32::try_from(nanos % 1_000_000_000).ok()?;
        UNIX_EPOCH.checked_add(Duration::new(seconds, subsecond))
    });
    time.ok_or_else(|| de::Error::custom("invalid object modification time"))
}

/// Removes queued staging paths and keeps each one that fails to go.
fn sweep_staging(cleanup: &StagingCleanup) {
    if let Ok(mut paths) = cleanup.lock() {
        paths.retain(|path| {
            std::fs::remove_file(path).is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
        });
    }
}

#[cfg(unix)]
fn open_staging_file(
    directory: &Path,
    unlink: StagingUnlink,
    cleanup: &StagingCleanup,
) -> io::Result<StdFile> {
    #[cfg(target_os = "linux")]
    {
        use nix::libc::{EISDIR, ENOENT, EOPNOTSUPP, O_TMPFILE};
        use std::os::unix::fs::OpenOptionsExt;

        match StdFile::options()
            .read(true)
            .write(true)
            .mode(STAGING_MODE)
            .custom_flags(O_TMPFILE)
            .open(directory)
        {
            Err(error) if matches!(error.raw_os_error(), Some(EISDIR | ENOENT | EOPNOTSUPP)) => {}
            Ok(_) if unlink.is_some() => {}
            result => return result,
        }
    }
    let (file, mut path) = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(STAGING_MODE))
        .tempfile_in(directory)?
        .into_parts();
    let unlink = unlink.unwrap_or(|path| std::fs::remove_file(path));
    if let Err(error) = unlink(&path) {
        // The store owns the path when the retry also fails.
        if unlink(&path).is_err()
            && let (Ok(kept), Ok(mut queue)) = (path.keep(), cleanup.lock())
        {
            queue.push(kept);
        }
        return Err(error);
    }
    path.disable_cleanup(true);
    Ok(file)
}

#[cfg(not(unix))]
fn open_staging_file(dir: &Path, _: StagingUnlink, _: &StagingCleanup) -> io::Result<StdFile> {
    tempfile::tempfile_in(dir)
}

#[cfg(unix)]
fn prepare_staging_file(file: &StdFile) -> Result<(), BlobError> {
    file.set_permissions(std::fs::Permissions::from_mode(STAGING_MODE))
        .map_err(|_| unavailable("blob staging file permission change failed"))?;
    verify_staging_file(file)
}

#[cfg(unix)]
fn verify_staging_file(file: &StdFile) -> Result<(), BlobError> {
    let meta = file
        .metadata()
        .map_err(|_| unavailable("blob staging file metadata read failed"))?;
    if meta.nlink() != 0 || meta.mode() & 0o777 != STAGING_MODE {
        return Err(unavailable(
            "blob staging file has invalid permissions or links",
        ));
    }
    Ok(())
}

/// Reads from byte zero with an independent offset for each stream.
fn staged_chunks(file: Arc<StdFile>, limit: u64) -> impl Stream<Item = io::Result<Vec<u8>>> {
    stream::try_unfold((file, 0_u64), move |(file, offset)| async move {
        if offset == limit {
            return Ok(None);
        }
        let count = usize::try_from(limit - offset)
            .unwrap_or(usize::MAX)
            .min(STAGING_CHUNK);
        let (file, bytes) = tokio::task::spawn_blocking(move || {
            let mut bytes = vec![0; count];
            let read = loop {
                #[cfg(unix)]
                let result = file.read_at(&mut bytes, offset);
                #[cfg(windows)]
                let result = file.seek_read(&mut bytes, offset);
                match result {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    result => break result?,
                }
            };
            bytes.truncate(read);
            Ok::<_, io::Error>((file, bytes))
        })
        .await
        .map_err(|_| io::Error::other("blob staging task failed"))??;
        if bytes.is_empty() {
            return Ok(None);
        }
        let next = offset + bytes.len() as u64;
        Ok(Some((bytes, (file, next))))
    })
}

async fn verify_stage(file: Arc<StdFile>, blob: &BlobRef) -> Result<String, BlobError> {
    let chunks = staged_chunks(file, blob.size.saturating_add(1));
    pin_mut!(chunks);
    let mut hasher = Sha256::new();
    let mut crc32c = !0_u32;
    let mut size = 0_u64;
    while let Some(chunk) = chunks
        .try_next()
        .await
        .map_err(|_| unavailable("blob staging read failed"))?
    {
        size += chunk.len() as u64;
        hasher.update(&chunk);
        crc32c = crc32c_update(crc32c, &chunk);
    }
    if size != blob.size || lower_hex(&hasher.finalize()) != blob.sha256 {
        return Err(BlobError::Corrupt("invalid staged blob".to_owned()));
    }
    Ok(crc32c_base64(!crc32c))
}

/// Gives conformance fixtures a weak reference to the staged file handle.
#[cfg(feature = "conformance")]
pub fn fixture_gcs_staged_file(staged: &Staged) -> Option<std::sync::Weak<StdFile>> {
    staged
        .backend_ref::<GcsStaged>()
        .map(|staged| Arc::downgrade(&staged.file))
}

/// The `crc32c` value that Cloud Storage reports for `bytes`, for fixtures.
#[cfg(feature = "conformance")]
pub fn fixture_crc32c(bytes: &[u8]) -> String {
    crc32c_base64(!crc32c_update(!0_u32, bytes))
}

fn crc32c_update(state: u32, bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0_u32; 256];
        let mut index = 0_u32;
        while index < 256 {
            let mut crc = index;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0x82F6_3B78
                } else {
                    crc >> 1
                };
                bit += 1;
            }
            table[index as usize] = crc;
            index += 1;
        }
        table
    };
    bytes.iter().fold(state, |crc, &byte| {
        TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

/// Encodes the big-endian Castagnoli checksum in the form Cloud Storage uses.
fn crc32c_base64(crc: u32) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    crc.to_be_bytes()
        .chunks(3)
        .flat_map(|chunk| {
            let bits = chunk
                .iter()
                .enumerate()
                .fold(0_u32, |bits, (index, &byte)| {
                    bits | (u32::from(byte) << (16 - 8 * index))
                });
            (0..4).map(move |index| {
                if index <= chunk.len() {
                    char::from(ALPHABET[((bits >> (18 - 6 * index)) & 63) as usize])
                } else {
                    '='
                }
            })
        })
        .collect()
}

/// Maps a status that the caller did not expect. Never includes a body.
fn status_error(status: StatusCode) -> BlobError {
    let message = format!("blob storage returned HTTP {}", status.as_u16());
    if status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
    {
        BlobError::Unavailable(message)
    } else {
        BlobError::Internal(message)
    }
}

fn transport(error: reqwest::Error) -> BlobError {
    // The error can name the URL or the peer; its text never goes into an error.
    drop(error);
    unavailable("blob storage request failed")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        BlobError, BucketReply, GcsConfig, GcsCore, Generation, Obj, ObjectMeta, Page,
        STORE_ID_MAX_BYTES, UploadReply, Url, Version, bucket_settings, crc32c_base64,
        crc32c_update, http_date_nanos, parse_generation, soft_delete_policy_required, unix_nanos,
        validate_bucket, validate_endpoint,
    };
    use serde_json::json;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tokio::task_local! {
        pub(super) static STAGING_FILE: std::cell::Cell<Option<std::fs::File>>;
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn open_staging_handles(file: &std::fs::File) -> usize {
        use std::os::unix::fs::MetadataExt;

        let staging = file.metadata().expect("staging file metadata");
        std::fs::read_dir("/dev/fd")
            .expect("open descriptors")
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                #[cfg(target_os = "macos")]
                let path = (path.metadata().ok()?.ino() == staging.ino())
                    .then(|| std::fs::File::open(path).ok())??;
                path.metadata().ok()
            })
            .filter(|meta| (meta.dev(), meta.ino()) == (staging.dev(), staging.ino()))
            .count()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn cancelled_stage_releases_its_open_handle() {
        use std::{cell::Cell, time::Duration};

        use tokio::io::AsyncWriteExt;

        let store = super::GcsBlobStore {
            core: std::sync::Arc::new(super::GcsCore {
                client: reqwest::Client::new(),
                config: super::GcsConfig::without_auth(
                    "https://example.invalid/".parse().expect("endpoint"),
                    "fixture-bucket",
                    "workspace".parse().expect("workspace"),
                ),
            }),
        };
        let (mut writer, mut reader) = tokio::io::duplex(16);
        STAGING_FILE.scope(Cell::new(None), async {
            let mut stage = Box::pin(crate::BlobStore::stage(&store, &mut reader, 64));
            tokio::select! {
                result = &mut stage => panic!("staging completed: {result:?}"),
                written = tokio::time::timeout(Duration::from_secs(5), writer.write_all(&[0; 32])) => {
                    written.expect("staging reads the input").expect("write to reader");
                }
            }
            let pin = STAGING_FILE.with(|slot| slot.take().expect("staging file"));
            assert_eq!(open_staging_handles(&pin), 2);
            drop(stage);
            tokio::time::timeout(Duration::from_secs(5), async {
                while open_staging_handles(&pin) != 1 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("cancelled staging releases its file");
            assert_eq!(open_staging_handles(&pin), 1);
        }).await;
    }

    #[tokio::test]
    async fn stale_unauthorized_does_not_pause_refresh_for_the_current_token() {
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };

        use super::{BearerTokenProvider, CachedToken, Digest, GcpMetadataTokenProvider, Sha256};

        let endpoint = "http://127.0.0.1/".parse().expect("metadata endpoint");
        let provider = GcpMetadataTokenProvider::for_emulator(&endpoint)
            .await
            .expect("metadata provider");
        let now = Instant::now();
        let current: Arc<str> = Arc::from("fixture-current");
        let mut cache = provider.cached.lock().await;
        for token in [Arc::from("fixture-first"), Arc::clone(&current)] {
            cache
                .install(
                    CachedToken {
                        digest: Sha256::digest(token.as_bytes()).into(),
                        token,
                        refresh_at: now,
                        expires_at: now + Duration::from_secs(60),
                    },
                    now,
                )
                .expect("install fixture credential");
        }
        drop(cache);
        provider.invalidate(1).await;
        let cache = provider.cached.lock().await;
        assert_eq!(cache.retry_at, None);
        assert!(cache.rejected.contains(&cache.issued[&1]));
        assert!(
            cache
                .valid_at(now)
                .is_some_and(|token| token.token == current),
            "cached bearer stays the same"
        );
    }

    #[cfg(unix)]
    #[test]
    fn staging_guard_requires_unlinked_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;

        let linked = tempfile::NamedTempFile::new().expect("linked file");
        linked
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .expect("owner-only mode");
        let anonymous = tempfile::tempfile().expect("anonymous file");
        anonymous
            .set_permissions(std::fs::Permissions::from_mode(0o644))
            .expect("readable mode");
        let outcomes = [
            super::verify_staging_file(linked.as_file()),
            super::verify_staging_file(&anonymous),
        ];
        assert_eq!(
            outcomes.map(|result| matches!(result, Err(crate::BlobError::Unavailable(_)))),
            [true, true]
        );

        assert_eq!(super::prepare_staging_file(&anonymous), Ok(()));
        assert_eq!(super::verify_staging_file(&anonymous), Ok(()));
    }

    #[test]
    fn replies_are_objects_with_one_strict_generation_parser() {
        let meta = |body: &[u8]| serde_json::from_slice::<Obj<ObjectMeta>>(body).is_ok();
        assert!(meta(
            br#"{"name":"n","generation":"7","size":"1","updated":"2026-01-01T00:00:00Z"}"#
        ));
        for (case, body) in (0..).zip([
            &br#"["n","7","1","2026-01-01T00:00:00Z"]"#[..],
            br#"{"name":"n","name":"n","generation":"7","size":"1","updated":"2026-01-01T00:00:00Z"}"#,
            br#"{"name":"n","generation":"7","size":"1","updated":"2026-01-01T00:00:00Z","crc32c":"AAAAAA=="}"#,
            br#"{"name":"n","generation":"0","size":"1","updated":"2026-01-01T00:00:00Z"}"#,
            br#"{"name":"n","generation":"+7","size":"1","updated":"2026-01-01T00:00:00Z"}"#,
        ]) {
            assert!(!meta(body), "case {case}");
        }
        let upload = br#"{"name":"n","generation":"7","size":"1"}"#;
        assert!(serde_json::from_slice::<Obj<UploadReply>>(upload).is_err());
        let iam =
            json!({ "timeCreated": "2026-01-01T00:00:00Z", "iamConfiguration": ["enforced"] });
        assert!(serde_json::from_value::<Obj<BucketReply>>(iam).is_err());
        let page = json!({ "items": [["n", "7"]] });
        assert!(serde_json::from_value::<Obj<Page<Version>>>(page).is_err());
        let error = br#"{"error":[400,[["SoftDeletePolicyRequired"]]]}"#;
        assert!(!soft_delete_policy_required(error));
        assert_eq!(parse_generation("12").map(Generation::get), Some(12));
        for text in ["", "0", "+1", "-1", " 1", "1.0", "18446744073709551616"] {
            assert_eq!(parse_generation(text), None, "{text}");
        }
    }

    #[test]
    fn offsets_and_http_dates() {
        let same = |offset: &str, utc: &str| {
            assert!(unix_nanos(offset).is_some());
            assert_eq!(unix_nanos(offset), unix_nanos(utc), "{offset}");
        };
        same("2024-03-01T00:30:00+01:00", "2024-02-29T23:30:00Z");
        same("2023-12-31T20:00:00.5-05:00", "2024-01-01T01:00:00.5Z");
        same("2024-02-28T23:15:00-00:45", "2024-02-29T00:00:00Z");
        for text in [
            "2024-03-01T00:00:00+24:00",
            "2024-03-01T00:00:00+01:60",
            "2024-03-01T00:00:00+0100",
            "2024-03-01T00:00:00*01:00",
            "1970-01-01T00:30:00+01:00",
        ] {
            assert_eq!(unix_nanos(text), None, "{text}");
        }
        let date = http_date_nanos("Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(date, unix_nanos("1994-11-06T08:49:37Z"));
        for text in [
            "Sun, 06 Nov 1994 08:49:37 UTC",
            "Sun, 6 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37.5 GMT",
            "Mon, 06 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37 GMT ",
            "x",
        ] {
            assert_eq!(http_date_nanos(text), None, "{text}");
        }
    }

    #[test]
    fn soft_delete_policy_required_needs_one_exact_error() {
        let error = |code: u64, errors: serde_json::Value| {
            json!({ "error": { "code": code, "errors": errors, "message": "m" } }).to_string()
        };
        let required = json!({ "reason": "SoftDeletePolicyRequired", "domain": "global" });
        let required = error(400, json!([required]));
        assert!(soft_delete_policy_required(required.as_bytes()));
        for (case, body) in (0..).zip([
            error(400, json!([{ "reason": "invalidArgument" }])),
            error(
                400,
                json!([{ "reason": "SoftDeletePolicyRequired" }, { "reason": "x" }]),
            ),
            error(
                400,
                json!([{ "reason": "SoftDeletePolicyRequired", "extra": 1 }]),
            ),
            error(400, json!([])),
            error(500, json!([{ "reason": "SoftDeletePolicyRequired" }])),
            required.replace("\"m\"", "null"),
            "Bad Request".to_owned(),
        ]) {
            assert!(!soft_delete_policy_required(body.as_bytes()), "case {case}");
        }
    }

    #[test]
    fn times_checksums_and_proven_clear_soft_delete() {
        let at = |text: &str| unix_nanos(text).expect("valid time");
        assert_eq!(unix_nanos("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(at("2024-03-01T12:00:00.123Z"), 1_709_294_400_123_000_000);
        assert_eq!(at("2024-02-29T00:00:00.000000001+00:00") % 1_000_000_000, 1);
        for text in [
            "2025-02-31T00:00:00Z",
            "2023-02-29T00:00:00Z",
            "2024-04-31T00:00:00Z",
            "2024-13-01T00:00:00Z",
            "2024-03-01T24:00:00Z",
            "2024-03-01T00:60:00Z",
            "2024-03-01T00:00:60Z",
            "2024-03-01 00:00:00Z",
            "2024-03-01T00:00:00.Z",
            "2024-03-01T00:00:00.1234567890Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(unix_nanos(text), None, "{text}");
        }
        assert_eq!(
            crc32c_base64(!crc32c_update(!0_u32, b"123456789")),
            "4waSgw=="
        );
        let now = at("2026-06-01T00:00:00Z");
        let settings = |created: &str, effective: &str| {
            let bucket: BucketReply = serde_json::from_value(json!({ "timeCreated": created,
                "softDeletePolicy": { "retentionDurationSeconds": 0, "effectiveTime": effective },
                "iamConfiguration": { "publicAccessPrevention": "enforced",
                    "uniformBucketLevelAccess": { "enabled": true } } }))
            .expect("valid settings");
            bucket_settings(&bucket, now)
        };
        let clear =
            |created: &str, effective: &str| settings(created, effective).expect("accepted");
        // A time in the future of the service time fails, also when both are equal.
        let future = "2026-06-01T00:00:01Z";
        assert!(settings(future, "2026-01-01T00:00:00Z").is_err());
        assert!(settings(future, future).is_err());
        assert!(settings("2026-01-01T00:00:00Z", "2026-06-01T00:00:00.999Z").is_ok());
        // Off since creation, compared to the nanosecond.
        assert!(clear(
            "2026-05-01T00:00:00.900Z",
            "2026-05-01T00:00:00.100Z"
        ));
        assert!(!clear(
            "2026-05-01T00:00:00.100Z",
            "2026-05-01T00:00:00.900Z"
        ));
        // Off for more than 90 days; exactly 90 days is not enough.
        assert!(!clear("2026-01-01T00:00:00Z", "2026-03-03T00:00:00Z"));
        assert!(clear(
            "2026-01-01T00:00:00Z",
            "2026-03-02T23:59:59.999999999Z"
        ));
    }

    #[test]
    fn endpoints_must_be_https_service_roots() {
        for endpoint in [
            "https://storage.googleapis.com/",
            "https://storage.example.test/prefix/",
            "http://127.0.0.1:9/",
            "http://[::1]:9/",
        ] {
            let url = endpoint.parse().expect("valid URL");
            assert!(validate_endpoint(&url).is_ok(), "refused {endpoint}");
        }
        for (case, endpoint) in (0..).zip([
            "http://storage.example.test/",
            "http://10.0.0.1/",
            "https://user:secret@storage.example.test/",
            "https://storage.example.test/?x=1",
            "https://storage.example.test/#x",
            "data:text/plain,x",
            // DNS names are not accepted; literal IP only.
            "http://localhost:9/",
            // IPv4-mapped addresses are not loopback.
            "http://[::ffff:127.0.0.1]:9/",
        ]) {
            let url = endpoint.parse().expect("valid URL");
            assert!(validate_endpoint(&url).is_err(), "case {case}");
        }
    }

    #[test]
    fn bucket_names_follow_cloud_storage_rules() {
        let part = |length: usize| "b".repeat(length);
        let dotted = |parts: &[usize]| parts.iter().map(|&length| part(length)).collect::<Vec<_>>();
        for name in [
            "abc".to_owned(),
            "fixture-bucket_1".to_owned(),
            part(63),
            dotted(&[63, 63]).join("."),
            dotted(&[63, 63, 63, 30]).join("."),
        ] {
            assert!(validate_bucket(&name).is_ok(), "refused {name:?}");
        }
        for name in [
            "ab".to_owned(),
            "Bucket".to_owned(),
            "a/b".to_owned(),
            "a%2Fb".to_owned(),
            "a b".to_owned(),
            part(64),
            dotted(&[63, 63, 63, 31]).join("."),
            dotted(&[64, 3]).join("."),
            "a..b".to_owned(),
            ".abc".to_owned(),
            "abc.".to_owned(),
            "-abc".to_owned(),
            "abc_".to_owned(),
            "192.168.5.4".to_owned(),
            "goog-bucket".to_owned(),
            "my-google-bucket".to_owned(),
            "my-g00gle-bucket".to_owned(),
        ] {
            assert!(validate_bucket(&name).is_err(), "accepted {name:?}");
        }
    }

    // Helper: a GcsCore pointed at a mock server with no token provider.
    fn test_core(endpoint: Url) -> Arc<GcsCore> {
        Arc::new(GcsCore {
            client: reqwest::Client::new(),
            config: GcsConfig::without_auth(
                endpoint,
                "fixture-bucket",
                "ws".parse().expect("workspace"),
            ),
        })
    }

    type ReplyQueue = std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<(u16, Vec<u8>)>>>;

    // A minimal response-sequence server: each request pops the next
    // pre-canned (status, body) reply from a shared queue.
    async fn serve_sequence(replies: Vec<(u16, Vec<u8>)>) -> (Url, tokio::task::JoinHandle<()>) {
        use axum::{Router, body::Body, extract::State, response::Response};

        async fn pop_reply(State(q): State<ReplyQueue>) -> Response<Body> {
            let (status, body) = q
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or((503, Vec::new()));
            // Include a Date header so bucket-settings checks find a
            // valid service time.
            Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .header("date", "Mon, 01 Jun 2026 00:00:00 GMT")
                .body(Body::from(body))
                .expect("reply")
        }

        let queue: ReplyQueue =
            std::sync::Arc::new(std::sync::Mutex::new(replies.into_iter().collect()));

        let app = Router::new().fallback(pop_reply).with_state(queue);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("port").port();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://127.0.0.1:{port}/").parse().expect("url");
        (url, task)
    }

    // Builds a minimal GCS listing page JSON body.
    fn list_page_body(items: &[&str], next_page_token: Option<&str>) -> Vec<u8> {
        let items_json: Vec<serde_json::Value> = items
            .iter()
            .map(|name| serde_json::json!({ "name": name, "updated": "2026-01-01T00:00:00Z" }))
            .collect();
        let mut obj = serde_json::json!({ "items": items_json });
        if let Some(token) = next_page_token {
            obj["nextPageToken"] = serde_json::json!(token);
        }
        obj.to_string().into_bytes()
    }

    #[tokio::test]
    async fn oversized_store_id_marker_is_corrupt() {
        // A marker body that exceeds STORE_ID_MAX_BYTES bytes returns Corrupt.
        let big = vec![b'a'; STORE_ID_MAX_BYTES + 1];
        let (url, _task) = serve_sequence(vec![(200, big)]).await;
        let core = test_core(url);
        let result = core.read_store_id_inner().await;
        assert!(
            matches!(result, Err(BlobError::Corrupt(_))),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test]
    async fn empty_store_id_marker_is_corrupt() {
        // An empty marker body returns Corrupt.
        let (url, _task) = serve_sequence(vec![(200, Vec::new())]).await;
        let core = test_core(url);
        let result = core.read_store_id_inner().await;
        assert!(
            matches!(result, Err(BlobError::Corrupt(_))),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test]
    async fn write_store_id_refuses_a_foreign_marker() {
        // write_store_id_inner installs (using a 412 to simulate an existing
        // marker), then reads back. If the read returns a different id, the
        // result is Corrupt.
        use board_core::StoreId;

        let own_id = StoreId::new();
        let other_id = StoreId::new();
        // A valid private bucket-settings body for check_permanent_erasure.
        let bucket_ok = serde_json::json!({
            "timeCreated": "2026-01-01T00:00:00Z",
            "softDeletePolicy": {
                "retentionDurationSeconds": "0",
                "effectiveTime": "2026-01-01T00:00:00Z",
            },
            "defaultEventBasedHold": false,
            "iamConfiguration": {
                "publicAccessPrevention": "enforced",
                "uniformBucketLevelAccess": { "enabled": true },
            },
        })
        .to_string()
        .into_bytes();
        // Sequence: bucket check → 200; POST → 412 (marker exists, skip second check);
        // GET marker → 200 with other id.
        let foreign_body = other_id.to_string().into_bytes();
        let (url, _task) = serve_sequence(vec![
            (200, bucket_ok),
            (412, Vec::new()),
            (200, foreign_body),
        ])
        .await;
        let core = test_core(url);
        let result = core.write_store_id_inner(own_id).await;
        assert!(
            matches!(result, Err(BlobError::Corrupt(_))),
            "unexpected result: {result:?}"
        );
    }

    #[tokio::test]
    async fn list_page_inner_counts_unexpected_entries_across_pages() {
        // Page 1: one valid key and one unexpected name, plus a next token.
        // Page 2: one valid key and no token (last page).
        // list_page_inner follows the token and counts names it cannot parse.
        let valid1 = format!("ws/sha256/{}", "a".repeat(64));
        let valid2 = format!("ws/sha256/{}", "b".repeat(64));
        let unexpected = "ws/sha256/not-a-digest";
        let page1 = list_page_body(&[valid1.as_str(), unexpected], Some("token-page-2"));
        let page2 = list_page_body(&[valid2.as_str()], None);
        let (url, _task) = serve_sequence(vec![(200, page1), (200, page2)]).await;
        let core = test_core(url);
        let page = core
            .list_page_inner(None, 10)
            .await
            .expect("list_page_inner");
        assert_eq!(page.keys.len(), 2, "two valid keys across two pages");
        assert_eq!(page.unexpected, 1, "one unexpected entry counted");
    }
}
