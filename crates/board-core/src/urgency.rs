//! Typed delivery urgency: who a notice is for and how soon
//! it should reach them.
//!
//! [`classify`] is a pure table. In shadow mode (PR 1) the store records its
//! answer on every message and in every delivery payload, but delivery timing
//! does not change: every row stays in the channel's one lane.

use serde::{Deserialize, Serialize};

use crate::{
    AgentId, CoreError, Timestamp,
    inbox::{Message, MessageKind, Topic},
    status::StatusCategory,
};

/// How soon a notice should reach its recipient.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    /// An action item: deliver at once.
    Immediate,
    /// Routine progress: may wait for the recipient's next digest.
    Digest,
    /// An urgency this build does not know.
    #[serde(other)]
    Unknown,
}

impl Urgency {
    /// Stable wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "immediate",
            Self::Digest => "digest",
            Self::Unknown => "unknown",
        }
    }
}

/// Why a recipient gets a notice: their relation to its item or board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipientRole {
    /// The item's owner (unchanged by the event).
    Owner,
    /// The agent that became the item's owner.
    NewOwner,
    /// The agent that stopped being the item's owner.
    PreviousOwner,
    /// A subscriber of the item, or a watcher of the board.
    Subscriber,
    /// A participant of a comment thread, or the author of a reacted comment.
    Participant,
    /// An agent named in an item's title, description or comment.
    Mentioned,
    /// The agent an item waits (or waited) on.
    WaitedOn,
    /// The agent that asked the question of an answered wait.
    Asker,
    /// A board member (join, removal, role and instruction notices).
    Member,
    /// The escalation agent of a delivery channel.
    Escalation,
    /// The recipient of a direct message.
    Direct,
    /// A role this build does not know.
    #[serde(other)]
    Unknown,
}

impl RecipientRole {
    /// Stable wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::NewOwner => "new_owner",
            Self::PreviousOwner => "previous_owner",
            Self::Subscriber => "subscriber",
            Self::Participant => "participant",
            Self::Mentioned => "mentioned",
            Self::WaitedOn => "waited_on",
            Self::Asker => "asker",
            Self::Member => "member",
            Self::Escalation => "escalation",
            Self::Direct => "direct",
            Self::Unknown => "unknown",
        }
    }

    /// Tie-break order when two roles classify the same: a lower number is
    /// the closer relation to the item.
    const fn precedence(self) -> u8 {
        match self {
            Self::Direct => 0,
            Self::Escalation => 1,
            Self::Mentioned => 2,
            Self::WaitedOn => 3,
            Self::Asker => 4,
            Self::NewOwner => 5,
            Self::Owner => 6,
            Self::Member => 7,
            Self::Participant => 8,
            Self::PreviousOwner => 9,
            Self::Subscriber => 10,
            Self::Unknown => 11,
        }
    }

    /// The most urgent of the roles one recipient holds for a `topic` notice:
    /// a role that classifies [`Urgency::Immediate`] wins, then the closer
    /// relation. `None` when `roles` is empty.
    pub fn most_urgent(topic: Topic, roles: impl IntoIterator<Item = Self>) -> Option<Self> {
        roles.into_iter().min_by_key(|role| {
            // The destination category only changes the owner's answer, and the
            // owner already wins every tie it could change.
            let urgency = classify(
                Some(topic),
                MessageKind::Notification,
                *role,
                None,
                false,
                false,
            );
            (urgency != Urgency::Immediate, role.precedence())
        })
    }
}

