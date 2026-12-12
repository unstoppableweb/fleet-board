//! The hosted backend against a disposable local server. The server follows
//! the Google Cloud Storage JSON API rules that the backend uses: bucket
//! erasure settings, media upload, metadata and media reads (also chunked),
//! `ifGenerationMatch` on upload and delete, paged listing by prefix, and the
//! `versions` and `softDeleted` listings of kept generations. It makes no outside call and holds no secret.
#![expect(
    clippy::expect_used,
    reason = "the fixture server must fail the test on a broken request"
)]

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use board_blob::{
    BlobError, BlobKey, BlobStore, DeleteOutcome, GcsBlobStore, Generation, PublishOutcome,
    conformance,
};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, net::TcpListener, sync::oneshot, task::JoinHandle};

const BUCKET: &str = "fixture-bucket";
const OTHER_BUCKET: &str = "fixture-bucket-2";
const CREATED: &str = "2026-01-01T00:00:00Z";
const TOKEN: &str = "fixture-token";
/// A page holds at most this many names, so listing must follow page tokens.
const PAGE: usize = 2;

type Shared = Arc<Mutex<Bucket>>;
type Params = Query<HashMap<String, String>>;

#[derive(Default)]
struct Bucket {
    objects: BTreeMap<String, (Vec<u8>, u64)>,
    uploads: u64,
    fault: Option<Fault>,
    delete_pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    /// Bucket metadata; `None` is a bucket with soft delete off.
    policy: Option<Value>,
    /// Serves media reads with chunked encoding and no `Content-Length`.
    chunked: Option<Chunked>,
    /// Requests that reached the server.
    requests: u64,
    /// Generations kept by versioning or by soft delete after a delete.
    noncurrent: Vec<(String, u64)>,
    soft_deleted: Vec<(String, u64)>,
    /// After a delete, stores the same bytes again as a new generation.
    republish_on_delete: bool,
    /// Answers the `softDeleted` listing (200 lists the soft-deleted objects;
    /// the default is the 400 of a bucket without a soft delete policy).
    soft_list: Option<(u16, &'static str)>,
    /// Answers every listing page after the first with this status and body.
    page2_error: Option<(u16, &'static str)>,
    /// Leaves `generation` out of the `versions` listing.
    drop_generation: bool,
    /// Statuses for media reads and for deletes.
    media_status: Option<u16>,
    delete_status: Option<u16>,
    /// Reports a wrong `size` or `crc32c` for the next upload.
    upload_fault: Option<&'static str>,
    /// Bucket metadata that takes effect right after the next upload.
    policy_after_upload: Option<Value>,
    /// Upload requests that passed the token and bucket checks.
    posts: u64,
}

/// The Cloud Storage answer to a `softDeleted` listing on a bucket without a
/// soft delete policy, and an `invalidArgument` answer that must not count.
const REQUIRED_400: &str = r#"{"error":{"code":400,"message":"Soft delete policy is required.","errors":[{"message":"Soft delete policy is required.","domain":"global","reason":"SoftDeletePolicyRequired"}]}}"#;
const INVALID_400: &str = r#"{"error":{"code":400,"message":"Cannot list soft-deleted objects on a bucket without a soft delete policy.","errors":[{"message":"Cannot list soft-deleted objects on a bucket without a soft delete policy.","domain":"global","reason":"invalidArgument"}]}}"#;

/// Private metadata with soft delete off since creation, changed by `policy`: a
/// `null` value removes a field, and a value that is not an object replaces
/// the whole metadata.
fn bucket_metadata(policy: Option<&Value>) -> Value {
    let mut metadata = json!({
        "timeCreated": CREATED,
        "softDeletePolicy": { "retentionDurationSeconds": "0", "effectiveTime": CREATED },
        "defaultEventBasedHold": false,
        "iamConfiguration": {
            "publicAccessPrevention": "enforced",
            "uniformBucketLevelAccess": { "enabled": true },
        },
    });
    let Some(policy) = policy else {
        return metadata;
    };
    let (Value::Object(base), Value::Object(changes)) = (&mut metadata, policy) else {
        return policy.clone();
    };
    for (field, value) in changes {
        if value.is_null() {
            base.remove(field);
        } else {
            base.insert(field.clone(), value.clone());
        }
    }
    metadata
}

impl Bucket {
    fn next_generation(&mut self) -> u64 {
        self.uploads += 1;
        1_700_000_000_000_000 + self.uploads
    }

    fn setting_on(&self, pointer: &str) -> bool {
        let value = self
            .policy
            .as_ref()
            .and_then(|policy| policy.pointer(pointer));
        value.is_some_and(|value| {
            value.as_bool() == Some(true) || value.as_str().is_some_and(|text| text != "0")
        })
    }
}

#[derive(Clone, Copy)]
enum Chunked {
    Exact,
    Short,
    Long,
}

enum Fault {
    Timeout,
    CorruptThenTimeout(&'static [u8]),
}

struct Server {
    state: Shared,
    base: url::Url,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start() -> Self {
        let state = Shared::default();
        let app = Router::new()
            .route("/storage/v1/b/{bucket}", get(bucket_policy))
            .route("/upload/storage/v1/b/{bucket}/o", post(upload))
            .route("/storage/v1/b/{bucket}/o", get(list))
            .route(
                "/storage/v1/b/{bucket}/o/{object}",
                get(read).delete(remove),
            )
            .with_state(Arc::clone(&state));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("local address");
        let base: url::Url = format!("http://{address}/").parse().expect("base URL");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        Self { state, base, task }
    }

    async fn try_open(&self, workspace: &str) -> Result<GcsBlobStore, BlobError> {
        let workspace: board_blob::WorkspaceId = workspace.parse().expect("workspace");
        GcsBlobStore::open(self.base.clone(), BUCKET, workspace, Some(TOKEN.to_owned())).await
    }

    async fn open(&self, workspace: &str) -> GcsBlobStore {
        self.try_open(workspace)
            .await
            .expect("open hosted blob store")
    }

    fn bucket(&self) -> std::sync::MutexGuard<'_, Bucket> {
        self.state.lock().expect("bucket lock")
    }

    /// Reads the stored bytes and generation without the backend.
    fn raw(&self, workspace: &str, key: &BlobKey) -> Option<(Vec<u8>, Generation)> {
        let bucket = self.bucket();
        let (bytes, generation) = bucket.objects.get(&format!("{workspace}/{key}"))?;
        Some((bytes.clone(), Generation::new(*generation)))
    }
}

fn refused(state: &Shared, bucket: &str, headers: &HeaderMap) -> Option<StatusCode> {
    state.lock().expect("bucket lock").requests += 1;
    let expected = format!("Bearer {TOKEN}");
    if headers
        .get(header::AUTHORIZATION)
        .map(axum::http::HeaderValue::as_bytes)
        != Some(expected.as_bytes())
    {
        return Some(StatusCode::UNAUTHORIZED);
    }
    (bucket != BUCKET && bucket != OTHER_BUCKET).then_some(StatusCode::NOT_FOUND)
}

fn precondition(query: &HashMap<String, String>) -> Option<u64> {
    let value = query.get("ifGenerationMatch")?;
    Some(value.parse().expect("numeric generation precondition"))
}

fn meta(name: &str, bytes: &[u8], generation: u64) -> Value {
    let (generation, size) = (generation.to_string(), bytes.len().to_string());
    let crc32c = board_blob::fixture_crc32c(bytes);
    json!({ "name": name, "generation": generation, "size": size, "crc32c": crc32c })
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).expect("status")
}

async fn bucket_policy(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status.into_response();
    }
    let policy = state.lock().expect("bucket lock").policy.clone();
    Json(bucket_metadata(policy.as_ref())).into_response()
}

