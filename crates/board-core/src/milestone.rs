//! Project-scoped milestones and progress counters.

use serde::{Deserialize, Serialize};

use crate::{
    error::CoreError,
    id::{MilestoneId, ProjectId},
    limits,
    text::{single_line, validated_string},
};

validated_string!(MilestoneName);

impl MilestoneName {
    /// Parses a trimmed single-line milestone name.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        single_line("milestone name", raw, limits::MAX_MILESTONE_NAME_LEN).map(Self)
    }

    /// ASCII lowercase uniqueness key.
    #[must_use]
    pub fn fold(&self) -> String {
        self.0.to_ascii_lowercase()
    }
}

/// Ordered milestone definition belonging to a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMilestone {
    pub id: MilestoneId,
    pub project_id: ProjectId,
    pub name: MilestoneName,
    pub position: u64,
}

/// Compact milestone reference projected onto task cards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneRef {
    pub id: MilestoneId,
    pub name: MilestoneName,
}

/// Live task counts for one milestone bucket or unassigned tasks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneCounts {
    pub scope: u64,
    pub started: u64,
    pub completed: u64,
}

/// One milestone paired with its live task counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneRow {
    pub milestone: ProjectMilestone,
    pub counts: MilestoneCounts,
}

/// All milestones of a project in display order plus unassigned counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneCatalog {
    pub milestones: Vec<MilestoneRow>,
    pub unassigned: MilestoneCounts,
}
