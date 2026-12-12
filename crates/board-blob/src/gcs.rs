//! A hosted object-storage backend for the Google Cloud Storage JSON API.
//!
//! Each handle binds to one bucket and one workspace. Object names are
//! `<workspace>/sha256/<hex>`; both parts are validated types, so a name
//! cannot leave its workspace prefix. Create-only publish sends
//! `ifGenerationMatch=0`, and fenced delete sends the expected generation, so
//! the service applies both checks atomically. `open` refuses a bucket that
//! keeps or holds deleted objects (soft delete, versioning, a retention policy
//! or a default event-based hold), so a delete is permanent. It also refuses a
//! bucket without enforced public access prevention and uniform bucket-level
//! access, so objects stay private with no object ACLs. The backend logs
//! nothing and never puts the bearer token, a URL or a response body in an
//! error.

use std::{
    fmt, io,
    net::{IpAddr, Ipv4Addr},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use futures::stream;
use reqwest::{Client, RequestBuilder, Response, StatusCode, header::CONTENT_TYPE};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::StreamReader;
use url::{Host, Url};

use crate::{
    BlobError, BlobKey, BlobObject, BlobRef, BlobStat, BlobStore, DeleteOutcome, Generation,
    PublishOutcome, Staged, WorkspaceId, model::lower_hex,
};

/// A [`BlobStore`] for one workspace in a Google Cloud Storage bucket.
pub struct GcsBlobStore {
    client: Client,
    endpoint: Url,
    bucket: String,
    workspace: WorkspaceId,
    token: Option<String>,
}

// shortcut: staged bytes stay in memory, so the file cap bounds memory per
// upload; stage to a temporary file before hosted caps go above the default.
struct GcsStaged {
    endpoint: Url,
    bucket: String,
    workspace: WorkspaceId,
    bytes: Vec<u8>,
}

#[derive(Deserialize)]
struct ObjectMeta {
    generation: String,
    size: String,
    crc32c: Option<String>,
}

/// The most listing pages that one post-delete check reads.
const MAX_PAGES: usize = 1000;
/// The longest soft delete retention that Cloud Storage allows.
const MAX_SOFT_DELETE_SECS: u64 = 90 * 86_400;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListPage {
    #[serde(default)]
    items: Vec<ListItem>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct ListItem {
    name: String,
    generation: Option<String>,
    /// Set on a noncurrent version that versioning keeps (any value counts).
    #[serde(rename = "timeDeleted")]
    time_deleted: Option<Value>,
}

impl GcsBlobStore {
    /// Opens a handle for `workspace` in `bucket`.
    ///
    /// `endpoint` is the service root, for example
    /// `https://storage.googleapis.com/`. It must use HTTPS, except a loopback
    /// host may use HTTP. `token` is sent as a bearer token and is never
    /// logged or shown by `Debug`.
    pub async fn open(
        endpoint: Url,
        bucket: &str,
        workspace: WorkspaceId,
        token: Option<String>,
    ) -> Result<Self, BlobError> {
        // Both checks come before any client or request.
        validate_endpoint(&endpoint)?;
        validate_bucket(bucket)?;
        // TLS trust initialization can perform blocking OS I/O.
        let client = tokio::task::spawn_blocking(|| {
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(60))
                .build()
        })
        .await
        .map_err(|error| BlobError::Internal(error.to_string()))?
        .map_err(transport)?;
        let store = Self {
            client,
            endpoint,
            bucket: bucket.to_owned(),
            workspace,
            token,
        };
        store.check_permanent_erasure().await?;
        Ok(store)
    }

    /// Reads the bucket settings and refuses a bucket that keeps or holds
    /// deleted bytes, or that is not private (see `bucket_settings`).
    async fn check_permanent_erasure(&self) -> Result<bool, BlobError> {
        let mut url = self.url(&["storage", "v1", "b", &self.bucket]);
        url.query_pairs_mut().append_pair(
            "fields",
            "timeCreated,softDeletePolicy,retentionPolicy,versioning,\
             defaultEventBasedHold,\
             iamConfiguration(publicAccessPrevention,uniformBucketLevelAccess)",
        );
        let response = self.send(self.client.get(url)).await?;
        if response.status() != StatusCode::OK {
            return Err(status_error(response.status()));
        }
        let bucket: Value = response.json().await.map_err(transport)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        bucket_settings(&bucket, now)
    }

    fn object_name(&self, key: &BlobKey) -> String {
        format!("{}/{key}", self.workspace)
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.endpoint.clone();
        // `open` refuses an endpoint that cannot be a base. Each segment is
        // percent-encoded, `/` included.
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(segments);
        }
        url
    }

    fn object_url(&self, key: &BlobKey) -> Url {
        let name = self.object_name(key);
        self.url(&["storage", "v1", "b", &self.bucket, "o", &name])
    }

    fn media_url(&self, key: &BlobKey) -> Url {
        let mut url = self.object_url(key);
        url.query_pairs_mut().append_pair("alt", "media");
        url
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, BlobError> {
        let request = match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        request.send().await.map_err(transport)
    }

    /// Requests one page of the bucket's object listing.
    async fn list_response(
        &self,
        query: &[(&str, &str)],
        page_token: Option<&str>,
    ) -> Result<Response, BlobError> {
        let mut url = self.url(&["storage", "v1", "b", &self.bucket, "o"]);
        {
            let mut pairs = url.query_pairs_mut();
            pairs.extend_pairs(query);
            if let Some(token) = page_token {
                pairs.append_pair("pageToken", token);
            }
        }
        self.send(self.client.get(url)).await
    }

    /// Reads one page of the bucket's object listing.
    async fn list_page(
        &self,
        query: &[(&str, &str)],
        page_token: Option<&str>,
    ) -> Result<ListPage, BlobError> {
        let response = self.list_response(query, page_token).await?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        response.json().await.map_err(transport)
    }

    /// After a delete, confirms that the bucket keeps no deleted copy of the
    /// key: the erasure settings are still off, no noncurrent version or
    /// soft-deleted object of the name exists (of any generation), and
    /// `generation` is not listed. A newer live generation is not a copy. A
    /// failure is `Unavailable`, so the caller keeps its erasure record.
    async fn check_erased(&self, key: &BlobKey, generation: Generation) -> Result<(), BlobError> {
        let proven_clear = self.check_permanent_erasure().await.map_err(retryable)?;
        let name = self.object_name(key);
        'listings: for listing in ["versions", "softDeleted"] {
            let soft_deleted = listing == "softDeleted";
            let mut page_token: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let query = [("prefix", name.as_str()), (listing, "true")];
                let response = self.list_response(&query, page_token.as_deref()).await?;
                // A bucket without a soft delete policy refuses this listing.
                // That proves no kept copy only if soft delete was off long
                // enough for any earlier copy to expire.
                if soft_deleted
                    && page_token.is_none()
                    && response.status() == StatusCode::BAD_REQUEST
                {
                    if proven_clear && soft_delete_policy_required(&bounded_body(response).await?) {
                        continue 'listings;
                    }
                    return Err(BlobError::Unavailable(
                        "blob storage refused the soft-deleted listing".to_owned(),
                    ));
                }
                if response.status() != StatusCode::OK {
                    return Err(retryable(status_error(response.status())));
                }
                let page: ListPage = response.json().await.map_err(transport)?;
                // A soft-deleted or noncurrent item, an item without a valid
                // generation, or the requested generation is a kept copy.
                if page.items.iter().any(|item| {
                    item.name == name
                        && (soft_deleted
                            || item.time_deleted.is_some()
                            || item
                                .generation
                                .as_deref()
                                .and_then(|value| value.parse().ok())
                                .is_none_or(|value: u64| value == generation.get()))
                }) {
                    return Err(BlobError::Unavailable(
                        "the bucket still keeps a deleted copy of the blob".to_owned(),
                    ));
                }
                match page.next_page_token {
                    Some(token) => page_token = Some(token),
                    None => continue 'listings,
                }
            }
            return Err(BlobError::Unavailable(
                "the kept-copy listing has too many pages".to_owned(),
            ));
        }
        Ok(())
    }

    /// Sends a delete of `key` fenced on `generation`.
    async fn fenced_delete(
        &self,
        key: &BlobKey,
        generation: Generation,
    ) -> Result<Response, BlobError> {
        let mut url = self.object_url(key);
        url.query_pairs_mut()
            .append_pair("ifGenerationMatch", &generation.to_string());
        self.send(self.client.delete(url)).await
    }

    /// Reads the object at `blob.key` and returns its generation if its bytes
    /// match `blob`. Never changes the object.
    async fn verify_existing(&self, blob: &BlobRef) -> Result<Generation, BlobError> {
        let mut response = self
            .send(self.client.get(self.media_url(&blob.key)))
            .await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => {
                return Err(BlobError::Unavailable(
                    "the existing blob was removed during publish".to_owned(),
                ));
            }
            status => return Err(status_error(status)),
        }
        let generation = header_generation(&response)?;
        let mut hasher = Sha256::new();
        let mut size = 0_u64;
        while let Some(chunk) = response.chunk().await.map_err(transport)? {
            size = size.saturating_add(chunk.len() as u64);
            if size > blob.size {
                break;
            }
            hasher.update(&chunk);
        }
        if size != blob.size || lower_hex(&hasher.finalize()) != blob.sha256 {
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
            .field("bucket", &self.bucket)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl BlobStore for GcsBlobStore {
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
        let staged = GcsStaged {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            workspace: self.workspace.clone(),
            bytes,
        };
        Ok(Staged::new(size, sha256, head, staged))
    }

    async fn publish(&self, staged: Staged) -> Result<BlobRef, BlobError> {
        match self.publish_new(staged).await? {
            PublishOutcome::Created { blob, .. } | PublishOutcome::Existed { blob, .. } => Ok(blob),
        }
    }

    async fn publish_new(&self, staged: Staged) -> Result<PublishOutcome, BlobError> {
        let (size, sha256, staged) = staged.into_backend::<GcsStaged>()?;
        let GcsStaged {
            endpoint,
            bucket,
            workspace,
            bytes,
        } = *staged;
        // The staged bytes belong to one endpoint, bucket and workspace.
        if endpoint != self.endpoint
            || bucket != self.bucket
            || workspace != self.workspace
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
        // The bucket settings can change after `open`: check them before each upload.
        self.check_permanent_erasure().await.map_err(retryable)?;
        let crc32c = crc32c_base64(&bytes);
        let mut url = self.url(&["upload", "storage", "v1", "b", &self.bucket, "o"]);
        url.query_pairs_mut()
            .append_pair("uploadType", "media")
            .append_pair("name", &self.object_name(&blob.key))
            .append_pair("ifGenerationMatch", "0");
        let request = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/octet-stream")
            .body(bytes);
        let response = self.send(request).await?;
        match response.status() {
            StatusCode::OK => {}
            // The object exists: reuse it only if its bytes match.
            StatusCode::PRECONDITION_FAILED => {
                let generation = self.verify_existing(&blob).await?;
                return Ok(PublishOutcome::Existed { blob, generation });
            }
            status => return Err(status_error(status)),
        }
        let meta: ObjectMeta = response.json().await.map_err(transport)?;
        let generation = parse_generation(&meta.generation)?;
        // An upload has no bucket-settings precondition, so check the stored
        // object and the settings again. On a failure, remove this generation.
        let checked = if meta.size != size.to_string() || meta.crc32c != Some(crc32c) {
            Err(BlobError::Corrupt(
                "the uploaded blob does not match the staged bytes".to_owned(),
            ))
        } else {
            self.check_permanent_erasure().await.map_err(retryable)
        };
        if let Err(error) = checked {
            let _ = self.fenced_delete(&blob.key, generation).await;
            return Err(error);
        }
        Ok(PublishOutcome::Created { blob, generation })
    }

    async fn discard(&self, staged: Staged) {
        drop(staged);
    }

    async fn get(&self, key: &BlobKey) -> Result<BlobObject, BlobError> {
        let response = self.send(self.client.get(self.media_url(key))).await?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_FOUND => return Err(BlobError::NotFound),
            status => return Err(status_error(status)),
        }
        let size = if let Some(size) = response.content_length() {
            size
        } else {
            // A chunked response has no length: use this generation's metadata.
            let (stat, generation) = self.stat_generation(key).await?;
            if generation != header_generation(&response)? {
                return Err(BlobError::Unavailable(
                    "the blob changed during the read".to_owned(),
                ));
            }
            stat.size
        };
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
                    Err(error) => (Err(io::Error::other(error.without_url())), read),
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
        self.stat_generation(key).await.map(|(stat, _)| stat)
    }

    async fn stat_generation(&self, key: &BlobKey) -> Result<(BlobStat, Generation), BlobError> {
        let response = self.send(self.client.get(self.object_url(key))).await?;
        match response.status() {
            status if status.is_success() => {}
            StatusCode::NOT_FOUND => return Err(BlobError::NotFound),
            status => return Err(status_error(status)),
        }
        let meta: ObjectMeta = response.json().await.map_err(transport)?;
        let size = meta
            .size
            .parse()
            .map_err(|_| BlobError::Corrupt("invalid object size".to_owned()))?;
        // shortcut: no modification time, so the collector's age check never
        // passes; parse `updated` when the hosted collector is wired.
        let stat = BlobStat {
            size,
            modified: None,
        };
        Ok((stat, parse_generation(&meta.generation)?))
    }

    async fn delete(&self, key: &BlobKey) -> Result<(), BlobError> {
        let response = self.send(self.client.delete(self.object_url(key))).await?;
        match response.status() {
            status if status.is_success() || status == StatusCode::NOT_FOUND => Ok(()),
            status => Err(status_error(status)),
        }
    }

    async fn delete_if_generation(
        &self,
        key: &BlobKey,
        generation: Generation,
    ) -> Result<DeleteOutcome, BlobError> {
        let response = self.fenced_delete(key, generation).await?;
        let outcome = match response.status() {
            StatusCode::NO_CONTENT => DeleteOutcome::Deleted,
            StatusCode::NOT_FOUND => DeleteOutcome::Gone,
            // A newer generation is live; the requested one must still be gone.
            StatusCode::PRECONDITION_FAILED => DeleteOutcome::GenerationChanged,
            // A hold, a retention lock or an auth failure keeps the record.
            status => return Err(retryable(status_error(status))),
        };
        self.check_erased(key, generation).await?;
        Ok(outcome)
    }

    async fn list(&self, after: Option<&BlobKey>, limit: u32) -> Result<Vec<BlobKey>, BlobError> {
        let workspace_prefix = format!("{}/", self.workspace);
        let prefix = format!("{workspace_prefix}sha256/");
        let start = after.map(|key| self.object_name(key));
        let mut keys: Vec<BlobKey> = Vec::new();
        let mut page_token: Option<String> = None;
        let max_results = limit.saturating_add(1).to_string();
        let mut query = vec![
            ("prefix", prefix.as_str()),
            ("maxResults", max_results.as_str()),
        ];
        if let Some(start) = &start {
            query.push(("startOffset", start.as_str()));
        }
        // The service may return a short page before the end; follow its token.
        while keys.len() < limit as usize {
            let page = self.list_page(&query, page_token.as_deref()).await?;
            // `startOffset` is inclusive; unexpected names are skipped.
            keys.extend(
                page.items
                    .iter()
                    .filter_map(|item| {
                        item.name
                            .strip_prefix(&workspace_prefix)?
                            .parse::<BlobKey>()
                            .ok()
                    })
                    .filter(|key| after.is_none_or(|after| key > after)),
            );
            match page.next_page_token {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
        keys.truncate(limit as usize);
        Ok(keys)
    }

    async fn presign_get(&self, _key: &BlobKey, _ttl: Duration) -> Result<Option<Url>, BlobError> {
        Ok(None)
    }
}

/// Checks the Cloud Storage bucket name rules: 3 to 63 characters, or up to
/// 222 with dots and at most 63 between dots; a letter or digit at each end;
/// not an IPv4 address; no `goog` prefix and no `google` or `g00gle`.
fn validate_bucket(name: &str) -> Result<(), BlobError> {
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

/// Accepts an HTTPS service root, or HTTP to a loopback host for tests, with
/// no credentials, query or fragment.
fn validate_endpoint(endpoint: &Url) -> Result<(), BlobError> {
    let loopback = match endpoint.host() {
        Some(Host::Domain(host)) => host == "localhost",
        Some(Host::Ipv4(address)) => IpAddr::V4(address).is_loopback(),
        Some(Host::Ipv6(address)) => IpAddr::V6(address).is_loopback(),
        None => false,
    };
    if !(endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback))
        || endpoint.cannot_be_a_base()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
    {
        return Err(BlobError::Internal(
            "blob storage endpoint must be an HTTPS service root".to_owned(),
        ));
    }
    Ok(())
}

fn header_generation(response: &Response) -> Result<Generation, BlobError> {
    response
        .headers()
        .get("x-goog-generation")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| BlobError::Corrupt("blob storage did not report a generation".to_owned()))
        .and_then(parse_generation)
}

