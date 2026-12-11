//! The hosted backend against a disposable local server. The server follows
//! the Google Cloud Storage JSON API rules that the backend uses: media
//! upload, metadata and media reads, `ifGenerationMatch` on upload and delete,
//! and paged listing by prefix. It makes no outside call and holds no secret.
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
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use board_blob::{BlobError, BlobKey, BlobStore, GcsBlobStore, Generation, conformance};
use serde_json::json;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

const BUCKET: &str = "fixture-bucket";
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

    async fn open(&self, workspace: &str) -> GcsBlobStore {
        let workspace: board_blob::WorkspaceId = workspace.parse().expect("workspace");
        GcsBlobStore::open(self.base.clone(), BUCKET, workspace, Some(TOKEN.to_owned()))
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

fn refused(bucket: &str, headers: &HeaderMap) -> Option<StatusCode> {
    let expected = format!("Bearer {TOKEN}");
    if headers
        .get(header::AUTHORIZATION)
        .map(axum::http::HeaderValue::as_bytes)
        != Some(expected.as_bytes())
    {
        return Some(StatusCode::UNAUTHORIZED);
    }
    (bucket != BUCKET).then_some(StatusCode::NOT_FOUND)
}

fn precondition(query: &HashMap<String, String>) -> Option<u64> {
    let value = query.get("ifGenerationMatch")?;
    Some(value.parse().expect("numeric generation precondition"))
}

fn meta(name: &str, bytes: &[u8], generation: u64) -> Response {
    let (generation, size) = (generation.to_string(), bytes.len().to_string());
    Json(json!({ "name": name, "generation": generation, "size": size })).into_response()
}

async fn upload(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    Query(query): Params,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(status) = refused(&bucket, &headers) {
        return status.into_response();
    }
    assert_eq!(query.get("uploadType").map(String::as_str), Some("media"));
    let name = query.get("name").expect("object name").clone();
    let mut bucket = state.lock().expect("bucket lock");
    let current = bucket
        .objects
        .get(&name)
        .map_or(0, |(_, generation)| *generation);
    if precondition(&query).is_some_and(|expected| expected != current) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    bucket.uploads += 1;
    let generation = 1_700_000_000_000_000 + bucket.uploads;
    let fault = bucket.fault.take();
    let bytes = if let Some(Fault::CorruptThenTimeout(corrupt)) = fault {
        corrupt.to_vec()
    } else {
        body.to_vec()
    };
    let response = meta(&name, &bytes, generation);
    bucket.objects.insert(name, (bytes, generation));
    if fault.is_some() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    response
}

async fn read(
    State(state): State<Shared>,
    Path((bucket, object)): Path<(String, String)>,
    Query(query): Params,
    headers: HeaderMap,
) -> Response {
    if let Some(status) = refused(&bucket, &headers) {
        return status.into_response();
    }
    let bucket = state.lock().expect("bucket lock");
    let Some((bytes, generation)) = bucket.objects.get(&object) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if query.get("alt").map(String::as_str) == Some("media") {
        let generation = [("x-goog-generation", generation.to_string())];
        (generation, bytes.clone()).into_response()
    } else {
        meta(&object, bytes, *generation)
    }
}

async fn remove(
    State(state): State<Shared>,
    Path((bucket, object)): Path<(String, String)>,
    Query(query): Params,
    headers: HeaderMap,
) -> StatusCode {
    if let Some(status) = refused(&bucket, &headers) {
        return status;
    }
    let pause = state.lock().expect("bucket lock").delete_pause.take();
    if let Some((observed, resume)) = pause {
        observed.send(()).expect("signal the paused delete");
        resume.await.expect("resume the paused delete");
    }
    let mut bucket = state.lock().expect("bucket lock");
    let Some((_, current)) = bucket.objects.get(&object) else {
        return StatusCode::NOT_FOUND;
    };
    if precondition(&query).is_some_and(|expected| expected != *current) {
        return StatusCode::PRECONDITION_FAILED;
    }
    bucket.objects.remove(&object);
    StatusCode::NO_CONTENT
}

async fn list(
    State(state): State<Shared>,
    Path(bucket): Path<String>,
    Query(query): Params,
    headers: HeaderMap,
) -> Response {
    if let Some(status) = refused(&bucket, &headers) {
        return status.into_response();
    }
    let text = |name: &str| query.get(name).cloned().unwrap_or_default();
    let (prefix, start, token) = (text("prefix"), text("startOffset"), text("pageToken"));
    let max: usize = query
        .get("maxResults")
        .map_or(1000, |value| value.parse().expect("numeric page size"));
    let bucket = state.lock().expect("bucket lock");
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