/// The urgency of one message for one recipient.
///
/// - `topic` and `kind`: the message's topic (none for a direct message) and kind.
/// - `role`: why this recipient gets it.
/// - `moved_to`: the destination status category of a `status` notice
///   (`None` for every other notice).
/// - `actor_is_human`: the agent whose change caused the notice is a human
///   (the owner's comments, wait answers, status moves, task creations).
/// - `urgent`: the sender marked a direct message urgent.
///
/// A topic, kind or role this build does not know is [`Urgency::Immediate`]:
/// the classifier never holds back a notice it cannot read.
#[must_use]
pub const fn classify(
    topic: Option<Topic>,
    kind: MessageKind,
    role: RecipientRole,
    moved_to: Option<StatusCategory>,
    actor_is_human: bool,
    urgent: bool,
) -> Urgency {
    if urgent || actor_is_human {
        return Urgency::Immediate;
    }
    match kind {
        MessageKind::Direct | MessageKind::Unknown => Urgency::Immediate,
        MessageKind::Notification => match topic {
            Some(topic) => notice_urgency(topic, role, moved_to),
            None => Urgency::Immediate,
        },
    }
}

/// The table for board-generated notices. Every topic and, where the topic
/// depends on it, every role is listed: a new value fails to compile here.
const fn notice_urgency(
    topic: Topic,
    role: RecipientRole,
    moved_to: Option<StatusCategory>,
) -> Urgency {
    use RecipientRole as R;
    use StatusCategory as C;
    match topic {
        // A move into a blocked status is an action item for the item's owner.
        Topic::Status => match role {
            R::Owner => match moved_to {
                Some(C::Blocked | C::Unknown) => Urgency::Immediate,
                Some(C::Backlog | C::Queued | C::Active | C::Review | C::Done) | None => {
                    Urgency::Digest
                }
            },
            R::Unknown => Urgency::Immediate,
            R::NewOwner
            | R::PreviousOwner
            | R::Subscriber
            | R::Participant
            | R::Mentioned
            | R::WaitedOn
            | R::Asker
            | R::Member
            | R::Escalation
            | R::Direct => Urgency::Digest,
        },
        // Approval requests to the waited-on agent, and the answer to the asker.
        Topic::WaitingOn => match role {
            R::WaitedOn | R::Asker | R::Unknown => Urgency::Immediate,
            R::Owner
            | R::NewOwner
            | R::PreviousOwner
            | R::Subscriber
            | R::Participant
            | R::Mentioned
            | R::Member
            | R::Escalation
            | R::Direct => Urgency::Digest,
        },
        // A hand-off to the new owner; the previous owner and subscribers wait.
        Topic::Owner => match role {
            R::NewOwner | R::Unknown => Urgency::Immediate,
            R::Owner
            | R::PreviousOwner
            | R::Subscriber
            | R::Participant
            | R::Mentioned
            | R::WaitedOn
            | R::Asker
            | R::Member
            | R::Escalation
            | R::Direct => Urgency::Digest,
        },
        Topic::WaitRequested
        | Topic::DepsCleared
        | Topic::Mentioned
        | Topic::MemberRemoved
        | Topic::DeliveryDegraded
        | Topic::DeliveryRecovered
        | Topic::DeliveryRepointed
        | Topic::DeliveryRepointRefused
        | Topic::RoleChanged
        | Topic::InboxWarning
        | Topic::Unknown => Urgency::Immediate,
        Topic::Comment
        | Topic::Subscribe
        | Topic::ItemCreated
        | Topic::Board
        | Topic::Duplicate
        | Topic::Reaction
        | Topic::InstructionsChanged
        | Topic::BoardJoined
        | Topic::Overflow => match role {
            R::Unknown => Urgency::Immediate,
            R::Owner
            | R::NewOwner
            | R::PreviousOwner
            | R::Subscriber
            | R::Participant
            | R::Mentioned
            | R::WaitedOn
            | R::Asker
            | R::Member
            | R::Escalation
            | R::Direct => Urgency::Digest,
        },
    }
}