async fn upload(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    Query(query): Params,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status.into_response();
    }
    assert_eq!(query.get("uploadType").map(String::as_str), Some("media"));
    let name = query.get("name").expect("object name").clone();
    let mut bucket = state.lock().expect("bucket lock");
    bucket.posts += 1;
    let current = bucket
        .objects
        .get(&name)
        .map_or(0, |(_, generation)| *generation);
    if precondition(&query).is_some_and(|expected| expected != current) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let generation = bucket.next_generation();
    let fault = bucket.fault.take();
    let bytes = if let Some(Fault::CorruptThenTimeout(corrupt)) = fault {
        corrupt.to_vec()
    } else {
        body.to_vec()
    };
    let mut response = meta(&name, &bytes, generation);
    bucket.objects.insert(name, (bytes, generation));
    if fault.is_some() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match bucket.upload_fault.take() {
        Some("size") => response["size"] = json!("1"),
        Some(_) => response["crc32c"] = json!("AAAAAA=="),
        None => {}
    }
    if let Some(policy) = bucket.policy_after_upload.take() {
        bucket.policy = Some(policy);
    }
    Json(response).into_response()
}

async fn read(
    State(state): State<Shared>,
    Path((bucket, object)): Path<(String, String)>,
    Query(query): Params,
    headers: HeaderMap,
) -> Response {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status.into_response();
    }
    let bucket = state.lock().expect("bucket lock");
    let Some((bytes, generation)) = bucket.objects.get(&object) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if query.get("alt").map(String::as_str) == Some("media") {
        let header = [("x-goog-generation", generation.to_string())];
        if let Some(code) = bucket.media_status {
            let location = [(header::LOCATION, format!("/storage/v1/b/{BUCKET}/o/x"))];
            return (status(code), header, location, bytes.clone()).into_response();
        }
        let Some(chunked) = bucket.chunked else {
            return (header, bytes.clone()).into_response();
        };
        let mut body = bytes.clone();
        match chunked {
            Chunked::Exact => {}
            Chunked::Short => body.truncate(body.len().saturating_sub(1)),
            Chunked::Long => body.push(b'!'),
        }
        let chunks: Vec<Result<Bytes, std::io::Error>> = body
            .chunks(4)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        (header, Body::from_stream(futures::stream::iter(chunks))).into_response()
    } else {
        Json(meta(&object, bytes, *generation)).into_response()
    }
}

