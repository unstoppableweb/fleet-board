//! Registered identities and validated agent references.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::CoreError;
use crate::id::AgentId;
use crate::text::validated_string;
use crate::time::Timestamp;

validated_string!(
    /// A normalized agent name: `[a-z0-9][a-z0-9._-]{0,63}`.
    AgentName
);

impl AgentName {
    /// Parses and normalizes an agent name to lowercase ASCII.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        let name = raw.trim().to_ascii_lowercase();
        let valid = !name.is_empty()
            && name.len() <= 64
            && name
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if valid {
            Ok(Self(name))
        } else {
            Err(CoreError::invalid(
                "agent",
                "expected 1-64 ASCII characters matching [a-z0-9][a-z0-9._-]{0,63}",
            ))
        }
    }
}

/// Whether an identity is an automated agent or a human.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    /// An automated or otherwise non-human agent.
    #[default]
    Agent,
    /// A person using the board.
    Human,
    /// A kind this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// The host or harness an agent is using.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    /// Claude Code.
    ClaudeCode,
    /// Codex.
    Codex,
    /// Cursor.
    Cursor,
    /// `OpenCode`.
    Opencode,
    /// Fleet.
    Fleet,
    /// Another known host.
    Other,
    /// A harness this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// Whether an agent may authenticate.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// The agent may authenticate.
    #[default]
    Active,
    /// The agent's token is disabled.
    Disabled,
    /// A state this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// The daemon-derived liveness of a registered identity.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceState {
    /// Seen recently or holding an open stream.
    Active,
    /// No recent request and no open stream.
    Inactive,
    /// Authentication has been disabled.
    Disabled,
    /// The agent's configured expiry has passed.
    Expired,
    /// A state added by a newer protocol version.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

/// The current presence projection for an identity.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Presence {
    /// The state derived by the daemon.
    pub state: PresenceState,
    /// The most recent authenticated request, rounded down to a minute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<Timestamp>,
}

/// A revision within one daemon incarnation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceRev {
    /// Random identifier generated when the daemon starts.
    pub incarnation: String,
    /// Monotonic transition counter within `incarnation`.
    pub counter: u64,
}

/// A registered agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    /// Stable id.
    pub id: AgentId,
    /// Parent agent that registered this delegate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<AgentRef>,
    /// Expiry time, when the identity is temporary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    /// Unique normalized name.
    pub name: AgentName,
    /// Whether this identity belongs to a human or an agent.
    pub kind: AgentKind,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional execution harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
    /// Optional harness-specific reference, such as a session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_ref: Option<String>,
    /// Whether this agent may authenticate.
    #[serde(default)]
    pub state: AgentState,
    /// When the agent was registered.
    pub created_at: Timestamp,
    /// Most recent authenticated activity, when recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<Timestamp>,
    /// Administrator-approved channels; routing visible only to administrator and owner.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery_channels: Vec<crate::DeliveryChannel>,
    /// Read-only delivery summary. The daemon sets it on
    /// agent reads only for the local administrator, the agent itself and an
    /// agent that shares a board with it; the store never stores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<crate::DeliveryReach>,
    /// Delivery lanes and digests (feature `delivery.lanes`); absent means
    /// the default, digests off. Set by the agent itself or the local
    /// administrator.
    #[serde(default, skip_serializing_if = "crate::DeliveryPrefs::is_default")]
    pub delivery_prefs: crate::DeliveryPrefs,
}

/// Input used to register an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAgent {
    /// Unique normalized name.
    pub name: AgentName,
    /// Parent agent lookup for a delegate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<AgentLookup>,
    /// Lifetime in seconds, from 60 seconds through 30 days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
    /// Whether this identity belongs to a human or an agent.
    pub kind: AgentKind,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Optional execution harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<Harness>,
    /// Optional harness-specific reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_ref: Option<String>,
    /// Administrator-approved push channels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivery_channels: Vec<crate::DeliveryChannelRegistration>,
}

impl NewAgent {
    /// Validates fields supplied when registering an agent.
    pub fn validate(self) -> Result<Self, CoreError> {
        if self
            .ttl_secs
            .is_some_and(|ttl| !(60..=2_592_000).contains(&ttl))
        {
            return Err(CoreError::invalid(
                "ttl_secs",
                "must be between 60 and 2592000 seconds",
            ));
        }
        if self.kind == AgentKind::Unknown {
            return Err(CoreError::invalid("kind", "must be a known agent kind"));
        }
        if self.harness == Some(Harness::Unknown) {
            return Err(CoreError::invalid("harness", "must be a known harness"));
        }
        if let Some(display_name) = &self.display_name {
            validate_display_name(display_name)?;
        }
        validate_harness_ref(self.harness_ref.as_deref())?;
        for channel in &self.delivery_channels {
            channel.validate()?;
        }
        if self.delivery_channels.len() > 64 {
            return Err(CoreError::invalid(
                "delivery_channels",
                "at most 64 channels",
            ));
        }
        Ok(self)
    }
}

