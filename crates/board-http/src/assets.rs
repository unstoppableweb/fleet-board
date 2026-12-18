//! Embedded UI asset responses.

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::Response,
};
use board_ui::Asset;

const CSP: &str =
    "default-src 'self'; connect-src 'self'; img-src 'self' blob:; frame-ancestors 'none'";
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";
const NO_CACHE: &str = "no-cache";
const NO_STORE: &str = "no-store";
const NOT_FOUND_BODY: &[u8] = b"Not Found\n";
const METHOD_NOT_ALLOWED_BODY: &[u8] = b"Method Not Allowed\n";

pub(crate) fn attachment_viewer(method: &Method) -> Response {
    const SHELL: &str = include_str!("attachment-viewer.html");
    const POLICY: &str = concat!(
        "default-src 'none'; sandbox allow-scripts; frame-ancestors 'self'; ",
        "script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; ",
        "connect-src 'none'; form-action 'none'; ",
        "frame-src 'none'; base-uri 'none'; worker-src 'none'; object-src 'none'"
    );
    const PERMISSIONS: &str = concat!(
        "camera=(), microphone=(), geolocation=(), clipboard-read=(), clipboard-write=(), ",
        "payment=(), usb=(), serial=(), hid=(), bluetooth=(), display-capture=(), ",
        "fullscreen=(), autoplay=(), accelerometer=(), gyroscope=(), magnetometer=(), ",
        "midi=(), picture-in-picture=(), publickey-credentials-get=(), screen-wake-lock=(), ",
        "web-share=(), xr-spatial-tracking=()"
    );
    let probe = cfg!(debug_assertions) && option_env!("BOARD_REPORT_PROBE") == Some("1");
    let (status, bytes) = if method == Method::GET || method == Method::HEAD {
        let shell = if probe {
            const EMPTY: &str = r#"guest.setAttribute("sandbox", "");"#;
            const ACTIVE: &str = r#"guest.setAttribute("sandbox", "allow-scripts");"#;
            assert_eq!(SHELL.matches(r#"guest.setAttribute("sandbox","#).count(), 1);
            assert!(SHELL.contains(EMPTY));
            Bytes::from(SHELL.replace(EMPTY, ACTIVE))
        } else {
            Bytes::from_static(SHELL.as_bytes())
        };
        (StatusCode::OK, shell)
    } else {
        (
            StatusCode::METHOD_NOT_ALLOWED,
            Bytes::from_static(METHOD_NOT_ALLOWED_BODY),
        )
    };
    let length = bytes.len();
    let mut response = Response::new(if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(bytes)
    });
    *response.status_mut() = status;
    let headers = response.headers_mut();
    if probe {
        headers.insert("connection-allowlist", HeaderValue::from_static("()"));
    }
    if status == StatusCode::METHOD_NOT_ALLOWED {
        headers.insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
    }
    for (name, value) in [
        ("content-type", "text/html; charset=utf-8"),
        ("cache-control", NO_STORE),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "SAMEORIGIN"),
        ("referrer-policy", "no-referrer"),
        ("x-dns-prefetch-control", "off"),
        ("content-security-policy", POLICY),
        ("permissions-policy", PERMISSIONS),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    insert_content_length(headers, length);
    response
}

pub(crate) fn response(method: &Method, path: &str, headers: &HeaderMap) -> Response {
    let is_head = method == Method::HEAD;
    if method != Method::GET && !is_head {
        return error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            METHOD_NOT_ALLOWED_BODY,
            is_head,
            Some("GET, HEAD"),
        );
    }

    if path.starts_with("/assets/") {
        let path = path.strip_prefix('/').unwrap_or(path);
        return match board_ui::asset(path) {
            Some(asset) => asset_response(method, asset, IMMUTABLE_CACHE, headers),
            None => error_response(StatusCode::NOT_FOUND, NOT_FOUND_BODY, is_head, None),
        };
    }

    if path == "/" {
        return asset_response(method, board_ui::index(), NO_CACHE, headers);
    }

    if let Some(path) = path.strip_prefix('/')
        && !path.contains('/')
        && let Some(asset) = board_ui::asset(path)
    {
        return asset_response(method, asset, NO_CACHE, headers);
    }

    asset_response(method, board_ui::index(), NO_CACHE, headers)
}

fn asset_response(
    method: &Method,
    asset: Asset,
    cache_control: &'static str,
    request_headers: &HeaderMap,
) -> Response {
    let not_modified = if_none_match(request_headers, asset.etag);
    let status = if not_modified {
        StatusCode::NOT_MODIFIED
    } else {
        StatusCode::OK
    };
    let body = if status == StatusCode::NOT_MODIFIED || method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(asset.bytes)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;

    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(header::ETAG, HeaderValue::from_static(asset.etag));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    add_security_headers(headers);
    if status != StatusCode::NOT_MODIFIED {
        insert_content_length(headers, asset.bytes.len());
    }
    response
}

fn error_response(
    status: StatusCode,
    body_bytes: &'static [u8],
    is_head: bool,
    allow: Option<&'static str>,
) -> Response {
    let body = if is_head {
        Body::empty()
    } else {
        Body::from(body_bytes)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(NO_STORE));
    add_security_headers(headers);
    insert_content_length(headers, body_bytes.len());
    if let Some(allow) = allow {
        headers.insert(header::ALLOW, HeaderValue::from_static(allow));
    }
    response
}

fn add_security_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
}

fn insert_content_length(headers: &mut HeaderMap, length: usize) {
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
}

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|candidate| {
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        })
}