async fn remove(
    State(state): State<Shared>,
    Path((bucket, object)): Path<(String, String)>,
    Query(query): Params,
    headers: HeaderMap,
) -> StatusCode {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status;
    }
    let pause = state.lock().expect("bucket lock").delete_pause.take();
    if let Some((observed, resume)) = pause {
        observed.send(()).expect("signal the paused delete");
        resume.await.expect("resume the paused delete");
    }
    let mut bucket = state.lock().expect("bucket lock");
    if let Some(code) = bucket.delete_status {
        return status(code);
    }
    let Some(&(_, current)) = bucket.objects.get(&object) else {
        return StatusCode::NOT_FOUND;
    };
    if precondition(&query).is_some_and(|expected| expected != current) {
        return StatusCode::PRECONDITION_FAILED;
    }
    let (bytes, _) = bucket.objects.remove(&object).expect("checked object");
    if bucket.setting_on("/softDeletePolicy/retentionDurationSeconds") {
        bucket.soft_deleted.push((object.clone(), current));
    }
    if bucket.setting_on("/versioning/enabled") {
        bucket.noncurrent.push((object.clone(), current));
    }
    if bucket.republish_on_delete {
        let generation = bucket.next_generation();
        bucket.objects.insert(object, (bytes, generation));
    }
    StatusCode::NO_CONTENT
}

