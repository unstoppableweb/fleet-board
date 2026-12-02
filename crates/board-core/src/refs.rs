//! String references parsed at the protocol edge and resolved by the store.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::board::BoardSlug;
use crate::error::CoreError;
use crate::id::{BoardId, StatusId};
use crate::item::{ItemId, ItemKey};
use crate::status::StatusName;

/// A board named by id or slug.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BoardRef {
    /// Stable board id.
    Id(BoardId),
    /// Normalized board slug.
    Slug(BoardSlug),
}

impl FromStr for BoardRef {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let raw = raw.trim();
        if BoardId::looks_like(raw) {
            raw.parse().map(Self::Id)
        } else {
            BoardSlug::parse(raw).map(Self::Slug)
        }
    }
}

impl fmt::Display for BoardRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => fmt::Display::fmt(id, f),
            Self::Slug(slug) => fmt::Display::fmt(slug, f),
        }
    }
}

/// A status named by id or case-insensitive display name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StatusRef {
    /// Stable status id.
    Id(StatusId),
    /// Case-insensitive status name.
    Name(StatusName),
}

impl FromStr for StatusRef {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let raw = raw.trim();
        if StatusId::looks_like(raw) {
            raw.parse().map(Self::Id)
        } else {
            StatusName::parse(raw).map(Self::Name)
        }
    }
}

impl fmt::Display for StatusRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => fmt::Display::fmt(id, f),
            Self::Name(name) => fmt::Display::fmt(name, f),
        }
    }
}

/// An item named by id, board-local number or board-local key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ItemRef {
    /// Stable task or project id.
    Id(ItemId),
    /// Board-local item number, such as web#42.
    Number(BoardRef, u64),
    /// Board-local key, such as web/release-42.
    Key(BoardRef, ItemKey),
}

impl ItemRef {
    /// Parses #number relative to a default board, when supplied.
    pub fn parse_with_default(
        raw: &str,
        default_board: Option<&BoardRef>,
    ) -> Result<Self, CoreError> {
        let raw = raw.trim();
        if let (Some(rest), Some(board)) = (raw.strip_prefix('#'), default_board) {
            return parse_number(rest).map(|number| Self::Number(board.clone(), number));
        }
        raw.parse()
    }
}

fn parse_number(raw: &str) -> Result<u64, CoreError> {
    match raw.parse::<u64>() {
        Ok(number) if number > 0 => Ok(number),
        _ => Err(CoreError::invalid(
            "item",
            "expected a positive item number",
        )),
    }
}

impl FromStr for ItemRef {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let raw = raw.trim();
        if ItemId::looks_like(raw) {
            return raw.parse().map(Self::Id);
        }
        if let Some((board, number)) = raw.split_once('#') {
            return Ok(Self::Number(board.parse()?, parse_number(number)?));
        }
        if let Some((board, key)) = raw.split_once('/') {
            return Ok(Self::Key(board.parse()?, ItemKey::parse(key)?));
        }
        Err(CoreError::invalid(
            "item",
            "expected tsk_ or prj_ id, <board>#<number> or <board>/<key>",
        ))
    }
}

impl fmt::Display for ItemRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => fmt::Display::fmt(id, f),
            Self::Number(board, number) => write!(f, "{board}#{number}"),
            Self::Key(board, key) => write!(f, "{board}/{key}"),
        }
    }
}

/// A GitHub repository named by its owner and repository name.
///
/// Both components are stored in lowercase because GitHub repository names
/// are case-insensitive.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoRef {
    owner: String,
    repo: String,
}

impl RepoRef {
    /// Parses `owner/repo` and stores its canonical lowercase form.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let Some((owner, repo)) = raw.split_once('/') else {
            return Err(invalid_repo_ref());
        };
        Self::from_parts(owner, repo)
    }

    fn from_parts(owner: &str, repo: &str) -> Result<Self, CoreError> {
        if !valid_github_owner(owner) {
            return Err(CoreError::invalid(
                "repo",
                "owner must contain 1-39 ASCII letters, digits or single hyphens",
            ));
        }
        if !valid_github_repo(repo) {
            return Err(CoreError::invalid(
                "repo",
                "repository must contain 1-100 ASCII letters, digits, '.', '_' or '-' and cannot be '.' or '..'",
            ));
        }
        Ok(Self {
            owner: owner.to_ascii_lowercase(),
            repo: repo.to_ascii_lowercase(),
        })
    }

    /// The canonical, lowercase owner.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// The canonical, lowercase repository name.
    pub fn repo(&self) -> &str {
        &self.repo
    }
}

impl FromStr for RepoRef {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.repo)
    }
}

