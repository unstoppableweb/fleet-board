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

/// Optional project display values. Missing values use client defaults.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAppearance {
    /// A supported Lucide icon name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// An RGB hex color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
}

impl ProjectAppearance {
    /// Validates the item kind and normalizes the chosen color.
    pub fn validate(&mut self, kind: crate::ItemKind) -> Result<(), CoreError> {
        check_kind(kind, self.icon.is_some() || self.color.is_some())?;
        if let Some(icon) = &self.icon {
            validate_icon(icon)?;
        }
        self.color = self.color.take().map(Color::into_rgb);
        Ok(())
    }

    /// The fields and event values that changed.
    pub fn changes(&self, from: &Self) -> [Option<(&'static str, crate::ItemChange)>; 2] {
        [
            (self.icon != from.icon).then(|| {
                (
                    "icon",
                    crate::ItemChange::Icon {
                        from: from.icon.clone(),
                        to: self.icon.clone(),
                    },
                )
            }),
            (self.color != from.color).then(|| {
                (
                    "color",
                    crate::ItemChange::Color {
                        from: from.color.clone(),
                        to: self.color.clone(),
                    },
                )
            }),
        ]
    }
}

/// Project appearance updates. Missing fields keep the value and null clears it.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectAppearancePatch {
    /// New icon name, or null for the default.
    #[serde(
        default,
        with = "crate::input::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<String>"))]
    pub icon: Option<Option<String>>,
    /// New color, or null for the default.
    #[serde(
        default,
        with = "crate::input::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[cfg_attr(feature = "json-schema", schemars(with = "Option<Color>"))]
    pub color: Option<Option<Color>>,
}

impl ProjectAppearancePatch {
    /// Whether the request omits both appearance fields.
    pub fn is_empty(&self) -> bool {
        self.icon.is_none() && self.color.is_none()
    }

    /// Applies the supplied fields after checking the current item kind.
    pub fn apply(self, card: &mut crate::ItemCard) -> Result<(), CoreError> {
        check_kind(card.kind, !self.is_empty())?;
        if let Some(icon) = self.icon {
            if let Some(name) = &icon {
                validate_icon(name)?;
            }
            card.appearance.icon = icon;
        }
        if let Some(color) = self.color {
            card.appearance.color = color.map(Color::into_rgb);
        }
        Ok(())
    }
}

fn check_kind(kind: crate::ItemKind, supplied: bool) -> Result<(), CoreError> {
    if supplied && kind != crate::ItemKind::Project {
        return Err(CoreError::invalid(
            "appearance",
            "icon and color are project-only",
        ));
    }
    Ok(())
}