async fn list(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    Query(query): Params,
    headers: HeaderMap,
) -> Response {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status.into_response();
    }
    let text = |name: &str| query.get(name).cloned().unwrap_or_default();
    let (prefix, start, token) = (text("prefix"), text("startOffset"), text("pageToken"));
    let max: usize = query
        .get("maxResults")
        .map_or(1000, |value| value.parse().expect("numeric page size"));
    let bucket = state.lock().expect("bucket lock");
    let listed = |name: &str| query.get(name).is_some_and(|value| value == "true");
    if listed("versions") || listed("softDeleted") {
        if let (Some((code, body)), false) = (bucket.page2_error, token.is_empty()) {
            return (status(code), body).into_response();
        }
        if listed("softDeleted") && bucket.soft_list.is_none_or(|(code, _)| code != 200) {
            let (code, body) = bucket.soft_list.unwrap_or((400, REQUIRED_400));
            let json = [(header::CONTENT_TYPE, "application/json")];
            return (status(code), json, body).into_response();
        }
        // `timeDeleted` marks a noncurrent version that versioning keeps.
        let live = bucket
            .objects
            .iter()
            .map(|(name, (_, generation))| (name, *generation, false));
        let noncurrent = bucket
            .noncurrent
            .iter()
            .map(|(name, generation)| (name, *generation, true));
        let soft = bucket
            .soft_deleted
            .iter()
            .map(|(name, generation)| (name, *generation, false));
        let entries: Vec<(&String, u64, bool)> = if listed("softDeleted") {
            soft.collect()
        } else {
            live.chain(noncurrent).collect()
        };
        let items: Vec<_> = entries
            .into_iter()
            .filter(|(name, _, _)| name.starts_with(&prefix))
            .map(|(name, generation, kept)| {
                let mut item = json!({ "name": name, "generation": generation.to_string() });
                if kept {
                    item["timeDeleted"] = json!(CREATED);
                }
                if let (true, Some(item)) = (bucket.drop_generation, item.as_object_mut()) {
                    item.remove("generation");
                }
                item
            })
            .collect();
        let start: usize = token.parse().unwrap_or(0);
        let page: Vec<_> = items.iter().skip(start).take(PAGE).collect();
        let next = (start + PAGE < items.len()).then(|| (start + PAGE).to_string());
        return Json(json!({ "items": page, "nextPageToken": next })).into_response();
    }
    let names: Vec<&String> = bucket
        .objects
        .keys()
        .filter(|name| name.starts_with(&prefix) && **name >= start && **name > token)
        .collect();
    let page = &names[..names.len().min(max).min(PAGE)];
    let items: Vec<_> = page.iter().map(|name| json!({ "name": name })).collect();
    let next = page.last().filter(|_| page.len() < names.len());
    Json(json!({ "items": items, "nextPageToken": next })).into_response()
}

board_blob::conformance_tests!(|| async {
    let server = Server::start().await;
    let store: Arc<dyn BlobStore> = Arc::new(server.open("first").await);
    (store, server)
});

#[tokio::test]
async fn create_only_publish() -> Result<(), BlobError> {
    let server = Server::start().await;
    conformance::create_only_publish_contract(&server.open("first").await).await
}

#[tokio::test]
async fn workspace_isolation() -> Result<(), BlobError> {
    let server = Server::start().await;
    let (first, second) = (server.open("first").await, server.open("second").await);
    conformance::workspace_isolation_contract(&first, &second).await
}

#[tokio::test]
async fn retry_after_publish_timeout() -> Result<(), BlobError> {
    let server = Server::start().await;
    server.bucket().fault = Some(Fault::Timeout);
    conformance::uncertain_publish_contract(&server.open("first").await).await
}

#[tokio::test]
async fn retry_detects_corrupt_bytes() -> Result<(), BlobError> {
    let server = Server::start().await;
    server.bucket().fault = Some(Fault::CorruptThenTimeout(b"mismatch"));
    let raw = |key: &BlobKey| server.raw("first", key);
    conformance::corrupt_retry_contract(&server.open("first").await, b"expected", &raw).await
}

#[tokio::test]
async fn stale_generation_delete() -> Result<(), BlobError> {
    let server = Server::start().await;
    conformance::stale_generation_delete_contract(&server.open("first").await).await
}

#[tokio::test]
async fn concurrent_replacement_delete() -> Result<(), BlobError> {
    let server = Server::start().await;
    let (deleting, replacing) = (server.open("first").await, server.open("first").await);
    let (observed, wait_for_observation) = oneshot::channel();
    let (resume, wait_for_resume) = oneshot::channel();
    server.bucket().delete_pause = Some((observed, wait_for_resume));
    conformance::concurrent_replacement_delete_contract(
        &deleting,
        &replacing,
        wait_for_observation,
        resume,
    )
    .await
}

#[tokio::test]
async fn list_skips_names_outside_the_key_form() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let mut body = b"listed".as_slice();
    let blob = store.publish(store.stage(&mut body, 64).await?).await?;
    for stray in ["first/sha256/not-hex", "first/other", "firstx/sha256/00"] {
        server
            .bucket()
            .objects
            .insert(stray.to_owned(), (Vec::new(), 1));
    }
    assert_eq!(store.list(None, 10).await?, [blob.key]);
    Ok(())
}

