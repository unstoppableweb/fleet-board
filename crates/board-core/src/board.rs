//! Boards, their orchestration instructions, and their status sets.

use serde::{Deserialize, Serialize};

use crate::agent::AgentRef;
use crate::appearance::{BoardAppearance, validate_icon};
use crate::conflict::ConflictReason;
use crate::error::CoreError;
use crate::id::BoardId;
use crate::input::{NewStatus, double_option};
use crate::limits;
use crate::status::{Color, Status};
use crate::text::{multi_line, single_line, validated_string};
use crate::time::Timestamp;

/// A viewer's saved order of readable boards.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardOrder {
    /// Stable board IDs in display order.
    pub ids: Vec<BoardId>,
    /// Zero until the viewer saves an order.
    pub revision: i64,
}

/// A member's authority on a board.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardRole {
    /// May manage board structure and membership.
    Admin,
    /// May work on board items.
    #[default]
    Member,
    /// A role added by a newer protocol version; treated as a member.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// Who may move or release owned items on a board.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovePolicy {
    /// Any board member may move items.
    #[default]
    Any,
    /// Only the item's owner and board admins may move or release it.
    Owner,
    /// A policy added by a newer protocol version; treated as `any`.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// A board's estimate scale (as Linear's team setting): which
/// points an item on the board may be estimated at, and their labels.
/// `off` (the default) turns estimates off: a write cannot set one, and
/// text output and the web UI hide stored values (`--json`, MCP and the wire
/// still carry them). A scale change never changes a stored estimate, so a
/// value can be off the current scale: readers show its points.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateScale {
    /// Estimates are off.
    #[default]
    Off,
    /// 1, 2, 4, 8, 16.
    Exponential,
    /// 1, 2, 3, 5, 8.
    Fibonacci,
    /// 1, 2, 3, 4, 5.
    Linear,
    /// XS 1, S 2, M 3, L 5, XL 8.
    Tshirt,
    /// A scale added by a newer protocol version; treated as `off`.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl EstimateScale {
    /// Every scale a board can choose.
    pub const ALL: [Self; 5] = [
        Self::Off,
        Self::Exponential,
        Self::Fibonacci,
        Self::Linear,
        Self::Tshirt,
    ];

    /// The stored and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Exponential => "exponential",
            Self::Fibonacci => "fibonacci",
            Self::Linear => "linear",
            Self::Tshirt => "tshirt",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known scale name.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|scale| scale.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| {
                CoreError::invalid(
                    "estimate_scale",
                    "expected one of off, exponential, fibonacci, linear, tshirt",
                )
            })
    }

    /// Whether estimates are on (`off` and an unknown scale are not).
    pub fn is_on(self) -> bool {
        !self.points().is_empty()
    }

    /// The points a write may set, in order.
    pub fn points(self) -> &'static [u8] {
        match self {
            Self::Off | Self::Unknown => &[],
            Self::Exponential => &[1, 2, 4, 8, 16],
            Self::Fibonacci | Self::Tshirt => &[1, 2, 3, 5, 8],
            Self::Linear => &[1, 2, 3, 4, 5],
        }
    }

    /// Whether a write may set this estimate on the scale.
    pub fn accepts(self, estimate: crate::Estimate) -> bool {
        self.points().contains(&estimate.points())
    }

    /// The label of an estimate: a T-shirt size on that scale, else its
    /// points. A value off the scale shows its points.
    pub fn label(self, estimate: crate::Estimate) -> String {
        let size = match (self, estimate.points()) {
            (Self::Tshirt, 1) => Some("XS"),
            (Self::Tshirt, 2) => Some("S"),
            (Self::Tshirt, 3) => Some("M"),
            (Self::Tshirt, 5) => Some("L"),
            (Self::Tshirt, 8) => Some("XL"),
            _ => None,
        };
        size.map_or_else(|| estimate.to_string(), str::to_owned)
    }
}

/// A structured change to board-level metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", rename_all = "snake_case")]
pub enum BoardChange {
    /// The board's move policy changed.
    MovePolicy { from: MovePolicy, to: MovePolicy },
    /// The board's estimate scale changed. Stored estimates do not change.
    EstimateScale {
        from: EstimateScale,
        to: EstimateScale,
    },
    /// The selected icon changed.
    Icon {
        from: Option<String>,
        to: Option<String>,
    },
    /// The selected color changed.
    Color {
        from: Option<Color>,
        to: Option<Color>,
    },
    /// A change field added by a newer protocol version; its values are
    /// dropped, so a client shows a generic board edit instead of failing.
    #[serde(other)]
    Unknown,
}

