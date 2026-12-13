//! Opaque event cursors (ADR 0002, "M2 Events"): base64url of
//! `{v: 1, stream, agent (inbox only), filter, pos}`. A cursor works only
//! for the stream, the agent and the normalized arguments it was minted
//! for; any other use is `-32602`, so one agent's inbox cursor is useless
//! to another, and a cursor never carries over to other filters.
//!
//! A cursor also carries the subscription's targets as stable ids,
//! resolved once when the subscription starts. Later polls never resolve
//! a `board#n` ref, a key, a slug or a name again, so the subscription
//! keeps working (and reports the deletion) after its item is deleted or
//! its board is renamed. The targets only narrow the caller's own reads:
//! the daemon checks access on every read.

use board_core::{AgentId, BoardId, Cursor, ItemId};
use data_encoding::BASE64URL_NOPAD;
use rmcp::ErrorData;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::catalog::{Parsed, Subscription};

/// The log a cursor points into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Stream {
    Board,
    Inbox,
}

/// The cursor format version.
const VERSION: u8 = 1;

/// A subscription's targets as stable ids (empty when it names none).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Targets {
    /// `boards`, sorted and de-duplicated; empty follows every board.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) boards: Vec<BoardId>,
    /// `item`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) item: Option<ItemId>,
    /// The inbox `from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) from: Option<AgentId>,
    /// The inbox `about`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) about: Option<ItemId>,
}