#[tokio::test]
async fn open_requires_permanent_erasure() {
    let server = Server::start().await;
    for policy in [
        json!({}),
        json!({ "softDeletePolicy": { "retentionDurationSeconds": "0" } }),
        json!({ "versioning": { "enabled": false } }),
        json!({ "retentionPolicy": { "retentionPeriod": "0" } }),
        json!({ "softDeletePolicy": null, "defaultEventBasedHold": null }),
    ] {
        server.bucket().policy = Some(policy.clone());
        assert!(server.try_open("first").await.is_ok(), "refused {policy}");
    }
    for policy in [
        json!({ "softDeletePolicy": { "retentionDurationSeconds": "604800" } }),
        json!({ "versioning": { "enabled": true } }),
        json!({ "retentionPolicy": { "retentionPeriod": "86400" } }),
        json!({ "defaultEventBasedHold": true }),
        json!({ "iamConfiguration": null }),
        weak_access("inherited", true),
        weak_access("enforced", false),
        json!([]),
        json!({ "versioning": true }),
        json!({ "retentionPolicy": "1" }),
        json!({ "softDeletePolicy": { "retentionDurationSeconds": "x" } }),
        json!({ "defaultEventBasedHold": "false" }),
    ] {
        server.bucket().policy = Some(policy.clone());
        let opened = server.try_open("first").await;
        assert!(
            matches!(opened, Err(BlobError::Internal(_))),
            "opened with {policy}"
        );
    }
}

#[tokio::test]
async fn chunked_media_uses_the_metadata_size() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let content = b"a media body sent in chunks";
    let mut body = content.as_slice();
    let blob = store.publish(store.stage(&mut body, 64).await?).await?;
    server.bucket().chunked = Some(Chunked::Exact);

    let mut object = store.get(&blob.key).await?;
    assert_eq!(object.size, content.len() as u64);
    let mut read = Vec::new();
    object
        .reader
        .read_to_end(&mut read)
        .await
        .expect("read the chunked body");
    assert_eq!(read, content);
    let directory = tempfile::tempdir().expect("copy directory");
    assert_eq!(
        store.copy_to_dir(&blob.key, directory.path()).await?,
        content.len() as u64
    );

    for chunked in [Chunked::Short, Chunked::Long] {
        server.bucket().chunked = Some(chunked);
        let object = store.get(&blob.key).await?;
        let (size, mut reader) = (object.size, object.reader);
        let mut read = Vec::new();
        let error = reader
            .read_to_end(&mut read)
            .await
            .expect_err("a body of the wrong size fails the read");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(read.len() as u64 <= size);
        let directory = tempfile::tempdir().expect("copy directory");
        assert!(matches!(
            store.copy_to_dir(&blob.key, directory.path()).await,
            Err(BlobError::Corrupt(_))
        ));
    }
    Ok(())
}

async fn open_at(endpoint: url::Url, bucket: &str) -> Result<GcsBlobStore, BlobError> {
    let workspace: board_blob::WorkspaceId = "first".parse().expect("workspace");
    GcsBlobStore::open(endpoint, bucket, workspace, Some(TOKEN.to_owned())).await
}

async fn created(store: &GcsBlobStore, bytes: &[u8]) -> Result<(BlobKey, Generation), BlobError> {
    let mut body = bytes;
    match store.publish_new(store.stage(&mut body, 64).await?).await? {
        PublishOutcome::Created { blob, generation } => Ok((blob.key, generation)),
        outcome @ PublishOutcome::Existed { .. } => {
            panic!("expected a new object, got {outcome:?}")
        }
    }
}

fn weak_access(prevention: &str, uniform: bool) -> Value {
    json!({ "iamConfiguration": {
        "publicAccessPrevention": prevention,
        "uniformBucketLevelAccess": { "enabled": uniform },
    } })
}

