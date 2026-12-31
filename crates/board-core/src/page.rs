//! Keyset pagination (ARCHITECTURE §4 "Pagination and filtering").

use serde::{Deserialize, Serialize};

use crate::cursor::Cursor;
use crate::error::CoreError;
use crate::limits;

/// An opaque page token produced by the store; clients pass it back as is.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PageToken(pub String);

impl PageToken {
    /// Decodes a JSON page token, naming an event cursor when one was passed instead.
    pub fn decode_json<T: serde::de::DeserializeOwned>(&self) -> Result<T, CoreError> {
        serde_json::from_str(&self.0).map_err(|error| {
            let reason = if self.0.parse::<Cursor>().is_ok() {
                "got an event cursor; pass the previous page's `next` token (continue only while `next` holds a token)".into()
            } else {
                error.to_string()
            };
            CoreError::invalid("after", reason)
        })
    }
}

/// Which page to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRequest {
    /// Items per page, 1..=500.
    pub limit: u32,
    /// Continue after this token (`None`: the first page).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<PageToken>,
}

impl PageRequest {
    /// A validated request; `limit` defaults to 100.
    pub fn new(limit: Option<u32>, after: Option<PageToken>) -> Result<Self, CoreError> {
        let limit = limit.unwrap_or(limits::DEFAULT_PAGE_LIMIT);
        if limit == 0 || limit > limits::MAX_PAGE_LIMIT {
            return Err(CoreError::invalid("limit", "must be between 1 and 500"));
        }
        Ok(Self { limit, after })
    }

    /// The first page with the default size.
    pub fn first() -> Self {
        Self {
            limit: limits::DEFAULT_PAGE_LIMIT,
            after: None,
        }
    }
}

/// One page of a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    /// The items, in the list's documented order.
    pub items: Vec<T>,
    /// The token for the next page, absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<PageToken>,
    /// The cursor this page's snapshot is consistent with.
    pub cursor: Cursor,
}
