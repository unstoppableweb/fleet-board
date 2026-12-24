//! Board statuses, separated by item kind.

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::id::{BoardId, StatusId};
use crate::limits;
use crate::text::{single_line, validated_string};

/// Whether a status belongs to tasks or projects.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// A task item.
    #[default]
    Task,
    /// A project item.
    Project,
    /// A kind this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl ItemKind {
    /// Every known kind.
    pub const ALL: [Self; 2] = [Self::Task, Self::Project];

    /// Wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Project => "project",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known item kind.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| CoreError::invalid("kind", "expected task or project"))
    }
}

/// Stable meaning of a status. Unknown future values remain readable.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusCategory {
    /// Not ready to be worked on.
    Backlog,
    /// Ready for a task claim.
    Queued,
    /// Being worked on.
    Active,
    /// Waiting for review.
    Review,
    /// Parked for a reason other than dependencies.
    Blocked,
    /// Finished.
    Done,
    /// A category this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// A status's system-defined role, independent of its display name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusRole {
    /// The protected task status entered through `mark_duplicate`.
    Duplicate,
    /// A role introduced by a newer protocol version.
    #[serde(other)]
    Unknown,
}

impl StatusCategory {
    /// Every known category.
    pub const ALL: [Self; 6] = [
        Self::Backlog,
        Self::Queued,
        Self::Active,
        Self::Review,
        Self::Blocked,
        Self::Done,
    ];

    /// Wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Queued => "queued",
            Self::Active => "active",
            Self::Review => "review",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known status category.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|category| category.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| {
                CoreError::invalid(
                    "category",
                    "expected one of backlog, queued, active, review, blocked, done",
                )
            })
    }
}

validated_string!(
    /// A status name: 1-80 characters on one line.
    StatusName
);

impl StatusName {
    /// Parses a status name.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        single_line("status name", raw, limits::MAX_NAME_LEN).map(Self)
    }

    /// ASCII case-folding key for uniqueness.
    pub fn fold(&self) -> String {
        self.0.to_ascii_lowercase()
    }
}

validated_string!(
    /// A CSS hex color: #rgb or #rrggbb, normalized lowercase.
    Color
);

impl Color {
    /// Expands a short hex color to the six-digit form used for entity appearance.
    #[must_use]
    pub fn into_rgb(self) -> Self {
        if self.0.len() != 4 {
            return self;
        }
        let mut color = String::with_capacity(7);
        color.push('#');
        for digit in self.0.chars().skip(1) {
            color.push(digit);
            color.push(digit);
        }
        Self(color)
    }

    /// Parses a CSS hex color.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let color = raw.trim().to_ascii_lowercase();
        let valid = color.strip_prefix('#').is_some_and(|hex| {
            matches!(hex.len(), 3 | 6) && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if valid {
            Ok(Self(color))
        } else {
            Err(CoreError::invalid("color", "expected #rgb or #rrggbb"))
        }
    }
}

/// A status column for a board and item kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Stable id.
    pub id: StatusId,
    /// Owning board.
    pub board_id: BoardId,
    /// Which items use this status set.
    pub kind: ItemKind,
    /// Optional system-defined status role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<StatusRole>,
    /// Display name, unique case-insensitively within this set.
    pub name: StatusName,
    /// Stable meaning.
    pub category: StatusCategory,
    /// Zero-based position in the status order.
    pub position: u32,
    /// Optional display color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
}

/// The default ordered statuses for one item kind.
pub fn default_statuses(kind: ItemKind) -> Vec<(StatusName, StatusCategory)> {
    let defaults: &[(&str, StatusCategory)] = match kind {
        ItemKind::Task => &[
            ("Backlog", StatusCategory::Backlog),
            ("Queued", StatusCategory::Queued),
            ("In Progress", StatusCategory::Active),
            ("In Review", StatusCategory::Review),
            ("Blocked", StatusCategory::Blocked),
            ("Done", StatusCategory::Done),
        ],
        ItemKind::Project => &[
            ("Planned", StatusCategory::Backlog),
            ("Active", StatusCategory::Active),
            ("In Review", StatusCategory::Review),
            ("Blocked", StatusCategory::Blocked),
            ("Done", StatusCategory::Done),
        ],
        ItemKind::Unknown => &[],
    };
    defaults
        .iter()
        .map(|(name, category)| (StatusName((*name).to_owned()), *category))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_round_trip_and_tolerate_unknown() {
        for category in StatusCategory::ALL {
            let json = serde_json::to_string(&category).unwrap();
            assert_eq!(json, format!("\"{}\"", category.as_str()));
            assert_eq!(
                serde_json::from_str::<StatusCategory>(&json).unwrap(),
                category
            );
        }
        assert_eq!(
            serde_json::from_str::<StatusCategory>("\"someday\"").unwrap(),
            StatusCategory::Unknown
        );
        assert!(StatusCategory::parse("someday").is_err());
    }

    #[test]
    fn colors_are_normalized_hex_only() {
        assert_eq!(Color::parse("#ABC").unwrap().as_str(), "#abc");
        assert!(Color::parse("red").is_err());
        assert!(Color::parse("#abcd").is_err());
    }
}