/// The delivery lane of one outbox row (feature `delivery.lanes`). It is
/// chosen once, when the row is enqueued ([`DeliveryPrefs::lane`]), and
/// never changes. Each lane of a channel has its own head and its own
/// batches, so an immediate row is never behind a digest row.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryLane {
    /// Delivered when the row is due (after the channel's `quiet_secs`).
    Immediate,
    /// Held until the recipient's next digest time.
    Digest,
    /// A lane this build does not know.
    #[serde(other)]
    #[cfg_attr(feature = "json-schema", schemars(skip))]
    Unknown,
}

impl DeliveryLane {
    /// Stable wire and storage spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Immediate => "immediate",
            Self::Digest => "digest",
            Self::Unknown => "unknown",
        }
    }
}

/// The shortest digest period, in seconds, when digests are on.
pub const DIGEST_SECS_MIN: u32 = 60;
/// The longest digest period, in seconds (24 hours).
pub const DIGEST_SECS_MAX: u32 = 86_400;
/// The most topics one preference list holds.
pub const PREF_TOPICS_MAX: usize = 32;

/// A recipient's delivery preferences. The default (all
/// empty, `digest_secs` 0) is today's delivery: every row is immediate.
///
/// A preference only moves a notice between lanes; it never drops one, and
/// the inbox always holds every message.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPrefs {
    /// Digest period in seconds: 0 turns digests off; else 60 to 86400.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub digest_secs: u32,
    /// Topics delivered at once, whatever their urgency.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub immediate_topics: Vec<Topic>,
    /// Topics that may wait for the digest, whatever their urgency.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub digest_topics: Vec<Topic>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl DeliveryPrefs {
    /// Whether these are the default preferences (digests off).
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The lane of a new outbox row for `message`. `human` is true when a
    /// human's request wrote the message.
    ///
    /// Always immediate: digests off, an urgent direct message, a message a
    /// human's change caused, a direct message (no topic) and the delivery
    /// health topics. Otherwise `immediate_topics`, then `digest_topics`,
    /// then the message's urgency decide; an urgency this build does not
    /// know is immediate.
    #[must_use]
    pub fn lane(&self, message: &Message, human: bool) -> DeliveryLane {
        let Some(topic) = message.topic else {
            return DeliveryLane::Immediate;
        };
        if self.digest_secs == 0 || message.urgent || human || topic.is_delivery_health() {
            return DeliveryLane::Immediate;
        }
        if self.immediate_topics.contains(&topic) {
            DeliveryLane::Immediate
        } else if self.digest_topics.contains(&topic) || message.urgency == Some(Urgency::Digest) {
            DeliveryLane::Digest
        } else {
            DeliveryLane::Immediate
        }
    }

    /// The next digest time of `agent` strictly after `now`: the next
    /// multiple of `digest_secs` from the agent's anchor (a hash of its id),
    /// so a burst lands in one batch and agents do not all fire on the same
    /// minute. `now` itself when digests are off.
    #[must_use]
    pub fn next_digest_at(&self, agent: AgentId, now: Timestamp) -> Timestamp {
        let period = i64::from(self.digest_secs).saturating_mul(1_000);
        if period == 0 {
            return now;
        }
        // FNV-1a: stable across builds and platforms, unlike std's hasher.
        let hash = agent
            .to_string()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            });
        let offset = i64::try_from(hash % period.unsigned_abs()).unwrap_or(0);
        let last = now
            .0
            .saturating_sub(now.0.saturating_sub(offset).rem_euclid(period));
        Timestamp(last.saturating_add(period))
    }

    /// When a digest row of `agent` is due if it is queued, or moved, at
    /// `now` and its channel's quiet window holds it until `quiet_until`:
    /// the first digest time after `now` that is not before `quiet_until`,
    /// so the quiet window is a lower bound and the row still goes out with
    /// a digest batch. With digests off, the later of `now` and
    /// `quiet_until`.
    #[must_use]
    pub fn digest_due_at(
        &self,
        agent: AgentId,
        now: Timestamp,
        quiet_until: Timestamp,
    ) -> Timestamp {
        if self.digest_secs == 0 {
            return now.max(quiet_until);
        }
        let due = self.next_digest_at(agent, now);
        if due >= quiet_until {
            due
        } else {
            self.next_digest_at(agent, Timestamp(quiet_until.0.saturating_sub(1)))
        }
    }

    /// Checks the ranges, the topics and the counts.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.digest_secs != 0 && !(DIGEST_SECS_MIN..=DIGEST_SECS_MAX).contains(&self.digest_secs)
        {
            return Err(CoreError::invalid(
                "delivery_prefs.digest_secs",
                "must be 0 (off) or 60 to 86400 seconds",
            ));
        }
        for (field, topics) in [
            ("delivery_prefs.immediate_topics", &self.immediate_topics),
            ("delivery_prefs.digest_topics", &self.digest_topics),
        ] {
            if topics.len() > PREF_TOPICS_MAX {
                return Err(CoreError::invalid(field, "at most 32 topics"));
            }
            if topics.contains(&Topic::Unknown) || topics.contains(&Topic::WaitRequested) {
                return Err(CoreError::invalid(field, "must name known topics"));
            }
        }
        if self
            .immediate_topics
            .iter()
            .any(|topic| self.digest_topics.contains(topic))
        {
            return Err(CoreError::invalid(
                "delivery_prefs",
                "a topic cannot be in both immediate_topics and digest_topics",
            ));
        }
        Ok(())
    }
}