fn size_mismatch() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the blob size did not match its metadata",
    )
}

fn parse_generation(value: &str) -> Result<Generation, BlobError> {
    value
        .parse()
        .map(Generation::new)
        .map_err(|_| BlobError::Corrupt("invalid object generation".to_owned()))
}

fn retryable(error: BlobError) -> BlobError {
    match error {
        BlobError::Internal(message) => BlobError::Unavailable(message),
        error => error,
    }
}

/// Reads an error body of at most 64 KiB. The body is never logged or shown.
async fn bounded_body(mut response: Response) -> Result<Vec<u8>, BlobError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > 64 * 1024 {
            return Err(BlobError::Unavailable(
                "blob storage returned a large error body".to_owned(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Recognizes the Cloud Storage error for a soft-deleted listing on a bucket
/// without a soft delete policy: code 400 with reason `SoftDeletePolicyRequired`.
fn soft_delete_policy_required(body: &[u8]) -> bool {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = &body["error"];
    error["code"].as_u64() == Some(400)
        && error["errors"].as_array().is_some_and(|errors| {
            errors
                .iter()
                .any(|entry| entry["reason"] == "SoftDeletePolicyRequired")
        })
}

/// Refuses bucket metadata unless the bucket is private and keeps or holds
/// no deleted object. An absent erasure field is off. A present one must be
/// the documented form with a zero or `false` value; any other form fails.
/// Returns whether soft delete is proven off for any object that the bucket
/// can still hold: the policy is present with a zero duration, and it took
/// effect when the bucket was made or longer ago than the longest retention.
fn bucket_settings(bucket: &Value, now: u64) -> Result<bool, BlobError> {
    let refuse = |message: &str| {
        Err(BlobError::Internal(format!(
            "the blob storage bucket {message}"
        )))
    };
    let Some(bucket) = bucket.as_object() else {
        return refuse("metadata is not an object");
    };
    let zero = |value: &Value| value.as_u64() == Some(0) || value.as_str() == Some("0");
    let off = |field: &str, key: &str, zero: &dyn Fn(&Value) -> bool| match bucket.get(field) {
        None => true,
        Some(Value::Object(object)) => object.get(key).is_none_or(zero),
        Some(_) => false,
    };
    if !off("softDeletePolicy", "retentionDurationSeconds", &zero)
        || !off("retentionPolicy", "retentionPeriod", &zero)
        || !off("versioning", "enabled", &|value| {
            value.as_bool() == Some(false)
        })
        || bucket
            .get("defaultEventBasedHold")
            .is_some_and(|hold| hold.as_bool() != Some(false))
    {
        return refuse(
            "keeps deleted objects; turn off soft delete, versioning, the retention \
             policy and the default event-based hold",
        );
    }
    let iam = bucket.get("iamConfiguration");
    let setting = |path: &[&str]| path.iter().try_fold(iam?, |value, key| value.get(key));
    if setting(&["publicAccessPrevention"]).and_then(Value::as_str) != Some("enforced")
        || setting(&["uniformBucketLevelAccess", "enabled"]).and_then(Value::as_bool) != Some(true)
    {
        return refuse("must enforce public access prevention and uniform bucket-level access");
    }
    let time = |value: Option<&Value>| value.and_then(Value::as_str).and_then(unix_seconds);
    let policy = bucket.get("softDeletePolicy");
    let effective = time(policy.and_then(|policy| policy.get("effectiveTime")));
    let created = time(bucket.get("timeCreated"));
    Ok(policy.is_some()
        && matches!((effective, created), (Some(effective), Some(created))
            if effective <= created || now.saturating_sub(effective) > MAX_SOFT_DELETE_SECS))
}

/// Parses an RFC 3339 UTC time (`YYYY-MM-DDTHH:MM:SS[.digits]Z`, or
/// `+00:00`) from 1970 on as Unix seconds.
fn unix_seconds(text: &str) -> Option<u64> {
    let text = text
        .strip_suffix('Z')
        .or_else(|| text.strip_suffix("+00:00"))?;
    let (date, time) = text.split_once('T')?;
    let (time, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let number = |part: &str, length: usize| {
        let digits = part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit());
        digits.then(|| part.parse::<u64>().ok()).flatten()
    };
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
    if fraction.is_empty()
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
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
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// The `crc32c` value that Cloud Storage reports for `bytes`, for fixtures.
#[cfg(feature = "conformance")]
pub fn fixture_crc32c(bytes: &[u8]) -> String {
    crc32c_base64(bytes)
}

/// Returns the base64 CRC32C (Castagnoli) of `bytes`, big-endian, as Cloud
/// Storage reports it in `crc32c`.
fn crc32c_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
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
    let crc = !bytes.iter().fold(!0_u32, |crc, &byte| {
        TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    });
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
    // The URL can carry query values; it never goes into an error.
    BlobError::Unavailable(error.without_url().to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        bucket_settings, crc32c_base64, soft_delete_policy_required, unix_seconds, validate_bucket,
        validate_endpoint,
    };
    use serde_json::{Value, json};

    #[test]
    fn soft_delete_policy_required_needs_the_exact_reason() {
        let error = |code: u64, reason: &str| {
            json!({ "error": { "code": code, "errors": [{ "reason": reason }] } }).to_string()
        };
        assert!(soft_delete_policy_required(
            error(400, "SoftDeletePolicyRequired").as_bytes()
        ));
        for body in [
            error(400, "invalidArgument"),
            error(500, "SoftDeletePolicyRequired"),
            "Bad Request".to_owned(),
        ] {
            assert!(
                !soft_delete_policy_required(body.as_bytes()),
                "accepted {body}"
            );
        }
    }

    #[test]
    fn times_checksums_and_proven_clear_soft_delete() {
        assert_eq!(unix_seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            unix_seconds("2024-03-01T12:00:00.123Z"),
            Some(1_709_294_400)
        );
        for text in [
            "2024-13-01T00:00:00Z",
            "2024-03-01 00:00:00Z",
            "2024-03-01T00:00:00+01:00",
            "2024-02-29T00:00:00+00:00.1",
            "2024-03-01T00:00:00.Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(unix_seconds(text), None, "{text}");
        }
        assert_eq!(crc32c_base64(b"123456789"), "4waSgw==");
        let bucket = |policy: Value| {
            json!({ "timeCreated": "2026-01-01T00:00:00Z", "softDeletePolicy": policy,
                "iamConfiguration": { "publicAccessPrevention": "enforced",
                    "uniformBucketLevelAccess": { "enabled": true } } })
        };
        let now = unix_seconds("2026-06-01T00:00:00Z").expect("time");
        let clear = |policy| bucket_settings(&bucket(policy), now).expect("accepted");
        let at = |time: &str| json!({ "retentionDurationSeconds": "0", "effectiveTime": time });
        assert!(clear(at("2026-01-01T00:00:00Z")));
        assert!(clear(at("2026-02-01T00:00:00Z")));
        assert!(!clear(at("2026-05-01T00:00:00Z")));
        assert!(!clear(json!({ "retentionDurationSeconds": 0 })));
        assert!(bucket_settings(&bucket(json!({ "retentionDurationSeconds": "1" })), now).is_err());
    }

    #[test]
    fn endpoints_must_be_https_service_roots() {
        for endpoint in [
            "https://storage.googleapis.com/",
            "https://storage.example.test/prefix/",
            "http://127.0.0.1:9/",
            "http://localhost:9/",
            "http://[::1]:9/",
        ] {
            let url = endpoint.parse().expect("valid URL");
            assert!(validate_endpoint(&url).is_ok(), "refused {endpoint}");
        }
        for endpoint in [
            "http://storage.example.test/",
            "http://10.0.0.1/",
            "https://user:secret@storage.example.test/",
            "https://storage.example.test/?x=1",
            "https://storage.example.test/#x",
            "data:text/plain,x",
        ] {
            let url = endpoint.parse().expect("valid URL");
            assert!(validate_endpoint(&url).is_err(), "accepted {endpoint}");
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
}
