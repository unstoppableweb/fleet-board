//! Validated file attachment metadata. Blob contents and storage keys live in
//! the blob store and never cross the wire with this metadata.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{AgentRef, AttachmentId, BoardId, CommentId, CoreError, ItemId, Timestamp};

/// A sanitised file name safe to display or use in a download header.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachmentName(String);

impl AttachmentName {
    /// Removes controls, bidi, zero-width and format characters, separators
    /// and `.`/`..` segments, then trims and truncates the result. This
    /// function always returns a name, and the name it returns sanitises to
    /// itself, so it always parses back (`TryFrom`, serde): nothing written
    /// can become unreadable.
    pub fn sanitize(raw: &str) -> Self {
        Self(sanitize_with(raw, is_removed_name_character))
    }

    /// The sanitised name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consumes this value and returns its sanitised text.
    pub fn into_string(self) -> String {
        self.0
    }
}

/// The sanitiser, given which characters it removes besides controls.
fn sanitize_with(raw: &str, removed: fn(char) -> bool) -> String {
    let mut flattened = String::with_capacity(raw.len().min(255));
    let mut segment = String::new();
    for character in raw.chars() {
        if character == '/' || character == '\\' {
            keep_segment(&segment, &mut flattened);
            segment.clear();
        } else if !character.is_control() && !removed(character) {
            segment.push(character);
        }
    }
    keep_segment(&segment, &mut flattened);

    // Truncate, then trim again: a cut can end on whitespace.
    let mut name = String::with_capacity(flattened.len().min(255));
    let mut bytes = 0;
    for character in flattened.trim().chars() {
        let character_bytes = character.len_utf8();
        if bytes + character_bytes > 255 {
            break;
        }
        name.push(character);
        bytes += character_bytes;
    }
    let name = name.trim_end();
    // A name of dots alone (`..`, `...`) reads as a path, not a file.
    if name.is_empty() || name.chars().all(|character| character == '.') {
        return "attachment".to_owned();
    }
    name.to_owned()
}

/// Appends a path segment unless it is `.` or `..`: those are path steps,
/// never names, and joining the rest must not rebuild one (`./.` would
/// otherwise become `..`).
fn keep_segment(segment: &str, flattened: &mut String) {
    if !matches!(segment.trim(), "." | "..") {
        flattened.push_str(segment);
    }
}

/// The bidi controls the first release's sanitiser removed. Names stored
/// then may still hold the characters added since (zero-width and format
/// characters, U+061C, U+2028/U+2029), and must still decode.
fn is_removed_by_first_release(character: char) -> bool {
    matches!(
        character,
        '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

fn is_removed_name_character(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

impl TryFrom<String> for AttachmentName {
    type Error = CoreError;

    /// Accepts a name either sanitiser leaves unchanged: today's, or the
    /// first release's, whose stored names (rows, event and result payloads)
    /// must keep decoding after the stricter character set.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if sanitize_with(&value, is_removed_name_character) == value
            || sanitize_with(&value, is_removed_by_first_release) == value
        {
            Ok(Self(value))
        } else {
            Err(CoreError::invalid(
                "attachment_name",
                "must already be sanitised",
            ))
        }
    }
}

impl FromStr for AttachmentName {
    type Err = CoreError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.to_owned())
    }
}

impl fmt::Display for AttachmentName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for AttachmentName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for AttachmentName {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AttachmentName {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_from(value).map_err(serde::de::Error::custom)
    }
}

/// A lower-case MIME type and subtype.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentType(String);

impl ContentType {
    /// Parses a lower-case ASCII `type/subtype` token of at most 127 bytes.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.len() > 127 {
            return Err(CoreError::invalid(
                "content_type",
                "must be at most 127 bytes",
            ));
        }
        let Some((kind, subtype)) = raw.split_once('/') else {
            return Err(CoreError::invalid(
                "content_type",
                "must contain a type and subtype",
            ));
        };
        if !is_mime_token(kind) || !is_mime_token(subtype) || subtype.contains('/') {
            return Err(CoreError::invalid(
                "content_type",
                "must be a lower-case ASCII type/subtype token",
            ));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The MIME type.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_mime_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'!' | b'#'..=b'$' | b'%' | b'&' | b'\'' | b'*' | b'+'
                    | b'-'..=b'.' | b'^' | b'_' | b'`' | b'|' | b'~')
        })
}