/// Changes to an agent. An inner `None` clears an optional value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPatch {
    /// New display name, or `Some(None)` to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub display_name: Option<Option<String>>,
    /// New harness, or `Some(None)` to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub harness: Option<Option<Harness>>,
    /// New harness reference, or `Some(None)` to clear it.
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub harness_ref: Option<Option<String>>,
    /// Replace channels atomically; an empty list removes all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_channels: Option<Vec<crate::DeliveryChannelRegistration>>,
    /// Change delivery preferences: each present field replaces that field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_prefs: Option<crate::DeliveryPrefsPatch>,
}

impl AgentPatch {
    /// Whether the patch changes no fields.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Validates profile values supplied in the patch.
    pub fn validate(self) -> Result<Self, CoreError> {
        if self.harness == Some(Some(Harness::Unknown)) {
            return Err(CoreError::invalid("harness", "must be a known harness"));
        }
        if let Some(Some(display_name)) = &self.display_name {
            validate_display_name(display_name)?;
        }
        validate_harness_ref(self.harness_ref.as_ref().and_then(Option::as_deref))?;
        if let Some(channels) = &self.delivery_channels {
            if channels.len() > 64 {
                return Err(CoreError::invalid(
                    "delivery_channels",
                    "at most 64 channels",
                ));
            }
            for channel in channels {
                channel.validate()?;
            }
        }
        Ok(self)
    }
}

/// Validates a harness reference: at most `MAX_HARNESS_REF_BYTES` bytes, no NUL bytes.
pub fn validate_harness_ref(harness_ref: Option<&str>) -> Result<(), CoreError> {
    if harness_ref.is_some_and(|text| text.contains('\0')) {
        return Err(CoreError::invalid(
            "harness_ref",
            "must not contain NUL bytes",
        ));
    }
    if harness_ref.is_some_and(|text| text.len() > crate::limits::MAX_HARNESS_REF_BYTES) {
        return Err(CoreError::invalid(
            "harness_ref",
            "must be at most 1024 bytes",
        ));
    }
    Ok(())
}

/// Validates a display name: 1-80 characters, no control or bidi control characters.
pub fn validate_display_name(display_name: &str) -> Result<(), CoreError> {
    let length = display_name.chars().count();
    if !(1..=80).contains(&length) {
        return Err(CoreError::invalid(
            "display_name",
            "must contain 1-80 characters",
        ));
    }
    if display_name.chars().any(char::is_control) {
        return Err(CoreError::invalid(
            "display_name",
            "must not contain control characters",
        ));
    }
    // A display name shows inside other agents' text (mention chips): a bidi
    // control could reverse or reorder what follows it.
    if display_name.chars().any(is_bidi_control) {
        return Err(CoreError::invalid(
            "display_name",
            "must not contain bidirectional control characters",
        ));
    }
    Ok(())
}

/// The Unicode bidirectional formatting characters: the marks (ALM, LRM,
/// RLM), embeddings and overrides (LRE, RLE, PDF, LRO, RLO) and isolates
/// (LRI, RLI, FSI, PDI).
fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// An id and its denormalized name.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentRef {
    /// Stable id.
    pub id: AgentId,
    /// Current normalized name.
    pub name: AgentName,
    /// Daemon-derived presence; omitted from stored and historical projections.
    /// Accepted and ignored on input, so an owner read from an item can be
    /// passed back as a guard unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<Presence>,
}

/// Visits agent references in a structured JSON value, skipping free-form item
/// field maps. Agent references are objects with a valid agent id and name.
pub fn visit_agent_refs_mut(
    value: &mut serde_json::Value,
    mut visit: impl FnMut(&mut serde_json::Map<String, serde_json::Value>),
) {
    fn walk(
        value: &mut serde_json::Value,
        visit: &mut impl FnMut(&mut serde_json::Map<String, serde_json::Value>),
    ) {
        match value {
            serde_json::Value::Array(values) => {
                for value in values.iter_mut() {
                    walk(value, visit);
                }
            }
            serde_json::Value::Object(object) => {
                let is_agent_ref = object
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
                    && object
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|id| id.parse::<AgentId>().is_ok());
                let is_fields_change =
                    object.get("field").and_then(serde_json::Value::as_str) == Some("fields");
                if is_agent_ref {
                    visit(object);
                }
                for (key, nested) in object.iter_mut() {
                    let is_item_field_map =
                        matches!(key.as_str(), "fields" | "set_fields" | "unset_fields")
                            || (is_fields_change && matches!(key.as_str(), "set" | "unset"));
                    if !is_item_field_map {
                        walk(nested, visit);
                    }
                }
            }
            _ => {}
        }
    }

    walk(value, &mut visit);
}

