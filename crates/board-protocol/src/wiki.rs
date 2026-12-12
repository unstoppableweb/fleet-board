//! Wiki HTTP routes and their request and response shapes.

use board_core::{BoardId, Cursor, PageToken, id::WikiPageId};
use serde::{Deserialize, Serialize};

/// Raw Markdown write endpoint, advertised by `wiki.write`.
pub const PATH_WIKI_WRITE: &str = "/api/v1/wiki/write";
/// Read a page by path, advertised by `wiki.read`.
pub const PATH_WIKI_READ: &str = "/api/v1/wiki/read";
/// List page metadata, advertised by `wiki.read`.
pub const PATH_WIKI_PAGES: &str = "/api/v1/wiki/pages";
/// Required operation header: `create`, `replace`, or `append`.
pub const HEADER_OPERATION: &str = "X-Board-Wiki-Operation";
/// Required board ID header.
pub const HEADER_BOARD: &str = "X-Board-Wiki-Board";
/// Once-percent-encoded UTF-8 vault-relative path for read or create.
pub const HEADER_PATH: &str = "X-Board-Wiki-Path";
/// Stable page ID for replace or append.
pub const HEADER_PAGE: &str = "X-Board-Wiki-Page";
/// Required expected revision for replace or append.
pub const HEADER_EXPECTED_REVISION: &str = "X-Board-Wiki-Expected-Revision";
/// Aggregate byte cap for encoded operation metadata, including a retry key.
pub const MAX_METADATA_BYTES: usize = 8 * 1024;
/// Read reply bound: JSON can use six bytes per input byte, plus envelope fields.
pub const MAX_READ_RESPONSE_BYTES: u64 =
    6 * (board_core::limits::MAX_WIKI_PAGE_BYTES + MAX_METADATA_BYTES as u64) + 1024;
/// Required media type. The body is always raw UTF-8.
pub const CONTENT_TYPE: &str = "text/markdown";

/// Query for one page of wiki metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiListQuery {
    /// Stable ID of the board that owns the vault.
    pub board: BoardId,
    /// Maximum page count, from 1 through 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Opaque continuation token from the last list reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

/// Result in the usual JSON success envelope after a write or keyed replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiWriteResult {
    /// Stable page ID.
    pub id: WikiPageId,
    /// Revision accepted by the write.
    pub revision: u64,
    /// Event cursor from the accepted write.
    pub cursor: Cursor,
    /// Whether the Store returned the original result for a retry key.
    pub replayed: bool,
}
