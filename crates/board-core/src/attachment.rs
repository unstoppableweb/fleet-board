//! Validated file attachment metadata. Blob contents and storage keys live in
//! the blob store and never cross the wire with this metadata.

use std::{fmt, str::FromStr};

use icu_normalizer::ComposingNormalizerBorrowed;
use icu_properties::{
    CodePointMapData, CodePointSetData,
    props::{DefaultIgnorableCodePoint, GeneralCategory},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{AgentRef, AttachmentId, BoardId, CommentId, CoreError, ItemId, Timestamp};

const MAX_NAME_BYTES: usize = 255;
const MAX_SEGMENTS: usize = 8;

/// The display name of an attachment, including any virtual folders.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachmentName(String);

impl AttachmentName {
    /// Rewrites an upload name into at most eight slash-separated segments.
    /// The result always parses back and sanitises to itself.
    pub fn sanitize(raw: &str) -> Self {
        Self::rewrite(raw, crate::secret::holds_attachment_token)
    }

    fn rewrite(raw: &str, matches_token: fn(&str) -> bool) -> Self {
        let ignorable = CodePointSetData::new::<DefaultIgnorableCodePoint>();
        let cleaned: String = raw
            .chars()
            .filter(|&ch| {
                !ch.is_control() && !is_removed_name_character(ch) && !ignorable.contains(ch)
            })
            .collect();
        let mut parts: Vec<String> = Vec::new();
        for part in cleaned.split(['/', '\\']) {
            let part = trim_segment(part);
            if part.is_empty() {
                continue;
            }
            let prefix = if is_device(part) { "_" } else { "" };
            if parts.len() == MAX_SEGMENTS {
                let last = &mut parts[MAX_SEGMENTS - 1];
                last.push('_');
                last.push_str(prefix);
                last.push_str(part);
            } else {
                parts.push(format!("{prefix}{part}"));
            }
        }
        if parts.is_empty() {
            return Self("attachment".into());
        }
        fit_name(&mut parts);
        for part in &mut parts {
            if !matches_token(part) {
                continue;
            }
            if let Some(index) = part.rfind('_') {
                part.replace_range(index..=index, "-");
                if !matches_token(part) {
                    continue;
                }
            }
            "attachment".clone_into(part);
        }
        let path = parts.join("/");
        if path.len() > MAX_NAME_BYTES
            || parts.iter().any(|part| matches_token(part))
            || matches_token(&path)
        {
            return Self("attachment".into());
        }
        Self(path)
    }

    /// The sanitised name.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The last segment, without any folder names.
    pub fn file_name(&self) -> &str {
        self.0
            .rsplit_once('/')
            .map_or(self.as_str(), |(_, leaf)| leaf)
    }

    /// A portable leaf for saving the downloaded bytes.
    #[must_use]
    pub fn download_name(&self) -> Self {
        let leaf = Self::sanitize(self.file_name());
        if is_portable_leaf(leaf.as_str()) {
            leaf
        } else {
            Self("attachment".into())
        }
    }

    /// The path for a replay lookup under the stored text rule.
    pub fn replay_path(raw: &str) -> Self {
        Self::rewrite(raw, crate::holds_token)
    }

    pub fn legacy_upload_name(raw: &str) -> Self {
        let mut flat = String::new();
        for part in raw.split(['/', '\\']) {
            let segment: String = part
                .chars()
                .filter(|&ch| !ch.is_control() && !is_removed_name_character(ch))
                .collect();
            if !matches!(segment.trim(), "." | "..") {
                flat.push_str(&segment);
            }
        }
        let flat = flat.trim();
        let name = flat[..flat.floor_char_boundary(MAX_NAME_BYTES)].trim_end();
        if name.chars().all(|ch| ch == '.') {
            Self("attachment".into())
        } else {
            Self(name.to_owned())
        }
    }

    /// Consumes this value and returns its sanitised text.
    pub fn into_string(self) -> String {
        self.0
    }
}

fn trim_segment(part: &str) -> &str {
    part.trim_start()
        .trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace())
}

