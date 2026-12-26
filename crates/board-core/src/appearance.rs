//! Shared validation for optional entity appearance.

use serde::{Deserialize, Serialize};

use crate::{Color, CoreError};

/// The icon and color of a board at the time an editor read it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoardAppearance {
    /// The current icon, or none for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The current color, or none for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
}

const ICON_NAMES: &str = "\
    kanban folder box flag target briefcase calendar clipboard-list book-open bookmark library \
    files pencil archive notebook code terminal database cpu cloud settings monitor laptop radio \
    server git-branch workflow braces bug circuit-board tree-pine leaf sun moon mountain flame \
    waves snowflake flower-2 sprout wind bird fish shell cloud-rain star heart zap rocket shield \
    compass anchor gem lightbulb trophy puzzle key music camera map";

/// Accepts only a supported, lowercase Lucide icon name.
pub fn validate_icon(name: &str) -> Result<(), CoreError> {
    if ICON_NAMES.split_ascii_whitespace().any(|icon| icon == name) {
        Ok(())
    } else {
        Err(CoreError::invalid(
            "icon",
            "expected a supported Lucide icon name",
        ))
    }
}
