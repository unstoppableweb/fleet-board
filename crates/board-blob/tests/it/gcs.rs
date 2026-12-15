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
    io, path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant, UNIX_EPOCH},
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
    BearerTokenProvider, BlobError, BlobKey, BlobStore, DeleteOutcome, GcpMetadataTokenProvider,
    GcsBlobStore, GcsConfig, Generation, PublishOutcome, StaticToken, conformance,
    fixture_gcs_staged_file,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, ReadBuf, Repeat, SeekFrom, Take},
    net::TcpListener,
    sync::oneshot,
    task::JoinHandle,
};

const BUCKET: &str = "fixture-bucket";
const OTHER_BUCKET: &str = "fixture-bucket-2";
const CREATED: &str = "2026-01-01T00:00:00Z";
const TOKEN: &str = "fixture-token";
const AUTH_ERROR_BODY: &str = "fixture unauthorized response";
const UPDATED: &str = "2026-01-02T01:00:00.123456789+01:00";
const METADATA_PATH: &str = "computeMetadata/v1/instance/service-accounts/default/token";
/// A page holds at most this many names, so listing must follow page tokens.
const PAGE: usize = 2;

type Shared = Arc<Mutex<Bucket>>;
type Params = Query<HashMap<String, String>>;

#[derive(Default)]
struct Bucket {
    updated: Option<Value>,
    unauthenticated: bool,
    metadata_fetches: u64,
    metadata_generation: u64,
    pinned_metadata_generation: Option<u64>,
    metadata_fails: bool,
    metadata_pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    policy_401_generation: Option<u64>,
    token_lifetime: Option<u64>,
    metadata_reply: Option<Value>,
    metadata_raw_reply: Option<String>,
    upload_401s: u8,
    upload_pause: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    attempted_uploads: Vec<(bool, Bytes)>,
    upload_hash: Option<axum::http::HeaderValue>,
    early_upload_reply: Option<(String, u64)>,
    early_upload_bytes: usize,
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
    /// Replaces the object with a new generation just before a delete.
    replace_before_delete: bool,
    /// Adds a `Content-Range` to full media reads, and an `error` field to
    /// object replies.
    content_range: bool,
    meta_extra: bool,
    /// Adds `crc32c` to object metadata and leaves it out of upload replies.
    cross_projection: bool,
    /// `x-goog-generation` values for media reads instead of the generation.
    generation_header: Vec<String>,
    /// The `Date` headers of bucket replies; none sends `DATE`.
    dates: Vec<&'static str>,
    /// Listing requests by kind: `list`, `versions` or `softDeleted`.
    listings: HashMap<&'static str, u64>,
    /// Pages of the `softDeleted` listing, by page index.
    soft_pages: Vec<(u16, Value)>,
    /// Makes a listing (`list`, `versions` or `softDeleted`) send only a
    /// next page token: the same one when `true`, a new one when `false`.
    stall: Option<(&'static str, bool)>,
}

/// The service time of the fixture; bucket times are before it.
const DATE: &str = "Mon, 01 Jun 2026 00:00:00 GMT";

/// Leaves a field out of the bucket metadata (JSON `null` is sent as is).
const OMIT: &str = "<omit>";

/// The Cloud Storage answer to a `softDeleted` listing on a bucket without a
/// soft delete policy, and an `invalidArgument` answer that must not count.
const REQUIRED_400: &str = r#"{"error":{"code":400,"message":"Soft delete policy is required.","errors":[{"message":"Soft delete policy is required.","domain":"global","reason":"SoftDeletePolicyRequired"}]}}"#;
const MIXED_400: &str = r#"{"error":{"code":400,"errors":[{"reason":"SoftDeletePolicyRequired"},{"reason":"invalidArgument"}]}}"#;
const INVALID_400: &str = r#"{"error":{"code":400,"message":"Cannot list soft-deleted objects on a bucket without a soft delete policy.","errors":[{"message":"Cannot list soft-deleted objects on a bucket without a soft delete policy.","domain":"global","reason":"invalidArgument"}]}}"#;

/// Private metadata with soft delete off since creation, changed by `policy`:
/// `OMIT` removes a field, and a value that is not an object replaces all.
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
        if value == OMIT {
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
            .route(&format!("/{METADATA_PATH}"), get(metadata_token))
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
        let config = GcsConfig::without_auth(self.base.clone(), BUCKET, workspace)
            .with_token_provider(Arc::new(StaticToken::new(TOKEN)));
        GcsBlobStore::open(config).await
    }

    async fn open(&self, workspace: &str) -> GcsBlobStore {
        self.try_open(workspace)
            .await
            .expect("open hosted blob store")
    }

    fn bucket(&self) -> std::sync::MutexGuard<'_, Bucket> {
        self.state.lock().expect("bucket lock")
    }

    /// Moves the live object of `key` to the copies that soft delete or
    /// versioning keeps.
    fn keep(&self, key: &BlobKey, soft: bool) {
        let name = format!("first/{key}");
        let mut bucket = self.bucket();
        let (_, generation) = bucket.objects.remove(&name).expect("live object");
        let kept = if soft {
            &mut bucket.soft_deleted
        } else {
            &mut bucket.noncurrent
        };
        kept.push((name, generation));
    }

    /// Reads the stored bytes and generation without the backend.
    fn raw(&self, workspace: &str, key: &BlobKey) -> Option<(Vec<u8>, Generation)> {
        let bucket = self.bucket();
        let (bytes, generation) = bucket.objects.get(&format!("{workspace}/{key}"))?;
        Some((bytes.clone(), Generation::new(*generation)))
    }
}

fn refused(state: &Shared, bucket: &str, headers: &HeaderMap) -> Option<StatusCode> {
    let mut state = state.lock().expect("bucket lock");
    state.requests += 1;
    let expected = if state.metadata_generation > 0 {
        format!("Bearer {TOKEN}-{}", state.metadata_generation)
    } else {
        format!("Bearer {TOKEN}")
    };
    let authorization = headers.get(header::AUTHORIZATION);
    let accepted = if state.unauthenticated {
        authorization.is_none()
    } else {
        authorization.is_some_and(|value| value.as_bytes() == expected.as_bytes())
    };
    if !accepted {
        return Some(StatusCode::UNAUTHORIZED);
    }
    (bucket != BUCKET && bucket != OTHER_BUCKET).then_some(StatusCode::NOT_FOUND)
}

fn precondition(query: &HashMap<String, String>) -> Option<u64> {
    let value = query.get("ifGenerationMatch")?;
    Some(value.parse().expect("numeric generation precondition"))
}

/// An object reply with the fields that `query` names.
fn meta(query: &HashMap<String, String>, name: &str, bytes: &[u8], generation: u64) -> Value {
    let fields = query.get("fields").map(String::as_str);
    let upload = match fields {
        Some("name,generation,size" | "name,generation,size,updated") => false,
        Some("name,generation,size,crc32c") => true,
        other => panic!("unexpected object fields {other:?}"),
    };
    let (generation, size) = (generation.to_string(), bytes.len().to_string());
    let mut meta = json!({ "name": name, "generation": generation, "size": size });
    if upload {
        meta["crc32c"] = json!(board_blob::fixture_crc32c(bytes));
    }
    meta
}

/// Sends the other projection of an object reply.
fn cross(meta: &mut Value) {
    let crc32c = json!(board_blob::fixture_crc32c(b""));
    if let Some(meta) = meta.as_object_mut()
        && meta.remove("crc32c").is_none()
    {
        meta.insert("crc32c".to_owned(), crc32c);
    }
}

/// A listing page; `nextPageToken` is left out on the last page.
fn page(items: &[Value], start: usize, max: usize) -> Response {
    let mut page = json!({ "items": items.iter().skip(start).take(max).collect::<Vec<_>>() });
    if start + max < items.len() {
        page["nextPageToken"] = json!((start + max).to_string());
    }
    Json(page).into_response()
}

fn status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).expect("status")
}

async fn bucket_policy(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    Query(query): Params,
    headers: HeaderMap,
) -> Response {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status.into_response();
    }
    assert!(
        query.contains_key("fields"),
        "a JSON request names its fields"
    );
    let mut bucket = state.lock().expect("bucket lock");
    if bucket.policy_401_generation == Some(bucket.metadata_generation) {
        bucket.policy_401_generation = None;
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut dates = HeaderMap::new();
    for date in if bucket.dates.is_empty() {
        &[DATE][..]
    } else {
        &bucket.dates[..]
    } {
        dates.append(header::DATE, date.parse().expect("date header"));
    }
    (dates, Json(bucket_metadata(bucket.policy.as_ref()))).into_response()
}

