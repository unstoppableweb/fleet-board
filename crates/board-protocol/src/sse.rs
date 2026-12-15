//! SSE framing and an incremental parser (§5).

use crate::EventEnvelope;
use crate::InboxEventEnvelope;
use board_core::{AgentRef, Cursor, Presence, PresenceRev};
use serde::Serialize;

/// SSE comment emitted to keep idle connections alive.
pub const HEARTBEAT: &str = ": hb\n\n";

/// One parsed SSE message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseMessage {
    /// Last event id in effect when this message was dispatched.
    pub id: Option<String>,
    /// Explicit event name, if provided.
    pub event: Option<String>,
    /// Joined `data:` fields, separated by newlines.
    pub data: String,
}

/// Ephemeral presence transition. It has no durable cursor or event-log id.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct PresenceFrame {
    /// The identity whose derived state changed.
    pub agent: AgentRef,
    /// Current daemon-derived state.
    pub presence: Presence,
    /// Revision of this daemon's presence transition stream.
    pub presence_rev: PresenceRev,
}

/// Formats an event envelope as one SSE message with single-line JSON data.
pub fn format_event(event: &EventEnvelope) -> String {
    let data = json_line(event);
    format!(
        "id: {}\nevent: {}\ndata: {data}\n\n",
        event.cursor, event.kind
    )
}

/// Formats a private inbox event as one resumable SSE message.
pub fn format_inbox_event(event: &InboxEventEnvelope) -> String {
    let data = json_line(event);
    format!(
        "id: {}\nevent: {}\ndata: {data}\n\n",
        event.cursor, event.kind
    )
}

/// Formats an ephemeral presence transition without an `id:` resume cursor.
pub fn format_presence(frame: &PresenceFrame) -> String {
    let data = json_line(frame);
    format!("event: presence\ndata: {data}\n\n")
}

/// Formats a `presence_resync` hint that a receiver must refresh its snapshot.
pub fn format_presence_resync() -> String {
    "event: presence_resync\ndata: {}\n\n".to_owned()
}

/// Formats a reset notification that tells a client to take a fresh snapshot.
pub fn format_reset(reason: &str, cursor: &Cursor) -> String {
    let payload = serde_json::json!({ "reason": reason, "cursor": cursor.to_string() });
    let data = json_line(&payload);
    format!("event: reset\ndata: {data}\n\n")
}

fn json_line<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// The most bytes of one line that the parser keeps (1 MiB).
pub const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
/// The most bytes of one message's data that the parser keeps (1 MiB).
pub const MAX_SSE_MESSAGE_BYTES: usize = 1024 * 1024;

/// Incrementally parses an SSE byte stream, including UTF-8 split between chunks.
#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
    last_event_id: Option<String>,
    event: Option<String>,
    data_lines: Vec<String>,
    data_bytes: usize,
    has_data: bool,
    overflowed: bool,
}

impl SseParser {
    /// Creates a parser with no buffered input or event state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a byte chunk and returns each complete message found in it. A
    /// line or a message over its limit sets [`SseParser::overflowed`]; the
    /// parser then drops its input and takes no more.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseMessage> {
        if self.overflowed {
            return Vec::new();
        }
        // The buffer holds no newline, so the last one is in the new chunk.
        let Some(last_newline) = chunk.iter().rposition(|byte| *byte == b'\n') else {
            if self.buffer.len() + chunk.len() > MAX_SSE_LINE_BYTES {
                self.overflow();
            } else {
                self.buffer.extend_from_slice(chunk);
            }
            return Vec::new();
        };

