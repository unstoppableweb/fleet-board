//! Conservative content-type sniffing for attachment downloads.

/// Selects a safe media type from the first bytes and an optional declaration.
///
/// Known binary formats are recognized by magic bytes. UTF-8 text is accepted
/// without NUL bytes, allowing an incomplete final code point when the 512-byte
/// sniff window cuts through one. Text is JSON only when it parses as JSON, or,
/// in a full window, is a valid JSON prefix; anything else (markdown opening
/// with `[`, say) is plain text. HTML, SVG, and XML declarations are never
/// returned as such.
pub fn content_type(head: &[u8], declared: Option<&str>) -> String {
    let sniffed = sniff(head);
    let Some(declared) = declared else {
        return sniffed;
    };

    let Some(essence) = declared_essence(declared) else {
        return "application/octet-stream".to_owned();
    };
    if is_active_markup(essence) {
        return "application/octet-stream".to_owned();
    }

    if let Some(canonical) = binary_essence(&sniffed) {
        return if essence.eq_ignore_ascii_case(canonical) {
            sniffed
        } else {
            "application/octet-stream".to_owned()
        };
    }

    let json = sniffed == "application/json";
    if is_text_essence(essence) {
        return if json || sniffed.starts_with("text/") || head.is_empty() {
            format!("{}; charset=utf-8", essence.to_ascii_lowercase())
        } else {
            "application/octet-stream".to_owned()
        };
    }
    if essence.eq_ignore_ascii_case("application/json") && json {
        return "application/json".to_owned();
    }
    if essence.eq_ignore_ascii_case(&sniffed) {
        sniffed
    } else {
        "application/octet-stream".to_owned()
    }
}

/// How many leading bytes of a file the sniffer is given (`Blob::head`); a
/// head this long may have been cut short.
pub const HEAD_LEN: usize = 512;

fn sniff(head: &[u8]) -> String {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png".to_owned();
    }
    if head.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg".to_owned();
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return "image/gif".to_owned();
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return "image/webp".to_owned();
    }
    if head.starts_with(b"%PDF-") {
        return "application/pdf".to_owned();
    }
    if head.starts_with(b"PK\x03\x04")
        || head.starts_with(b"PK\x05\x06")
        || head.starts_with(b"PK\x07\x08")
    {
        return "application/zip".to_owned();
    }
    if head.starts_with(b"\x1f\x8b") {
        return "application/gzip".to_owned();
    }

    if head.is_empty() {
        return "application/octet-stream".to_owned();
    }
    if head.contains(&0) {
        return "application/octet-stream".to_owned();
    }

    let text = match std::str::from_utf8(head) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() => {
            // `valid_up_to` points to an incomplete final scalar only here.
            let Ok(text) = std::str::from_utf8(&head[..error.valid_up_to()]) else {
                return "application/octet-stream".to_owned();
            };
            text
        }
        Err(_) => return "application/octet-stream".to_owned(),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if is_json(text, head.len() >= HEAD_LEN) {
        "application/json".to_owned()
    } else {
        "text/plain; charset=utf-8".to_owned()
    }
}

/// The longest partial token a cut head can end in that the parser does not
/// report as an unexpected end: a number's `-`, `.`, `e` or `e+`, say.
const PARTIAL_TOKEN: usize = 5;

/// Whether `text` is one JSON object or array: it parses, or, when the head
/// may have been cut short (`truncated`), it is a valid prefix of one. A cut
/// can fall inside a token (`1e+`); the prefix before that token then ends
/// early, so the last few characters are dropped one at a time and tried
/// again. Dropping them cannot excuse an error earlier in the text.
fn is_json(text: &str, truncated: bool) -> bool {
    let first = text.chars().find(|character| !character.is_whitespace());
    if !matches!(first, Some('{' | '[')) {
        return false;
    }
    let ends_early = |text: &str| match serde_json::from_str::<serde::de::IgnoredAny>(text) {
        Ok(_) => None,
        Err(error) => Some(error.is_eof()),
    };
    match (ends_early(text), truncated) {
        (None, _) | (Some(true), true) => true,
        (Some(_), false) => false,
        (Some(false), true) => text
            .char_indices()
            .rev()
            .take(PARTIAL_TOKEN)
            .any(|(cut, _)| ends_early(&text[..cut]) == Some(true)),
    }
}

fn declared_essence(declared: &str) -> Option<&str> {
    let essence = declared.split(';').next()?.trim();
    let (kind, subtype) = essence.split_once('/')?;
    if kind.is_empty()
        || subtype.is_empty()
        || essence.matches('/').count() != 1
        || !kind.bytes().chain(subtype.bytes()).all(is_mime_token_byte)
    {
        return None;
    }
    Some(essence)
}

fn is_mime_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
        )
}

fn is_active_markup(essence: &str) -> bool {
    let essence = essence.to_ascii_lowercase();
    essence == "text/html"
        || essence == "application/xhtml+xml"
        || essence
            .split_once('/')
            .is_some_and(|(_, subtype)| subtype == "xml" || subtype.ends_with("+xml"))
}

fn is_text_essence(essence: &str) -> bool {
    matches!(
        essence.to_ascii_lowercase().as_str(),
        "text/plain" | "text/markdown" | "text/csv" | "text/x-log"
    )
}