async fn upload(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    Query(query): Params,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(status) = refused(&state, &bucket, &headers) {
        return status.into_response();
    }
    let early_reply = state.lock().expect("bucket lock").early_upload_reply.take();
    if let Some((crc32c, size)) = early_reply {
        use futures::StreamExt;

        let mut chunks = body.into_data_stream();
        let chunk = chunks
            .next()
            .await
            .expect("upload chunk")
            .expect("body bytes");
        state.lock().expect("bucket lock").early_upload_bytes = chunk.len();
        let reply = json!({
            "name": query.get("name").expect("object name"),
            "generation": "1",
            "size": size.to_string(),
            "crc32c": crc32c,
        });
        let frame = Ok::<_, io::Error>(Bytes::from(reply.to_string()));
        let receipt = futures::stream::iter([frame]).chain(futures::stream::pending());
        return (
            [(header::CONTENT_TYPE, "application/json")],
            Body::from_stream(receipt),
        )
            .into_response();
    }
    let body = axum::body::to_bytes(body, 2 * 1024 * 1024)
        .await
        .expect("upload body");
    let (rejected, pause) = {
        let mut state = state.lock().expect("bucket lock");
        state.upload_hash = headers.get("x-goog-hash").cloned();
        let rejected = state.upload_401s > 0;
        if state.metadata_fetches > 0 || state.upload_401s > 0 {
            state.attempted_uploads.push((rejected, body.clone()));
        }
        if rejected {
            state.upload_401s -= 1;
        }
        let pause = if rejected && state.upload_401s == 0 {
            state.upload_pause.take()
        } else {
            None
        };
        (rejected, pause)
    };
    if let Some((started, resume)) = pause {
        started.send(()).expect("signal terminal upload response");
        resume.await.expect("release terminal upload response");
    }
    if rejected {
        return (StatusCode::UNAUTHORIZED, AUTH_ERROR_BODY).into_response();
    }
    assert_eq!(query.get("uploadType").map(String::as_str), Some("media"));
    let name = query.get("name").expect("object name").clone();
    let mut bucket = state.lock().expect("bucket lock");
    bucket.posts += 1;
    if let Some(policy) = bucket.policy_after_upload.take() {
        bucket.policy = Some(policy);
    }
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
    let mut response = meta(&query, &name, &bytes, generation);
    bucket.objects.insert(name, (bytes, generation));
    if fault.is_some() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    match bucket.upload_fault.take() {
        Some("size") => response["size"] = json!("1"),
        Some(_) => response["crc32c"] = json!("AAAAAA=="),
        None => {}
    }
    if bucket.meta_extra {
        response["error"] = json!({ "code": 500 });
    }
    if bucket.cross_projection {
        cross(&mut response);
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
        let mut header = HeaderMap::new();
        if bucket.generation_header.is_empty() {
            let value = generation.to_string().parse().expect("generation header");
            header.insert("x-goog-generation", value);
        }
        for value in &bucket.generation_header {
            header.append(
                "x-goog-generation",
                value.parse().expect("generation header"),
            );
        }
        if let Some(code) = bucket.media_status {
            let location = [(header::LOCATION, format!("/storage/v1/b/{BUCKET}/o/x"))];
            return (status(code), header, location, bytes.clone()).into_response();
        }
        if bucket.content_range {
            let range = format!("bytes 0-3/{}", bytes.len());
            return (header, [(header::CONTENT_RANGE, range)], bytes.clone()).into_response();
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
        let mut response = meta(&query, &object, bytes, *generation);
        add_updated(&query, &bucket, &mut response);
        if bucket.meta_extra {
            response["error"] = json!({ "code": 500 });
        }
        if bucket.cross_projection {
            cross(&mut response);
        }
        Json(response).into_response()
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
    if bucket.replace_before_delete {
        let generation = bucket.next_generation();
        if let Some(stored) = bucket.objects.get_mut(&object) {
            stored.1 = generation;
        }
    }
    let Some(&(_, current)) = bucket.objects.get(&object) else {
        return StatusCode::NOT_FOUND;
    };
    if precondition(&query).is_some_and(|expected| expected != current) {
        return StatusCode::PRECONDITION_FAILED;
    }
    let (bytes, _) = bucket.objects.remove(&object).expect("checked object");
    if std::mem::take(&mut bucket.republish_on_delete) {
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
    assert!(
        query.contains_key("fields"),
        "a JSON request names its fields"
    );
    let mut bucket = state.lock().expect("bucket lock");
    let listed = |name: &str| query.get(name).is_some_and(|value| value == "true");
    let kind = ["versions", "softDeleted"]
        .into_iter()
        .find(|kind| listed(kind))
        .unwrap_or("list");
    *bucket.listings.entry(kind).or_default() += 1;
    if let Some((_, repeat)) = bucket.stall.filter(|(stalled, _)| *stalled == kind) {
        let index: usize = token.parse().unwrap_or(0);
        let next = if repeat {
            "same".to_owned()
        } else {
            (index + 1).to_string()
        };
        return Json(json!({ "nextPageToken": next })).into_response();
    }
    if kind == "softDeleted" && !bucket.soft_pages.is_empty() {
        // A token this fixture never sent (also an empty one) is refused.
        let index = if query.contains_key("pageToken") {
            token.parse().ok()
        } else {
            Some(0)
        };
        let Some((code, body)) = index.and_then(|index| bucket.soft_pages.get(index)) else {
            return StatusCode::BAD_REQUEST.into_response();
        };
        return (status(*code), Json(body.clone())).into_response();
    }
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
        return page(&items, token.parse().unwrap_or(0), PAGE);
    }
    let items: Vec<Value> = bucket
        .objects
        .keys()
        .filter(|name| name.starts_with(&prefix) && **name >= start)
        .map(|name| {
            let mut item = json!({ "name": name });
            add_updated(&query, &bucket, &mut item);
            item
        })
        .collect();
    page(&items, token.parse().unwrap_or(0), max.min(PAGE))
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
    let zero_locked = |locked: Value| json!({ "retentionPolicy": { "retentionPeriod": "0", "isLocked": locked } });
    let soft = |fields: Value| json!({ "softDeletePolicy": fields });
    let cases = [
        ("ok", json!({})),
        (
            "ok",
            json!({ "softDeletePolicy": OMIT, "defaultEventBasedHold": OMIT }),
        ),
        ("ok", json!({ "versioning": { "enabled": false } })),
        ("ok", zero_locked(json!(false))),
        ("ok", json!({ "retentionPolicy": { "retentionPeriod": 0 } })),
        (
            "refused",
            soft(json!({ "retentionDurationSeconds": "604800", "effectiveTime": CREATED })),
        ),
        ("refused", json!({ "versioning": { "enabled": true } })),
        (
            "refused",
            json!({ "retentionPolicy": { "retentionPeriod": "86400" } }),
        ),
        ("refused", zero_locked(json!(true))),
        ("refused", json!({ "defaultEventBasedHold": true })),
        ("refused", weak_access("inherited", true)),
        ("refused", weak_access("enforced", false)),
        ("invalid", json!({ "iamConfiguration": null })),
        ("invalid", json!({ "iamConfiguration": OMIT })),
        ("invalid", json!([])),
        ("invalid", json!({ "versioning": true })),
        ("invalid", json!({ "versioning": {} })),
        ("invalid", json!({ "retentionPolicy": "1" })),
        ("invalid", json!({ "retentionPolicy": {} })),
        ("invalid", zero_locked(Value::Null)),
        ("invalid", json!({ "softDeletePolicy": null })),
        ("invalid", soft(json!({}))),
        ("invalid", soft(json!({ "retentionDurationSeconds": "0" }))),
        (
            "invalid",
            soft(json!({ "retentionDurationSeconds": "x", "effectiveTime": CREATED })),
        ),
        ("invalid", json!({ "defaultEventBasedHold": "false" })),
        ("invalid", json!({ "defaultEventBasedHold": null })),
        ("invalid", json!({ "timeCreated": "2025-02-31T00:00:00Z" })),
        ("invalid", json!({ "timeCreated": "2026-06-01T00:00:01Z" })),
        (
            "invalid",
            soft(
                json!({ "retentionDurationSeconds": "0", "effectiveTime": "2026-06-02T00:00:00Z" }),
            ),
        ),
        (
            "invalid",
            json!({ "iamConfiguration": ["enforced", { "enabled": true }] }),
        ),
        ("invalid", json!({ "versioning": [false] })),
        ("invalid", json!({ "extra": 1 })),
    ];
    for (expected, policy) in cases {
        server.bucket().policy = Some(policy.clone());
        let opened = server.try_open("first").await;
        let kind = match opened {
            Ok(_) => "ok",
            Err(BlobError::Internal(_)) => "refused",
            Err(BlobError::Unavailable(_)) => "invalid",
            Err(_) => "other",
        };
        assert_eq!(kind, expected, "{policy}");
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
    let config = GcsConfig::without_auth(endpoint, bucket, workspace)
        .with_token_provider(Arc::new(StaticToken::new(TOKEN)));
    GcsBlobStore::open(config).await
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
        "effectiveTime": "2026-05-01T00:00:00Z" } })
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
    for soft in [true, false] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"erase a kept copy").await?;
        // The bucket kept this generation; then soft delete went off recently.
        server.keep(&key, soft);
        server.bucket().policy = soft.then(recently_off);
        let deleted = store.delete_if_generation(&key, generation).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{soft}: {deleted:?}"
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