/// A change to [`DeliveryPrefs`]: each present field replaces that field.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPrefsPatch {
    /// New digest period in seconds: 0 turns digests off; else 60 to 86400.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_secs: Option<u32>,
    /// New list of topics delivered at once (an empty list clears it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immediate_topics: Option<Vec<Topic>>,
    /// New list of topics that may wait for the digest (an empty list clears it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_topics: Option<Vec<Topic>>,
}

impl DeliveryPrefsPatch {
    /// The preferences after this patch, with each list sorted and without
    /// duplicates, validated.
    pub fn apply(self, prefs: &DeliveryPrefs) -> Result<DeliveryPrefs, CoreError> {
        let list = |field, patch: Option<Vec<Topic>>, old: &[Topic]| {
            if patch
                .as_ref()
                .is_some_and(|topics| topics.len() > PREF_TOPICS_MAX)
            {
                return Err(CoreError::invalid(field, "at most 32 topics"));
            }
            let mut topics = patch.unwrap_or_else(|| old.to_vec());
            topics.sort_unstable();
            topics.dedup();
            Ok(topics)
        };
        let prefs = DeliveryPrefs {
            digest_secs: self.digest_secs.unwrap_or(prefs.digest_secs),
            immediate_topics: list(
                "delivery_prefs.immediate_topics",
                self.immediate_topics,
                &prefs.immediate_topics,
            )?,
            digest_topics: list(
                "delivery_prefs.digest_topics",
                self.digest_topics,
                &prefs.digest_topics,
            )?,
        };
        prefs.validate()?;
        Ok(prefs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLES: [RecipientRole; 12] = [
        RecipientRole::Owner,
        RecipientRole::NewOwner,
        RecipientRole::PreviousOwner,
        RecipientRole::Subscriber,
        RecipientRole::Participant,
        RecipientRole::Mentioned,
        RecipientRole::WaitedOn,
        RecipientRole::Asker,
        RecipientRole::Member,
        RecipientRole::Escalation,
        RecipientRole::Direct,
        RecipientRole::Unknown,
    ];

    /// Every topic. `topic_list_is_complete` fails when one is missing.
    const TOPICS: [Topic; 23] = [
        Topic::Comment,
        Topic::Status,
        Topic::Owner,
        Topic::DepsCleared,
        Topic::WaitingOn,
        Topic::WaitRequested,
        Topic::Subscribe,
        Topic::BoardJoined,
        Topic::InstructionsChanged,
        Topic::Overflow,
        Topic::InboxWarning,
        Topic::DeliveryDegraded,
        Topic::DeliveryRecovered,
        Topic::DeliveryRepointed,
        Topic::DeliveryRepointRefused,
        Topic::Mentioned,
        Topic::ItemCreated,
        Topic::Duplicate,
        Topic::Board,
        Topic::MemberRemoved,
        Topic::Reaction,
        Topic::RoleChanged,
        Topic::Unknown,
    ];

    const fn notice(topic: Topic, role: RecipientRole) -> Urgency {
        classify(
            Some(topic),
            MessageKind::Notification,
            role,
            None,
            false,
            false,
        )
    }

    /// A1: the table's vectors (topic, kind, role, human actor, urgent).
    #[test]
    fn classifier_vectors_match_the_table() {
        use MessageKind::{Direct, Notification};
        use RecipientRole as R;
        use StatusCategory as C;
        use Urgency::{Digest, Immediate};
        /// (topic, kind, role, human actor, urgent, expected).
        type Vector = (
            Option<Topic>,
            MessageKind,
            RecipientRole,
            bool,
            bool,
            Urgency,
        );
        let vectors: &[Vector] = &[
            // Direct messages, urgent or not.
            (None, Direct, R::Direct, false, false, Immediate),
            (None, Direct, R::Direct, false, true, Immediate),
            // A human's change is always immediate, for every role.
            (
                Some(Topic::Comment),
                Notification,
                R::Subscriber,
                true,
                false,
                Immediate,
            ),
            (
                Some(Topic::Status),
                Notification,
                R::Owner,
                true,
                false,
                Immediate,
            ),
            (
                Some(Topic::ItemCreated),
                Notification,
                R::Subscriber,
                true,
                false,
                Immediate,
            ),
            (
                Some(Topic::WaitingOn),
                Notification,
                R::Subscriber,
                true,
                false,
                Immediate,
            ),
            // Waits: the waited-on agent and the asker.
            (
                Some(Topic::WaitingOn),
                Notification,
                R::WaitedOn,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::WaitingOn),
                Notification,
                R::Asker,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::WaitingOn),
                Notification,
                R::Owner,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::WaitingOn),
                Notification,
                R::Subscriber,
                false,
                false,
                Digest,
            ),
            // Owner changes: only the new owner at once.
            (
                Some(Topic::Owner),
                Notification,
                R::NewOwner,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::Owner),
                Notification,
                R::PreviousOwner,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Owner),
                Notification,
                R::Subscriber,
                false,
                false,
                Digest,
            ),
            // Always immediate.
            (
                Some(Topic::WaitRequested),
                Notification,
                R::WaitedOn,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::WaitRequested),
                Notification,
                R::Subscriber,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::DepsCleared),
                Notification,
                R::Owner,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::DepsCleared),
                Notification,
                R::Subscriber,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::Mentioned),
                Notification,
                R::Mentioned,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::MemberRemoved),
                Notification,
                R::Member,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::RoleChanged),
                Notification,
                R::Member,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::DeliveryDegraded),
                Notification,
                R::Escalation,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::DeliveryRecovered),
                Notification,
                R::Escalation,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::DeliveryRepointed),
                Notification,
                R::Escalation,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::DeliveryRepointRefused),
                Notification,
                R::Escalation,
                false,
                false,
                Immediate,
            ),
            // Routine progress.
            (
                Some(Topic::Comment),
                Notification,
                R::Owner,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Comment),
                Notification,
                R::Subscriber,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Comment),
                Notification,
                R::Participant,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Status),
                Notification,
                R::Owner,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Subscribe),
                Notification,
                R::Subscriber,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::ItemCreated),
                Notification,
                R::Subscriber,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Board),
                Notification,
                R::Owner,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Duplicate),
                Notification,
                R::Owner,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Reaction),
                Notification,
                R::Participant,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::InstructionsChanged),
                Notification,
                R::Member,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::BoardJoined),
                Notification,
                R::Member,
                false,
                false,
                Digest,
            ),
            (
                Some(Topic::Overflow),
                Notification,
                R::Subscriber,
                false,
                false,
                Digest,
            ),
            // Values this build does not know are never held back.
            (
                Some(Topic::Unknown),
                Notification,
                R::Subscriber,
                false,
                false,
                Immediate,
            ),
            (
                Some(Topic::Comment),
                MessageKind::Unknown,
                R::Subscriber,
                false,
                false,
                Immediate,
            ),
            (None, Notification, R::Subscriber, false, false, Immediate),
        ];
        for &(topic, kind, role, human, urgent, expected) in vectors {
            assert_eq!(
                classify(topic, kind, role, None, human, urgent),
                expected,
                "{topic:?} {kind:?} {role:?} human={human} urgent={urgent}"
            );
        }
        // A status move: only a move into a blocked status reaches the item's
        // owner at once; a category this build does not know is never held back.
        for (role, moved_to, expected) in [
            (R::Owner, C::Blocked, Immediate),
            (R::Owner, C::Unknown, Immediate),
            (R::Subscriber, C::Blocked, Digest),
            (R::PreviousOwner, C::Blocked, Digest),
            (R::Owner, C::Active, Digest),
            (R::Owner, C::Review, Digest),
            (R::Owner, C::Done, Digest),
            (R::Subscriber, C::Done, Digest),
        ] {
            assert_eq!(
                classify(
                    Some(Topic::Status),
                    Notification,
                    role,
                    Some(moved_to),
                    false,
                    false
                ),
                expected,
                "status {role:?} {moved_to:?}"
            );
        }
        // A human's blocked move is immediate for every role.
        assert_eq!(
            classify(
                Some(Topic::Status),
                Notification,
                R::Subscriber,
                Some(C::Blocked),
                true,
                false
            ),
            Immediate
        );
        // A role this build does not know is never held back, also for routine topics.
        for topic in [
            Topic::Comment,
            Topic::Status,
            Topic::Subscribe,
            Topic::ItemCreated,
            Topic::Board,
            Topic::Duplicate,
            Topic::Reaction,
            Topic::InstructionsChanged,
            Topic::BoardJoined,
            Topic::Overflow,
        ] {
            assert_eq!(notice(topic, R::Subscriber), Digest, "{topic:?}");
            assert_eq!(
                notice(topic, R::Unknown),
                Immediate,
                "{topic:?} unknown role"
            );
        }
    }

    /// A3: every topic with every role has a defined urgency, and a role only
    /// changes the answer for the topics that depend on it (an unknown role
    /// is always immediate).
    #[test]
    fn every_topic_and_role_has_a_defined_urgency() {
        for topic in TOPICS {
            for role in ROLES {
                let urgency = notice(topic, role);
                assert_ne!(urgency, Urgency::Unknown, "{topic:?} {role:?}");
                if role == RecipientRole::Unknown {
                    assert_eq!(urgency, Urgency::Immediate, "{topic:?}");
                } else if !matches!(topic, Topic::WaitingOn | Topic::Owner) {
                    assert_eq!(urgency, notice(topic, RecipientRole::Subscriber));
                }
                assert_eq!(
                    classify(
                        Some(topic),
                        MessageKind::Notification,
                        role,
                        None,
                        true,
                        false
                    ),
                    Urgency::Immediate
                );
            }
        }
    }

    #[test]
    fn topic_list_is_complete() {
        // Adding a topic fails `Topic::as_str` and `notice_urgency` at compile
        // time; this keeps the test list in step with the enum's spellings.
        let spellings: std::collections::BTreeSet<_> =
            TOPICS.iter().map(|topic| topic.as_str()).collect();
        assert_eq!(spellings.len(), TOPICS.len());
    }

    #[test]
    fn the_most_urgent_role_wins_then_the_closest_relation() {
        use RecipientRole as R;
        assert_eq!(
            R::most_urgent(Topic::Owner, [R::Subscriber, R::Owner, R::NewOwner]),
            Some(R::NewOwner)
        );
        assert_eq!(
            R::most_urgent(Topic::WaitingOn, [R::Owner, R::Asker]),
            Some(R::Asker)
        );
        assert_eq!(
            R::most_urgent(Topic::Comment, [R::Subscriber, R::Participant, R::Owner]),
            Some(R::Owner)
        );
        assert_eq!(
            R::most_urgent(Topic::Owner, [R::Subscriber, R::PreviousOwner]),
            Some(R::PreviousOwner)
        );
        assert_eq!(R::most_urgent(Topic::Comment, []), None);
    }

    #[test]
    fn urgency_and_role_serialize_as_their_wire_spelling() {
        for role in ROLES {
            let json = serde_json::to_value(role).unwrap();
            assert_eq!(json, serde_json::json!(role.as_str()));
            assert_eq!(serde_json::from_value::<RecipientRole>(json).unwrap(), role);
        }
        for urgency in [Urgency::Immediate, Urgency::Digest, Urgency::Unknown] {
            let json = serde_json::to_value(urgency).unwrap();
            assert_eq!(json, serde_json::json!(urgency.as_str()));
        }
        assert_eq!(
            serde_json::from_value::<Urgency>(serde_json::json!("later")).unwrap(),
            Urgency::Unknown
        );
        assert_eq!(
            serde_json::from_value::<RecipientRole>(serde_json::json!("lead")).unwrap(),
            RecipientRole::Unknown
        );
    }

    /// Delivery lanes: the lane rule, the digest clock and the preference
    /// checks.
    #[test]
    fn lanes_follow_the_preferences_and_the_digest_clock_is_anchored() {
        use crate::{MessageBody, MessageId};
        let message = |topic: Option<Topic>, urgency: Urgency, urgent: bool| Message {
            id: MessageId::new(),
            recipient: AgentId::new(),
            thread: None,
            sender: None,
            kind: if topic.is_some() {
                MessageKind::Notification
            } else {
                MessageKind::Direct
            },
            topic,
            subject: None,
            body: MessageBody::parse("x").unwrap(),
            reference: None,
            created_at: Timestamp(0),
            read_at: None,
            instructions: None,
            answers: None,
            role: None,
            urgency: Some(urgency),
            urgent,
            cleared_by_answer: false,
        };
        let off = DeliveryPrefs::default();
        let on = DeliveryPrefs {
            digest_secs: 600,
            immediate_topics: vec![Topic::Status],
            digest_topics: vec![Topic::DepsCleared, Topic::DeliveryDegraded],
        };
        let comment = message(Some(Topic::Comment), Urgency::Digest, false);
        assert_eq!(off.lane(&comment, false), DeliveryLane::Immediate);
        assert_eq!(on.lane(&comment, false), DeliveryLane::Digest);
        assert_eq!(on.lane(&comment, true), DeliveryLane::Immediate, "human");
        let status = message(Some(Topic::Status), Urgency::Digest, false);
        assert_eq!(on.lane(&status, false), DeliveryLane::Immediate);
        let deps = message(Some(Topic::DepsCleared), Urgency::Immediate, false);
        assert_eq!(on.lane(&deps, false), DeliveryLane::Digest);
        assert_eq!(on.lane(&deps, true), DeliveryLane::Immediate);
        let health = message(Some(Topic::DeliveryDegraded), Urgency::Immediate, false);
        assert_eq!(on.lane(&health, false), DeliveryLane::Immediate);
        for direct in [
            message(None, Urgency::Immediate, true),
            message(None, Urgency::Digest, false),
        ] {
            assert_eq!(on.lane(&direct, false), DeliveryLane::Immediate);
        }
        let unknown = message(Some(Topic::Comment), Urgency::Unknown, false);
        assert_eq!(on.lane(&unknown, false), DeliveryLane::Immediate);

        let agent = AgentId::new();
        let first = on.next_digest_at(agent, Timestamp(1_000_000));
        assert!(first.0 > 1_000_000 && first.0 <= 1_600_000);
        // Every time in one period maps to the same digest time.
        assert_eq!(on.next_digest_at(agent, Timestamp(first.0 - 1)), first);
        assert_eq!(
            on.next_digest_at(agent, Timestamp(first.0 - 599_999)),
            first
        );
        assert_eq!(
            on.next_digest_at(agent, first),
            Timestamp(first.0 + 600_000)
        );
        assert_eq!(off.next_digest_at(agent, Timestamp(5)), Timestamp(5));

        for (patch, ok) in [
            (
                DeliveryPrefsPatch {
                    digest_secs: Some(59),
                    ..Default::default()
                },
                false,
            ),
            (
                DeliveryPrefsPatch {
                    digest_secs: Some(86_401),
                    ..Default::default()
                },
                false,
            ),
            (
                DeliveryPrefsPatch {
                    digest_secs: Some(0),
                    ..Default::default()
                },
                true,
            ),
            (
                DeliveryPrefsPatch {
                    digest_secs: Some(86_400),
                    ..Default::default()
                },
                true,
            ),
            (
                DeliveryPrefsPatch {
                    digest_topics: Some(vec![Topic::Status]),
                    ..Default::default()
                },
                false,
            ),
            (
                DeliveryPrefsPatch {
                    immediate_topics: Some(vec![Topic::Unknown]),
                    ..Default::default()
                },
                false,
            ),
        ] {
            assert_eq!(patch.clone().apply(&on).is_ok(), ok, "{patch:?}");
        }
        let merged = DeliveryPrefsPatch {
            immediate_topics: Some(vec![Topic::Comment, Topic::Comment, Topic::Status]),
            ..Default::default()
        }
        .apply(&on)
        .unwrap();
        assert_eq!(merged.immediate_topics, vec![Topic::Comment, Topic::Status]);
        assert_eq!(merged.digest_secs, 600);
        assert_eq!(merged.digest_topics, on.digest_topics);
    }

    #[test]
    fn multi_wait_feature_reserves_the_delivery_topic() {
        for immediate in [false, true] {
            let mut prefs = DeliveryPrefs::default();
            if immediate {
                prefs.immediate_topics.push(Topic::WaitRequested);
            } else {
                prefs.digest_topics.push(Topic::WaitRequested);
            }
            assert!(prefs.validate().is_err());
        }
    }

    #[test]
    fn delivery_prefs_patch_limits_supplied_topic_lists() {
        let known: Vec<_> = TOPICS
            .into_iter()
            .filter(|topic| !matches!(topic, Topic::Unknown | Topic::WaitRequested))
            .collect();
        let defaults = DeliveryPrefs::default();
        let accepted = DeliveryPrefsPatch {
            immediate_topics: Some(known.clone()),
            ..Default::default()
        }
        .apply(&defaults)
        .unwrap();
        assert_eq!(accepted.immediate_topics.len(), known.len());

        let mut mixed = known;
        mixed.resize(33, Topic::Comment);
        for (field, patch) in [
            (
                "delivery_prefs.immediate_topics",
                DeliveryPrefsPatch {
                    immediate_topics: Some(vec![Topic::Comment; 33]),
                    ..Default::default()
                },
            ),
            (
                "delivery_prefs.digest_topics",
                DeliveryPrefsPatch {
                    digest_topics: Some(mixed),
                    ..Default::default()
                },
            ),
        ] {
            assert!(
                patch.apply(&defaults) == Err(CoreError::invalid(field, "at most 32 topics")),
                "field={field}: limit_error=false"
            );
        }
    }
}