/// Soft delete turned off after the bucket was made, less than 90 days ago.
fn recently_off() -> Value {
    json!({ "softDeletePolicy": { "retentionDurationSeconds": "0",
        "effectiveTime": "2099-01-01T00:00:00Z" } })
}

/// Turns off only the setting of `policy`: soft delete becomes recently off,
/// and versioning goes off with soft delete still proven off.
fn turned_off(policy: &Value) -> Option<Value> {
    policy.get("softDeletePolicy").map(|_| recently_off())
}

fn keeping_policies() -> [Value; 2] {
    [
        json!({ "softDeletePolicy": { "retentionDurationSeconds": "604800" } }),
        json!({ "versioning": { "enabled": true } }),
    ]
}

#[tokio::test]
async fn open_refuses_invalid_input_without_a_request() {
    let server = Server::start().await;
    let mut with_query = server.base.clone();
    with_query.set_query(Some("x=1"));
    let mut with_user = server.base.clone();
    with_user.set_username("user").expect("username");
    for endpoint in [with_query, with_user] {
        let opened = open_at(endpoint, BUCKET).await;
        assert!(matches!(opened, Err(BlobError::Internal(_))));
    }
    for bucket in [
        "Fixture-Bucket",
        "a..b",
        "fixture-bucket-",
        &"b".repeat(64),
        "192.168.5.4",
        "goog-bucket",
        "my-google-bucket",
        "my-g00gle-bucket",
    ] {
        let opened = open_at(server.base.clone(), bucket).await;
        assert!(
            matches!(opened, Err(BlobError::Internal(_))),
            "opened {bucket:?}"
        );
    }
    assert_eq!(server.bucket().requests, 0);
    assert!(open_at(server.base.clone(), BUCKET).await.is_ok());
    assert!(server.bucket().requests > 0);
}

#[tokio::test]
async fn fenced_delete_fails_closed_after_a_policy_change() -> Result<(), BlobError> {
    let weakened = [
        json!({ "defaultEventBasedHold": true }),
        weak_access("inherited", true),
    ];
    for policy in keeping_policies().into_iter().chain(weakened) {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"erase after a policy change").await?;
        server.bucket().policy = Some(policy.clone());
        let deleted = store.delete_if_generation(&key, generation).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{policy}: {deleted:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn fenced_delete_fails_closed_on_a_kept_copy() -> Result<(), BlobError> {
    for policy in keeping_policies() {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"erase a kept copy").await?;
        // The bucket keeps a copy of this generation; then the setting goes off.
        server.bucket().policy = Some(policy.clone());
        store.delete(&key).await?;
        server.bucket().policy = turned_off(&policy);
        let deleted = store.delete_if_generation(&key, generation).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{policy}: {deleted:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn fenced_delete_allows_a_newer_live_generation() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, generation) = created(&store, b"erase one generation").await?;
    // Another writer publishes a newer generation right after the delete.
    server.bucket().republish_on_delete = true;
    assert_eq!(
        store.delete_if_generation(&key, generation).await?,
        DeleteOutcome::Deleted
    );
    assert_ne!(store.stat_generation(&key).await?.1, generation);
    Ok(())
}

/// Keeps a deleted copy of `bytes` under `policy`, turns the setting off, and
/// publishes the same bytes again. Returns the kept and the live generations.
async fn kept_then_republished(
    server: &Server,
    store: &GcsBlobStore,
    policy: Value,
    bytes: &[u8],
) -> Result<(BlobKey, Generation, Generation), BlobError> {
    let (key, kept) = created(store, bytes).await?;
    server.bucket().policy = Some(policy.clone());
    store.delete(&key).await?;
    server.bucket().policy = turned_off(&policy);
    let (_, live) = created(store, bytes).await?;
    Ok((key, kept, live))
}

#[tokio::test]
async fn fenced_delete_fails_closed_on_an_older_kept_generation() -> Result<(), BlobError> {
    for policy in keeping_policies() {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, _, live) =
            kept_then_republished(&server, &store, policy.clone(), b"older kept copy").await?;
        let deleted = store.delete_if_generation(&key, live).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{policy}: {deleted:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn generation_changed_checks_for_kept_copies() -> Result<(), BlobError> {
    // A clean replacement: the stale delete reports the change and keeps it.
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, first) = created(&store, b"replaced cleanly").await?;
    store.delete(&key).await?;
    let (_, second) = created(&store, b"replaced cleanly").await?;
    assert_eq!(
        store.delete_if_generation(&key, first).await?,
        DeleteOutcome::GenerationChanged
    );
    assert_eq!(store.stat_generation(&key).await?.1, second);

    // The requested generation is still kept: the 412 retry fails closed.
    for policy in keeping_policies() {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, kept, live) =
            kept_then_republished(&server, &store, policy.clone(), b"replaced, copy kept").await?;
        let deleted = store.delete_if_generation(&key, kept).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{policy}: {deleted:?}"
        );
        assert_eq!(store.stat_generation(&key).await?.1, live);
    }
    Ok(())
}

/// Deletes a new object after the metadata and listing answer change.
async fn delete_with(
    policy: Option<Value>,
    soft_list: Option<(u16, &'static str)>,
) -> Result<DeleteOutcome, BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, generation) = created(&store, b"soft delete proof").await.expect("create");
    server.bucket().policy = policy;
    server.bucket().soft_list = soft_list;
    store.delete_if_generation(&key, generation).await
}