/// Keeps a deleted copy of `bytes` by soft delete (then recently off) or by
/// versioning, and publishes the same bytes again. Returns the kept and the
/// live generations.
async fn kept_then_republished(
    server: &Server,
    store: &GcsBlobStore,
    soft: bool,
    bytes: &[u8],
) -> Result<(BlobKey, Generation, Generation), BlobError> {
    let (key, kept) = created(store, bytes).await?;
    server.keep(&key, soft);
    server.bucket().policy = soft.then(recently_off);
    let (_, live) = created(store, bytes).await?;
    Ok((key, kept, live))
}

#[tokio::test]
async fn fenced_delete_fails_closed_on_an_older_kept_generation() -> Result<(), BlobError> {
    for soft in [true, false] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, _, live) = kept_then_republished(&server, &store, soft, b"older kept").await?;
        let deleted = store.delete_if_generation(&key, live).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{soft}: {deleted:?}"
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
    for soft in [true, false] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, kept, live) = kept_then_republished(&server, &store, soft, b"kept").await?;
        let deleted = store.delete_if_generation(&key, kept).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{soft}: {deleted:?}"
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
        json!({ "softDeletePolicy": OMIT }),
        json!({ "timeCreated": null }),
        json!({ "softDeletePolicy": { "retentionDurationSeconds": "0", "effectiveTime": "x" } }),
        recently_off(),
    ];
    let big: &'static str = Box::leak(" ".repeat(70_000).into_boxed_str());
    let answers = [
        (400, INVALID_400),
        (400, MIXED_400),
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
        (false, None, false, false),
        (false, Some((400, REQUIRED_400)), false, true),
        // Any soft-deleted object under the prefix, also another name, fails.
        (true, None, false, true),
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
        server.open("second").await,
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
async fn publish_leaves_an_upload_that_fails_its_checks() -> Result<(), BlobError> {
    let hold = json!({ "defaultEventBasedHold": true });
    for (fault, policy, reply, existing) in [
        (Some("size"), None, "", false),
        (Some("crc"), None, "", false),
        (None, Some(hold.clone()), "", false),
        (None, None, "extra", false),
        (None, None, "cross", false),
        // The settings change while the bytes are reused (412).
        (None, Some(hold), "", true),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        if existing {
            created(&store, b"checked after upload").await?;
        }
        server.bucket().upload_fault = fault;
        server.bucket().policy_after_upload = policy;
        server.bucket().meta_extra = reply == "extra";
        server.bucket().cross_projection = reply == "cross";
        let mut body = b"checked after upload".as_slice();
        let staged = store.stage(&mut body, 64).await?;
        let key: BlobKey = format!("sha256/{}", staged.sha256()).parse()?;
        let published = store.publish_new(staged).await;
        assert!(
            matches!(published, Err(BlobError::Unavailable(_))),
            "{fault:?}: {published:?}"
        );
        // Another caller may already use the object, so it stays.
        assert!(server.raw("first", &key).is_some(), "{fault:?}");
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
    server.bucket().media_status = None;
    server.bucket().content_range = true;
    errors.push(format!(
        "{:?}",
        store.get(&key).await.expect_err("no ranges")
    ));
    server.bucket().content_range = false;
    server.bucket().meta_extra = true;
    errors.push(format!(
        "{:?}",
        store.stat(&key).await.expect_err("no extra fields")
    ));
    server.bucket().meta_extra = false;
    server.bucket().cross_projection = true;
    errors.push(format!(
        "{:?}",
        store.stat(&key).await.expect_err("one projection")
    ));
    server.bucket().cross_projection = false;
    // The real generation, with a sign or twice; and 0.
    let real = generation.to_string();
    for values in [
        vec![format!("+{real}")],
        vec![real.clone(), real],
        vec!["0".to_owned()],
    ] {
        server.bucket().generation_header = values;
        errors.push(format!(
            "{:?}",
            store.get(&key).await.expect_err("one generation")
        ));
    }
    server.bucket().generation_header = Vec::new();
    let before = server.bucket().requests;
    let zero = store.delete_if_generation(&key, Generation::new(0)).await;
    assert!(matches!(zero, Err(BlobError::Internal(_))), "{zero:?}");
    assert_eq!(
        server.bucket().requests,
        before,
        "no request for generation 0"
    );
    server.bucket().delete_status = Some(202);
    let deleted = store.delete(&key).await;
    assert!(
        matches!(deleted, Err(BlobError::Unavailable(_))),
        "{deleted:?}"
    );
    let wrong = GcsBlobStore::open(
        GcsConfig::without_auth(server.base.clone(), BUCKET, "first".parse()?)
            .with_token_provider(Arc::new(StaticToken::new("x"))),
    );
    errors.push(format!(
        "{:?} {store:?}",
        wrong.await.expect_err("exact token")
    ));
    assert!(
        errors.iter().all(|error| !error.contains(TOKEN)),
        "error output omits the bearer value"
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

#[tokio::test]
async fn delete_is_fenced_and_proves_erasure() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    // A replacement between the metadata read and the delete stays.
    let (key, _) = created(&store, b"fenced delete").await?;
    server.bucket().replace_before_delete = true;
    let deleted = store.delete(&key).await;
    assert!(
        matches!(deleted, Err(BlobError::Unavailable(_))),
        "{deleted:?}"
    );
    assert!(server.raw("first", &key).is_some());
    // A 404 while the bucket keeps a copy fails closed.
    server.bucket().replace_before_delete = false;
    server.keep(&key, false);
    let deleted = store.delete(&key).await;
    assert!(
        matches!(deleted, Err(BlobError::Unavailable(_))),
        "{deleted:?}"
    );
    let many = store.delete_many(std::slice::from_ref(&key)).await;
    assert!(matches!(many, Err(BlobError::Unavailable(_))), "{many:?}");
    Ok(())
}

#[tokio::test]
async fn errors_never_carry_reader_or_transport_text() {
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    struct Failing;
    impl tokio::io::AsyncRead for Failing {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::other("MARKER-7f3a")))
        }
    }
    let server = Server::start().await;
    let store = server.open("first").await;
    let staged = store
        .stage(&mut Failing, 64)
        .await
        .expect_err("failing reader");
    let closed = "http://127.0.0.1:1/".parse().expect("closed port");
    let unreachable = open_at(closed, BUCKET).await.expect_err("no server");
    for (case, error) in (0..).zip([staged, unreachable]) {
        let text = format!("{error} {error:?}");
        assert!(matches!(error, BlobError::Unavailable(_)), "case {case}");
        assert!(
            !text.contains("MARKER") && !text.contains("127.0.0.1"),
            "case {case}"
        );
    }
}

#[tokio::test]
async fn delete_many_erases_a_listed_key_once() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, _) = created(&store, b"listed twice").await?;
    // A replacement made after the first delete stays.
    server.bucket().republish_on_delete = true;
    assert_eq!(store.delete_many(&[key.clone(), key.clone()]).await?, 1);
    assert!(server.raw("first", &key).is_some());
    Ok(())
}

