//! Serde helpers for wire fields with more than two presence states.

/// Serde adapter for patch fields where absent means "unchanged" and null
/// means "clear".
pub mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// Serializes a nested optional value, preserving an explicit null.
    pub fn serialize<T, S>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        match value {
            None | Some(None) => serializer.serialize_none(),
            Some(Some(value)) => serializer.serialize_some(value),
        }
    }

    /// Deserializes a present value into `Some(Some(value))` or null into
    /// `Some(None)`; use `#[serde(default)]` so an absent field stays `None`.
    pub fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}
