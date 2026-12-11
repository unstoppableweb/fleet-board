//! Raw Markdown write route and its JSON result.

use board_core::{Cursor, id::WikiPageId};
use serde::{Deserialize, Serialize};

/// Raw Markdown write endpoint, advertised by `wiki.write`.
pub const PATH_WIKI_WRITE: &str = "/api/v1/wiki/write";
/// Required operation header: `create`, `replace`, or `append`.
pub const HEADER_OPERATION: &str = "X-Board-Wiki-Operation";
/// Required board ID header.
pub const HEADER_BOARD: &str = "X-Board-Wiki-Board";
/// Once-percent-encoded UTF-8 vault-relative path for create.
pub const HEADER_PATH: &str = "X-Board-Wiki-Path";
/// Stable page ID for replace or append.
pub const HEADER_PAGE: &str = "X-Board-Wiki-Page";
/// Required expected revision for replace or append.
pub const HEADER_EXPECTED_REVISION: &str = "X-Board-Wiki-Expected-Revision";
/// Aggregate byte cap for encoded operation metadata, including a retry key.
pub const MAX_METADATA_BYTES: usize = 8 * 1024;
/// Required media type. The body is always raw UTF-8.
pub const CONTENT_TYPE: &str = "text/markdown";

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