validated_string!(
    /// A unique board slug: [a-z0-9][a-z0-9-]{0,39}.
    BoardSlug
);

impl BoardSlug {
    /// Parses and normalizes a board slug to lowercase ASCII.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let slug = raw.trim().to_ascii_lowercase();
        let valid = !slug.is_empty()
            && slug.len() <= limits::MAX_SLUG_LEN
            && slug
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && slug
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(slug))
        } else {
            Err(CoreError::invalid(
                "slug",
                "expected 1-40 characters of a-z, 0-9 and '-', starting with a letter or digit",
            ))
        }
    }
}

validated_string!(
    /// Markdown orchestration instructions, limited to 64 KiB.
    Instructions
);

impl Instructions {
    /// Parses board orchestration instructions.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        multi_line("instructions", raw, limits::MAX_INSTRUCTIONS_BYTES).map(Self)
    }

    /// Empty instructions.
    pub fn empty() -> Self {
        Self(String::new())
    }

    /// These instructions with `addition` appended as a new paragraph: one
    /// blank line between, ending with a single newline. Blank lines at
    /// either end of the addition (lines of only spaces or tabs included),
    /// and at the end of the current text, are dropped; the first real
    /// line keeps its indentation. An addition with nothing but whitespace
    /// is refused, as is a result over the size limit.
    pub fn appended(&self, addition: &str) -> Result<Self, CoreError> {
        let leading_blank: usize = addition
            .split_inclusive('\n')
            .take_while(|line| line.trim().is_empty())
            .map(str::len)
            .sum();
        let addition = addition[leading_blank..].trim_end();
        if addition.trim().is_empty() {
            return Err(CoreError::invalid(
                "append_instructions",
                "must contain text",
            ));
        }
        let current = self.0.trim_end();
        let text = if current.is_empty() {
            format!("{addition}\n")
        } else {
            format!("{current}\n\n{addition}\n")
        };
        Self::parse(&text)
    }
}

impl Default for Instructions {
    fn default() -> Self {
        Self::empty()
    }
}

/// A board and its full orchestration instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    /// Stable id.
    pub id: BoardId,
    /// Unique, normalized short name.
    pub slug: BoardSlug,
    /// Display name.
    pub name: String,
    /// Optional markdown description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Current orchestration instructions.
    #[serde(default)]
    pub instructions: Instructions,
    /// Policy governing moves and releases of owned items.
    #[serde(default)]
    pub move_policy: MovePolicy,
    /// Which estimates items may have; `off` by default.
    #[serde(default)]
    pub estimate_scale: EstimateScale,
    /// Optional icon name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Optional color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Increments when instructions change effectively.
    pub instructions_version: u64,
    /// Increments on every effective board-row change.
    pub version: u64,
    /// The agent that created the board.
    pub created_by: AgentRef,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last board-row change time.
    pub updated_at: Timestamp,
    /// Set on a tombstone: a keyed result's copy of a board that a later
    /// board delete removed. Its text is gone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// The signed-in viewer's role on this board; `None` when not a member or
    /// when the daemon did not populate the field (fall back to `list_members`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_role: Option<BoardRole>,
}

impl Board {
    /// Fields initialized in the board creation event.
    pub fn creation_fields(&self) -> Vec<String> {
        let mut fields = ["slug", "name", "description", "instructions", "move_policy"]
            .map(String::from)
            .to_vec();
        if self.icon.is_some() {
            fields.push("icon".into());
        }
        if self.color.is_some() {
            fields.push("color".into());
        }
        fields
    }

