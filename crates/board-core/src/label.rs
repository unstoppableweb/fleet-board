//! Board-scoped labels and validated label references.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;
use crate::id::{BoardId, LabelId};
use crate::limits;
use crate::status::Color;
use crate::text::{multi_line, single_line, validated_string};
use crate::time::Timestamp;

validated_string!(
    /// A label name, preserving display case and comparing through a Unicode lowercase key.
    LabelName
);

impl LabelName {
    /// Parses a label name.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let name = single_line("label name", raw, limits::MAX_LABEL_NAME_LEN)?;
        if name.contains(',') {
            return Err(CoreError::invalid("label name", "must not contain commas"));
        }
        Ok(Self(name))
    }

    /// The Unicode lowercase uniqueness key.
    pub fn fold(&self) -> String {
        self.0.to_lowercase()
    }
}

/// Kinds of items a label may be applied to.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelAppliesTo {
    /// Tasks and projects.
    #[default]
    Any,
    /// Tasks only.
    Task,
    /// Projects only.
    Project,
    /// A value this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl LabelAppliesTo {
    /// Whether this label may be applied to the supplied item kind.
    pub fn accepts(self, kind: crate::item::ItemKind) -> bool {
        matches!(
            (self, kind),
            (
                Self::Any,
                crate::item::ItemKind::Task | crate::item::ItemKind::Project
            ) | (Self::Task, crate::item::ItemKind::Task)
                | (Self::Project, crate::item::ItemKind::Project)
        )
    }
}

/// A label reference by id or by case-insensitive name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LabelRef {
    /// Stable label id.
    Id(LabelId),
    /// Case-insensitive label name.
    Name(LabelName),
}

impl LabelRef {
    /// Parses a label id or a case-insensitive label name.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        raw.parse()
    }
}

impl FromStr for LabelRef {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let raw = raw.trim();
        if LabelId::looks_like(raw) {
            raw.parse().map(Self::Id)
        } else {
            LabelName::parse(raw).map(Self::Name)
        }
    }
}

impl fmt::Display for LabelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => fmt::Display::fmt(id, f),
            Self::Name(name) => fmt::Display::fmt(name, f),
        }
    }
}

impl Serialize for LabelRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for LabelRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A board label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    /// Stable id.
    pub id: LabelId,
    /// Board that owns the label.
    pub board_id: BoardId,
    /// Display name.
    pub name: LabelName,
    /// Optional CSS hex color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Optional markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional exclusive-group label id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<LabelId>,
    /// Item kinds this label accepts.
    #[serde(default)]
    pub applies_to: LabelAppliesTo,
    /// Agent who created the label.
    pub created_by: crate::agent::AgentRef,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last change time.
    pub updated_at: Timestamp,
    /// Increments on every effective label change.
    pub version: u64,
}

/// Small board-view projection used to render cards without per-card reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelCatalogEntry {
    /// Stable id.
    pub id: LabelId,
    /// Display name.
    pub name: LabelName,
    /// Optional CSS hex color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Optional exclusive-group label id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<LabelId>,
}

impl From<&Label> for LabelCatalogEntry {
    fn from(label: &Label) -> Self {
        Self {
            id: label.id,
            name: label.name.clone(),
            color: label.color.clone(),
            group: label.group,
        }
    }
}

/// Validated label creation input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewLabel {
    /// Display name.
    pub name: LabelName,
    /// Optional CSS hex color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Optional markdown description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional exclusive-group label id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<LabelId>,
    /// Item kinds this label accepts.
    #[serde(default)]
    pub applies_to: LabelAppliesTo,
}

impl NewLabel {
    /// Validates description bounds and rejects unknown item kinds.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_description(self.description.as_deref())?;
        if self.applies_to == LabelAppliesTo::Unknown {
            return Err(CoreError::invalid(
                "applies_to",
                "must be any, task or project",
            ));
        }
        Ok(())
    }
}

/// Changes to a board label. An inner `None` clears optional fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelPatch {
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<LabelName>,
    /// New color, or null to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<Option<Color>>,
    /// New description, or null to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Option<String>>,
    /// New exclusive-group label id, or null to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub group: Option<Option<LabelId>>,
    /// New accepted item kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_to: Option<LabelAppliesTo>,
}

impl LabelPatch {
    /// Whether no fields were supplied.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Validates all supplied field values.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_description(self.description.as_ref().and_then(Option::as_deref))?;
        if self.applies_to == Some(LabelAppliesTo::Unknown) {
            return Err(CoreError::invalid(
                "applies_to",
                "must be any, task or project",
            ));
        }
        Ok(())
    }
}

/// Validates a label description: at most 500 characters of markdown.
pub fn validate_description(description: Option<&str>) -> Result<(), CoreError> {
    if let Some(description) = description {
        if description.chars().count() > limits::MAX_LABEL_DESCRIPTION_CHARS {
            return Err(CoreError::invalid(
                "description",
                "must be at most 500 characters",
            ));
        }
        multi_line("description", description, usize::MAX)?;
    }
    Ok(())
}

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(
        clippy::option_option,
        clippy::ref_option,
        reason = "serde distinguishes absent, clear, and set patch values"
    )]
    pub(super) fn serialize<T, S>(
        value: &Option<Option<T>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        T: Serialize,
        S: Serializer,
    {
        value.serialize(serializer)
    }

    #[expect(
        clippy::option_option,
        reason = "serde distinguishes absent, clear, and set patch values"
    )]
    pub(super) fn deserialize<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        T: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_names_are_case_preserving_and_bounded() {
        let name = LabelName::parse(" API Work ").unwrap();
        assert_eq!(name.as_str(), "API Work");
        assert_eq!(name.fold(), "api work");
        assert_eq!(
            LabelName::parse("Bug").unwrap().fold(),
            LabelName::parse("BUG").unwrap().fold()
        );
        assert_eq!(
            LabelName::parse("Ä").unwrap().fold(),
            LabelName::parse("ä").unwrap().fold()
        );
        assert!(LabelName::parse("a,b").is_err());
        assert!(LabelName::parse(&"x".repeat(65)).is_err());
        assert!(LabelName::parse("two\nlines").is_err());
    }

    #[test]
    fn label_refs_round_trip_as_strings() {
        let id = LabelId::new();
        let reference = LabelRef::Id(id);
        assert_eq!(
            serde_json::to_string(&reference).unwrap(),
            format!("\"{id}\"")
        );
        assert_eq!(id.to_string().parse::<LabelRef>().unwrap(), reference);
        assert!(matches!(
            "API".parse::<LabelRef>().unwrap(),
            LabelRef::Name(_)
        ));
    }

    #[test]
    fn new_label_and_patch_validate_limits() {
        let new = NewLabel {
            name: LabelName::parse("bug").unwrap(),
            color: None,
            description: Some("A bug".to_owned()),
            group: None,
            applies_to: LabelAppliesTo::Task,
        };
        assert!(new.validate().is_ok());
        assert!(
            LabelPatch {
                description: Some(Some("x".repeat(501))),
                ..LabelPatch::default()
            }
            .validate()
            .is_err()
        );
        let clear: LabelPatch =
            serde_json::from_value(serde_json::json!({"description":null,"group":null})).unwrap();
        assert_eq!(clear.description, Some(None));
        assert_eq!(clear.group, Some(None));
        let unicode = "界".repeat(500);
        let new = NewLabel {
            name: LabelName::parse("unicode").unwrap(),
            color: None,
            description: Some(unicode),
            group: None,
            applies_to: LabelAppliesTo::Any,
        };
        assert!(new.validate().is_ok());
    }
}