/// Removes `presence` from every structured agent reference in a JSON tree.
/// Presence is response-only telemetry, so requests (and their idempotency
/// fingerprints) and stored projections never carry it. Free-form item field
/// maps are skipped so user data named `presence` remains unchanged.
pub fn strip_agent_presence(value: &mut serde_json::Value) {
    visit_agent_refs_mut(value, |object| {
        object.remove("presence");
    });
}

impl fmt::Display for AgentRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "@{}", self.name)
    }
}

impl From<&Agent> for AgentRef {
    fn from(agent: &Agent) -> Self {
        Self {
            id: agent.id,
            name: agent.name.clone(),
            presence: None,
        }
    }
}

/// Request actor and attribution identity; credentials never enter wire projections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActorRef {
    /// A registered agent and the credential used to authenticate this request.
    Agent {
        /// Public identity used for attribution.
        agent: AgentRef,
        /// Revalidated inside every write transaction, including self-rotation.
        token_digest: TokenDigest,
    },
    /// The local administrator acting without an agent identity.
    LocalAdmin,
    /// The local administrator attributing a request to an active agent.
    LocalAdminOnBehalfOf {
        /// Identity recorded as the event actor; local-admin authority is retained.
        agent: AgentRef,
    },
}

impl ActorRef {
    /// Returns the agent reference when the event actor is a registered agent.
    pub fn as_agent(&self) -> Option<&AgentRef> {
        match self {
            Self::Agent { agent, .. } | Self::LocalAdminOnBehalfOf { agent } => Some(agent),
            Self::LocalAdmin => None,
        }
    }

    /// Returns the event actor's agent ID, when it has one.
    pub fn id(&self) -> Option<AgentId> {
        self.as_agent().map(|agent| agent.id)
    }

    /// Returns whether this request retains local-administrator authority.
    pub const fn is_local_admin(&self) -> bool {
        matches!(self, Self::LocalAdmin | Self::LocalAdminOnBehalfOf { .. })
    }

    /// Returns whether the local administrator attributed this request to an agent.
    pub const fn is_on_behalf_of(&self) -> bool {
        matches!(self, Self::LocalAdminOnBehalfOf { .. })
    }

    /// Returns the agent name or `local-admin`.
    pub fn name(&self) -> &str {
        match self {
            Self::Agent { agent, .. } | Self::LocalAdminOnBehalfOf { agent } => agent.name.as_str(),
            Self::LocalAdmin => "local-admin",
        }
    }
}

/// An agent named by stable id or normalized name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AgentLookup {
    /// `agt_…`
    Id(AgentId),
    /// `name` or `@name`
    Name(AgentName),
}

impl FromStr for AgentLookup {
    type Err = CoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let value = raw.trim();
        if AgentId::looks_like(value) {
            return value.parse().map(Self::Id);
        }
        let name = value.strip_prefix('@').unwrap_or(value);
        AgentName::parse(name).map(Self::Name)
    }
}

impl fmt::Display for AgentLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => fmt::Display::fmt(id, f),
            Self::Name(name) => write!(f, "@{name}"),
        }
    }
}

