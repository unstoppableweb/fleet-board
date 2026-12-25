//! Structured errors shared by the HTTP server and clients (§4).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use board_core::ConflictReason;

/// Stable error categories exposed on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The request body or one of its fields is invalid.
    #[error("invalid request")]
    InvalidRequest,
    /// The caller is not authenticated.
    #[error("unauthorized")]
    Unauthorized,
    /// The caller is authenticated but is not allowed to perform this action.
    #[error("forbidden")]
    Forbidden,
    /// The requested resource does not exist.
    #[error("not found")]
    NotFound,
    /// The request conflicts with the current board state.
    #[error("conflict")]
    Conflict,
    /// The client's cursor is no longer valid for this event log.
    #[error("snapshot required")]
    SnapshotRequired,
    /// The protocol feature or method is not implemented.
    #[error("unsupported")]
    Unsupported,
    /// The daemon cannot currently serve the request.
    #[error("unavailable")]
    Unavailable,
    /// The caller exceeded a request rate limit; retry after backing off.
    #[error("rate limited")]
    RateLimited,
    /// The client gave up waiting; the outcome of the request is unknown.
    #[error("request outcome unknown")]
    Timeout,
    /// An unexpected internal error occurred.
    #[error("internal error")]
    Internal,
    /// An error code this client build does not know.
    #[serde(other)]
    #[error("unknown error")]
    Unknown,
}

impl ErrorCode {
    /// The HTTP status associated with this code.
    pub const fn http_status(self) -> u16 {
        match self {
            Self::InvalidRequest => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::Conflict => 409,
            Self::SnapshotRequired => 410,
            Self::Unsupported => 501,
            Self::Unavailable => 503,
            Self::RateLimited => 429,
            Self::Timeout => 504,
            Self::Internal | Self::Unknown => 500,
        }
    }
}

/// The `details.reason` of [`ApiError::token_in_text`].
pub const TOKEN_IN_TEXT: &str = "token_in_text";

/// The `details.reason` of [`ApiError::store_unsupported`].
pub const STORE_UNSUPPORTED: &str = "store_unsupported";

/// The `details.reason` of [`ApiError::malformed_request`].
pub const MALFORMED_REQUEST: &str = "malformed_request";

/// The fixed message of [`ApiError::malformed_request`].
const MALFORMED_REQUEST_MESSAGE: &str =
    "the request does not match the method's schema; compare it with the schema";

/// Error payload returned for a failed RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    /// Stable machine-readable category.
    pub code: ErrorCode,
    /// Human-readable explanation.
    pub message: String,
    /// Optional machine-readable detail payload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// Whether retrying the same request may succeed.
    pub retryable: bool,
}