impl TryFrom<String> for ContentType {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl FromStr for ContentType {
    type Err = CoreError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for ContentType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ContentType {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for ContentType {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ContentType {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// A 64-character lower-case hexadecimal SHA-256 digest.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256Hex(String);

impl Sha256Hex {
    /// Parses a lower-case SHA-256 hexadecimal value.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.len() != 64
            || !raw
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(CoreError::invalid(
                "sha256",
                "expected 64 lower-case hexadecimal characters",
            ));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The hexadecimal digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for Sha256Hex {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl FromStr for Sha256Hex {
    type Err = CoreError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

impl fmt::Display for Sha256Hex {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for Sha256Hex {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Serialize for Sha256Hex {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Sha256Hex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(&value).map_err(serde::de::Error::custom)
    }
}

/// A backend-neutral content-addressed blob reference used by the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobDigest {
    /// Opaque key in the blob store.
    pub key: String,
    /// Number of bytes in the blob.
    pub size: u64,
    /// Content digest.
    pub sha256: Sha256Hex,
}

/// Public metadata for a file attached to an item or comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// Stable attachment id.
    pub id: AttachmentId,
    /// Board containing the attachment.
    pub board_id: BoardId,
    /// Item containing the attachment.
    pub item_id: ItemId,
    /// Comment containing the attachment, when attached to a comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment_id: Option<CommentId>,
    /// Sanitised display name.
    pub name: AttachmentName,
    /// Size in bytes.
    pub size: u64,
    /// Validated MIME type.
    pub content_type: ContentType,
    /// SHA-256 of the contents.
    pub sha256: Sha256Hex,
    /// Agent who uploaded the file, with their display name at upload time.
    pub uploader: AgentRef,
    /// Time the attachment was recorded.
    pub created_at: Timestamp,
}

/// The name that replaces a removed attachment's after a parent delete.
pub const DELETED_ATTACHMENT_NAME: &str = "deleted-attachment";
/// The declared type that replaces a removed attachment's.
pub const DELETED_ATTACHMENT_TYPE: &str = "application/octet-stream";
/// The hash that replaces a removed attachment's.
pub const DELETED_ATTACHMENT_SHA256: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

impl Attachment {
    /// Replaces the metadata that the user chose or that comes from the
    /// file (name, declared type, hash). Id, board, item, comment, size,
    /// uploader and time stay.
    pub fn redact_file_metadata(&mut self) {
        self.name = AttachmentName::sanitize(DELETED_ATTACHMENT_NAME);
        self.content_type = ContentType(DELETED_ATTACHMENT_TYPE.to_owned());
        self.sha256 = Sha256Hex(DELETED_ATTACHMENT_SHA256.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_name_sanitization_is_a_stable_security_boundary() {
        let name = AttachmentName::sanitize("  ../reports\\..\\ok\0\u{0085}\u{202e}.pdf  ");
        assert_eq!(name.as_str(), "reportsok.pdf");
        assert_eq!(
            AttachmentName::sanitize(
                "left\u{061c}\u{200b}\u{200c}\u{200d}\u{2060}\u{2061}\u{2062}\u{2063}\u{2064}\u{feff}\u{2028}\u{2029}right"
            )
            .as_str(),
            "leftright"
        );
        assert_eq!(AttachmentName::sanitize(name.as_str()), name);
        assert_eq!(AttachmentName::sanitize("../../").as_str(), "attachment");
        assert_eq!(
            AttachmentName::sanitize("x".repeat(256).as_str())
                .as_str()
                .len(),
            255
        );
        // Joining the kept segments never rebuilds a path step, and a cut
        // that ends on whitespace is trimmed again.
        assert_eq!(AttachmentName::sanitize("./.").as_str(), "attachment");
        assert_eq!(AttachmentName::sanitize(".\\.").as_str(), "attachment");
        assert_eq!(AttachmentName::sanitize("...").as_str(), "attachment");
        let cut = format!("{} tail", "x".repeat(254));
        assert_eq!(AttachmentName::sanitize(&cut).as_str(), "x".repeat(254));
        // Whatever sanitising returns parses back, so a stored name always reads.
        for raw in [
            "./.",
            ".\\.",
            "a/./b",
            " . /.. / x ",
            "..\u{202e}..",
            "left\u{061c}\u{200b}\u{200c}\u{200d}\u{2060}\u{2061}\u{2062}\u{2063}\u{2064}\u{feff}\u{2028}\u{2029}right",
            cut.as_str(),
            "\u{0}",
            "€".repeat(100).as_str(),
        ] {
            let name = AttachmentName::sanitize(raw);
            assert_eq!(
                AttachmentName::try_from(name.as_str().to_owned()).ok(),
                Some(name)
            );
        }
        // A name stored by the first release keeps decoding after the stricter
        // character set, while a new upload of it is cleaned.
        let legacy = "report\u{200b}final\u{2028}.pdf";
        assert_eq!(
            AttachmentName::try_from(legacy.to_owned())
                .ok()
                .map(AttachmentName::into_string),
            Some(legacy.to_owned())
        );
        assert!(
            serde_json::from_value::<AttachmentName>(serde_json::Value::String(legacy.to_owned()))
                .is_ok()
        );
        assert_eq!(AttachmentName::sanitize(legacy).as_str(), "reportfinal.pdf");
        // Neither rule admits what the first release already refused.
        assert!(AttachmentName::try_from("a\u{202e}b".to_owned()).is_err());
        assert!(serde_json::from_str::<AttachmentName>(r#""../unsafe""#).is_err());
        assert_eq!(
            serde_json::from_str::<AttachmentName>(r#""safe.pdf""#)
                .unwrap()
                .as_str(),
            "safe.pdf"
        );
    }

    #[test]
    fn content_types_and_digests_require_canonical_text() {
        assert!(ContentType::parse("application/pdf").is_ok());
        assert!(ContentType::parse("Application/pdf").is_err());
        assert!(ContentType::parse("text/plain; charset=utf-8").is_err());
        assert!(Sha256Hex::parse(&"a".repeat(64)).is_ok());
        assert!(Sha256Hex::parse(&"A".repeat(64)).is_err());
    }
}
