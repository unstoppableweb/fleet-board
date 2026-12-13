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

use board_core::{AgentId, BoardId, Cursor, ItemId, StoreId};
use data_encoding::{BASE32HEX_NOPAD, BASE64URL_NOPAD};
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
}

/// The open-gap mark: it flips the UUID version of the store id in `pos`
/// from 7, the version of a generated store id, to 15. A decoder without
/// the mark reads a cursor of another store, which the daemon answers with
/// `snapshot_required`.
const GAP_MARK: u8 = 0x80;

/// The UUID version of a store id that can carry the open-gap mark.
const MARKABLE_VERSION: usize = 7;

/// The UUID version of a store id that carries the open-gap mark.
const MARKED_VERSION: usize = 15;

/// `pos` with the open-gap mark, for a store id that can carry it. A store
/// id of another UUID version stays as it is: its cursor has no open-gap
/// state.
fn mark_gap(pos: Cursor) -> Cursor {
    if pos.store_id.as_uuid().get_version_num() == MARKABLE_VERSION {
        flip_gap_mark(pos)
    } else {
        pos
    }
}

/// `pos` with the open-gap mark of its store id flipped.
fn flip_gap_mark(pos: Cursor) -> Cursor {
    let mut bytes = *pos.store_id.as_uuid().as_bytes();
    bytes[6] ^= GAP_MARK;
    let text = format!(
        "{}{}",
        StoreId::PREFIX,
        BASE32HEX_NOPAD.encode(&bytes).to_ascii_lowercase()
    );
    // The encoding is canonical, so the id parses.
    let store_id = text.parse().unwrap_or(pos.store_id);
    Cursor { store_id, ..pos }
}

/// Whether `pos` carries the open-gap mark.
fn gap_marked(pos: &Cursor) -> bool {
    pos.store_id.as_uuid().get_version_num() == MARKED_VERSION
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
            pos: if self.gap {
                mark_gap(self.pos)
            } else {
                self.pos
            },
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
        let gap = gap_marked(&wire.pos);
        Ok(Self {
            stream: wire.stream,
            agent: wire.agent,
            filter: wire.filter,
            targets: wire.targets,
            pos: if gap {
                flip_gap_mark(wire.pos)
            } else {
                wire.pos
            },
            gap,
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

#[cfg(test)]
mod tests {
    use super::{EventCursor, Stream, Targets, VERSION};
    use crate::events::catalog::Subscription;
    use board_core::{AgentId, Cursor, EventTag, Seq, StoreId};
    use data_encoding::{BASE32HEX_NOPAD, BASE64URL_NOPAD};
    use serde::Deserialize;

    /// The cursor wire of a decoder without open-gap state.
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct PlainWire {
        v: u8,
        stream: Stream,
        #[serde(default)]
        agent: Option<AgentId>,
        filter: String,
        #[serde(default)]
        targets: Targets,
        pos: Cursor,
    }

    #[test]
    fn an_open_gap_cursor_decodes_with_and_without_gap_state() {
        let parsed = Subscription::parse("fleet_board.board_event", Some(serde_json::json!({})))
            .unwrap()
            .unwrap();
        let store_id = StoreId::new();
        assert_eq!(store_id.as_uuid().get_version_num(), 7);
        let pos = Cursor {
            store_id,
            seq: Seq((1 << 63) | 0x2a),
            tag: EventTag(7),
        };
        let cursor = EventCursor::new(Stream::Board, None, &parsed, Targets::default(), pos);
        for (text, gap) in [
            (cursor.encode(), false),
            (cursor.in_gap(pos).encode(), true),
        ] {
            let decoded = EventCursor::decode(&text, Stream::Board, None, &parsed).unwrap();
            assert_eq!((decoded.pos, decoded.gap_open()), (pos, gap));
            let plain: PlainWire =
                serde_json::from_slice(&BASE64URL_NOPAD.decode(text.as_bytes()).unwrap()).unwrap();
            assert_eq!(plain.v, VERSION);
            assert_eq!(plain.stream, Stream::Board);
            assert_eq!(plain.agent, None);
            assert_eq!(plain.filter.len(), 32);
            assert_eq!(plain.targets, Targets::default());
            assert_eq!((plain.pos.seq, plain.pos.tag), (pos.seq, pos.tag));
            // An open gap names a store that no store id names.
            assert_eq!(plain.pos.store_id == store_id, !gap);
            let version = plain.pos.store_id.as_uuid().get_version_num();
            assert_eq!(version, if gap { 15 } else { 7 });
        }
    }

    /// A store id with the UUID version `version` and the other bits of a
    /// generated store id.
    fn store_id_of_version(version: u8) -> StoreId {
        let mut bytes = *StoreId::new().as_uuid().as_bytes();
        bytes[6] = (bytes[6] & 0x0f) | (version << 4);
        let text = format!(
            "{}{}",
            StoreId::PREFIX,
            BASE32HEX_NOPAD.encode(&bytes).to_ascii_lowercase()
        );
        text.parse().unwrap()
    }

    #[test]
    fn only_a_v7_store_id_carries_the_open_gap_mark() {
        let parsed = Subscription::parse("fleet_board.board_event", Some(serde_json::json!({})))
            .unwrap()
            .unwrap();
        for (version, marked) in [(7, true), (4, false), (8, false), (0, false)] {
            let store_id = store_id_of_version(version);
            assert_eq!(store_id.as_uuid().get_version_num(), usize::from(version));
            let pos = Cursor {
                store_id,
                seq: Seq(0x2a),
                tag: EventTag(7),
            };
            let cursor = EventCursor::new(Stream::Board, None, &parsed, Targets::default(), pos);
            let text = cursor.in_gap(pos).encode();
            let decoded = EventCursor::decode(&text, Stream::Board, None, &parsed).unwrap();
            assert_eq!((decoded.pos, decoded.gap_open()), (pos, marked));
            let plain: PlainWire =
                serde_json::from_slice(&BASE64URL_NOPAD.decode(text.as_bytes()).unwrap()).unwrap();
            let wire = plain.pos.store_id.as_uuid().get_version_num();
            assert_eq!(wire, if marked { 15 } else { usize::from(version) });
            assert_eq!(plain.pos.store_id == store_id, !marked);
        }
    }
}