#[tokio::test]
async fn service_time_bounds_the_soft_delete_proof() -> Result<(), BlobError> {
    // Off since 2000 is proven at the fixture time, not 14 days after it.
    let long_off = json!({ "timeCreated": "1990-01-01T00:00:00Z", "softDeletePolicy":
        { "retentionDurationSeconds": "0", "effectiveTime": "2000-01-01T00:00:00Z" } });
    // Exactly 90 days before the fixture time is not proven; half a second
    // more in the `Date` would be.
    let cutoff = json!({ "timeCreated": "2026-01-01T00:00:00Z", "softDeletePolicy":
        { "retentionDurationSeconds": "0", "effectiveTime": "2026-03-03T00:00:00Z" } });
    let late = "Mon, 01 Jun 2026 00:00:00.5 GMT";
    for (policy, dates) in [
        (&long_off, vec!["Sat, 15 Jan 2000 00:00:00 GMT"]),
        (&long_off, vec!["yesterday"]),
        (&long_off, vec![DATE, DATE]),
        (&long_off, vec![DATE, "Tue, 02 Jun 2026 00:00:00 GMT"]),
        (&long_off, vec!["Tue, 01 Jun 2026 00:00:00 GMT"]),
        (&cutoff, vec![late]),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"service time").await?;
        server.bucket().policy = Some(policy.clone());
        server.bucket().dates.clone_from(&dates);
        let deleted = store.delete_if_generation(&key, generation).await;
        assert!(
            matches!(deleted, Err(BlobError::Unavailable(_))),
            "{dates:?}: {deleted:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn soft_deleted_pages() -> Result<(), BlobError> {
    let required: Value = serde_json::from_str(REQUIRED_400).expect("error body");
    let item = json!({ "items": [{ "name": "first/x", "generation": "1" }] });
    let first = (200, json!({ "nextPageToken": "1" }));
    // Each case: the pages, the expected outcome and the soft-deleted listings.
    for (pages, erased, requests) in [
        (vec![first.clone(), (200, json!({}))], true, 2),
        (vec![first.clone(), (200, item)], false, 2),
        (vec![first, (400, required)], false, 2),
        // An empty or `null` token fails at once, with no second request.
        (vec![(200, json!({ "nextPageToken": "" }))], false, 1),
        (vec![(200, json!({ "nextPageToken": null }))], false, 1),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"soft-deleted pages").await?;
        server.bucket().soft_pages = pages.clone();
        let deleted = store.delete_if_generation(&key, generation).await;
        assert_eq!(deleted.is_ok(), erased, "{pages:?}: {deleted:?}");
        assert_eq!(
            server.bucket().listings["softDeleted"],
            requests,
            "{pages:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn listings_stop_without_progress() -> Result<(), BlobError> {
    let limit = std::time::Duration::from_secs(60);
    // A repeated token stops at the second page; new tokens at the page cap.
    for (kind, repeat, requests) in [
        ("list", true, 2),
        ("list", false, 1000),
        ("softDeleted", false, 1000),
    ] {
        let server = Server::start().await;
        let store = server.open("first").await;
        let (key, generation) = created(&store, b"no progress").await?;
        server.bucket().stall = Some((kind, repeat));
        let result = tokio::time::timeout(limit, async {
            if kind == "list" {
                store.list(None, 10).await.map(|_| ())
            } else {
                store
                    .delete_if_generation(&key, generation)
                    .await
                    .map(|_| ())
            }
        })
        .await
        .expect("the listing stops");
        assert!(
            matches!(result, Err(BlobError::Unavailable(_))),
            "{kind}: {result:?}"
        );
        assert_eq!(server.bucket().listings[kind], requests, "{kind}");
    }
    Ok(())
}

fn add_updated(query: &HashMap<String, String>, bucket: &Bucket, item: &mut Value) {
    if query
        .get("fields")
        .is_some_and(|fields| fields.contains("updated"))
    {
        let updated = bucket.updated.clone().unwrap_or_else(|| json!(UPDATED));
        if updated != OMIT {
            item["updated"] = updated;
        }
    }
}

async fn metadata_token(State(state): State<Shared>, headers: HeaderMap) -> Response {
    assert!(
        headers
            .get("metadata-flavor")
            .is_some_and(|value| value == "Google")
    );
    assert!(!headers.contains_key(header::AUTHORIZATION));
    let pause = {
        let mut bucket = state.lock().expect("bucket lock");
        bucket.metadata_fetches += 1;
        bucket.metadata_pause.take()
    };
    if let Some((started, resume)) = pause {
        started.send(()).expect("signal metadata request");
        let _ = resume.await;
    }
    let mut bucket = state.lock().expect("bucket lock");
    if bucket.metadata_fails {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    bucket.metadata_generation = bucket
        .pinned_metadata_generation
        .unwrap_or(bucket.metadata_fetches);
    if let Some(reply) = &bucket.metadata_raw_reply {
        return ([("metadata-flavor", "Google")], reply.clone()).into_response();
    }
    let reply = bucket.metadata_reply.clone().unwrap_or_else(|| {
        json!({
            "access_token": format!("{TOKEN}-{}", bucket.metadata_generation),
            "expires_in": bucket.token_lifetime.unwrap_or(3600),
            "token_type": "Bearer",
        })
    });
    ([("metadata-flavor", "Google")], Json(reply)).into_response()
}

async fn open_configured(
    server: &Server,
    staging_dir: &path::Path,
    metadata: bool,
) -> Result<GcsBlobStore, BlobError> {
    let config = GcsConfig::without_auth(server.base.clone(), BUCKET, "first".parse()?)
        .with_staging_dir(staging_dir);
    let config = if metadata {
        let provider = GcpMetadataTokenProvider::for_emulator(&server.base).await?;
        config.with_token_provider(Arc::new(provider))
    } else {
        config
    };
    GcsBlobStore::open(config).await
}

fn staged_files(directory: &path::Path) -> Vec<path::PathBuf> {
    std::fs::read_dir(directory)
        .expect("staging directory")
        .map(|entry| entry.expect("staged file").path())
        .collect()
}

#[tokio::test]
async fn stage_uses_private_file_and_cleans_up() -> Result<(), BlobError> {
    struct Generated(Take<Repeat>, usize);

    impl AsyncRead for Generated {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            self.1 = self.1.max(buffer.capacity() - buffer.filled().len());
            Pin::new(&mut self.0).poll_read(cx, buffer)
        }
    }

    let server = Server::start().await;
    server.bucket().unauthenticated = true;
    let directory = tempfile::tempdir().expect("staging directory");
    let store = open_configured(&server, directory.path(), false).await?;
    let files = || staged_files(directory.path());
    let bytes = b"private staged bytes".repeat(4096);
    let cap = bytes.len() as u64;
    let generated_size = 4 * 1024 * 1024;
    let mut generated = Generated(tokio::io::repeat(b'p').take(generated_size), 0);
    let staged = store.stage(&mut generated, generated_size).await?;
    assert_eq!(generated.1, 256 * 1024);
    let weak = fixture_gcs_staged_file(&staged).expect("staging handle");
    let metadata = weak
        .upgrade()
        .expect("staged file")
        .metadata()
        .expect("file metadata");
    assert_eq!(metadata.len(), generated_size);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        assert_eq!(files(), Vec::<path::PathBuf>::new());
        assert_eq!(metadata.nlink(), 0);
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
    assert_eq!(staged.head(), &[b'p'; 512]);
    drop(staged);
    assert!(weak.upgrade().is_none());
    assert_eq!(files(), Vec::<path::PathBuf>::new());

    let mut body = bytes.as_slice();
    let result = store.stage(&mut body, 4).await;
    assert!(matches!(result, Err(BlobError::TooLarge { limit: 4 })));
    assert_eq!(body.len(), bytes.len() - 5);
    assert_eq!(files(), Vec::<path::PathBuf>::new());

    let staged = store.stage(&mut bytes.as_slice(), cap).await?;
    let weak = fixture_gcs_staged_file(&staged).expect("staging handle");
    store.discard(staged).await;
    assert!(weak.upgrade().is_none());
    assert_eq!(files(), Vec::<path::PathBuf>::new());

    let staged = store.stage(&mut bytes.as_slice(), cap).await?;
    let blob = store.publish(staged).await?;
    assert_eq!(server.raw("first", &blob.key).expect("published").0, bytes);
    assert_eq!(files(), Vec::<path::PathBuf>::new());

    let staged = store.stage(&mut bytes.as_slice(), cap).await?;
    let weak = fixture_gcs_staged_file(&staged).expect("staging handle");
    let file = weak
        .upgrade()
        .expect("staged file")
        .try_clone()
        .expect("clone staging handle");
    let mut file = tokio::fs::File::from_std(file);
    file.seek(SeekFrom::Start(0))
        .await
        .expect("seek to staged bytes");
    file.write_all(&[0]).await.expect("alter staged bytes");
    file.flush().await.expect("flush staged bytes");
    drop(file);
    assert!(matches!(
        store.publish(staged).await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(weak.upgrade().is_none());
    assert_eq!(server.bucket().posts, 1);
    assert_eq!(files(), Vec::<path::PathBuf>::new());
    Ok(())
}

struct MetadataClock(Arc<Mutex<Instant>>);

impl Default for MetadataClock {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }
}

impl MetadataClock {
    async fn provider(&self, server: &Server) -> Result<GcpMetadataTokenProvider, BlobError> {
        let clock = Arc::clone(&self.0);
        Ok(GcpMetadataTokenProvider::for_emulator(&server.base)
            .await?
            .with_clock(move || *clock.lock().expect("clock lock")))
    }

    fn advance(&self, duration: Duration) {
        *self.0.lock().expect("clock lock") += duration;
    }
}

impl Server {
    fn pause_metadata(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (started, requested) = oneshot::channel();
        let (resume, paused) = oneshot::channel();
        self.bucket().metadata_pause = Some((started, paused));
        (requested, resume)
    }

    async fn open_with_clock(&self, clock: &MetadataClock) -> Result<GcsBlobStore, BlobError> {
        let provider = Arc::new(clock.provider(self).await?);
        self.open_with_provider(provider).await
    }

    async fn open_with_provider(
        &self,
        provider: Arc<GcpMetadataTokenProvider>,
    ) -> Result<GcsBlobStore, BlobError> {
        let config = GcsConfig::without_auth(self.base.clone(), BUCKET, "first".parse()?)
            .with_token_provider(provider);
        GcsBlobStore::open(config).await
    }
}

async fn metadata_requested(requested: oneshot::Receiver<()>) {
    tokio::time::timeout(Duration::from_secs(5), requested)
        .await
        .expect("metadata request reaches the emulator")
        .expect("metadata response pauses");
}

#[tokio::test]
async fn metadata_retains_both_rejected_bearers() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    let store = server.open_with_clock(&clock).await?;
    server.bucket().upload_401s = 2;
    let staged = store
        .stage(&mut b"credential history".as_slice(), 64)
        .await?;
    assert!(matches!(
        store.publish_new(staged).await,
        Err(BlobError::Unavailable(_))
    ));
    let requests = {
        let mut bucket = server.bucket();
        assert_eq!(bucket.attempted_uploads.len(), 2);
        assert_eq!(bucket.metadata_fetches, 2);
        bucket.pinned_metadata_generation = Some(1);
        bucket.requests
    };

    clock.advance(Duration::from_secs(1));
    let listed = store.list(None, 1).await;
    {
        let bucket = server.bucket();
        assert_eq!(bucket.metadata_fetches, 3);
        assert_eq!(bucket.requests, requests, "storage receives no request");
        assert!(matches!(listed, Err(BlobError::Unavailable(_))));
    }

    clock.advance(Duration::from_secs(3600));
    assert!(unavailable(&store.list(None, 1).await), "A stays rejected");
    assert_eq!(server.bucket().requests, requests);
    assert_eq!(server.bucket().metadata_fetches, 4);
    Ok(())
}

fn unavailable<T>(result: &Result<T, BlobError>) -> bool {
    matches!(result, Err(BlobError::Unavailable(_)))
}

#[tokio::test]
async fn metadata_records_a_late_rejection_after_rotation() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    server.bucket().token_lifetime = Some(4);
    let provider = clock.provider(&server).await?;
    let first = provider.token(None).await?;
    clock.advance(Duration::from_secs(5));
    let second = provider.token(None).await?;
    provider.invalidate(first.generation).await;
    server.bucket().pinned_metadata_generation = Some(1);
    let refused = provider.token(Some(second.generation)).await;
    assert!(unavailable(&refused), "the late rejection holds");
    Ok(())
}

#[test]
fn metadata_refresh_recovers_after_its_runtime_stops() -> Result<(), BlobError> {
    let runtime = || tokio::runtime::Runtime::new().expect("runtime");
    let (first, second) = (runtime(), runtime());
    let server = second.block_on(Server::start());
    let clock = MetadataClock::default();
    let provider = second.block_on(clock.provider(&server))?;
    let (requested, _resume) = server.pause_metadata();
    first.block_on(async {
        let waiting = provider.token(None);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        metadata_requested(requested).await;
    });
    drop(first);
    second.block_on(async {
        assert!(unavailable(&provider.token(None).await), "cooldown");
        assert_eq!(server.bucket().metadata_fetches, 1);
        clock.advance(Duration::from_secs(1));
        assert!(provider.token(None).await.is_ok(), "new refresh");
        Ok(())
    })
}

#[tokio::test]
async fn static_token_rejection_ends_its_use() {
    let server = Server::start().await;
    let store = server.open("first").await;
    server.bucket().metadata_generation = 9;
    assert!(unavailable(&store.list(None, 1).await));
    let requests = server.bucket().requests;
    assert!(unavailable(&store.list(None, 1).await));
    assert_eq!(server.bucket().requests, requests, "no new request");
}

#[cfg(unix)]
#[tokio::test]
async fn staging_store_owns_a_file_it_fails_to_unlink() -> Result<(), BlobError> {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    static FAILURES: AtomicUsize = AtomicUsize::new(4);
    let server = Server::start().await;
    let directory = tempfile::tempdir().expect("staging directory");
    let config = GcsConfig::without_auth(server.base.clone(), BUCKET, "first".parse()?)
        .with_staging_dir(directory.path())
        .with_token_provider(Arc::new(StaticToken::new(TOKEN)))
        .with_staging_unlink(|path| {
            let failing = FAILURES.try_update(SeqCst, SeqCst, |n| n.checked_sub(1));
            if failing.is_ok() {
                return Err(io::Error::other("fixture unlink failure"));
            }
            std::fs::remove_file(path)
        });
    let store = GcsBlobStore::open(config).await?;
    let mut body: &[u8] = b"attachment";
    for _ in 0..2 {
        assert!(unavailable(&store.stage(&mut body, 64).await));
        assert_eq!(staged_files(directory.path()).len(), 1, "owned");
    }
    assert_eq!(body, b"attachment", "staging reads no bytes");
    drop(store);
    assert_eq!(staged_files(directory.path()), Vec::<path::PathBuf>::new());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_refresh_survives_waiter_cancellation() -> Result<(), BlobError> {
    let server = Server::start().await;
    let provider = Arc::new(GcpMetadataTokenProvider::for_emulator(&server.base).await?);
    let (requested, resume) = server.pause_metadata();
    let first = tokio::spawn({
        let provider = Arc::clone(&provider);
        async move { provider.token(None).await }
    });
    metadata_requested(requested).await;
    first.abort();
    assert!(first.await.is_err_and(|error| error.is_cancelled()));

    let second = provider.token(None);
    tokio::pin!(second);
    assert!(futures::poll!(&mut second).is_pending());
    let _ = resume.send(());
    assert!(second.await.is_ok(), "the refresh supplies a credential");
    assert_eq!(server.bucket().metadata_fetches, 1);
    Ok(())
}

#[tokio::test]
async fn metadata_refresh_refuses_a_bearer_rejected_after_expiry() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    let provider = Arc::new(clock.provider(&server).await?);
    let store = Arc::new(server.open_with_provider(Arc::clone(&provider)).await?);
    let (started, paused) = oneshot::channel();
    let (resume_upload, released) = oneshot::channel();
    {
        let mut bucket = server.bucket();
        bucket.token_lifetime = Some(4);
        bucket.upload_401s = 2;
        bucket.upload_pause = Some((started, released));
    }
    let staged = store
        .stage(&mut b"late unauthorized".as_slice(), 64)
        .await?;
    let upload = tokio::spawn({
        let store = Arc::clone(&store);
        async move { store.publish_new(staged).await }
    });
    tokio::time::timeout(Duration::from_secs(5), paused)
        .await
        .expect("the upload reaches the emulator")
        .expect("the terminal response pauses");
    {
        let mut bucket = server.bucket();
        assert_eq!(bucket.metadata_fetches, 2);
        bucket.pinned_metadata_generation = Some(2);
        bucket.token_lifetime = Some(3600);
    }

    let (requested, resume_refresh) = server.pause_metadata();
    clock.advance(Duration::from_secs(2));
    assert_eq!(provider.token(None).await?.generation, 2);
    metadata_requested(requested).await;
    let refreshed = provider
        .fixture_refresh_completion()
        .await
        .expect("active refresh");
    clock.advance(Duration::from_millis(2100));
    resume_upload
        .send(())
        .expect("release unauthorized response");
    assert!(
        matches!(upload.await.expect("upload task completes"), Err(BlobError::Unavailable(message))
            if message == "blob storage returned HTTP 401"),
        "the upload receives the terminal rejection"
    );
    resume_refresh.send(()).expect("release metadata reply");
    refreshed.await;

    let requests = server.bucket().requests;
    assert!(
        matches!(store.list(None, 1).await, Err(BlobError::Unavailable(_))),
        "the refresh refuses the rejected bearer"
    );
    assert_eq!(server.bucket().requests, requests);
    assert_eq!(server.bucket().metadata_fetches, 3);
    Ok(())
}

#[tokio::test]
async fn metadata_cooldown_joins_an_active_refresh() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    server.bucket().token_lifetime = Some(4);
    let provider = clock.provider(&server).await?;
    let current = provider.token(None).await?;
    let (requested, resume) = server.pause_metadata();
    clock.advance(Duration::from_secs(2));
    assert_eq!(provider.token(None).await?.generation, current.generation);
    metadata_requested(requested).await;
    provider.invalidate(current.generation).await;

    let joined = provider.token(None);
    tokio::pin!(joined);
    assert!(
        futures::poll!(&mut joined).is_pending(),
        "the caller waits for the active refresh"
    );
    resume.send(()).expect("release metadata reply");
    assert_eq!(joined.await?.generation, current.generation + 1);
    assert_eq!(server.bucket().metadata_fetches, 2);
    Ok(())
}