fn is_portable_leaf(leaf: &str) -> bool {
    if !is_portable_spelling(leaf) {
        return false;
    }
    let normalized: String = ComposingNormalizerBorrowed::new_nfkc()
        .normalize_iter(leaf.chars())
        .collect();
    normalized == leaf || is_portable_spelling(&normalized)
}

fn is_portable_spelling(leaf: &str) -> bool {
    let categories = CodePointMapData::<GeneralCategory>::new();
    let visible = leaf.chars().any(|ch| {
        !ch.is_whitespace()
            && !matches!(ch, '\u{2800}' | '\u{fffc}')
            && !matches!(
                categories.get(ch),
                GeneralCategory::Format
                    | GeneralCategory::NonspacingMark
                    | GeneralCategory::EnclosingMark
            )
    });
    let stem = device_stem(leaf);
    visible
        && trim_segment(leaf) == leaf
        && !leaf.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '"' | '<' | '>' | '|' | '?' | '*')
        })
        && !is_device(leaf)
        && !stem.eq_ignore_ascii_case("CONIN$")
        && !stem.eq_ignore_ascii_case("CONOUT$")
}

fn device_stem(part: &str) -> &str {
    part.split_once('.')
        .map_or(part, |(stem, _)| stem)
        .trim_end()
}

fn is_device(part: &str) -> bool {
    let stem = device_stem(part);
    match stem.as_bytes() {
        [prefix @ .., b'1'..=b'9'] => {
            prefix.eq_ignore_ascii_case(b"COM") || prefix.eq_ignore_ascii_case(b"LPT")
        }
        _ => ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|device| stem.eq_ignore_ascii_case(device)),
    }
}

/// Give earlier segments priority, reserving the first character of each
/// remaining segment and the final extension when it fits.
fn fit_name(parts: &mut [String]) {
    let separators = parts.len() - 1;
    if parts.iter().map(String::len).sum::<usize>() + separators <= MAX_NAME_BYTES {
        return;
    }
    let reserved: usize = parts.iter().map(|part| part.ceil_char_boundary(1)).sum();
    let mut extra = MAX_NAME_BYTES - separators - reserved;
    let extension = parts[separators]
        .rfind('.')
        .filter(|&dot| dot > 0)
        .map_or(0, |dot| parts[separators].len() - dot);
    let extension = if extension <= extra { extension } else { 0 };
    extra -= extension;
    for (index, part) in parts.iter_mut().enumerate() {
        let suffix = if index == separators { extension } else { 0 };
        let available = extra + part.ceil_char_boundary(1) + suffix;
        cut_segment(part, available, suffix);
        if is_device(part) {
            part.insert(0, '_');
            cut_segment(part, available, suffix);
        }
        extra = available - part.len();
    }
}

