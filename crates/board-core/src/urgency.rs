//! Typed delivery urgency: who a notice is for and how soon
//! it should reach them.
//!
//! [`classify`] is a pure table. In shadow mode (PR 1) the store records its
//! answer on every message and in every delivery payload, but delivery timing
//! does not change: every row stays in the channel's one lane.

use serde::{Deserialize, Serialize};

use crate::{
    inbox::{MessageKind, Topic},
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
        Topic::DepsCleared
        | Topic::Mentioned
        | Topic::MemberRemoved
        | Topic::DeliveryDegraded
        | Topic::DeliveryRecovered
        | Topic::DeliveryRepointed
        | Topic::DeliveryRepointRefused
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
    const TOPICS: [Topic; 20] = [
        Topic::Comment,
        Topic::Status,
        Topic::Owner,
        Topic::DepsCleared,
        Topic::WaitingOn,
        Topic::Subscribe,
        Topic::BoardJoined,
        Topic::InstructionsChanged,
        Topic::Overflow,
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
}