    /// Returns the event-safe board projection, which never contains the
    /// potentially large orchestration instructions text.
    pub fn summary(&self) -> BoardSummary {
        BoardSummary {
            id: self.id,
            slug: self.slug.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            move_policy: self.move_policy,
            estimate_scale: self.estimate_scale,
            icon: self.icon.clone(),
            color: self.color.clone(),
            instructions_version: self.instructions_version,
            version: self.version,
            created_by: self.created_by.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Board metadata suitable for shared events; instructions are re-read by id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSummary {
    /// Stable id.
    pub id: BoardId,
    /// Unique short name.
    pub slug: BoardSlug,
    /// Display name.
    pub name: String,
    /// Optional markdown description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Policy governing moves and releases of owned items.
    #[serde(default)]
    pub move_policy: MovePolicy,
    /// Which estimates items may have; `off` by default.
    #[serde(default)]
    pub estimate_scale: EstimateScale,
    /// Optional icon name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Optional color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Current instructions revision.
    pub instructions_version: u64,
    /// Increments on every effective board-row change.
    pub version: u64,
    /// The agent that created the board.
    pub created_by: AgentRef,
    /// Creation time.
    pub created_at: Timestamp,
    /// Last board-row change time.
    pub updated_at: Timestamp,
}

/// A board and both of its ordered status sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardWithStatuses {
    /// The board metadata and full instructions.
    pub board: Board,
    /// Ordered task statuses.
    pub task_statuses: Vec<Status>,
    /// Ordered project statuses.
    pub project_statuses: Vec<Status>,
}

/// An agent's membership on a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardMember {
    /// Member identity.
    pub agent: AgentRef,
    /// Parent identity when this member is a delegate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<AgentRef>,
    /// When membership began.
    pub joined_at: Timestamp,
    /// Authority granted to this member.
    #[serde(default)]
    pub role: BoardRole,
    /// Read-only delivery summary of the member, with the
    /// same visibility rule as on an agent read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<crate::DeliveryReach>,
}

/// How a board watch notifies its agent.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardWatchLevel {
    /// Notify about newly created items and moves into a done status.
    All,
    /// Notify about newly created items.
    #[default]
    New,
    /// Keep the watch without notifications.
    None,
    /// A level added by a newer protocol version.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl BoardWatchLevel {
    /// Every level accepted from a request.
    pub const ALL: [Self; 3] = [Self::New, Self::All, Self::None];

    /// Stable wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::All => "all",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }

    /// Parses a known board-watch level.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        Self::ALL
            .into_iter()
            .find(|level| level.as_str().eq_ignore_ascii_case(raw.trim()))
            .ok_or_else(|| CoreError::invalid("level", "expected new, all or none"))
    }
}

/// One agent's watch of a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardWatch {
    /// Stable board id.
    pub board_id: BoardId,
    /// Current board slug.
    pub board_slug: BoardSlug,
    /// Notifications selected by this watch.
    pub level: BoardWatchLevel,
}

/// Validated input for board creation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewBoard {
    /// Unique normalized slug.
    pub slug: BoardSlug,
    /// Display name.
    pub name: String,
    /// Optional icon name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Optional color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<Color>,
    /// Optional markdown description.
    #[serde(default)]
    pub description: String,
    /// Initial orchestration instructions.
    #[serde(default)]
    pub instructions: Instructions,
    /// Initial task statuses, in order; absence uses task defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_statuses: Option<Vec<NewStatus>>,
    /// Initial project statuses, in order; absence uses project defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_statuses: Option<Vec<NewStatus>>,
}

impl NewBoard {
    /// Validates all supplied board fields and status lists.
    pub fn validate(&self) -> Result<(), CoreError> {
        validate_board_name(&self.name)?;
        if let Some(icon) = &self.icon {
            validate_icon(icon)?;
        }
        validate_board_description(&self.description)?;
        validate_statuses("task_statuses", self.task_statuses.as_deref())?;
        validate_statuses("project_statuses", self.project_statuses.as_deref())
    }
}

/// Changes to a board. Missing fields are left unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPatch {
    /// New slug.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<BoardSlug>,
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New instructions; the empty string clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Instructions>,
    /// New move policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_policy: Option<MovePolicy>,
    /// New estimate scale. Stored estimates do not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate_scale: Option<EstimateScale>,
    /// New icon. Null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub icon: Option<Option<String>>,
    /// New color. Null clears it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub color: Option<Option<Color>>,
    /// Text to append to the current instructions as a new paragraph, in
    /// the write transaction (see [`Instructions::appended`]). Exclusive with
    /// `instructions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_instructions: Option<String>,
    /// Applies the patch only while the instructions are at this version,
    /// so an editor's read-modify-write can't lose a concurrent edit.
    /// Requires `instructions` or `append_instructions`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_instructions_version: Option<u64>,
    /// Matches both the current icon and the current color before applying the patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_appearance: Option<BoardAppearance>,
}

impl BoardPatch {
    /// Whether no fields were supplied.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Compares appearance inside the transaction that applies the patch.
    pub fn check_appearance(&self, board: &Board) -> Result<(), ConflictReason> {
        if let Some(expected) = &self.if_appearance
            && (expected.icon != board.icon
                || expected.color.clone().map(Color::into_rgb) != board.color)
        {
            return Err(ConflictReason::BoardAppearanceMismatch);
        }
        Ok(())
    }