fn cut_segment(part: &mut String, available: usize, suffix: usize) {
    if part.len() <= available {
        return;
    }
    let cut = part.floor_char_boundary(available - suffix);
    part.replace_range(cut..part.len() - suffix, "");
    part.truncate(trim_segment(part).len());
    if part.is_empty() {
        part.push('_');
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

    /// Flat names keep the first release's acceptance rule, which includes
    /// all names written by the stricter flat sanitiser. Never rewrite reads.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        let valid = if value.len() > MAX_NAME_BYTES {
            false
        } else if value.contains('/') {
            Self::rewrite(&value, crate::holds_token).as_str() == value
        } else {
            value.trim() == value
                && !value.chars().all(|ch| ch == '.')
                && !value
                    .chars()
                    .any(|ch| ch == '\\' || ch.is_control() || is_removed_by_first_release(ch))
        };
        if valid {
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

mod wire_name {
    use super::{AttachmentName, Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Fields<Text> {
        name: Text,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<Text>,
    }

    pub(super) fn serialize<S: Serializer>(
        name: &AttachmentName,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Fields {
            name: name.file_name(),
            path: name.as_str().contains('/').then_some(name.as_str()),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AttachmentName, D::Error> {
        let Fields { name, path } = Fields::<AttachmentName>::deserialize(deserializer)?;
        match path {
            Some(path) if path.as_str().contains('/') && path.file_name() == name.as_str() => {
                Ok(path)
            }
            None if !name.as_str().contains('/') => Ok(name),
            _ => Err(serde::de::Error::custom("invalid attachment name and path")),
        }
    }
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
    /// Full display name. The wire carries a flat `name` and an optional full `path`.
    #[serde(flatten, with = "wire_name")]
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

    fn assert_safe_rewrite(case: &str, raw: &str, flat_bytes: usize) {
        let flat = AttachmentName::legacy_upload_name(raw);
        assert_eq!(flat.as_str().len(), flat_bytes);
        assert!(!crate::holds_token(raw));
        assert!(!crate::holds_token(flat.as_str()));
        let stored = AttachmentName::sanitize(raw);
        assert_eq!(
            [
                crate::holds_token(stored.as_str()),
                crate::holds_token(stored.file_name()),
            ],
            [false, false],
            "{case} rewrite must keep the path and leaf token-free"
        );
        let expected_leaf = format!("bat-{}", "a".repeat(52));
        assert_eq!(stored.file_name(), expected_leaf);
        assert_eq!(AttachmentName::sanitize(stored.as_str()), stored);
        assert!(
            stored
                .as_str()
                .parse::<AttachmentName>()
                .is_ok_and(|name| name == stored)
        );
    }

    #[test]
    fn attachment_path_edge_preserves_token_safety() {
        let raw = format!("{}/bat_{}", "x".repeat(198), "a".repeat(53));
        assert_eq!(raw.len(), 256);
        assert_safe_rewrite("255-byte edge", &raw, 255);
        let folder = "x".repeat(196);
        let encoded = format!("{folder}/bat%5F{}", "a".repeat(53));
        assert!(!crate::holds_token(&encoded));
        let safe = AttachmentName::sanitize(&encoded);
        let expected = format!("{folder}/attachment");
        assert_eq!(safe.as_str(), expected);
        assert_eq!(AttachmentName::sanitize(safe.as_str()), safe);
    }

    #[test]
    fn attachment_segment_fold_preserves_token_safety() {
        let raw = format!("{}bat/{}", "x/".repeat(7), "a".repeat(52));
        assert_eq!(raw.len(), 70);
        assert_safe_rewrite("ninth-segment fold", &raw, 62);
        let extra = format!("{raw}.other_name");
        assert!(!crate::holds_token(&extra));
        let safe = AttachmentName::sanitize(&extra);
        assert_eq!(safe.as_str(), "x/x/x/x/x/x/x/attachment");
        assert_eq!(AttachmentName::sanitize(safe.as_str()), safe);
    }

    #[test]
    fn folded_attachment_names_have_stable_segments() {
        let folder = "x/".repeat(7);
        let body = "a".repeat(53);
        let raw = format!("{folder}bat/{body}");
        let leaf = format!("bat-{body}");
        let extra = format!("{raw}.other_name");
        let canonical = [
            (raw, leaf.as_str()),
            (extra, "attachment"),
            (format!("{folder}bat%5F{body}"), "attachment"),
        ]
        .map(|(input, expected)| {
            let stored = AttachmentName::sanitize(&input);
            let path = format!("{folder}{expected}");
            stored.file_name() == expected
                && stored.as_str() == path
                && AttachmentName::sanitize(stored.as_str()) == stored
                && stored.download_name().as_str() == expected
                && stored
                    .as_str()
                    .parse::<AttachmentName>()
                    .is_ok_and(|name| name == stored)
        });
        assert_eq!(
            canonical, [true; 3],
            "fold and fixed segments must give stable leaves and paths"
        );
    }

    #[test]
    fn stored_attachment_paths_decode_verbatim() {
        let segment = format!("bat_{}", "a".repeat(53));
        for path in [format!("{segment}/note"), format!("docs/{segment}")] {
            let wire = serde_json::to_string(&path).unwrap();
            let name: AttachmentName = serde_json::from_str(&wire).unwrap();
            assert_eq!(name.as_str(), path);
        }
    }

    #[test]
    fn attachment_download_names_are_portable() {
        for (stored, expected) in [
            ("docs/Résumé.txt", "Résumé.txt"),
            ("e\u{301}.txt", "e\u{301}.txt"),
            ("CON.txt", "_CON.txt"),
            ("\u{034f}\u{00ad}", "attachment"),
            ("\u{2800}\u{fffc}", "attachment"),
            ("docs/report／notes.txt", "attachment"),
            ("report＼notes.txt", "attachment"),
            ("C:notes.txt", "attachment"),
            ("Ｃ﹕notes.txt", "attachment"),
            ("COM¹.log", "attachment"),
            ("CONOUT$.log", "attachment"),
            ("notes．", "attachment"),
            ("notes?.txt", "attachment"),
        ] {
            let wire = serde_json::to_string(stored).unwrap();
            let decoded: AttachmentName = serde_json::from_str(&wire).unwrap();
            assert_eq!(decoded.as_str(), stored);
            assert_eq!(
                decoded.download_name().as_str(),
                expected,
                "portable download leaf for {stored:?}"
            );
        }
    }

    #[test]
    fn attachment_download_rejects_forbidden_original_characters() {
        for stored in ["<\u{0338}", "a<\u{0338}.txt"] {
            let name: AttachmentName = stored.parse().unwrap();
            assert_eq!(name.as_str(), stored);
            assert_eq!(
                name.download_name().as_str(),
                "attachment",
                "forbidden character in the original download leaf"
            );
        }
    }

    #[test]
    fn attachment_download_rejects_invisible_normalized_leaf() {
        let stored = "\u{ff9e}";
        let name: AttachmentName = stored.parse().unwrap();
        assert_eq!(name.as_str(), stored);
        assert_eq!(
            name.download_name().as_str(),
            "attachment",
            "no visible character in the normalized download leaf"
        );
    }

    #[test]
    fn attachment_name_sanitization_is_a_stable_security_boundary() {
        for legacy in [
            "\u{034f}",
            "CON.txt",
            "Con.tar.gz",
            "trailing.",
            "..hidden...",
            ".config",
            "abcdefghijk",
            "...\u{200b}...",
            "report\u{061c}final\u{2029}.pdf",
            DELETED_ATTACHMENT_NAME,
            &"x".repeat(255),
        ] {
            let decoded = AttachmentName::try_from(legacy.to_owned()).unwrap();
            assert_eq!(decoded.as_str(), legacy);
            let wire = serde_json::to_string(legacy).unwrap();
            assert_eq!(
                serde_json::from_str::<AttachmentName>(&wire).unwrap(),
                decoded
            );
        }
        for hidden in [
            '\u{034f}',
            '\u{ad}',
            '\u{115f}',
            '\u{fe0f}',
            '\u{e0061}',
            '\u{e0100}',
        ] {
            assert_eq!(
                AttachmentName::sanitize(&format!("docs/{hidden}")).as_str(),
                "docs",
                "drop default-ignorable segments U+{:04X}",
                u32::from(hidden)
            );
            assert_eq!(
                AttachmentName::sanitize(&hidden.to_string()).as_str(),
                "attachment"
            );
            assert_eq!(
                AttachmentName::sanitize(&format!("x{hidden}y/z")).as_str(),
                "xy/z"
            );
        }
        assert_eq!(
            AttachmentName::sanitize("e\u{301}.txt").as_str(),
            "e\u{301}.txt"
        );
        let name = AttachmentName::sanitize("  ../reports\\..\\ok\0\u{0085}\u{202e}.pdf  ");
        assert_eq!(name.as_str(), "reports/ok.pdf", "keep the folder separator");
        for (raw, stored) in [
            ("name.txt", "name.txt"),
            ("a/b/name.txt", "a/b/name.txt"),
            ("docs/spec v2.pdf", "docs/spec v2.pdf"),
            ("ü/日本語.txt", "ü/日本語.txt"),
            ("/abs//path.txt", "abs/path.txt"),
            ("../x/../y.txt", "x/y.txt"),
            (r"a\b\c.txt", "a/b/c.txt"),
            ("dir./file .txt . ", "dir/file .txt"),
            ("a/\u{202e}./..\u{200b}/b", "a/b"),
            ("CON/con.txt/Con.tar.gz", "_CON/_con.txt/_Con.tar.gz"),
            (
                "PrN/AUX/NUL.txt/COM1/lpt9.log",
                "_PrN/_AUX/_NUL.txt/_COM1/_lpt9.log",
            ),
            ("COM0/LPT0/CONSOLE/com10", "COM0/LPT0/CONSOLE/com10"),
            ("a/b/c/d/e/f/g/h/i/j.txt", "a/b/c/d/e/f/g/h_i_j.txt"),
            ("///", "attachment"),
            (DELETED_ATTACHMENT_NAME, "deleted-attachment"),
        ] {
            let name = AttachmentName::sanitize(raw);
            assert_eq!(name.as_str(), stored, "{raw:?}");
            assert_eq!(AttachmentName::sanitize(stored), name);
            assert_eq!(stored.parse::<AttachmentName>().unwrap(), name);
        }
        for invalid in [
            "/a",
            "a//b",
            "a/./b",
            "a/../b",
            r"a\b",
            "a/NUL",
            "a/b.",
            "...",
            "",
            " a",
            "a ",
            "a\0b",
            "a/\u{200b}b",
            "a/b/c/d/e/f/g/h/i",
            &"x".repeat(256),
        ] {
            assert!(invalid.parse::<AttachmentName>().is_err(), "{invalid:?}");
        }
        for (raw, stored) in [
            ("x".repeat(300), "x".repeat(255)),
            (
                format!("{}.txt", "x".repeat(300)),
                format!("{}.txt", "x".repeat(251)),
            ),
            (
                format!("dir/{}.txt", "x".repeat(300)),
                format!("dir/{}.txt", "x".repeat(247)),
            ),
            (format!("{}é", "x".repeat(254)), "x".repeat(254)),
            ("🦀".repeat(80), "🦀".repeat(63)),
            (
                format!("{}/🦀.txt", "x".repeat(300)),
                format!("{}/🦀.txt", "x".repeat(246)),
            ),
        ] {
            assert_eq!(AttachmentName::sanitize(&raw).as_str(), stored);
        }
        for stem in ["CONSOLE", "LPT90", "...text", "é. ..text"] {
            let raw = format!("{}/{stem}.txt", "x".repeat(247));
            let name = AttachmentName::sanitize(&raw);
            assert_eq!(name.file_name().rsplit('.').next(), Some("txt"));
            assert!(!is_device(name.file_name()));
            assert_eq!(AttachmentName::sanitize(name.as_str()), name);
        }
        let long = format!("{}/{}.txt", "日".repeat(100), "🦀".repeat(75));
        for left in ' '..='~' {
            for right in ' '..='~' {
                for middle in ["/", "\\", ".", " ", "/CON.txt/", "\0\u{202e}", &long] {
                    let raw = format!("{left}{middle}{right}");
                    let name = AttachmentName::sanitize(&raw);
                    let text = name.as_str();
                    assert_eq!(AttachmentName::sanitize(text), name, "{raw:?}");
                    assert!((1..=255).contains(&text.len()));
                    assert!(!text.contains('\\'));
                    assert!(text.split('/').count() <= 8);
                    for part in text.split('/') {
                        assert!(!matches!(part, "" | "." | ".."));
                        assert!(!part.ends_with(['.', ' ']));
                    }
                }
            }
        }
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
