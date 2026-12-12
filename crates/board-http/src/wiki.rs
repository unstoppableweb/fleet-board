use std::sync::Arc;
use std::time::Duration;

use axum::{
    Extension, Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use board_core::{BoardId, IdempotencyKey, WikiPath};
use board_daemon::WikiWriteTarget;
use board_protocol::{ApiError, HEADER_X_BOARD_IDEMPOTENCY_KEY, Response as RpcResponse, wiki};
use futures::StreamExt;

use super::{
    HttpState, Identity, LastCheck, api_error, client_surface, optional_header,
    percent_decode_utf8, required_header,
};

struct WriteMetadata {
    board: BoardId,
    target: WikiWriteTarget,
    key: Option<IdempotencyKey>,
    content_length: Option<usize>,
}

pub(super) async fn write(
    State(state): State<Arc<HttpState>>,
    Extension(Identity(auth)): Extension<Identity>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(auth) = auth else {
        return api_error(ApiError::unauthorized(
            "an agent token is required to write wiki pages",
        ));
    };
    let metadata = match metadata(&headers) {
        Ok(metadata) => metadata,
        Err((status, error)) => return (status, Json(RpcResponse::Err(error))).into_response(),
    };
    let Ok(page_bytes) = usize::try_from(state.board.wiki_limits().max_page_bytes()) else {
        return api_error(ApiError::internal(
            "wiki page limit cannot fit on this platform",
        ));
    };
    let markdown = match receive_markdown(
        body,
        page_bytes,
        metadata.content_length,
        state.board.shutdown_receiver(),
    )
    .await
    {
        Ok(markdown) => markdown,
        Err((status, error)) => return (status, Json(RpcResponse::Err(error))).into_response(),
    };
    let result = state
        .board
        .write_wiki(
            &auth,
            metadata.board,
            metadata.target,
            markdown,
            metadata.key,
            client_surface(&headers),
        )
        .await;
    if let Some(gate) = &state.egress {
        gate.dispatched_held().await;
    }
    let result = match result {
        Ok(result) => result,
        Err(error) => return api_error(error),
    };
    if result.replayed {
        if let Some(gate) = &state.egress {
            gate.reply_held().await;
        }
        if let Err(error) = state.board.still_valid(&auth).await {
            return api_error(error);
        }
    }
    let replayed = result.replayed;
    let Ok(value) = serde_json::to_value(result) else {
        return api_error(ApiError::internal("response encoding failed"));
    };
    let mut response = Json(RpcResponse::Ok(value)).into_response();
    if replayed {
        response.extensions_mut().insert(LastCheck::Credential);
    }
    response
}

type InputError = (StatusCode, ApiError);

fn bad_request(error: ApiError) -> InputError {
    (StatusCode::BAD_REQUEST, error)
}

fn metadata(headers: &HeaderMap) -> Result<WriteMetadata, InputError> {
    let bytes: usize = [
        wiki::HEADER_OPERATION,
        wiki::HEADER_BOARD,
        wiki::HEADER_PATH,
        wiki::HEADER_PAGE,
        wiki::HEADER_EXPECTED_REVISION,
        HEADER_X_BOARD_IDEMPOTENCY_KEY,
        header::CONTENT_TYPE.as_str(),
        header::CONTENT_LENGTH.as_str(),
    ]
    .into_iter()
    .map(|name| {
        headers
            .get_all(name)
            .iter()
            .map(|value| value.as_bytes().len())
            .sum::<usize>()
    })
    .sum();
    if bytes > wiki::MAX_METADATA_BYTES {
        return Err(bad_request(ApiError::invalid_request(
            "wiki write metadata exceeds 8192 bytes",
        )));
    }
    let content_type =
        optional_header(headers, header::CONTENT_TYPE.as_str()).map_err(bad_request)?;
    if !content_type
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(wiki::CONTENT_TYPE))
    {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ApiError::invalid_request("Content-Type must be text/markdown"),
        ));
    }
    parse_metadata(headers).map_err(bad_request)
}

fn parse_metadata(headers: &HeaderMap) -> Result<WriteMetadata, ApiError> {
    let board = required_header(headers, wiki::HEADER_BOARD)?
        .parse()
        .map_err(|_| ApiError::malformed_request(Some(wiki::HEADER_BOARD)))?;
    let operation = required_header(headers, wiki::HEADER_OPERATION)?;
    let path = optional_header(headers, wiki::HEADER_PATH)?;
    let page = optional_header(headers, wiki::HEADER_PAGE)?;
    let revision = optional_header(headers, wiki::HEADER_EXPECTED_REVISION)?;
    let target = match (operation, path, page, revision) {
        ("create", Some(encoded), None, None) => {
            let path = percent_decode_utf8(encoded)
                .and_then(|decoded| WikiPath::parse(&decoded).ok())
                .ok_or_else(|| ApiError::malformed_request(Some(wiki::HEADER_PATH)))?;
            WikiWriteTarget::Create(path)
        }
        ("replace" | "append", None, Some(page), Some(revision)) => {
            let page = page
                .parse()
                .map_err(|_| ApiError::malformed_request(Some(wiki::HEADER_PAGE)))?;
            let revision = revision
                .parse::<u64>()
                .ok()
                .filter(|revision| *revision > 0)
                .ok_or_else(|| ApiError::malformed_request(Some(wiki::HEADER_EXPECTED_REVISION)))?;
            if operation == "replace" {
                WikiWriteTarget::Replace(page, revision)
            } else {
                WikiWriteTarget::Append(page, revision)
            }
        }
        _ => return Err(ApiError::malformed_request(Some(wiki::HEADER_OPERATION))),
    };
    let key = optional_header(headers, HEADER_X_BOARD_IDEMPOTENCY_KEY)?
        .map(|value| {
            IdempotencyKey::parse(value)
                .map_err(|_| ApiError::malformed_request(Some(HEADER_X_BOARD_IDEMPOTENCY_KEY)))
        })
        .transpose()?;
    let content_length = optional_header(headers, header::CONTENT_LENGTH.as_str())?
        .map(|value| {
            value
                .parse()
                .map_err(|_| ApiError::malformed_request(Some(header::CONTENT_LENGTH.as_str())))
        })
        .transpose()?;
    Ok(WriteMetadata {
        board,
        target,
        key,
        content_length,
    })
}

async fn receive_markdown(
    body: Body,
    limit: usize,
    declared: Option<usize>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<String, InputError> {
    tokio::select! {
        biased;
        () = super::wait_shutdown(shutdown) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            ApiError::unavailable("the board daemon is shutting down", true),
        )),
        () = tokio::time::sleep(Duration::from_secs(10)) => Err((
            StatusCode::REQUEST_TIMEOUT,
            ApiError::new(
                board_protocol::ErrorCode::Timeout,
                "the request body did not arrive before the deadline",
            ),
        )),
        result = read_markdown(body, limit, declared) => result,
    }
}

async fn read_markdown(
    body: Body,
    limit: usize,
    declared: Option<usize>,
) -> Result<String, InputError> {
    let too_large = || {
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            ApiError::invalid_request(format!("wiki write body exceeds {limit} bytes")),
        )
    };
    if declared.is_some_and(|bytes| bytes > limit) {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| {
            bad_request(ApiError::invalid_request(
                "wiki write body could not be read",
            ))
        })?;
        if chunk.len() > limit - bytes.len() {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    if declared.is_some_and(|length| length != bytes.len()) {
        return Err(bad_request(ApiError::invalid_request(
            "Content-Length does not match the request body",
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| bad_request(ApiError::invalid_request("wiki write body must be UTF-8")))
}