#[tokio::test]
async fn soft_delete_proof() -> Result<(), BlobError> {
    // Off since the bucket was made, or off for longer than 90 days.
    let long_off = json!({ "timeCreated": "1990-01-01T00:00:00Z", "softDeletePolicy":
        { "retentionDurationSeconds": "0", "effectiveTime": "2000-01-01T00:00:00Z" } });
    for policy in [None, Some(long_off)] {
        assert_eq!(delete_with(policy, None).await?, DeleteOutcome::Deleted);
    }
    let unproven = [
        json!({ "softDeletePolicy": null }),
        json!({ "timeCreated": null }),
        json!({ "softDeletePolicy": { "retentionDurationSeconds": "0", "effectiveTime": "x" } }),
        recently_off(),
    ];
    let big: &'static str = Box::leak(" ".repeat(70_000).into_boxed_str());
    let answers = [
        (400, INVALID_400),
        (400, "Bad Request"),
        (500, REQUIRED_400),
        (400, big),
    ];
    let cases = unproven.into_iter().map(|policy| (Some(policy), None));
    for (policy, soft_list) in cases.chain(answers.map(|answer| (None, Some(answer)))) {
        let deleted = delete_with(policy.clone(), soft_list).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{policy:?}: {deleted:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn kept_copy_listings_read_every_page() -> Result<(), BlobError> {
    for (soft, page2_error, exact, expect_kept) in [
        (false, None, true, true),
        (true, None, true, true),
        (true, None, false, false),
        (true, Some((400, REQUIRED_400)), false, true),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"paged kept copies").await?;
        // Two other names under the same prefix fill the first page.
        let name = format!("first/{key}");
        let last = if exact {
            name.clone()
        } else {
            format!("{name}-c")
        };
        let copies = [format!("{name}-a"), format!("{name}-b"), last];
        let copies = copies.map(|name| (name, generation.get() - 1)).to_vec();
        {
            let mut bucket = server.bucket();
            if soft {
                bucket.soft_deleted = copies;
                bucket.soft_list = Some((200, ""));
            } else {
                bucket.noncurrent = copies;
            }
            bucket.page2_error = page2_error;
        }
        let deleted = store.delete_if_generation(&key, generation).await;
        let failed = matches!(deleted, Err(BlobError::Unavailable(_)));
        assert_eq!(
            failed, expect_kept,
            "{soft} {page2_error:?} {exact}: {deleted:?}"
        );
    }
    // A listed generation that cannot be read counts as a kept copy.
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, generation) = created(&store, b"no generation").await?;
    server.bucket().republish_on_delete = true;
    server.bucket().drop_generation = true;
    let deleted = store.delete_if_generation(&key, generation).await;
    assert!(
        matches!(deleted, Err(BlobError::Unavailable(_))),
        "{deleted:?}"
    );
    Ok(())
}

#[tokio::test]
async fn publish_fails_closed_after_a_policy_change() -> Result<(), BlobError> {
    for policy in [
        weak_access("inherited", true),
        weak_access("enforced", false),
        json!({ "defaultEventBasedHold": true }),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        server.bucket().policy = Some(policy.clone());
        let mut body = b"upload after a policy change".as_slice();
        let published = store.publish_new(store.stage(&mut body, 64).await?).await;
        assert!(
            matches!(published, Err(BlobError::Unavailable(_))),
            "{policy}: {published:?}"
        );
        assert_eq!(server.bucket().posts, 0, "{policy}");
    }
    Ok(())
}

#[tokio::test]
async fn staged_bytes_stay_with_their_endpoint_and_bucket() -> Result<(), BlobError> {
    let (server, other) = (Server::start().await, Server::start().await);
    let store = server.open("first").await;
    let targets = [
        open_at(other.base.clone(), BUCKET).await?,
        open_at(server.base.clone(), OTHER_BUCKET).await?,
    ];
    for target in targets {
        let mut body = b"bound to one bucket".as_slice();
        let staged = store.stage(&mut body, 64).await?;
        let before = (server.bucket().requests, other.bucket().requests);
        let published = target.publish_new(staged).await;
        assert!(
            matches!(published, Err(BlobError::Corrupt(_))),
            "{published:?}"
        );
        assert_eq!((server.bucket().requests, other.bucket().requests), before);
    }
    Ok(())
}

#[tokio::test]
async fn publish_removes_an_upload_that_fails_its_checks() -> Result<(), BlobError> {
    let hold = json!({ "defaultEventBasedHold": true });
    for (fault, policy) in [
        (Some("size"), None),
        (Some("crc"), None),
        (None, Some(hold)),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        server.bucket().upload_fault = fault;
        server.bucket().policy_after_upload = policy;
        let mut body = b"checked after upload".as_slice();
        let staged = store.stage(&mut body, 64).await?;
        let key: BlobKey = format!("sha256/{}", staged.sha256()).parse()?;
        let published = store.publish_new(staged).await;
        assert!(published.is_err(), "{fault:?}: {published:?}");
        assert_eq!(server.raw("first", &key), None, "{fault:?}");
    }
    Ok(())
}

#[tokio::test]
async fn unexpected_statuses_fail_closed_without_the_token() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, generation) = created(&store, b"status checks").await?;
    let mut errors = Vec::new();
    server.bucket().delete_status = Some(403);
    let deleted = store.delete_if_generation(&key, generation).await;
    assert!(
        matches!(deleted, Err(BlobError::Unavailable(_))),
        "{deleted:?}"
    );
    errors.push(format!("{deleted:?}"));
    server.bucket().delete_status = None;
    for code in [206, 302] {
        server.bucket().media_status = Some(code);
        errors.push(format!(
            "{:?}",
            store.get(&key).await.expect_err("only 200 reads")
        ));
        let mut body = b"status checks".as_slice();
        let existing = store.publish_new(store.stage(&mut body, 64).await?).await;
        errors.push(format!("{:?}", existing.expect_err("only 200 reads")));
    }
    let wrong = GcsBlobStore::open(
        server.base.clone(),
        BUCKET,
        "first".parse()?,
        Some("x".into()),
    );
    errors.push(format!(
        "{:?} {store:?}",
        wrong.await.expect_err("exact token")
    ));
    assert!(
        errors.iter().all(|error| !error.contains(TOKEN)),
        "{errors:?}"
    );
    Ok(())
}

#[tokio::test]
async fn restored_bytes_keep_their_new_generation() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, first) = created(&store, b"restored bytes").await?;
    let restored = Generation::new(first.get() + 100);
    let (bytes, _) = server.raw("first", &key).expect("stored");
    server
        .bucket()
        .objects
        .insert(format!("first/{key}"), (bytes, restored.get()));
    let mut body = b"restored bytes".as_slice();
    let existing = store.publish_new(store.stage(&mut body, 64).await?).await?;
    assert!(
        matches!(existing, PublishOutcome::Existed { generation, .. } if generation == restored)
    );
    let deleted = store.delete_if_generation(&key, first).await?;
    assert_eq!(deleted, DeleteOutcome::GenerationChanged);
    Ok(())
}