    /// Validates every supplied field.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.if_appearance.is_some() && self.icon.is_none() && self.color.is_none() {
            return Err(CoreError::invalid(
                "if_appearance",
                "requires icon or color",
            ));
        }
        if self.instructions.is_some() && self.append_instructions.is_some() {
            return Err(CoreError::invalid(
                "append_instructions",
                "cannot be combined with instructions",
            ));
        }
        if self.if_instructions_version.is_some()
            && self.instructions.is_none()
            && self.append_instructions.is_none()
        {
            return Err(CoreError::invalid(
                "if_instructions_version",
                "requires instructions or append_instructions",
            ));
        }
        if let Some(addition) = &self.append_instructions
            && addition.trim().is_empty()
        {
            return Err(CoreError::invalid(
                "append_instructions",
                "must contain text",
            ));
        }
        if let Some(name) = &self.name {
            validate_board_name(name)?;
        }
        if let Some(description) = &self.description {
            validate_board_description(description)?;
        }
        if self.move_policy == Some(MovePolicy::Unknown) {
            return Err(CoreError::invalid("move_policy", "must be any or owner"));
        }
        if self.estimate_scale == Some(EstimateScale::Unknown) {
            return Err(CoreError::invalid(
                "estimate_scale",
                "must be off, exponential, fibonacci, linear or tshirt",
            ));
        }
        if let Some(Some(icon)) = &self.icon {
            validate_icon(icon)?;
        }
        Ok(())
    }
}

/// Validates a board display name: 1-80 characters on one line.
pub fn validate_board_name(name: &str) -> Result<(), CoreError> {
    single_line("name", name, limits::MAX_NAME_LEN).map(|_| ())
}

/// Validates a board description: markdown up to 4 KiB.
pub fn validate_board_description(description: &str) -> Result<(), CoreError> {
    multi_line(
        "description",
        description,
        limits::MAX_BOARD_DESCRIPTION_BYTES,
    )
    .map(|_| ())
}

/// Checks the size of a status list: 1 to `MAX_STATUSES`.
pub fn validate_status_count(field: &'static str, count: usize) -> Result<(), CoreError> {
    if count == 0 || count > limits::MAX_STATUSES {
        return Err(CoreError::invalid(field, "must contain 1 to 32 statuses"));
    }
    Ok(())
}

fn validate_statuses(field: &'static str, statuses: Option<&[NewStatus]>) -> Result<(), CoreError> {
    let Some(statuses) = statuses else {
        return Ok(());
    };
    validate_status_count(field, statuses.len())?;
    let mut names = std::collections::HashSet::new();
    if statuses
        .iter()
        .any(|status| !names.insert(status.name.fold()))
    {
        return Err(CoreError::invalid(field, "status names must be unique"));
    }
    if statuses
        .iter()
        .any(|status| status.category == crate::status::StatusCategory::Unknown)
    {
        return Err(CoreError::invalid(field, "status categories must be known"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_slug_is_normalized_and_bounded() {
        assert_eq!(BoardSlug::parse(" Web-App ").unwrap().as_str(), "web-app");
        for invalid in ["", "-web", "web app", "a".repeat(41).as_str()] {
            assert!(BoardSlug::parse(invalid).is_err());
        }
    }

    #[test]
    fn unknown_board_change_fields_are_forward_compatible() {
        let change = serde_json::from_value::<BoardChange>(serde_json::json!({
            "field": "future_board_field",
            "value": "ignored"
        }));
        assert_eq!(change.unwrap(), BoardChange::Unknown);
    }

    #[test]
    fn instructions_are_bounded_and_allow_empty_markdown() {
        assert!(Instructions::parse("").is_ok());
        assert!(Instructions::parse("# workflow\n\nclaim before editing").is_ok());
        assert!(Instructions::parse(&"x".repeat(64 * 1024 + 1)).is_err());
    }

    #[test]
    fn summary_never_contains_instructions() {
        let board = Board {
            estimate_scale: crate::EstimateScale::default(),
            icon: None,
            color: None,
            id: BoardId::new(),
            slug: BoardSlug::parse("web").unwrap(),
            name: "Web".to_owned(),
            description: String::new(),
            instructions: Instructions::parse("secret process text").unwrap(),
            move_policy: MovePolicy::Any,
            instructions_version: 4,
            version: 4,
            created_by: AgentRef {
                id: crate::id::AgentId::new(),
                name: crate::agent::AgentName::parse("worker").unwrap(),
                presence: None,
            },
            created_at: Timestamp(1),
            updated_at: Timestamp(2),
            deleted: false,
            viewer_role: None,
        };
        let summary = serde_json::to_value(board.summary()).unwrap();
        assert!(summary.get("instructions").is_none());
        assert_eq!(summary["instructions_version"], 4);
    }
}