fn binary_essence(sniffed: &str) -> Option<&'static str> {
    match sniffed {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "application/pdf" => Some("application/pdf"),
        "application/zip" => Some("application/zip"),
        "application/gzip" => Some("application/gzip"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{HEAD_LEN, content_type};

    #[test]
    fn magic_bytes_and_safe_text_types() {
        let cases: &[(&[u8], Option<&str>, &str)] = &[
            (b"\x89PNG\r\n\x1a\nrest", None, "image/png"),
            (b"\xff\xd8\xffrest", Some("image/jpeg"), "image/jpeg"),
            (b"GIF89a", None, "image/gif"),
            (b"RIFFxxxxWEBP", None, "image/webp"),
            (b"%PDF-1.7", Some("application/pdf"), "application/pdf"),
            (b"PK\x03\x04", None, "application/zip"),
            (b"\x1f\x8b", None, "application/gzip"),
            (b"hello\n", None, "text/plain; charset=utf-8"),
            (b"\xef\xbb\xbf {\"ok\":true}", None, "application/json"),
            (b" [1, 2]", Some("application/json"), "application/json"),
            (
                b"plain",
                Some("text/markdown"),
                "text/markdown; charset=utf-8",
            ),
            (b"", Some("text/plain"), "text/plain; charset=utf-8"),
            (b"", None, "application/octet-stream"),
            (
                b"<html>no</html>",
                Some("text/html"),
                "application/octet-stream",
            ),
            (b"<svg/>", Some("image/svg+xml"), "application/octet-stream"),
            (
                b"<?xml version='1.0'?>",
                Some("application/xml"),
                "application/octet-stream",
            ),
            (
                b"valid text",
                Some("application/json"),
                "application/octet-stream",
            ),
            (b"\xffbad", None, "application/octet-stream"),
            (b"has\0nul", None, "application/octet-stream"),
        ];

        for (head, declared, expected) in cases {
            assert_eq!(
                content_type(head, *declared),
                *expected,
                "head: {head:?}, declared: {declared:?}"
            );
        }

        let mut truncated_utf8 = vec![b'a'; 511];
        truncated_utf8.push(0xc3);
        assert_eq!(
            content_type(&truncated_utf8, None),
            "text/plain; charset=utf-8"
        );
    }

    #[test]
    fn text_is_json_only_when_it_parses() {
        let cases: &[(&[u8], Option<&str>, &str)] = &[
            // Markdown that opens with a bracket is text.
            (
                b"[fleet-board] plan\n\n- step one\n",
                None,
                "text/plain; charset=utf-8",
            ),
            (
                b"[link](https://example.com) and more",
                None,
                "text/plain; charset=utf-8",
            ),
            (b"{ not json }", None, "text/plain; charset=utf-8"),
            (
                b"[fleet-board] plan",
                Some("text/markdown"),
                "text/markdown; charset=utf-8",
            ),
            (
                b"[fleet-board] plan",
                Some("application/json"),
                "application/octet-stream",
            ),
            // Real JSON objects and arrays still are JSON.
            (b"{\"ok\": true, \"n\": [1, 2]}\n", None, "application/json"),
            (b"[1, {\"b\": null}, \"x\"]", None, "application/json"),
            // A short head is the whole file: an unfinished value is text.
            (b"{\"ok\": tr", None, "text/plain; charset=utf-8"),
        ];
        for (head, declared, expected) in cases {
            assert_eq!(
                content_type(head, *declared),
                *expected,
                "head: {:?}, declared: {declared:?}",
                String::from_utf8_lossy(head)
            );
        }

        // A full sniff window cut through a JSON value is a valid prefix: JSON.
        let mut truncated_json = b"{\"items\": [".to_vec();
        while truncated_json.len() < HEAD_LEN {
            truncated_json.extend_from_slice(b"\"entry\", ");
        }
        truncated_json.truncate(HEAD_LEN);
        assert_eq!(content_type(&truncated_json, None), "application/json");

        // A full window cut inside a token (a literal, a number's sign,
        // point or exponent, a string escape) is still a JSON prefix.
        for tail in ["tru", "nul", "-", "1.", "1e+", "\"a\\", "\"\\u12"] {
            let mut head = b"[".to_vec();
            while head.len() + tail.len() < HEAD_LEN {
                head.extend_from_slice(b"0, ");
            }
            head.truncate(HEAD_LEN - tail.len());
            if head.ends_with(b"0") {
                head.pop();
                head.push(b' ');
            }
            head.extend_from_slice(tail.as_bytes());
            assert_eq!(head.len(), HEAD_LEN);
            assert_eq!(
                content_type(&head, None),
                "application/json",
                "cut inside {tail:?}"
            );
        }

        // A full window of markdown that opens with a bracket stays text.
        let mut truncated_markdown = b"[fleet-board] plan\n".to_vec();
        truncated_markdown.resize(HEAD_LEN, b'a');
        assert_eq!(
            content_type(&truncated_markdown, None),
            "text/plain; charset=utf-8"
        );
    }

    #[test]
    fn mismatched_declarations_are_rejected() {
        assert_eq!(
            content_type(b"%PDF-1.7", Some("text/plain")),
            "application/octet-stream"
        );
        assert_eq!(
            content_type(b"plain", Some("image/png")),
            "application/octet-stream"
        );
        assert_eq!(
            content_type(b"plain", Some("application/xml")),
            "application/octet-stream"
        );
    }
}