/// A validated GitHub pull-request reference.
///
/// The owner and repository are canonical lowercase values, and the number is
/// in the range `1..=i32::MAX`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PullRequestRef {
    repo: RepoRef,
    number: u32,
}

impl PullRequestRef {
    /// Parses `owner/repo#number` or a GitHub pull-request URL.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(invalid_pull_request_ref());
        }
        if raw.contains("://") {
            return Self::parse_url(raw);
        }

        let Some((repo, number)) = raw.split_once('#') else {
            return Err(invalid_pull_request_ref());
        };
        if number.contains('#') {
            return Err(invalid_pull_request_ref());
        }
        let repo = RepoRef::parse(repo)?;
        Self::with_number(repo, number)
    }

    fn parse_url(raw: &str) -> Result<Self, CoreError> {
        let Some((scheme, rest)) = raw.split_once("://") else {
            return Err(invalid_pull_request_ref());
        };
        if !scheme.eq_ignore_ascii_case("https") {
            return Err(invalid_pull_request_ref());
        }

        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if !authority.eq_ignore_ascii_case("github.com") {
            return Err(invalid_pull_request_ref());
        }

        let path_and_suffix = rest
            .get(authority_end..)
            .filter(|value| value.starts_with('/'))
            .ok_or_else(invalid_pull_request_ref)?;
        let path_end = path_and_suffix
            .find(['?', '#'])
            .unwrap_or(path_and_suffix.len());
        let path = &path_and_suffix[1..path_end];
        if path.split('/').any(|segment| matches!(segment, "." | "..")) {
            return Err(invalid_pull_request_ref());
        }
        let mut segments = path.split('/');
        let owner = segments.next().ok_or_else(invalid_pull_request_ref)?;
        let repo = segments.next().ok_or_else(invalid_pull_request_ref)?;
        if segments.next() != Some("pull") {
            return Err(invalid_pull_request_ref());
        }
        let number = segments.next().ok_or_else(invalid_pull_request_ref)?;
        let repo = RepoRef::from_parts(owner, repo)?;
        Self::with_number(repo, number)
    }

    fn with_number(repo: RepoRef, raw: &str) -> Result<Self, CoreError> {
        if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid_pull_request_ref());
        }
        let number = raw.parse::<u32>().map_err(|_| invalid_pull_request_ref())?;
        if number == 0 || number > i32::MAX.unsigned_abs() {
            return Err(invalid_pull_request_ref());
        }
        Ok(Self { repo, number })
    }

    /// The canonical, lowercase owner.
    pub fn owner(&self) -> &str {
        self.repo.owner()
    }

    /// The canonical, lowercase repository name.
    pub fn repo(&self) -> &str {
        self.repo.repo()
    }

    /// The pull-request number.
    pub const fn number(&self) -> u32 {
        self.number
    }

    /// The repository containing this pull request.
    pub const fn repository(&self) -> &RepoRef {
        &self.repo
    }

    /// Builds the canonical GitHub URL for this pull request.
    pub fn url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner(),
            self.repo(),
            self.number
        )
    }
}

impl FromStr for PullRequestRef {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl fmt::Display for PullRequestRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.repo, self.number)
    }
}

fn valid_github_owner(owner: &str) -> bool {
    if owner.is_empty() || owner.len() > 39 {
        return false;
    }
    let mut previous_was_hyphen = false;
    owner.bytes().enumerate().all(|(index, byte)| {
        if byte.is_ascii_alphanumeric() {
            previous_was_hyphen = false;
            true
        } else if byte == b'-' && index > 0 && index + 1 < owner.len() && !previous_was_hyphen {
            previous_was_hyphen = true;
            true
        } else {
            false
        }
    })
}