impl Targets {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Whether these targets have the shape of `parsed`'s arguments: a
    /// target for each argument that names one, and none for the others.
    /// Thus an edited cursor cannot widen a subscription to every board, or
    /// to more boards than its arguments name.
    fn fit(&self, parsed: &Parsed) -> bool {
        match &parsed.subscription {
            Subscription::Board(filter) => {
                self.boards.is_empty() == filter.boards.is_empty()
                    // At most one id per named board (two slugs can name
                    // one board): an edited cursor cannot grow the read.
                    && self.boards.len() <= filter.boards.len()
                    && self.item.is_some() == filter.item.is_some()
                    && self.from.is_none()
                    && self.about.is_none()
            }
            Subscription::Inbox(filter) => {
                self.boards.is_empty()
                    && self.item.is_none()
                    && self.from.is_some() == filter.from.is_some()
                    && self.about.is_some() == filter.about.is_some()
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    v: u8,
    stream: Stream,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<AgentId>,
    filter: String,
    #[serde(default, skip_serializing_if = "Targets::is_empty")]
    targets: Targets,
    pos: Cursor,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    gap: bool,
}

/// A decoded, checked event cursor.
#[derive(Debug)]
pub(crate) struct EventCursor {
    stream: Stream,
    agent: Option<AgentId>,
    filter: String,
    /// The subscription's targets, resolved when it started.
    pub(crate) targets: Targets,
    /// The position in the board or inbox log.
    pub(crate) pos: Cursor,
    /// A reported gap whose continuation pages have not delivered an event
    /// yet: `pos` can fall back to before the withheld event.
    gap: bool,
}

/// The hash that binds a cursor to an event type and its normalized
/// arguments.
fn filter_hash(parsed: &Parsed) -> String {
    let mut hash = Sha256::new();
    hash.update(parsed.event.name().as_bytes());
    hash.update(b"\n");
    hash.update(parsed.normalized.to_string().as_bytes());
    let digest = hash.finalize();
    digest[..16]
        .iter()
        .fold(String::with_capacity(32), |mut hex, byte| {
            use std::fmt::Write as _;
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

impl EventCursor {
    pub(crate) fn new(
        stream: Stream,
        agent: Option<AgentId>,
        parsed: &Parsed,
        targets: Targets,
        pos: Cursor,
    ) -> Self {
        Self {
            stream,
            agent,
            filter: filter_hash(parsed),
            targets,
            pos,
            gap: false,
        }
    }

    /// The log this cursor reads.
    pub(crate) fn stream(&self) -> Stream {
        self.stream
    }

    /// The same subscription at `pos`.
    pub(crate) fn at(&self, pos: Cursor) -> Self {
        Self {
            stream: self.stream,
            agent: self.agent,
            filter: self.filter.clone(),
            targets: self.targets.clone(),
            pos,
            gap: false,
        }
    }

    /// The same subscription at `pos`, with its reported gap still open.
    pub(crate) fn in_gap(&self, pos: Cursor) -> Self {
        Self {
            gap: true,
            ..self.at(pos)
        }
    }

    /// The same subscription at the same position, with the same open gap.
    pub(crate) fn resumed(&self) -> Self {
        Self {
            gap: self.gap,
            ..self.at(self.pos)
        }
    }

    /// Whether a reported gap is still open at this cursor.
    pub(crate) fn gap_open(&self) -> bool {
        self.gap
    }

    pub(crate) fn encode(&self) -> String {
        let wire = Wire {
            v: VERSION,
            stream: self.stream,
            agent: self.agent,
            filter: self.filter.clone(),
            targets: self.targets.clone(),
            pos: self.pos,
            gap: self.gap,
        };
        BASE64URL_NOPAD.encode(serde_json::to_string(&wire).unwrap_or_default().as_bytes())
    }

    /// Decodes `text` for this stream, caller and subscription.
    pub(crate) fn decode(
        text: &str,
        stream: Stream,
        agent: Option<AgentId>,
        parsed: &Parsed,
    ) -> Result<Self, ErrorData> {
        let wire: Wire = BASE64URL_NOPAD
            .decode(text.as_bytes())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| ErrorData::invalid_params("the cursor is not an event cursor", None))?;
        if wire.v != VERSION {
            return Err(ErrorData::invalid_params(
                "the cursor has an unsupported version",
                None,
            ));
        }
        // One message for every mismatch: it never says whose cursor it is.
        if wire.stream != stream
            || wire.agent != agent
            || wire.filter != filter_hash(parsed)
            || !wire.targets.fit(parsed)
        {
            return Err(ErrorData::invalid_params(
                "the cursor does not belong to this subscription",
                None,
            ));
        }
        Ok(Self {
            stream: wire.stream,
            agent: wire.agent,
            filter: wire.filter,
            targets: wire.targets,
            pos: wire.pos,
            gap: wire.gap,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::{EventCursor, Stream, Targets};

    use crate::events::catalog::Subscription;
    use board_core::{AgentId, Cursor};
    use serde_json::Value;

    /// Encodes a cursor for `name` and `arguments`, with no targets.
    pub(crate) fn encode(
        name: &str,
        arguments: Value,
        stream: Stream,
        agent: Option<AgentId>,
        pos: Cursor,
    ) -> String {
        encode_with(name, arguments, stream, agent, Targets::default(), pos)
    }

    /// Encodes a cursor for `name` and `arguments` with `targets`.
    pub(crate) fn encode_with(
        name: &str,
        arguments: Value,
        stream: Stream,
        agent: Option<AgentId>,
        targets: Targets,
        pos: Cursor,
    ) -> String {
        let parsed = Subscription::parse(name, Some(arguments)).unwrap().unwrap();
        EventCursor::new(stream, agent, &parsed, targets, pos).encode()
    }

    /// Decodes `text` for `name` and `arguments`.
    pub(crate) fn decode(
        text: &str,
        name: &str,
        arguments: Value,
        stream: Stream,
        agent: Option<AgentId>,
    ) -> Result<Cursor, rmcp::ErrorData> {
        let parsed = Subscription::parse(name, Some(arguments)).unwrap().unwrap();
        EventCursor::decode(text, stream, agent, &parsed).map(|cursor| cursor.pos)
    }

    pub(crate) use super::Stream as CursorStream;
    pub(crate) use super::Targets as CursorTargets;
}