#[tokio::test]
async fn metadata_keeps_the_last_rejected_bearer_until_a_new_one() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    server.bucket().token_lifetime = Some(4);
    let provider = clock.provider(&server).await?;
    let rejected = provider.token(None).await?;
    server.bucket().pinned_metadata_generation = Some(1);
    assert!(matches!(
        provider.token(Some(rejected.generation)).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(server.bucket().metadata_fetches, 2);

    for (step, fetches) in [(Duration::from_secs(5), 3), (Duration::from_secs(3600), 4)] {
        clock.advance(step);
        assert!(
            matches!(provider.token(None).await, Err(BlobError::Unavailable(_))),
            "the refresh refuses the last rejected bearer"
        );
        assert_eq!(server.bucket().metadata_fetches, fetches);
    }

    server.bucket().pinned_metadata_generation = None;
    clock.advance(Duration::from_secs(2));
    let accepted = provider.token(None).await?;
    assert!(accepted.token != rejected.token, "a different bearer");
    assert_eq!(accepted.generation, rejected.generation + 1);
    Ok(())
}

#[tokio::test]
async fn metadata_waiter_joins_a_replacement_refresh() -> Result<(), BlobError> {
    let server = Server::start().await;
    let provider = MetadataClock::default().provider(&server).await?;
    let (requested, resume) = server.pause_metadata();
    let waiter = provider.token(None);
    tokio::pin!(waiter);
    assert!(futures::poll!(&mut waiter).is_pending());
    metadata_requested(requested).await;
    let installed = provider
        .fixture_refresh_completion()
        .await
        .expect("active refresh");
    resume.send(()).expect("release metadata reply");
    installed.await;

    let first = provider.token(None).await?;
    assert_eq!(first.generation, 1);
    let (requested, resume) = server.pause_metadata();
    let rejecting = provider.token(Some(first.generation));
    tokio::pin!(rejecting);
    assert!(futures::poll!(&mut rejecting).is_pending());
    metadata_requested(requested).await;
    assert!(
        futures::poll!(&mut waiter).is_pending(),
        "the woken waiter joins the replacement refresh"
    );
    resume.send(()).expect("release metadata reply");
    assert_eq!(waiter.await?.generation, 2);
    assert_eq!(rejecting.await?.generation, 2);
    assert_eq!(server.bucket().metadata_fetches, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_proactive_refresh_serves_the_cached_bearer() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    server.bucket().token_lifetime = Some(4);
    let provider = clock.provider(&server).await?;
    let current = provider.token(None).await?;
    clock.advance(Duration::from_millis(2100));

    let (requested, resume) = server.pause_metadata();
    let first = tokio::time::timeout(Duration::from_secs(1), provider.token(None))
        .await
        .expect("the current credential returns while the reply is paused")?;
    assert!(first == current, "the current credential is shared");
    metadata_requested(requested).await;
    let results = futures::future::join_all((0..16).map(|_| provider.token(None))).await;
    assert!(
        results
            .into_iter()
            .all(|result| result.is_ok_and(|token| token == current)),
        "the current credential is shared"
    );
    assert_eq!(server.bucket().metadata_fetches, 2);
    resume.send(()).expect("release metadata reply");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_delayed_reply_shares_the_refresh_window() -> Result<(), BlobError> {
    delayed_reply_shares_the_refresh_window(1200).await?;
    delayed_reply_shares_the_refresh_window(650).await
}

async fn delayed_reply_shares_the_refresh_window(delay: u64) -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    server.bucket().token_lifetime = Some(1);
    let provider = clock.provider(&server).await?;
    let (requested, resume) = server.pause_metadata();
    let calls = futures::future::join_all((0..12).map(|_| provider.token(None)));
    let (results, ()) = tokio::join!(calls, async {
        metadata_requested(requested).await;
        clock.advance(Duration::from_millis(delay));
        resume.send(()).expect("release metadata reply");
    });
    assert!(
        results
            .into_iter()
            .all(|result| { result.is_ok_and(|credential| credential.generation == 1) }),
        "waiters share one credential generation"
    );
    assert_eq!(server.bucket().metadata_fetches, 1);

    let (requested, resume) = server.pause_metadata();
    clock.advance(Duration::from_millis(499));
    assert_eq!(provider.token(None).await?.generation, 1);
    assert!(
        provider.fixture_refresh_completion().await.is_none(),
        "the credential stays fresh just before the deadline"
    );

    clock.advance(Duration::from_millis(1));
    assert_eq!(provider.token(None).await?.generation, 1);
    metadata_requested(requested).await;
    let refreshed = provider
        .fixture_refresh_completion()
        .await
        .expect("active refresh");
    resume.send(()).expect("release metadata reply");
    refreshed.await;
    assert_eq!(provider.token(None).await?.generation, 2);
    assert_eq!(server.bucket().metadata_fetches, 2);
    Ok(())
}

#[tokio::test]
async fn metadata_reply_accepts_extensions_and_checks_known_fields() -> Result<(), BlobError> {
    let server = Server::start().await;
    for reply in [
        format!(
            r#"{{"access_token":"{TOKEN}","access_token":"{TOKEN}","expires_in":3600,"token_type":"Bearer"}}"#
        ),
        format!(
            r#"{{"access_token":"{TOKEN}","expires_in":3600,"expires_in":7200,"token_type":"Bearer"}}"#
        ),
        format!(
            r#"{{"access_token":"{TOKEN}","expires_in":3600,"token_type":"Bearer","token_type":"Bearer"}}"#
        ),
        r#"{"access_token":7,"expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
        format!(r#"{{"access_token":"{TOKEN}","expires_in":"3600","token_type":"Bearer"}}"#),
        format!(r#"{{"access_token":"{TOKEN}","expires_in":3600,"token_type":7}}"#),
    ] {
        server.bucket().metadata_raw_reply = Some(reply);
        let provider = GcpMetadataTokenProvider::for_emulator(&server.base).await?;
        assert!(matches!(
            provider.token(None).await,
            Err(BlobError::Unavailable(_))
        ));
    }

    server.bucket().metadata_raw_reply = None;
    server.bucket().metadata_reply = Some(json!({
        "access_token": TOKEN,
        "expires_in": 3600,
        "token_type": "Bearer",
        "extension": { "enabled": true },
    }));
    let provider = GcpMetadataTokenProvider::for_emulator(&server.base).await?;
    assert!(
        provider.token(None).await.is_ok(),
        "the reply includes an extension"
    );
    Ok(())
}

#[tokio::test]
async fn upload_sends_the_staged_crc32c() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    created(&store, b"123456789").await?;
    assert!(
        server
            .bucket()
            .upload_hash
            .as_ref()
            .is_some_and(|value| value == "crc32c=4waSgw=="),
        "the upload carries the staged checksum"
    );
    Ok(())
}

#[tokio::test]
async fn upload_requires_a_full_stream_for_a_create_receipt() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let bytes = vec![b'x'; 16 * 1024 * 1024];
    let size = bytes.len() as u64;
    server.bucket().early_upload_reply = Some((board_blob::fixture_crc32c(&bytes), size));
    let staged = store.stage(&mut bytes.as_slice(), size).await?;
    let published = tokio::time::timeout(Duration::from_secs(5), store.publish_new(staged))
        .await
        .expect("the publish inspects the response while the body is open");
    let observed = server.bucket().early_upload_bytes;
    assert!(
        (1..bytes.len()).contains(&observed),
        "the fixture reads a partial body"
    );
    assert!(
        matches!(published, Err(BlobError::Unavailable(message))
            if message == "the upload stream did not yield the staged size"),
        "a partial stream has no create receipt"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn metadata_refreshes_at_expiry_with_one_fetch() -> Result<(), BlobError> {
    let server = Server::start().await;
    let (key, _) = created(&server.open("first").await, b"token expiry").await?;
    server.bucket().token_lifetime = Some(1);
    let clock = MetadataClock::default();
    let store = server.open_with_clock(&clock).await?;
    assert_eq!(server.bucket().metadata_fetches, 1);
    server.bucket().token_lifetime = Some(3600);
    clock.advance(Duration::from_secs(1));
    let (stat, list) = tokio::join!(store.stat(&key), store.list(None, 3));
    assert!(stat.is_ok());
    assert_eq!(list?, vec![key]);
    assert_eq!(server.bucket().metadata_fetches, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_metadata_refresh_is_shared() -> Result<(), BlobError> {
    let server = Server::start().await;
    let (started, requested) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    {
        let mut bucket = server.bucket();
        bucket.metadata_fails = true;
        bucket.metadata_pause = Some((started, paused));
    }
    let provider = GcpMetadataTokenProvider::for_emulator(&server.base).await?;
    let calls = futures::future::join_all((0..50).map(|_| provider.token(None)));
    let (results, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(calls, async {
            requested
                .await
                .expect("first metadata request reaches emulator");
            resume.send(()).expect("release failing response");
        })
    })
    .await
    .expect("all callers finish within one request deadline");
    assert!(
        results
            .iter()
            .all(|result| matches!(result, Err(BlobError::Unavailable(_))))
    );
    assert_eq!(server.bucket().metadata_fetches, 1);
    Ok(())
}

#[tokio::test]
async fn failed_proactive_refresh_keeps_unexpired_token() -> Result<(), BlobError> {
    let server = Server::start().await;
    server.bucket().token_lifetime = Some(10);
    let clock = MetadataClock::default();
    let provider = clock.provider(&server).await?;
    let token = provider.token(None).await?;
    server.bucket().metadata_fails = true;

    let (requested, resume) = server.pause_metadata();
    clock.advance(Duration::from_secs(5));
    let (first, second) = tokio::join!(provider.token(None), provider.token(None));
    assert!(
        first? == token,
        "the first request uses the cached credential"
    );
    assert!(
        second? == token,
        "the second request uses the cached credential"
    );
    metadata_requested(requested).await;
    let refreshed = provider
        .fixture_refresh_completion()
        .await
        .expect("active refresh");
    resume.send(()).expect("release metadata reply");
    refreshed.await;
    assert!(
        provider
            .token(None)
            .await
            .is_ok_and(|cached| cached == token),
        "the cached credential survives the refresh failure"
    );
    assert_eq!(server.bucket().metadata_fetches, 2);

    assert!(matches!(
        provider.token(Some(token.generation)).await,
        Err(BlobError::Unavailable(_))
    ));
    assert!(matches!(
        provider.token(None).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(server.bucket().metadata_fetches, 2);
    Ok(())
}

#[tokio::test]
async fn upload_retry_uses_token_from_bucket_check() -> Result<(), BlobError> {
    let server = Server::start().await;
    let directory = tempfile::tempdir().expect("staging directory");
    let store = open_configured(&server, directory.path(), true).await?;
    {
        let mut bucket = server.bucket();
        bucket.upload_401s = 1;
        bucket.policy_401_generation = Some(2);
    }
    let bytes = b"upload with current token".repeat(4096);
    let staged = store
        .stage(&mut bytes.as_slice(), bytes.len() as u64)
        .await?;
    let blob = store.publish(staged).await?;
    assert_eq!(server.raw("first", &blob.key).expect("published").0, bytes);
    let bucket = server.bucket();
    assert_eq!(bucket.metadata_fetches, 3);
    assert_eq!(bucket.policy_401_generation, None);
    assert_eq!(bucket.attempted_uploads.len(), 2);
    assert_eq!(bucket.attempted_uploads[1].1.as_ref(), bytes);
    Ok(())
}

#[tokio::test]
async fn upload_replays_from_start_after_one_unauthorized() -> Result<(), BlobError> {
    let server = Server::start().await;
    let directory = tempfile::tempdir().expect("staging directory");
    let store = open_configured(&server, directory.path(), true).await?;
    let bytes = b"retry sees the entire staged file".repeat(4096);
    let cap = bytes.len() as u64;
    server.bucket().upload_401s = 1;
    let staged = store.stage(&mut bytes.as_slice(), cap).await?;
    let blob = store.publish(staged).await?;
    assert_eq!(server.raw("first", &blob.key).expect("published").0, bytes);
    assert_eq!(staged_files(directory.path()), Vec::<path::PathBuf>::new());
    {
        let bucket = server.bucket();
        assert_eq!(bucket.metadata_fetches, 2);
        assert_eq!(bucket.attempted_uploads.len(), 2);
        for (index, (rejected, body)) in bucket.attempted_uploads.iter().enumerate() {
            assert_eq!(*rejected, index == 0);
            assert_eq!(body.as_ref(), bytes);
        }
    }

    server.bucket().upload_401s = 2;
    let staged = store.stage(&mut bytes.as_slice(), cap).await?;
    let error = store
        .publish(staged)
        .await
        .expect_err("second 401 ends the request");
    let diagnostic = format!("{store:?} {error:?} {error}");
    assert!(
        !diagnostic.contains(TOKEN) && !diagnostic.contains(AUTH_ERROR_BODY),
        "diagnostic omits the bearer value and response body"
    );
    assert_eq!(
        error,
        BlobError::Unavailable("blob storage returned HTTP 401".to_owned())
    );
    assert_eq!(server.bucket().metadata_fetches, 3);
    assert_eq!(server.bucket().attempted_uploads.len(), 4);
    assert_eq!(staged_files(directory.path()), Vec::<path::PathBuf>::new());
    Ok(())
}

#[tokio::test]
async fn ordinary_refresh_refuses_a_rejected_token() -> Result<(), BlobError> {
    let server = Server::start().await;
    server.bucket().pinned_metadata_generation = Some(1);
    let clock = MetadataClock::default();
    let store = server.open_with_clock(&clock).await?;
    server.bucket().upload_401s = 1;
    let staged = store.stage(&mut b"rejected token".as_slice(), 64).await?;
    assert!(matches!(
        store.publish(staged).await,
        Err(BlobError::Unavailable(_))
    ));
    let requests = {
        let bucket = server.bucket();
        assert_eq!(bucket.metadata_fetches, 2);
        assert_eq!(bucket.attempted_uploads.len(), 1);
        bucket.requests
    };

    clock.advance(Duration::from_secs(1));
    let listed = store.list(None, 1).await;
    assert_eq!(server.bucket().requests, requests);
    assert!(matches!(listed, Err(BlobError::Unavailable(_))));
    assert_eq!(server.bucket().metadata_fetches, 3);

    server.bucket().pinned_metadata_generation = Some(2);
    clock.advance(Duration::from_secs(1));
    assert_eq!(store.list(None, 1).await?, Vec::<BlobKey>::new());
    let bucket = server.bucket();
    assert_eq!(bucket.requests, requests + 1);
    assert_eq!(bucket.metadata_fetches, 4);
    Ok(())
}

#[tokio::test]
async fn retry_unauthorized_invalidates_the_replacement() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    let store = server.open_with_clock(&clock).await?;
    server.bucket().upload_401s = 2;
    let staged = store
        .stage(&mut b"rejected replacement".as_slice(), 64)
        .await?;
    let error = store
        .publish(staged)
        .await
        .expect_err("both attempts return 401");
    assert_eq!(
        error,
        BlobError::Unavailable("blob storage returned HTTP 401".to_owned())
    );
    let requests = {
        let bucket = server.bucket();
        assert_eq!(bucket.attempted_uploads.len(), 2);
        assert_eq!(bucket.metadata_fetches, 2);
        bucket.requests
    };

    let listed = store.list(None, 1).await;
    assert_eq!(server.bucket().requests, requests);
    assert_eq!(server.bucket().metadata_fetches, 2);
    assert!(matches!(listed, Err(BlobError::Unavailable(_))));

    server.bucket().pinned_metadata_generation = Some(2);
    clock.advance(Duration::from_secs(1));
    let listed = store.list(None, 1).await;
    assert_eq!(server.bucket().requests, requests);
    assert_eq!(server.bucket().metadata_fetches, 3);
    assert!(matches!(listed, Err(BlobError::Unavailable(_))));
    Ok(())
}

#[tokio::test]
async fn duplicate_unauthorized_keeps_the_original_cooldown() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    let provider = clock.provider(&server).await?;
    let first = provider.token(None).await?;
    let replacement = provider.token(Some(first.generation)).await?;
    assert_eq!(first.generation, 1);
    assert_eq!(replacement.generation, 2);
    provider.invalidate(replacement.generation).await;
    assert!(matches!(
        provider.token(None).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(server.bucket().metadata_fetches, 2);

    clock.advance(Duration::from_secs(1));
    provider.invalidate(replacement.generation).await;
    let current = provider.token(None).await?;
    assert!(
        current.token.ne(&replacement.token),
        "replacement bearer differs"
    );
    assert_eq!(current.generation, 3);
    assert_eq!(server.bucket().metadata_fetches, 3);
    Ok(())
}

#[tokio::test]
async fn superseded_retry_leaves_the_refresh_deadline_in_place() -> Result<(), BlobError> {
    let server = Server::start().await;
    let clock = MetadataClock::default();
    let store = Arc::new(server.open_with_clock(&clock).await?);
    let (started, paused) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    {
        let mut bucket = server.bucket();
        bucket.upload_401s = 2;
        bucket.upload_pause = Some((started, released));
    }
    let staged = store.stage(&mut b"paused retry".as_slice(), 64).await?;
    let retry = tokio::spawn({
        let store = Arc::clone(&store);
        async move { store.publish(staged).await }
    });
    tokio::time::timeout(Duration::from_secs(5), paused)
        .await
        .expect("retry reaches the emulator")
        .expect("terminal response pauses");
    assert_eq!(server.bucket().metadata_fetches, 2);

    server.bucket().upload_401s = 1;
    let (key, _) = created(&store, b"replacement credential").await?;
    assert_eq!(server.bucket().metadata_fetches, 3);

    {
        let mut bucket = server.bucket();
        bucket.upload_401s = 1;
        bucket.metadata_fails = true;
    }
    let staged = store
        .stage(&mut b"unavailable refresh".as_slice(), 64)
        .await?;
    assert!(matches!(
        store.publish(staged).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(server.bucket().metadata_fetches, 4);

    server.bucket().metadata_fails = false;
    clock.advance(Duration::from_millis(500));
    resume
        .send(())
        .expect("release superseded credential response");
    let error = retry
        .await
        .expect("upload task completes")
        .expect_err("retry returns 401");
    assert_eq!(
        error,
        BlobError::Unavailable("blob storage returned HTTP 401".to_owned())
    );
    assert!(matches!(
        store.list(None, 10).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(server.bucket().metadata_fetches, 4);
    clock.advance(Duration::from_millis(500));

    assert_eq!(store.list(None, 10).await?, vec![key]);
    assert_eq!(server.bucket().metadata_fetches, 5);
    Ok(())
}

#[tokio::test]
async fn same_value_refresh_preserves_pending_rejection() -> Result<(), BlobError> {
    let server = Server::start().await;
    {
        let mut bucket = server.bucket();
        bucket.token_lifetime = Some(4);
        bucket.pinned_metadata_generation = Some(1);
    }
    let clock = MetadataClock::default();
    let store = Arc::new(server.open_with_clock(&clock).await?);
    let (started, paused) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    {
        let mut bucket = server.bucket();
        bucket.upload_401s = 1;
        bucket.upload_pause = Some((started, released));
    }
    let staged = store
        .stage(&mut b"upload during refresh".as_slice(), 64)
        .await?;
    let upload = tokio::spawn({
        let store = Arc::clone(&store);
        async move { store.publish(staged).await }
    });
    tokio::time::timeout(Duration::from_secs(5), paused)
        .await
        .expect("upload reaches the emulator")
        .expect("unauthorized response pauses");
    assert_eq!(server.bucket().metadata_fetches, 1);

    server.bucket().token_lifetime = Some(3600);
    let (requested, resume_refresh) = server.pause_metadata();
    clock.advance(Duration::from_secs(2));
    assert_eq!(store.list(None, 10).await?, Vec::<BlobKey>::new());
    metadata_requested(requested).await;
    resume_refresh.send(()).expect("release metadata reply");
    clock.advance(Duration::from_secs(2));
    assert_eq!(store.list(None, 10).await?, Vec::<BlobKey>::new());
    assert_eq!(server.bucket().metadata_fetches, 2);

    server.bucket().pinned_metadata_generation = Some(2);
    resume
        .send(())
        .expect("release first unauthorized response");
    let published = upload.await.expect("upload task completes");
    let listed = store.list(None, 10).await?;
    let (fetches, generation) = {
        let bucket = server.bucket();
        (bucket.metadata_fetches, bucket.metadata_generation)
    };
    assert_eq!((published.is_ok(), fetches, generation), (true, 3, 2));
    assert_eq!(listed, vec![published?.key]);
    Ok(())
}

#[tokio::test]
async fn metadata_response_has_a_size_limit() {
    let server = Server::start().await;
    server.bucket().metadata_reply = Some(json!({
        "access_token": TOKEN.repeat(2048),
        "expires_in": 3600,
        "token_type": "Bearer",
    }));
    let directory = tempfile::tempdir().expect("staging directory");
    let error = open_configured(&server, directory.path(), true)
        .await
        .expect_err("oversized token response");
    for marker in [TOKEN, "127.0.0.1", "access_token"] {
        assert!(!format!("{error:?} {error}").contains(marker));
    }
    assert_eq!(server.bucket().requests, 0);
}

#[tokio::test]
async fn updated_controls_collector_metadata() -> Result<(), BlobError> {
    let server = Server::start().await;
    let store = server.open("first").await;
    let (key, generation) = created(&store, b"collector metadata").await?;
    let expected = UNIX_EPOCH + Duration::new(1_767_312_000, 123_456_789);
    let (stat, observed) = store.stat_generation(&key).await?;
    assert_eq!(stat.modified, Some(expected));
    assert_eq!(observed, generation);
    assert_eq!(store.stat(&key).await?, stat);
    assert_eq!(store.list(None, 10).await?, vec![key.clone()]);
    for updated in [
        json!(OMIT),
        Value::Null,
        json!("2026-02-30T00:00:00Z"),
        json!("2026-01-02T00:00:00"),
    ] {
        server.bucket().updated = Some(updated);
        assert!(matches!(
            store.stat(&key).await,
            Err(BlobError::Unavailable(_))
        ));
        assert!(matches!(
            store.list(None, 10).await,
            Err(BlobError::Unavailable(_))
        ));
    }
    Ok(())
}