fn valid_github_repo(repo: &str) -> bool {
    !repo.is_empty()
        && repo.len() <= 100
        && repo != "."
        && repo != ".."
        && repo
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn invalid_repo_ref() -> CoreError {
    CoreError::invalid("repo", "expected a valid GitHub owner/repository")
}

fn invalid_pull_request_ref() -> CoreError {
    CoreError::invalid(
        "pull request",
        "expected owner/repo#number or an HTTPS GitHub pull-request URL with a number from 1 to 2147483647",
    )
}

macro_rules! serde_via_str {
    ($type:ty) => {
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    };
}

serde_via_str!(BoardRef);
serde_via_str!(StatusRef);
serde_via_str!(ItemRef);
serde_via_str!(RepoRef);
serde_via_str!(PullRequestRef);

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_board_refs_and_status_refs() {
        let id = BoardId::new();
        assert_eq!(
            id.to_string().parse::<BoardRef>().unwrap(),
            BoardRef::Id(id)
        );
        assert!(matches!(
            "Web-App".parse::<BoardRef>().unwrap(),
            BoardRef::Slug(_)
        ));
        assert!(matches!(
            "In Review".parse::<StatusRef>().unwrap(),
            StatusRef::Name(_)
        ));
        let status = StatusId::new();
        assert_eq!(
            status.to_string().parse::<StatusRef>().unwrap(),
            StatusRef::Id(status)
        );
    }

    #[test]
    fn parses_item_reference_forms() {
        let task = crate::id::TaskId::new();
        let project = crate::id::ProjectId::new();
        assert_eq!(
            task.to_string().parse::<ItemRef>().unwrap(),
            ItemRef::Id(task.into())
        );
        assert_eq!(
            project.to_string().parse::<ItemRef>().unwrap(),
            ItemRef::Id(project.into())
        );
        assert!(matches!(
            "web#42".parse::<ItemRef>().unwrap(),
            ItemRef::Number(_, 42)
        ));
        assert!(matches!(
            "web/fanout/7".parse::<ItemRef>().unwrap(),
            ItemRef::Key(_, _)
        ));
        assert!(
            "web#0"
                .parse::<ItemRef>()
                .unwrap_err()
                .to_string()
                .contains("positive")
        );
        assert!("nonsense".parse::<ItemRef>().is_err());
        let board: BoardRef = "web".parse().unwrap();
        assert_eq!(
            ItemRef::parse_with_default("#3", Some(&board)).unwrap(),
            ItemRef::Number(board, 3)
        );
    }

    #[test]
    fn parses_pull_request_and_repository_references() {
        let cases = [
            (
                "Owner/Repo#123",
                "owner/repo#123",
                "https://github.com/owner/repo/pull/123",
                123,
            ),
            (
                "OWNER/REPO#000123",
                "owner/repo#123",
                "https://github.com/owner/repo/pull/123",
                123,
            ),
            (
                "owner/...#1",
                "owner/...#1",
                "https://github.com/owner/.../pull/1",
                1,
            ),
            (
                "owner/repo#2147483647",
                "owner/repo#2147483647",
                "https://github.com/owner/repo/pull/2147483647",
                2_147_483_647,
            ),
            (
                "https://github.com/Owner/Repo/pull/123/files?diff=split#top",
                "owner/repo#123",
                "https://github.com/owner/repo/pull/123",
                123,
            ),
            (
                "https://GITHUB.COM/Owner/Repo/pull/123",
                "owner/repo#123",
                "https://github.com/owner/repo/pull/123",
                123,
            ),
            (
                "https://github.com/Owner/Repo/pull/123?tab=files",
                "owner/repo#123",
                "https://github.com/owner/repo/pull/123",
                123,
            ),
            (
                "https://github.com/Owner/Repo/pull/123#discussion",
                "owner/repo#123",
                "https://github.com/owner/repo/pull/123",
                123,
            ),
        ];
        for (raw, canonical, url, number) in cases {
            let reference = raw.parse::<PullRequestRef>().unwrap();
            assert_eq!(reference.to_string(), canonical, "input: {raw:?}");
            assert_eq!(reference.url(), url, "input: {raw:?}");
            assert_eq!(reference.number(), number);
            let (expected_owner, expected_repo_number) = canonical.split_once('/').unwrap();
            let (expected_repo, _) = expected_repo_number.split_once('#').unwrap();
            assert_eq!(reference.owner(), expected_owner);
            assert_eq!(reference.repo(), expected_repo);
        }

        let repo = "Owner/Some_Repo.v2".parse::<RepoRef>().unwrap();
        assert_eq!(repo.to_string(), "owner/some_repo.v2");
        assert_eq!(repo.owner(), "owner");
        assert_eq!(repo.repo(), "some_repo.v2");
    }

    #[test]
    fn rejects_invalid_pull_request_reference_forms() {
        let invalid = [
            "",
            "owner/repo",
            "/repo#1",
            "owner/#1",
            "owner/repo#",
            "owner/repo#0",
            "owner/repo#2147483648",
            "owner/repo#4294967296",
            "owner/repo#999999999999999999999999999999999",
            "owner/repo#-1",
            "owner/repo#+1",
            "owner/repo#1x",
            "owner/repo#1#2",
            " owner/repo#1",
            "owner/repo#1 ",
            "owner /repo#1",
            "owner/repo #1",
            "owner/repo#1\t",
            "-owner/repo#1",
            "owner-/repo#1",
            "owner--name/repo#1",
            "owner/repo name#1",
            "owner/..#1",
            "owner/repo#1/files",
            "http://github.com/owner/repo/pull/1",
            "https://github.com.evil/owner/repo/pull/1",
            "https://www.github.com/owner/repo/pull/1",
            "https://github.com./owner/repo/pull/1",
            "https://github.com:443/owner/repo/pull/1",
            "https://github.com:444/owner/repo/pull/1",
            "https://user@github.com/owner/repo/pull/1",
            "https://github.com@evil.example/owner/repo/pull/1",
            "https://example.com/owner/repo/pull/1",
            "https://github.com//repo/pull/1",
            "https://github.com/owner//pull/1",
            "https://github.com/owner/../repo/pull/1",
            "https://github.com/a/./pull/1",
            "https://github.com/owner/repo/pull/1/../files",
            "https://github.com/owner/repo/pull/1 with-space",
            "https://github.com/owner/repo/pull/1?q=with space",
            "https://github.com/owner/repo/pull/1#with space",
            "https://github.com/owner/repo/pull/1/files\0",
            "https://github.com/owner/repo/pull/1?tab=\u{0007}",
            "https://github.com/owner/repo/issues/1",
            "https://github.com/owner/repo/pull/0",
            "https://github.com/owner/repo/pull/2147483648",
            "https://github.com/owner/repo/pull/1x",
        ];
        for raw in invalid {
            assert!(raw.parse::<PullRequestRef>().is_err(), "input: {raw:?}");
        }
    }

    #[test]
    fn validates_github_owner_and_repository_bounds() {
        let owner_39 = format!("{}x", "a".repeat(38));
        let owner_40 = format!("{}x", "a".repeat(39));
        let repo_100 = format!("{}x", "a".repeat(99));
        let repo_101 = format!("{}x", "a".repeat(100));
        assert!(
            format!("{owner_39}/repo#1")
                .parse::<PullRequestRef>()
                .is_ok()
        );
        assert!(
            format!("{owner_40}/repo#1")
                .parse::<PullRequestRef>()
                .is_err()
        );
        assert!(
            format!("owner/{repo_100}#1")
                .parse::<PullRequestRef>()
                .is_ok()
        );
        assert!(
            format!("owner/{repo_101}#1")
                .parse::<PullRequestRef>()
                .is_err()
        );

        let invalid_repos = ["", ".", "..", "a/b", "a b", "é", "a#b"];
        for repo in invalid_repos {
            assert!(
                format!("owner/{repo}").parse::<RepoRef>().is_err(),
                "repo: {repo:?}"
            );
        }
        let invalid_owners = ["", "-owner", "owner-", "two--hyphens", "has space", "é"];
        for owner in invalid_owners {
            assert!(
                format!("{owner}/repo").parse::<RepoRef>().is_err(),
                "owner: {owner:?}"
            );
        }
        assert_eq!("owner/...".parse::<RepoRef>().unwrap().repo(), "...");
        assert!(" owner/repo".parse::<RepoRef>().is_err());
        assert!("owner/repo ".parse::<RepoRef>().is_err());
    }

    #[test]
    fn pull_request_references_serialize_as_canonical_strings() {
        let reference = "https://github.com/Owner/Repo/pull/42/files"
            .parse::<PullRequestRef>()
            .unwrap();
        assert_eq!(
            serde_json::to_string(&reference).unwrap(),
            "\"owner/repo#42\""
        );
        assert_eq!(
            serde_json::from_str::<PullRequestRef>("\"OWNER/REPO#42\"").unwrap(),
            reference
        );
        assert_eq!(
            serde_json::to_string(&reference.repository()).unwrap(),
            "\"owner/repo\""
        );
        assert!(serde_json::from_str::<PullRequestRef>("\"owner/repo#0\"").is_err());
    }

    proptest! {
        #[test]
        fn pull_request_references_round_trip(
            owner in "[A-Za-z0-9][A-Za-z0-9]{0,38}",
            repo in "[A-Za-z0-9][A-Za-z0-9._-]{0,30}",
            number in 1u32..=i32::MAX.unsigned_abs(),
        ) {
            let raw = format!("{owner}/{repo}#{number}");
            let parsed = raw.parse::<PullRequestRef>().unwrap();
            prop_assert_eq!(
                parsed.to_string(),
                format!("{}/{}#{number}", owner.to_ascii_lowercase(), repo.to_ascii_lowercase())
            );
        }

        #[test]
        fn number_refs_round_trip(slug in "[a-z0-9][a-z0-9-]{0,20}", number in 1u64..1_000_000) {
            let raw = format!("{slug}#{number}");
            let reference: ItemRef = raw.parse().unwrap();
            prop_assert_eq!(reference.to_string(), raw);
        }

        #[test]
        fn parsing_never_panics(raw in ".{0,80}") {
            let _ = raw.parse::<BoardRef>();
            let _ = raw.parse::<StatusRef>();
            let _ = raw.parse::<ItemRef>();
            let _ = raw.parse::<RepoRef>();
            let _ = raw.parse::<PullRequestRef>();
        }
    }
}