impl ApiError {
    /// Builds an error with no additional details; rate-limit and timeout errors are retryable.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::with_details(code, message, None, code == ErrorCode::Timeout)
    }

    /// Builds an error with explicit details and retry guidance.
    pub fn with_details(
        code: ErrorCode,
        message: impl Into<String>,
        details: Option<Value>,
        retryable: bool,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            details,
            retryable: retryable || code == ErrorCode::RateLimited,
        }
    }

    /// Builds an invalid-request error.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, message)
    }

    /// Builds an unauthorized error.
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unauthorized, message)
    }

    /// Builds a forbidden error.
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, message)
    }

    /// Refuses a write attempted from an agent session.
    pub fn session_write_refused(message: impl Into<String>) -> Self {
        Self::with_details(
            ErrorCode::Forbidden,
            message,
            Some(serde_json::json!({"reason":"session_write_refused"})),
            false,
        )
    }

    /// Builds a not-found error.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }

    /// Builds a conflict error whose details contain the tagged core reason.
    pub fn conflict(reason: ConflictReason) -> Self {
        let message = reason.to_string();
        let details = serde_json::to_value(reason)
            .unwrap_or_else(|_| serde_json::json!({ "reason": "unknown" }));
        Self {
            code: ErrorCode::Conflict,
            message,
            details: Some(details),
            retryable: false,
        }
    }

    /// Builds a snapshot-required error.
    pub fn snapshot_required(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::SnapshotRequired, message)
    }

    /// Builds an unsupported error.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unsupported, message)
    }

    /// Builds the error of an operation the store never serves:
    /// `unsupported`, with `details.reason` set to `store_unsupported`. The
    /// error is not retryable. `what` is a label chosen in code, never
    /// caller text.
    pub fn store_unsupported(what: &str) -> Self {
        Self::with_details(
            ErrorCode::Unsupported,
            format!("{what} is not supported by this store"),
            Some(serde_json::json!({ "reason": STORE_UNSUPPORTED })),
            false,
        )
    }

    /// Reports a write that may have committed.
    pub fn write_outcome_unknown(has_key: bool) -> Self {
        Self::with_details(
            ErrorCode::Unavailable,
            "This may have been stored. Read first, then decide.",
            Some(serde_json::json!({"outcome": "unknown"})),
            has_key,
        )
    }

    /// Reports whether the outcome is unknown.
    pub fn outcome_is_unknown(&self) -> bool {
        self.details
            .as_ref()
            .and_then(|details| details.get("outcome"))
            .and_then(Value::as_str)
            == Some("unknown")
    }

    /// Builds an unavailable error.
    pub fn unavailable(message: impl Into<String>, retryable: bool) -> Self {
        let mut error = Self::new(ErrorCode::Unavailable, message);
        error.retryable = retryable;
        error
    }

    /// Builds the answer to a request whose credential has a pending change:
    /// a retryable `unavailable`, the same for every token, and it says
    /// nothing about which token the change revokes.
    pub fn credential_change_pending() -> Self {
        Self::unavailable(
            "a credential change is in progress; send the request again",
            true,
        )
    }

    /// Builds the error of a `query_items` page that used all of its time
    /// budget: `unavailable`, with `details.reason` set to `query_budget`.
    /// The error stays retryable, but the same request will probably stop
    /// again. The client narrows the filter or the scope first.
    pub fn query_budget(message: impl Into<String>) -> Self {
        Self::with_details(
            ErrorCode::Unavailable,
            message,
            Some(serde_json::json!({ "reason": "query_budget" })),
            true,
        )
    }

    /// Builds the error of a `query_items` page that waited for a free read
    /// connection until its deadline: `unavailable`, with `details.reason`
    /// set to `query_busy`. The page never ran. The client sends the same
    /// request again, as it is, after a short wait.
    pub fn query_busy(message: impl Into<String>) -> Self {
        Self::with_details(
            ErrorCode::Unavailable,
            message,
            Some(serde_json::json!({ "reason": "query_busy" })),
            true,
        )
    }

    /// Builds the error of a keyed replay whose stored result is gone or
    /// replaced (a delete committed while the reply was prepared):
    /// `unavailable`, not retryable, with `details.read_first` set to `true`.
    /// The client reads the current state before it decides to send the
    /// request again: the delete can have removed what the key replays, and
    /// a resend would create it again.
    pub fn read_first(message: impl Into<String>) -> Self {
        Self::with_details(
            ErrorCode::Unavailable,
            message,
            Some(serde_json::json!({ "read_first": true })),
            false,
        )
    }

    /// Builds the refusal of a write that would store an agent token in
    /// caller text (feature `text.token_guard`):
    /// `invalid_request`, not retryable, with `details.reason`
    /// `token_in_text` and `details.field` the field's path. `field` is a
    /// schema path (`description`, `questions[2].options[0].label`), never
    /// caller text, and the error holds no part of the text or the token.
    pub fn token_in_text(field: &str) -> Self {
        Self::with_details(
            ErrorCode::InvalidRequest,
            format!(
                "The text in `{field}` holds an agent token (bat_ and 52 characters). Remove it \
                 and send the request again. If the token is real, rotate it now: `board agent \
                 rotate-token <agent> --admin`, or the agent itself with `board agent \
                 rotate-token`. Code spans and quotes do not exempt it. If this is not a real \
                 token, break it (for example, add a space after bat_) or shorten it."
            ),
            Some(serde_json::json!({ "reason": TOKEN_IN_TEXT, "field": field })),
            false,
        )
    }

    /// Builds the refusal of a request that does not decode: `invalid_request`
    /// with a fixed message, `details.reason` `malformed_request` and, when
    /// known, `details.field`. The reply never holds the decoder's text or
    /// any part of the input. `field` is a schema position (a header name, a query
    /// parameter, an argument's schema path), never caller text.
    pub fn malformed_request(field: Option<&str>) -> Self {
        let details = match field {
            Some(field) => serde_json::json!({ "reason": MALFORMED_REQUEST, "field": field }),
            None => serde_json::json!({ "reason": MALFORMED_REQUEST }),
        };
        Self::with_details(
            ErrorCode::InvalidRequest,
            MALFORMED_REQUEST_MESSAGE,
            Some(details),
            false,
        )
    }

    /// Builds a rate-limit error that instructs the caller to retry later.
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::RateLimited, message)
    }

    /// Builds an internal error.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    /// Parses a known conflict reason from this error's details, if present.
    pub fn conflict_reason(&self) -> Option<ConflictReason> {
        if self.code != ErrorCode::Conflict {
            return None;
        }
        self.details
            .clone()
            .and_then(|details| serde_json::from_value(details).ok())
    }
}
