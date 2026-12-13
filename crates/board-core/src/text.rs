//! Validated string newtypes shared across the model, and the helpers that
//! validate them. Each type deserializes through its validator, so a value
//! of the type is always valid.

use std::fmt;

use crate::error::CoreError;
use crate::limits;

/// Defines a string newtype whose only constructor is `parse`, with
/// `Display`, `AsRef<str>`, `Serialize` (as the string) and a validating
/// `Deserialize`.
macro_rules! validated_string {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// The validated text.
            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Consumes the value, returning the text.
            pub fn into_string(self) -> String {
                self.0
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl std::str::FromStr for $name {
            type Err = $crate::error::CoreError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::parse(s)
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(&self.0)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                Self::parse(&s).map_err(serde::de::Error::custom)
            }
        }
    };
}
pub(crate) use validated_string;

/// Whether `s` contains a control character (newlines included).
pub(crate) fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}

/// Whether a character is a terminal control or a Unicode direction or line control.
#[must_use]
pub fn needs_terminal_escape(character: char) -> bool {
    character.is_control()
        || matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Escapes controls in untrusted text. The caller emits layout newlines separately.
#[must_use]
pub fn escape_terminal_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if needs_terminal_escape(character) {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped
}

/// Validates single-line text: trimmed, non-empty, at most `max_chars`
/// characters, no control characters. Returns the trimmed text.
pub(crate) fn single_line(
    field: &'static str,
    raw: &str,
    max_chars: usize,
) -> Result<String, CoreError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(CoreError::invalid(field, "must not be empty"));
    }
    if s.chars().count() > max_chars {
        return Err(CoreError::invalid(
            field,
            format!("must be at most {max_chars} characters"),
        ));
    }
    if has_control(s) {
        return Err(CoreError::invalid(
            field,
            "must be a single line without control characters",
        ));
    }
    Ok(s.to_owned())
}

/// Validates multi-line text (markdown): at most `max_bytes` bytes, and no
/// control characters other than newline and tab. Empty is allowed.
pub(crate) fn multi_line(
    field: &'static str,
    raw: &str,
    max_bytes: usize,
) -> Result<String, CoreError> {
    if raw.len() > max_bytes {
        return Err(CoreError::invalid(
            field,
            format!("must be at most {max_bytes} bytes"),
        ));
    }
    if raw
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\t' && c != '\r')
    {
        return Err(CoreError::invalid(
            field,
            "must not contain control characters",
        ));
    }
    Ok(raw.to_owned())
}

validated_string!(
    /// A client-chosen key that makes a mutating request safe to retry
    /// (`meta.idempotency_key`, ARCHITECTURE §7). 1–128 printable ASCII
    /// characters without spaces.
    IdempotencyKey
);

impl IdempotencyKey {
    /// Parses an idempotency key.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.is_empty() || raw.len() > limits::MAX_IDEMPOTENCY_KEY_LEN {
            return Err(CoreError::invalid(
                "idempotency_key",
                "must be 1-128 characters",
            ));
        }
        if !raw.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(CoreError::invalid(
                "idempotency_key",
                "must be printable ASCII without spaces",
            ));
        }
        Ok(Self(raw.to_owned()))
    }
}

/// A SHA-256 digest of a request's method and canonical params, as 64
/// lowercase hex characters. Computed by the daemon; stored with idempotent
/// results and task keys so a retry can be told apart from a different
/// request reusing the key.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// Wraps a raw digest.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The raw digest.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parses the hex form.
    pub fn parse_hex(s: &str) -> Result<Self, CoreError> {
        let bad = || CoreError::invalid("fingerprint", "expected 64 hex characters");
        if s.len() != 64 {
            return Err(bad());
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(s.get(i * 2..i * 2 + 2).ok_or_else(bad)?, 16)
                .map_err(|_| bad())?;
        }
        Ok(Self(out))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idempotency_key_is_printable_ascii() {
        assert!(IdempotencyKey::parse("mv-42-review").is_ok());
        assert!(IdempotencyKey::parse("has space").is_err());
        assert!(IdempotencyKey::parse("").is_err());
    }

    #[test]
    fn fingerprint_hex_round_trips() {
        let fp = Fingerprint::from_bytes([0xab; 32]);
        assert_eq!(Fingerprint::parse_hex(&fp.to_string()).unwrap(), fp);
        assert!(Fingerprint::parse_hex("zz").is_err());
    }
}