        let split = self.buffer.len() + last_newline + 1;
        self.buffer.extend_from_slice(chunk);
        let trailing = self.buffer.split_off(split);
        let completed = std::mem::replace(&mut self.buffer, trailing);
        if self.buffer.len() > MAX_SSE_LINE_BYTES {
            self.overflow();
            return Vec::new();
        }
        let lines = completed
            .get(..completed.len().saturating_sub(1))
            .unwrap_or_default();
        let mut messages = Vec::new();
        for line in lines.split(|byte| *byte == b'\n') {
            self.process_line(line, &mut messages);
            if self.overflowed {
                break;
            }
        }
        messages
    }

    /// Whether a line or a message went over its limit. The stream is then
    /// not read further.
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    fn overflow(&mut self) {
        self.overflowed = true;
        self.buffer = Vec::new();
        self.data_lines = Vec::new();
        self.data_bytes = 0;
    }

    fn process_line(&mut self, bytes: &[u8], messages: &mut Vec<SseMessage>) {
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        if bytes.len() > MAX_SSE_LINE_BYTES {
            self.overflow();
            return;
        }
        let line = String::from_utf8_lossy(bytes);
        if line.is_empty() {
            self.dispatch(messages);
            return;
        }
        if line.starts_with(':') {
            return;
        }

        let (field, raw_value) = line.split_once(':').unwrap_or((line.as_ref(), ""));
        let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
        match field {
            "data" => {
                self.data_bytes += value.len();
                if self.data_bytes > MAX_SSE_MESSAGE_BYTES {
                    self.overflow();
                    return;
                }
                self.has_data = true;
                self.data_lines.push(value.to_owned());
            }
            "event" => self.event = Some(value.to_owned()),
            "id" if !value.contains('\0') => self.last_event_id = Some(value.to_owned()),
            _ => {}
        }
    }

    fn dispatch(&mut self, messages: &mut Vec<SseMessage>) {
        if self.has_data {
            messages.push(SseMessage {
                id: self.last_event_id.clone(),
                event: self.event.take(),
                data: self.data_lines.join("\n"),
            });
        } else {
            self.event = None;
        }
        self.data_lines.clear();
        self.data_bytes = 0;
        self.has_data = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use board_core::{
        AgentId, EventTag, InboxEvent, InboxEventBody, MessageId, MessageKind, MessageSummary, Seq,
        StoreId, Timestamp, Topic,
    };
    use proptest::prelude::*;

    const PROPERTY_STREAM: &str =
        "id: 1\r\nevent: tick\r\ndata: α\r\ndata: beta\r\n\r\nid: 2\ndata: done\n\n";

    #[test]
    fn parses_lf_crlf_multiline_data_and_comments() {
        let input = b":hb\r\nid: 12\r\nevent: update\r\ndata: first\r\ndata: second\r\n\r\n";
        let mut parser = SseParser::new();
        assert_eq!(
            parser.feed(input),
            vec![SseMessage {
                id: Some("12".to_owned()),
                event: Some("update".to_owned()),
                data: "first\nsecond".to_owned(),
            }]
        );
    }

    #[test]
    fn buffers_partial_lines_and_utf8_sequences() {
        let mut parser = SseParser::new();
        assert_eq!(parser.feed(b"data: caf\xc3"), Vec::<SseMessage>::new());
        assert_eq!(
            parser.feed(b"\xa9\n\n"),
            vec![SseMessage {
                id: None,
                event: None,
                data: "café".to_owned(),
            }]
        );
    }

    #[test]
    fn event_id_persists_and_null_id_is_ignored() {
        let mut parser = SseParser::new();
        assert_eq!(
            parser.feed(b"id: abc\ndata: one\n\ndata: two\nid: x\0y\n\n"),
            vec![
                SseMessage {
                    id: Some("abc".to_owned()),
                    event: None,
                    data: "one".to_owned()
                },
                SseMessage {
                    id: Some("abc".to_owned()),
                    event: None,
                    data: "two".to_owned()
                },
            ]
        );
    }

    #[test]
    fn formatters_emit_single_line_event_and_reset_messages() {
        let store_id: StoreId = "dbs_00000000000000000000000000".parse().unwrap();
        let cursor = Cursor {
            store_id,
            seq: Seq(4),
            tag: EventTag(9),
        };
        let event = EventEnvelope {
            cursor,
            seq: Seq(4),
            at: Timestamp(123),
            actor: Some(AgentId::new()),
            actor_name: "writer".to_owned(),
            actor_parent: None,
            via: None,
            board: None,
            item: None,
            kind: "future_event".to_owned(),
            data: serde_json::json!({ "text": "one\ntwo" }),
            surface: None,
            client_session: None,
            redacted: false,
        };
        let formatted = format_event(&event);
        assert!(formatted.starts_with(&format!("id: {cursor}\nevent: future_event\ndata: ")));
        assert!(formatted.ends_with("\n\n"));
        assert_eq!(
            formatted
                .lines()
                .filter(|line| line.starts_with("data: "))
                .count(),
            1
        );
        assert_eq!(
            format_reset("snapshot_required", &cursor),
            format!(
                "event: reset\ndata: {{\"cursor\":\"{cursor}\",\"reason\":\"snapshot_required\"}}\n\n"
            )
        );
        assert_eq!(HEARTBEAT, ": hb\n\n");
        assert_eq!(
            format_presence_resync(),
            "event: presence_resync\ndata: {}\n\n"
        );

        let recipient = AgentId::new();
        let inbox_event = crate::InboxEventEnvelope::from_event(
            store_id,
            &InboxEvent {
                recipient,
                seq: Seq(4),
                tag: EventTag(10),
                at: Timestamp(123),
                redacted: false,
                body: InboxEventBody::MessageReceived {
                    message: MessageSummary {
                        id: MessageId::new(),
                        recipient,
                        thread: None,
                        sender: None,
                        kind: MessageKind::Notification,
                        topic: Some(Topic::Comment),
                        subject: None,
                        reference: None,
                        created_at: Timestamp(123),
                        read_at: None,
                        answers: None,
                        text_hidden: false,
                    },
                },
            },
        );
        let formatted_inbox = format_inbox_event(&inbox_event);
        assert!(formatted_inbox.starts_with(&format!(
            "id: {}\nevent: message_received\ndata: ",
            inbox_event.cursor
        )));
    }

    /// A line or a message over 1 MiB overflows the parser; one at the limit
    /// is read; a long line in small chunks gives the same messages as at once.
    #[test]
    fn a_line_or_message_over_its_limit_overflows_the_parser() {
        const MIB: usize = 1024 * 1024;
        let mut parser = SseParser::new();
        let chunk = [b'a'; 4096];
        for _ in 0..=MIB / chunk.len() {
            assert_eq!(parser.feed(&chunk), Vec::<SseMessage>::new());
        }
        assert!(parser.overflowed());
        assert_eq!(parser.feed(b"data: x\n\n"), Vec::<SseMessage>::new());

        let mut parser = SseParser::new();
        let line = format!("data: {}\n", "x".repeat(1000));
        for _ in 0..=MIB / 1000 {
            parser.feed(line.as_bytes());
        }
        assert!(parser.overflowed());

        let mut parser = SseParser::new();
        let value = "x".repeat(MIB - "data: ".len());
        let messages = parser.feed(format!("data: {value}\n\n").as_bytes());
        assert!(!parser.overflowed());
        assert_eq!(messages.len(), 1);

        let stream = format!(
            "event: a\ndata: {}\n\nid: 7\ndata: b\n\n",
            "z".repeat(100_000)
        );
        let mut whole = SseParser::new();
        let expected = whole.feed(stream.as_bytes());
        let mut chunked = SseParser::new();
        let mut actual = Vec::new();
        for piece in stream.as_bytes().chunks(4096) {
            actual.extend(chunked.feed(piece));
        }
        assert_eq!(actual, expected);
        assert_eq!(expected.len(), 2);
    }

    proptest! {
        #[test]
        fn valid_stream_is_independent_of_one_chunk_boundary(split in 0usize..=PROPERTY_STREAM.len()) {
            let stream = PROPERTY_STREAM;
            let expected = vec![
                SseMessage { id: Some("1".to_owned()), event: Some("tick".to_owned()), data: "α\nbeta".to_owned() },
                SseMessage { id: Some("2".to_owned()), event: None, data: "done".to_owned() },
            ];
            let split = split.min(stream.len());
            let mut parser = SseParser::new();
            let mut actual = parser.feed(&stream.as_bytes()[..split]);
            actual.extend(parser.feed(&stream.as_bytes()[split..]));
            prop_assert_eq!(actual, expected);
        }
    }
}
