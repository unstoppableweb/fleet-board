//! Free-form item fields and search filters (`k=v`, `kind=target`). No I/O.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;
use crate::item::{Link, LinkKind, LinkTarget};
use crate::limits;
use crate::text::{single_line, validated_string};

validated_string!(
    /// A field key: `[a-z0-9][a-z0-9._-]{0,63}`.
    FieldKey
);

impl FieldKey {
    /// Parses a field key.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let valid = !raw.is_empty()
            && raw.len() <= limits::MAX_FIELD_KEY_LEN
            && raw
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && raw.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            });
        if valid {
            Ok(Self(raw.to_owned()))
        } else {
            Err(CoreError::invalid(
                "field",
                "keys match [a-z0-9][a-z0-9._-]{0,63}",
            ))
        }
    }
}

validated_string!(
    /// A field value: 1-512 characters on one line.
    FieldValue
);

impl FieldValue {
    /// Parses a field value.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        single_line("field value", raw, limits::MAX_FIELD_VALUE_CHARS).map(Self)
    }
}

/// An item's fields, ordered by key (at most `limits::MAX_ITEM_FIELDS`).
pub type ItemFields = BTreeMap<FieldKey, FieldValue>;

/// Checks a field map's size.
pub fn validate_fields(fields: &ItemFields) -> Result<(), CoreError> {
    if fields.len() > limits::MAX_ITEM_FIELDS {
        return Err(CoreError::invalid("fields", "at most 32 fields per item"));
    }
    Ok(())
}

/// Checks a field patch: bounded, and no key both set and unset.
pub fn validate_field_patch(set: &ItemFields, unset: &BTreeSet<FieldKey>) -> Result<(), CoreError> {
    validate_fields(set)?;
    if unset.len() > limits::MAX_ITEM_FIELDS {
        return Err(CoreError::invalid("unset_fields", "at most 32 keys"));
    }
    if set.keys().any(|key| unset.contains(key)) {
        return Err(CoreError::invalid(
            "fields",
            "a key cannot be both set and unset",
        ));
    }
    Ok(())
}

/// One field's change in an item's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldValueChange {
    /// Previous value; absent when the key was new.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<FieldValue>,
    /// New value.
    pub to: FieldValue,
}

/// An exact field match, `key=value` on the wire and in the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FieldFilter {
    /// Field key.
    pub key: FieldKey,
    /// Exact value.
    pub value: FieldValue,
}

impl FromStr for FieldFilter {
    type Err = CoreError;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (key, value) = raw
            .split_once('=')
            .ok_or_else(|| CoreError::invalid("field", "expected KEY=VALUE"))?;
        Ok(Self {
            key: FieldKey::parse(key)?,
            value: FieldValue::parse(value)?,
        })
    }
}

impl fmt::Display for FieldFilter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}={}", self.key.as_str(), self.value.as_str())
    }
}

impl Serialize for FieldFilter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for FieldFilter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// An exact link match, `kind=target` on the wire and in the CLI (the same
/// canonical spelling history uses).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LinkFilter {
    /// Link kind.
    pub kind: LinkKind,
    /// Exact target.
    pub target: LinkTarget,
}

impl FromStr for LinkFilter {
    type Err = CoreError;
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let link = Link::parse_pair(raw)?;
        Ok(Self {
            kind: link.kind,
            target: link.target,
        })
    }
}

impl fmt::Display for LinkFilter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}={}", self.kind.as_str(), self.target.as_str())
    }
}

impl Serialize for LinkFilter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LinkFilter {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
