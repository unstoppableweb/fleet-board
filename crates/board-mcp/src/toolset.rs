//! Toolsets: which tools a server lists (ADR 0002, "Toolsets").
//!
//! A toolset only filters what is listed. It grants nothing: the daemon
//! authorizes every call exactly as it authorizes the RPC.

use std::fmt;
use std::str::FromStr;

/// One named group of tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Toolset {
    /// Boards, items, claims, owners, subscribers, waiting, comments, the
    /// inbox, cursors and the inline waits. The default.
    Core,
    /// Less frequent item operations: deletes, relations, revisions, activity,
    /// mentions, attachment metadata, board watches and moving between boards.
    Items,
    /// Board, member, status and label administration.
    BoardAdmin,
    /// Agent directory, presence, the caller's display name, settings and the
    /// daemon status.
    Agents,
}

impl Toolset {
    /// Every toolset, in listing order.
    pub const ALL: [Self; 4] = [Self::Core, Self::Items, Self::BoardAdmin, Self::Agents];

    /// The name used in `--toolsets` and `?toolsets=`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Items => "items",
            Self::BoardAdmin => "board_admin",
            Self::Agents => "agents",
        }
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

impl fmt::Display for Toolset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// An unknown toolset name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown toolset `{0}`; expected core, items, board_admin or agents")]
pub struct UnknownToolset(pub String);

impl FromStr for Toolset {
    type Err = UnknownToolset;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|toolset| toolset.name() == raw.trim())
            .ok_or_else(|| UnknownToolset(raw.trim().to_owned()))
    }
}

/// A set of toolsets. The default is `core` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Toolsets(u8);

impl Toolsets {
    /// Only the `core` toolset.
    pub const CORE: Self = Self(Toolset::Core.bit());

    /// Every toolset.
    pub const ALL: Self = Self(
        Toolset::Core.bit()
            | Toolset::Items.bit()
            | Toolset::BoardAdmin.bit()
            | Toolset::Agents.bit(),
    );

    /// Whether `toolset` is in the set.
    pub const fn contains(self, toolset: Toolset) -> bool {
        self.0 & toolset.bit() != 0
    }

    /// The members, in listing order.
    pub fn iter(self) -> impl Iterator<Item = Toolset> {
        Toolset::ALL
            .into_iter()
            .filter(move |toolset| self.contains(*toolset))
    }
}

impl Default for Toolsets {
    fn default() -> Self {
        Self::CORE
    }
}

impl FromIterator<Toolset> for Toolsets {
    fn from_iter<I: IntoIterator<Item = Toolset>>(toolsets: I) -> Self {
        Self(
            toolsets
                .into_iter()
                .fold(0, |bits, toolset| bits | toolset.bit()),
        )
    }
}

impl FromStr for Toolsets {
    type Err = UnknownToolset;

    /// Parses a comma-separated list, such as `core,board_admin`. An empty
    /// list is the default (`core`); `all` names every toolset.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let mut names = raw
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .peekable();
        if names.peek().is_none() {
            return Ok(Self::default());
        }
        names
            .map(|name| {
                if name == "all" {
                    Ok(Self::ALL)
                } else {
                    name.parse::<Toolset>().map(|toolset| Self(toolset.bit()))
                }
            })
            .try_fold(Self(0), |set, parsed| parsed.map(|one| Self(set.0 | one.0)))
    }
}

impl fmt::Display for Toolsets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<_> = self.iter().map(Toolset::name).collect();
        f.write_str(&names.join(","))
    }
}
