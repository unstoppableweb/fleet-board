//! Shared JSON wire types for the daemon and every fleet-board client.
//!
//! This crate owns the HTTP protocol's data shapes, not dispatch or transport.
//! Domain values are the validated types from [`board_core`].

pub mod discovery;
pub mod error;
pub mod event;
pub mod handshake;
pub mod inbox;
pub mod rpc;
pub mod serde_util;
pub mod sse;
pub mod stored_text;
pub mod wiki;

/// Reexports the validated domain types used by the wire protocol.
pub use board_core;
/// Reexports daemon discovery record types.
pub use discovery::{DaemonInfo, ProtocolRange};
/// Reexports structured RPC error types.
pub use error::{ApiError, ErrorCode, MALFORMED_REQUEST, STORE_UNSUPPORTED, TOKEN_IN_TEXT};
/// Reexports the stable event envelope.
pub use event::EventEnvelope;
/// Reexports handshake types and feature names.
pub use handshake::{Manifest, ManifestLimits, Welcome, feature};
/// Reexports inbox RPC shapes and the private stream envelope.
pub use inbox::{
    GetSettingsParams, InboxAfterParams, InboxCounts, InboxCountsParams, InboxEventBatch,
    InboxEventEnvelope, InboxPage, ListInboxParams, MarkReadParams, MarkReadResult, MessageSent,
    ReadMessagesParams, ReadMessagesResult, SendMessageParams, SetSettingsParams, SettingsResult,
    SettingsWritten,
};
/// Reexports the top-level RPC envelope types.
pub use rpc::{Request, RequestBody, RequestMeta, Response};
/// Reexports the stored-text field path.
pub use stored_text::FieldPath;

/// The single protocol version implemented by this build.
pub const PROTOCOL_VERSION: u32 = 4;
/// The oldest protocol version this build accepts.
pub const PROTOCOL_MIN: u32 = PROTOCOL_VERSION;
/// The newest protocol version this build accepts.
pub const PROTOCOL_MAX: u32 = PROTOCOL_VERSION;
/// Header sent by clients after the initial handshake.
pub const PROTOCOL_HEADER: &str = "Board-Protocol";
/// Hello endpoint path.
pub const PATH_HELLO: &str = "/api/v1/hello";
/// RPC endpoint path.
pub const PATH_RPC: &str = "/api/v1/rpc";
/// File attachment upload endpoint.
pub const PATH_ATTACHMENTS: &str = "/api/v1/attachments";
/// File attachment content download path template.
pub const PATH_ATTACHMENT_CONTENT: &str = "/api/v1/attachments/{id}/content";
/// Upload item reference header.
pub const HEADER_X_BOARD_ITEM: &str = "X-Board-Item";
/// Optional upload comment id header.
pub const HEADER_X_BOARD_COMMENT: &str = "X-Board-Comment";
/// Percent-encoded UTF-8 upload name header.
pub const HEADER_X_BOARD_ATTACHMENT_NAME: &str = "X-Board-Attachment-Name";
/// Optional attachment or wiki write idempotency key header.
pub const HEADER_X_BOARD_IDEMPOTENCY_KEY: &str = "X-Board-Idempotency-Key";
/// Optional upload owner guard header.
pub const HEADER_X_BOARD_IF_OWNER: &str = "X-Board-If-Owner";
/// Optional upload board guard header.
pub const HEADER_X_BOARD_IF_BOARD: &str = "X-Board-If-Board";
/// Server-sent event endpoint path.
pub const PATH_EVENTS: &str = "/api/v1/events";
/// Private authenticated inbox stream endpoint.
pub const PATH_INBOX_EVENTS: &str = "/api/v1/inbox/events";
/// MCP Streamable HTTP endpoint, served only by `boardd --mcp-http` (feature
/// [`feature::MCP_HTTP`]; ADR 0002).
pub const PATH_MCP: &str = "/mcp";
/// Query parameter accepted by the SSE endpoint for the protocol version.
pub const PROTOCOL_QUERY: &str = "protocol";

#[cfg(test)]
mod tests;

/// Delivery channel probes and per-session inbox hooks.
pub mod delivery;
