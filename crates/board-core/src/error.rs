//! Validation errors raised while turning raw input into core types.

/// A value failed validation. `field` names the input (`title`, `slug`,
/// `labels[2]`, ...) so interfaces can point at it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// The value is malformed or out of bounds.
    #[error("invalid {field}: {reason}")]
    Invalid {
        /// Which input was invalid.
        field: &'static str,
        /// Why, in a short human sentence.
        reason: String,
    },
}

impl CoreError {
    /// Shorthand for [`CoreError::Invalid`].
    pub fn invalid(field: &'static str, reason: impl Into<String>) -> Self {
        Self::Invalid {
            field,
            reason: reason.into(),
        }
    }
}