impl Serialize for AgentLookup {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for AgentLookup {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A SHA-256 digest of an agent token.
#[derive(Clone, Copy)]
pub struct TokenDigest([u8; 32]);

impl TokenDigest {
    /// Wraps a digest's bytes.
    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The digest bytes.
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for TokenDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenDigest(<redacted>)")
    }
}

impl PartialEq for TokenDigest {
    fn eq(&self, other: &Self) -> bool {
        let mut difference = 0;
        for (left, right) in self.0.iter().zip(other.0.iter()) {
            difference |= std::hint::black_box(*left ^ *right);
        }
        difference == 0
    }
}

impl Eq for TokenDigest {}

impl Hash for TokenDigest {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[expect(
        clippy::option_option,
        clippy::ref_option,
        reason = "serde must preserve absent, clear, and set patch values"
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
        reason = "serde must preserve absent, clear, and set patch values"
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
    fn harness_references_reject_nul() {
        assert!(validate_harness_ref(Some("session\0ref")).is_err());
        assert!(validate_harness_ref(Some("session-ref")).is_ok());
    }

    #[test]
    fn agent_names_normalize_ascii_and_reject_other_spellings() {
        assert_eq!(
            AgentName::parse("  My.Agent_1 ").unwrap().as_str(),
            "my.agent_1"
        );
        let too_long = "a".repeat(65);
        for name in [
            "",
            ".agent",
            "agent name",
            "équipe",
            "-agent",
            too_long.as_str(),
        ] {
            assert!(AgentName::parse(name).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn agent_lookup_accepts_ids_names_and_at_names() {
        let id = AgentId::new();
        assert_eq!(
            id.to_string().parse::<AgentLookup>().unwrap(),
            AgentLookup::Id(id)
        );
        assert_eq!(
            "Agent.Name".parse::<AgentLookup>().unwrap(),
            AgentLookup::Name(AgentName::parse("agent.name").unwrap())
        );
        assert_eq!(
            "@Agent.Name".parse::<AgentLookup>().unwrap(),
            AgentLookup::Name(AgentName::parse("agent.name").unwrap())
        );
    }

    #[test]
    fn agent_patch_distinguishes_absent_and_null_fields() {
        let patch: AgentPatch =
            serde_json::from_value(serde_json::json!({ "display_name": null })).unwrap();
        assert_eq!(patch.display_name, Some(None));
        assert_eq!(patch.harness_ref, None);
        let round_trip = serde_json::to_value(patch).unwrap();
        assert_eq!(round_trip, serde_json::json!({ "display_name": null }));
    }

    #[test]
    fn token_digest_debug_is_redacted_and_bytes_are_available() {
        let digest = TokenDigest::new([0xa5; 32]);
        assert_eq!(digest.as_bytes(), &[0xa5; 32]);
        assert!(!format!("{digest:?}").contains("a5"));
        assert!(format!("{digest:?}").contains("redacted"));
    }

    #[test]
    fn new_agent_and_patch_validate_profile_fields() {
        let new_agent = NewAgent {
            name: AgentName::parse("worker").unwrap(),
            parent: None,
            ttl_secs: None,
            kind: AgentKind::Agent,
            display_name: Some("Build Worker".to_owned()),
            harness: Some(Harness::Codex),
            harness_ref: None,
            delivery_channels: Vec::new(),
        };
        assert!(new_agent.validate().is_ok());
        assert!(
            NewAgent {
                name: AgentName::parse("worker").unwrap(),
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Unknown,
                display_name: None,
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            }
            .validate()
            .is_err()
        );
        assert!(
            NewAgent {
                name: AgentName::parse("worker").unwrap(),
                parent: None,
                ttl_secs: None,
                kind: AgentKind::Agent,
                display_name: Some("line\nbreak".to_owned()),
                harness: None,
                harness_ref: None,
                delivery_channels: Vec::new(),
            }
            .validate()
            .is_err()
        );

        assert!(
            AgentPatch {
                display_name: Some(Some("New name".to_owned())),
                harness: Some(None),
                harness_ref: None,
                delivery_channels: None,
                delivery_prefs: None,
            }
            .validate()
            .is_ok()
        );
        assert!(
            AgentPatch {
                display_name: Some(Some(String::new())),
                ..AgentPatch::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AgentPatch {
                display_name: Some(Some("x".repeat(81))),
                ..AgentPatch::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AgentPatch {
                harness: Some(Some(Harness::Unknown)),
                ..AgentPatch::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            AgentPatch {
                display_name: Some(Some("x".repeat(80))),
                ..AgentPatch::default()
            }
            .validate()
            .is_ok()
        );
        // Bidi controls would reorder the text around a mention chip.
        for name in ["alice\u{202E}", "\u{2066}alice", "a\u{200F}b", "a\u{061C}b"] {
            assert!(
                AgentPatch {
                    display_name: Some(Some(name.to_owned())),
                    ..AgentPatch::default()
                }
                .validate()
                .is_err(),
                "accepted {name:?}"
            );
        }
        // Other format characters (a ZWJ emoji sequence) stay allowed.
        assert!(
            AgentPatch {
                display_name: Some(Some("Builder \u{1F468}\u{200D}\u{1F4BB}".to_owned())),
                ..AgentPatch::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn token_digest_equality_matches_all_bytes() {
        let digest = TokenDigest::new([0x11; 32]);
        assert_eq!(digest, TokenDigest::new([0x11; 32]));
        assert_ne!(digest, TokenDigest::new([0x10; 32]));
        let mut different_last_byte = [0x11; 32];
        different_last_byte[31] = 0x10;
        assert_ne!(digest, TokenDigest::new(different_last_byte));
    }
}
