use std::collections::BTreeMap;
use std::path::PathBuf;

use board_core::{
    ActivityKind, ActivitySince, Agent, AgentId, AgentKind, AgentLookup, AgentName, AgentRef,
    AgentState, Attachment, AttachmentId, AttachmentName, Board, BoardChange, BoardId, BoardMember,
    BoardRef, BoardRole, BoardSlug, BoardWatchLevel, Color, Comment, CommentBody, CommentId,
    CommentKind, ConflictReason, ContentType, Cursor, Description, DescriptionRevision, Event,
    EventBody, EventKind, EventTag, HandOffReason, Harness, IdempotencyKey, Instructions,
    ItemBoardPosition, ItemCard, ItemChange, ItemDetail, ItemId, ItemKey, ItemKind, ItemRef,
    ItemSnapshot, Label, LabelAppliesTo, LabelId, LabelName, LabelRef, LabelSnapshot, Link,
    LinkKind, LinkTarget, MentionListItem, MilestoneCounts, MilestoneId, MilestoneName,
    MilestoneRef, MilestoneRow, MovePolicy, MoveReason, Page, PageToken, Presence, PresenceRev,
    PresenceState, Priority, ProjectId, ProjectMilestone, Rank, RelatedItem, Relation,
    RelationChangeReason, RelationKind, RelationRecord, RelationRecordKind, Seq, Status,
    StatusCategory, StatusId, StatusName, StatusRef, StatusRole, StatusSnapshot, StoreId, TaskId,
    Timestamp, WaitingQuestion, WaitingSnapshot,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::discovery::{DaemonInfo, ProtocolRange};
use crate::error::{ApiError, ErrorCode};
use crate::event::EventEnvelope;
use crate::handshake::{
    CONFLICT_REASONS, INBOX_EVENT_KINDS, Manifest, ManifestLimits, PRESENCE_EVENT_KINDS, TOPICS,
    Welcome, feature,
};
use crate::inbox::*;
use crate::rpc::*;
use crate::{sse, wiki};

fn store_id() -> StoreId {
    "dbs_00000000000000000000000000".parse().unwrap()
}

fn board_id() -> BoardId {
    "brd_00000000000000000000000000".parse().unwrap()
}

fn label_id() -> LabelId {
    "lbl_00000000000000000000000000".parse().unwrap()
}

fn milestone_id() -> MilestoneId {
    "mil_00000000000000000000000000".parse().unwrap()
}

fn second_milestone_id() -> MilestoneId {
    "mil_00000000000000000000000004".parse().unwrap()
}

fn milestone_name() -> MilestoneName {
    MilestoneName::parse("MVP").unwrap()
}

fn project_milestone() -> ProjectMilestone {
    ProjectMilestone {
        id: milestone_id(),
        project_id: project_id(),
        name: milestone_name(),
        position: 1,
    }
}

fn milestone_row() -> MilestoneRow {
    MilestoneRow {
        milestone: project_milestone(),
        counts: MilestoneCounts {
            scope: 3,
            started: 1,
            completed: 1,
        },
    }
}

fn project_id() -> ProjectId {
    "prj_00000000000000000000000000".parse().unwrap()
}

fn status_id() -> StatusId {
    "sts_00000000000000000000000008".parse().unwrap()
}

fn queued_status_id() -> StatusId {
    "sts_0000000000000000000000000c".parse().unwrap()
}

fn project_status_id() -> StatusId {
    "sts_0000000000000000000000000g".parse().unwrap()
}

fn task_id() -> TaskId {
    "tsk_0000000000000000000000000g".parse().unwrap()
}

fn parent_task_id() -> TaskId {
    "tsk_00000000000000000000000008".parse().unwrap()
}

fn comment_id() -> CommentId {
    "cmt_0000000000000000000000000o".parse().unwrap()
}

fn wait_id() -> board_core::WaitId {
    "wqt_00000000000000000000000000".parse().unwrap()
}

fn wait_questions() -> Vec<board_core::WaitQuestion> {
    vec![board_core::WaitQuestion {
        id: "api-shape".to_owned(),
        header: "API shape".to_owned(),
        question: "Which response API should we use?".to_owned(),
        options: vec![board_core::WaitOption {
            label: "REST".to_owned(),
            description: Some("Use the existing endpoints".to_owned()),
        }],
        multi_select: false,
        recommended: Some(0),
        context: Some("https://example.invalid/decision".to_owned()),
    }]
}

fn resolved_wait_answers() -> Vec<board_core::ResolvedWaitAnswer> {
    vec![board_core::ResolvedWaitAnswer {
        question_id: "api-shape".to_owned(),
        selected: vec![board_core::ResolvedWaitOption {
            index: 0,
            label: "REST".to_owned(),
        }],
        freeform: Some("Keep the existing endpoints.".to_owned()),
    }]
}

fn message_id() -> board_core::MessageId {
    "msg_00000000000000000000000004".parse().unwrap()
}

fn message_thread_id() -> board_core::MessageId {
    "msg_00000000000000000000000008".parse().unwrap()
}

fn agent_id() -> AgentId {
    "agt_00000000000000000000000000".parse().unwrap()
}

fn subscriber_agent_id() -> AgentId {
    "agt_00000000000000000000000004".parse().unwrap()
}

fn agent_name() -> AgentName {
    AgentName::parse("protocol-agent").unwrap()
}

fn agent_ref() -> AgentRef {
    AgentRef {
        id: agent_id(),
        name: agent_name(),
        presence: None,
    }
}

fn presence() -> Presence {
    Presence {
        state: PresenceState::Active,
        last_seen_at: Some(Timestamp(1_800_000_000_000)),
    }
}

fn agent_ref_with_presence() -> AgentRef {
    AgentRef {
        presence: Some(presence()),
        ..agent_ref()
    }
}

fn parent_agent_ref() -> AgentRef {
    AgentRef {
        id: subscriber_agent_id(),
        name: AgentName::parse("parent-agent").unwrap(),
        presence: None,
    }
}

fn agent() -> Agent {
    Agent {
        id: agent_id(),
        parent: Some(parent_agent_ref()),
        expires_at: Some(Timestamp(1_800_000_000_000)),
        name: agent_name(),
        kind: AgentKind::Agent,
        display_name: Some("Protocol Agent".to_owned()),
        harness: Some(Harness::Codex),
        harness_ref: Some("session-123".to_owned()),
        delivery_channels: Vec::new(),
        state: AgentState::Active,
        created_at: Timestamp(1_799_999_900_000),
        last_seen_at: Some(Timestamp(1_800_000_000_000)),
        delivery: None,
        delivery_prefs: board_core::DeliveryPrefs::default(),
    }
}

/// The read-only delivery summary.
fn delivery_reach() -> board_core::DeliveryReach {
    board_core::DeliveryReach {
        reachable: true,
        state: board_core::ReachState::Ok,
        // A summary never carries the completion order (0, not serialized).
        last: Some(board_core::LastDelivery {
            result: board_core::DeliveryResult::Delivered,
            at: timestamp(),
            order: 0,
        }),
    }
}

/// An agent as `get_agent` and `list_agents` show it to a caller that may see
/// its delivery summary.
fn agent_with_delivery() -> Agent {
    Agent {
        delivery: Some(delivery_reach()),
        ..agent()
    }
}

#[test]
fn agent_list_row_accepts_missing_presence_from_an_older_protocol_four_daemon() {
    let mut wire = serde_json::to_value(AgentListRow {
        agent: agent(),
        presence: Some(presence()),
    })
    .unwrap();
    wire.as_object_mut().unwrap().remove("presence");

    let decoded: AgentListRow = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(decoded.presence, None);
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
}

fn agent_delivery_channel_states() -> Vec<board_core::DeliveryChannel> {
    vec![
        board_core::DeliveryChannel {
            id: "chn_pending".to_owned(),
            registration: board_core::DeliveryChannelRegistration::Fleet {
                session: "ses_current".to_owned(),
                fleet_home: Some("/tmp/fleet".to_owned()),
                wake: vec![board_core::FleetSessionState::Idle],
                content: board_core::DeliveryContent::Notice,
                format_json: false,
                quiet_secs: 0,
                escalate_to: None,
            },
            state: board_core::DeliveryChannelState::Ok,
            next_probe_at: None,
            pending_session: Some("ses_pending".to_owned()),
            repoint_refused: None,
            last_error: None,
            last_delivery: Some(board_core::LastDelivery {
                result: board_core::DeliveryResult::Delivered,
                at: timestamp(),
                order: 6,
            }),
        },
        board_core::DeliveryChannel {
            id: "chn_refused".to_owned(),
            registration: board_core::DeliveryChannelRegistration::Fleet {
                session: "ses_previous".to_owned(),
                fleet_home: None,
                wake: vec![board_core::FleetSessionState::Idle],
                content: board_core::DeliveryContent::Notice,
                format_json: false,
                quiet_secs: 0,
                escalate_to: None,
            },
            state: board_core::DeliveryChannelState::Ok,
            next_probe_at: None,
            pending_session: None,
            repoint_refused: Some(board_core::RepointRefused {
                at: timestamp(),
                reason: board_core::RepointRefusedReason::OtherWorktree,
            }),
            last_error: None,
            last_delivery: None,
        },
        board_core::DeliveryChannel {
            id: "chn_failing".to_owned(),
            registration: board_core::DeliveryChannelRegistration::Fleet {
                session: "ses_failing".to_owned(),
                fleet_home: None,
                wake: vec![board_core::FleetSessionState::Idle],
                content: board_core::DeliveryContent::Notice,
                format_json: false,
                quiet_secs: 0,
                escalate_to: None,
            },
            state: board_core::DeliveryChannelState::Degraded,
            next_probe_at: Some(timestamp()),
            pending_session: None,
            repoint_refused: None,
            last_error: Some(unauthorized_failure()),
            last_delivery: Some(board_core::LastDelivery {
                result: board_core::DeliveryResult::Failed,
                at: timestamp(),
                order: 7,
            }),
        },
    ]
}

/// fleet's reach refusal, as boardd records it.
fn unauthorized_failure() -> board_core::DeliveryFailure {
    board_core::DeliveryFailure {
        reason: board_core::DeliveryFailureReason::UnauthorizedCaller,
        at: timestamp(),
        exit_code: Some(1),
        http_status: None,
        // A detail reads back through serde; code builds one only from
        // fleet's refusal template.
        detail: serde_json::from_value(serde_json::json!(
            "fleet refused the caller: session ses_failing, target mode full_access, caller floor plan"
        ))
        .unwrap(),
    }
}

fn timestamp() -> Timestamp {
    Timestamp(1_800_000_000_123)
}

fn cursor() -> Cursor {
    Cursor {
        store_id: store_id(),
        seq: Seq(7),
        tag: EventTag(0x0a0b_0c0d),
    }
}

fn board_ref() -> BoardRef {
    "web".parse().unwrap()
}

fn status_ref() -> StatusRef {
    "In Progress".parse().unwrap()
}

fn item_ref() -> ItemRef {
    "web#42".parse().unwrap()
}

fn related_item() -> RelatedItem {
    RelatedItem {
        id: ItemId::Task(parent_task_id()),
        board_id: board_id(),
        number: 7,
        title: board_core::ItemTitle::parse("Related task").unwrap(),
        status_category: Some(StatusCategory::Review),
    }
}

fn cleared_relation() -> board_core::ClearedRelation {
    board_core::ClearedRelation {
        canonical: related_item(),
        repointed: vec![board_core::DependencyTransfer {
            dependent: RelatedItem {
                id: ItemId::Task(task_id()),
                board_id: board_id(),
                number: 42,
                title: board_core::ItemTitle::parse("Ship the protocol").unwrap(),
                status_category: Some(StatusCategory::Active),
            },
            to: related_item(),
        }],
    }
}

fn relation_record() -> RelationRecord {
    let left = ItemId::Task(task_id());
    let right = ItemId::Task(parent_task_id());
    let (a, b) = if left.to_string() < right.to_string() {
        (left, right)
    } else {
        (right, left)
    };
    RelationRecord {
        kind: RelationRecordKind::Related,
        a,
        b,
    }
}

fn label_ref() -> LabelRef {
    "Protocol".parse().unwrap()
}

fn board() -> Board {
    Board {
        estimate_scale: board_core::EstimateScale::Tshirt,
        icon: Some("tree-pine".to_owned()),
        color: Some(Color::parse("#aabbcc").unwrap()),
        id: board_id(),
        slug: BoardSlug::parse("web").unwrap(),
        name: "Web Board".to_owned(),
        description: "Board description".to_owned(),
        instructions: Instructions::parse("Claim before editing.\nReport status changes.").unwrap(),
        move_policy: MovePolicy::Owner,
        instructions_version: 2,
        version: 3,
        created_by: agent_ref(),
        created_at: Timestamp(1_799_999_999_000),
        updated_at: timestamp(),
        deleted: false,
        viewer_role: None,
    }
}

fn status() -> Status {
    Status {
        id: status_id(),
        board_id: board_id(),
        kind: ItemKind::Task,
        role: None,
        name: StatusName::parse("In Progress").unwrap(),
        category: StatusCategory::Active,
        position: 2,
        color: Some(Color::parse("#abc").unwrap()),
    }
}

fn duplicate_status() -> Status {
    Status {
        role: Some(StatusRole::Duplicate),
        name: StatusName::parse("Duplicate").unwrap(),
        category: StatusCategory::Done,
        ..status()
    }
}

fn project_status() -> Status {
    Status {
        id: project_status_id(),
        board_id: board_id(),
        kind: ItemKind::Project,
        role: None,
        name: StatusName::parse("Active").unwrap(),
        category: StatusCategory::Active,
        position: 1,
        color: None,
    }
}

fn label() -> Label {
    Label {
        id: label_id(),
        board_id: board_id(),
        name: LabelName::parse("Protocol").unwrap(),
        color: Some(Color::parse("#abc").unwrap()),
        description: Some("Protocol work".to_owned()),
        group: None,
        applies_to: LabelAppliesTo::Task,
        created_by: agent_ref(),
        created_at: Timestamp(1_799_999_900_000),
        updated_at: timestamp(),
        version: 2,
    }
}

fn item_card() -> ItemCard {
    ItemCard {
        appearance: board_core::appearance::ProjectAppearance::default(),
        estimate: Some(board_core::Estimate::try_from(3).unwrap()),
        due: Some(board_core::DueDate::parse("2026-11-20").unwrap()),
        id: ItemId::Task(task_id()),
        board_id: board_id(),
        kind: ItemKind::Task,
        duplicate_of: None,
        number: 42,
        key: Some(ItemKey::parse("release/42").unwrap()),
        title: board_core::ItemTitle::parse("Ship the protocol").unwrap(),
        status_id: status_id(),
        waiting_on: None,
        waiting_by: None,
        waiting_question: None,
        waiting_questions: None,
        wait_id: None,
        waiting_since: None,
        waits: Vec::new(),
        status_category: Some(board_core::StatusCategory::Active),
        rank: Rank::first(),
        owner: Some(agent_ref()),
        subscriber_ids: vec![subscriber_agent_id()],
        subscriber_count: 1,
        attachment_count: 2,
        priority: Priority::High,
        labels: vec![label_id()],
        pull_requests: Vec::new(),
        fields: [("fleet.session", "ses_abc123"), ("brief", "docs/brief.md")]
            .into_iter()
            .map(|(k, v)| {
                (
                    board_core::FieldKey::parse(k).unwrap(),
                    board_core::FieldValue::parse(v).unwrap(),
                )
            })
            .collect(),
        project_id: Some(project_id()),
        milestone: None,
        parent_id: Some(parent_task_id()),
        version: 5,
        comment_count: 2,
        child_count: Some(1),
        open_child_count: Some(1),
        open_deps: None,
        dep_count: None,
        task_count: None,
        open_task_count: None,
        created_by: agent_ref(),
        created_at: Timestamp(1_799_999_900_000),
        updated_at: timestamp(),
        status_changed_at: Timestamp(1_800_000_000_000),
        claimed_at: Some(Timestamp(1_799_999_950_000)),
        owner_active_at: Some(Timestamp(1_799_999_950_000)),
        owner_assigned_at: None,
        completed_at: None,
        deleted: false,
    }
}

fn waiting_item_card() -> ItemCard {
    ItemCard {
        appearance: board_core::appearance::ProjectAppearance::default(),
        waiting_on: Some(AgentRef {
            id: subscriber_agent_id(),
            name: "waiting-agent".parse().unwrap(),
            presence: None,
        }),
        waiting_by: Some(agent_ref()),
        waiting_question: Some(
            "### API shape\n\nWhich response API should we use?\n1. REST (recommended) — Use the existing endpoints\nContext: https://example.invalid/decision".to_owned(),
        ),
        waiting_questions: Some(wait_questions()),
        wait_id: Some(wait_id()),
        waiting_since: Some(Timestamp(1_799_999_975_000)),
        ..item_card()
    }
}

fn item_detail() -> ItemDetail {
    ItemDetail {
        card: item_card(),
        description: Description::parse("@protocol-agent").unwrap(),
        mentions: vec![board_core::ItemMention {
            source: board_core::MentionSource::Description,
            agent: agent_ref(),
            start: 0,
            len: 15,
        }],
        links: vec![
            Link::new(
                LinkKind::Url,
                LinkTarget::parse("https://example.invalid/board/42").unwrap(),
                Some("Spec"),
            )
            .unwrap(),
        ],
        subscribers: vec![board_core::SubscriptionRef {
            agent: agent_ref(),
            level: board_core::SubscriptionLevel::All,
        }],
        dependencies: vec![board_core::DependencyRef {
            id: parent_task_id(),
            number: 8,
            title: board_core::ItemTitle::parse("Parent task").unwrap(),
            status_id: status_id(),
            done: false,
            board: None,
        }],
        dependents: Vec::new(),
        relations: board_core::ItemRelations::default(),
        active_waits: Vec::new(),
    }
}

fn comment() -> Comment {
    Comment {
        id: comment_id(),
        item_id: ItemId::Task(task_id()),
        author: agent_ref(),
        body: CommentBody::parse("@protocol-agent").unwrap(),
        kind: CommentKind::Progress,
        mentions: vec![board_core::MentionOccurrence {
            agent: agent_ref(),
            start: 0,
            len: 15,
        }],
        created_at: timestamp(),
        reply_to: None,
        resolved_at: None,
        resolved_by: None,
        resolved_by_comment: None,
        attachments: vec![attachment()],
        structured: None,
        surface: Some(board_core::Surface::Web),
        client_session: Some("ses_fixture1".to_owned()),
        revision: 0,
        edited_at: None,
        deleted_at: None,
        deleted_by: None,
        redacted: false,
        reactions: Vec::new(),
    }
}

fn reaction_summary() -> board_core::ReactionSummary {
    board_core::ReactionSummary {
        name: board_core::ReactionName::PlusOne,
        count: 2,
        agents: vec![agent_ref()],
    }
}

fn attachment() -> Attachment {
    Attachment {
        id: "att_00000000000000000000000000"
            .parse::<AttachmentId>()
            .unwrap(),
        board_id: board_id(),
        item_id: ItemId::Task(task_id()),
        comment_id: Some(comment_id()),
        name: AttachmentName::sanitize("protocol.pdf"),
        size: 1234,
        content_type: ContentType::parse("application/pdf").unwrap(),
        sha256: board_core::Sha256Hex::parse(&"a".repeat(64)).unwrap(),
        uploader: agent_ref(),
        created_at: timestamp(),
    }
}

#[test]
fn attachment_path_extends_a_flat_name_without_replacing_it() {
    let mut file = attachment();
    let mut wire = serde_json::to_value(&file).unwrap();
    assert!(wire.get("path").is_none());
    file.name = AttachmentName::sanitize("docs/protocol.pdf");
    wire["path"] = serde_json::json!("docs/protocol.pdf");
    assert_eq!(serde_json::to_value(&file).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<Attachment>(wire.clone()).unwrap(),
        file
    );
    for path in ["docs/other.pdf", "protocol.pdf", "../protocol.pdf"] {
        wire["path"] = serde_json::json!(path);
        assert!(serde_json::from_value::<Attachment>(wire.clone()).is_err());
    }
    wire["path"] = serde_json::Value::Null;
    wire["name"] = serde_json::json!("docs/protocol.pdf");
    assert!(serde_json::from_value::<Attachment>(wire).is_err());
}

fn inbox_message() -> board_core::Message {
    board_core::Message {
        id: message_id(),
        recipient: agent_id(),
        thread: Some(message_thread_id()),
        sender: None,
        kind: board_core::MessageKind::Notification,
        topic: Some(board_core::Topic::Status),
        subject: Some(
            board_core::MessageSubject::parse("web#42 Ship protocol: Queued → Active").unwrap(),
        ),
        body: board_core::MessageBody::parse("PR is ready.").unwrap(),
        reference: Some(board_core::MessageRef {
            board: Some(board_id()),
            item: Some(ItemId::Task(task_id())),
            comment: None,
            seq: Some(Seq(9)),
            ..board_core::MessageRef::default()
        }),
        created_at: timestamp(),
        read_at: None,
        instructions: None,
        answers: None,
        role: None,
        urgency: None,
        urgent: false,
    }
}

/// D1: a frozen delivery payload with the shadow-mode
/// fields: `event_id` on every message, `seq` for a board notice, `role`
/// and `urgency`. A direct urgent message has no `seq`.
fn delivery_payload() -> board_core::DeliveryPayload {
    let mut notice = inbox_message();
    notice.role = Some(board_core::RecipientRole::Owner);
    notice.urgency = Some(board_core::Urgency::Digest);
    let mut direct = inbox_message();
    direct.id = "msg_0000000000000000000000000c".parse().unwrap();
    direct.kind = board_core::MessageKind::Direct;
    direct.topic = None;
    direct.sender = Some(agent_id());
    direct.reference = None;
    direct.role = Some(board_core::RecipientRole::Direct);
    direct.urgency = Some(board_core::Urgency::Immediate);
    direct.urgent = true;
    let mut payload = board_core::DeliveryPayload::from_messages(
        agent_ref(),
        &[notice, direct],
        2,
        board_core::DeliveryContent::Notice,
    );
    payload.messages[0].sender_name = Some("fleet-board".to_owned());
    payload.messages[0].item_ref = Some("web#42".to_owned());
    payload.messages[0].item_title = Some("Ship protocol".to_owned());
    payload.messages[0].status_from = Some("Queued".to_owned());
    payload.messages[0].status_to = Some("Active".to_owned());
    payload.messages[1].sender_name = Some("builder".to_owned());
    // Only a digest batch names its lane.
    payload.lane = Some(board_core::DeliveryLane::Digest);
    payload
}

/// Delivery lanes: an agent with delivery lanes and digests on.
fn agent_with_delivery_prefs() -> Agent {
    Agent {
        delivery_prefs: board_core::DeliveryPrefs {
            digest_secs: 1_800,
            immediate_topics: vec![board_core::Topic::Status],
            digest_topics: vec![board_core::Topic::Comment, board_core::Topic::Reaction],
        },
        ..agent()
    }
}

fn structured_wait_message() -> board_core::Message {
    let mut message = inbox_message();
    message.topic = Some(board_core::Topic::WaitingOn);
    message.subject = Some(
        board_core::MessageSubject::parse("web#42 Ship protocol: No longer waiting on you")
            .unwrap(),
    );
    message.body = board_core::MessageBody::parse("The wait was answered.").unwrap();
    message.answers = Some(resolved_wait_answers());
    message
}

fn inbox_event() -> board_core::InboxEvent {
    board_core::InboxEvent {
        recipient: agent_id(),
        seq: Seq(9),
        tag: EventTag(0x0102_0304),
        at: timestamp(),
        redacted: false,
        body: board_core::InboxEventBody::MessageReceived {
            message: (&inbox_message()).into(),
        },
    }
}

fn request(body: RequestBody) -> Request {
    let on_behalf_of = matches!(&body, RequestBody::DisableAgent(_)).then_some(agent_id());
    Request {
        body,
        meta: RequestMeta {
            idempotency_key: Some(IdempotencyKey::parse("wire-contract-1").unwrap()),
            on_behalf_of,
        },
    }
}

fn requests() -> Vec<Request> {
    vec![
        request(RequestBody::DaemonStatus(DaemonStatusParams {})),
        request(RequestBody::Shutdown(ShutdownParams {})),
        request(RequestBody::RegisterAgent(RegisterAgentParams {
            name: agent_name(),
            parent: Some(AgentLookup::Name(AgentName::parse("parent-agent").unwrap())),
            ttl_secs: Some(3_600),
            kind: Some(AgentKind::Human),
            display_name: Some("Protocol Agent".to_owned()),
            harness: Some(Harness::Codex),
            harness_ref: Some("session-123".to_owned()),
            delivery_channels: Vec::new(),
        })),
        request(RequestBody::Whoami(WhoamiParams {})),
        request(RequestBody::GetAgent(GetAgentParams {
            agent: "@protocol-agent".parse().unwrap(),
        })),
        request(RequestBody::GetPresence(GetPresenceParams {
            agents: vec![agent_id(), subscriber_agent_id()],
        })),
        request(RequestBody::ListAgents(ListAgentsParams {
            limit: Some(25),
            after: Some(PageToken("agents-next".to_owned())),
            presence: Some(vec![PresenceState::Active, PresenceState::Inactive]),
            board: Some(board_ref()),
            parent: Some(AgentLookup::Id(subscriber_agent_id())),
        })),
        request(RequestBody::UpdateAgent(UpdateAgentParams {
            agent: None,
            display_name: Some(None),
            harness: Some(Some(Harness::Cursor)),
            harness_ref: Some(Some("session-456".to_owned())),
            delivery_channels: None,
            delivery_prefs: Some(board_core::DeliveryPrefsPatch {
                digest_secs: Some(1_800),
                immediate_topics: Some(vec![board_core::Topic::Status]),
                digest_topics: Some(vec![board_core::Topic::Comment]),
            }),
        })),
        request(RequestBody::RepointFleetChannel(
            RepointFleetChannelParams {
                agent: None,
                channel: "chn_test".to_owned(),
                session: "session-123".to_owned(),
            },
        )),
        request(RequestBody::RotateAgentToken(RotateAgentTokenParams {
            agent: Some(AgentLookup::Id(agent_id())),
        })),
        request(RequestBody::DisableAgent(DisableAgentParams {
            agent: AgentLookup::Name(agent_name()),
        })),
        request(RequestBody::CreateBoard(CreateBoardParams {
            icon: Some("tree-pine".to_owned()),
            color: Some(Color::parse("#abc").unwrap()),
            slug: BoardSlug::parse("web").unwrap(),
            name: Some("Web Board".to_owned()),
            description: Some("Board description".to_owned()),
            instructions: Some(Instructions::parse("Claim before editing.").unwrap()),
            task_statuses: Some(vec![NewStatusParam {
                name: StatusName::parse("In Progress").unwrap(),
                category: StatusCategory::Active,
                color: Some(Color::parse("#abc").unwrap()),
            }]),
            project_statuses: None,
        })),
        request(RequestBody::ListBoards(ListBoardsParams {
            member: Some(true),
            limit: Some(20),
            after: Some(PageToken("boards-next".to_owned())),
        })),
        request(RequestBody::GetBoard(GetBoardParams { board: board_ref() })),
        request(RequestBody::UpdateBoard(UpdateBoardParams {
            icon: Some(Some("tree-pine".to_owned())),
            color: Some(None),
            estimate_scale: Some(board_core::EstimateScale::Fibonacci),
            board: board_ref(),
            slug: Some(BoardSlug::parse("web-app").unwrap()),
            name: Some("Web Application".to_owned()),
            description: Some("Updated description".to_owned()),
            instructions: Some(Instructions::parse("New process.").unwrap()),
            move_policy: Some(MovePolicy::Owner),
            append_instructions: None,
            if_instructions_version: Some(3),
            if_appearance: Some(board_core::appearance::BoardAppearance::default()),
        })),
        request(RequestBody::ReleaseBoardAlias(ReleaseBoardAliasParams {
            board: board_ref(),
            alias: BoardSlug::parse("old-web").unwrap(),
        })),
        request(RequestBody::DeleteBoard(DeleteBoardParams {
            board: board_ref(),
        })),
        request(RequestBody::JoinBoard(JoinBoardParams {
            board: board_ref(),
        })),
        request(RequestBody::LeaveBoard(LeaveBoardParams {
            board: board_ref(),
        })),
        request(RequestBody::AddMember(AddMemberParams {
            board: board_ref(),
            agent: AgentLookup::Name(agent_name()),
            role: Some(BoardRole::Admin),
        })),
        request(RequestBody::RemoveMember(RemoveMemberParams {
            board: board_ref(),
            agent: AgentLookup::Name(agent_name()),
            release: Some(true),
        })),
        request(RequestBody::WatchBoard(WatchBoardParams {
            board: board_ref(),
            level: Some(BoardWatchLevel::All),
        })),
        request(RequestBody::UnwatchBoard(UnwatchBoardParams {
            board: board_ref(),
        })),
        request(RequestBody::ListBoardWatches(ListBoardWatchesParams {
            limit: Some(20),
            after: Some(PageToken("watches-next".to_owned())),
        })),
        request(RequestBody::ListMembers(ListMembersParams {
            board: board_ref(),
            limit: Some(20),
            after: Some(PageToken("members-next".to_owned())),
        })),
        request(RequestBody::SetMemberRole(SetMemberRoleParams {
            board: board_ref(),
            agent: AgentLookup::Name(agent_name()),
            role: BoardRole::Admin,
        })),
        request(RequestBody::ListStatuses(ListStatusesParams {
            board: board_ref(),
            kind: ItemKind::Task,
        })),
        request(RequestBody::CreateStatus(CreateStatusParams {
            board: board_ref(),
            kind: ItemKind::Task,
            name: StatusName::parse("In Progress").unwrap(),
            category: StatusCategory::Active,
            color: Some(Color::parse("#abc").unwrap()),
            after: Some("Queued".parse().unwrap()),
        })),
        request(RequestBody::UpdateStatus(UpdateStatusParams {
            board: board_ref(),
            kind: ItemKind::Task,
            status: status_ref(),
            name: Some(StatusName::parse("Working").unwrap()),
            category: Some(StatusCategory::Review),
            color: Some(None),
        })),
        request(RequestBody::ReorderStatuses(ReorderStatusesParams {
            board: board_ref(),
            kind: ItemKind::Project,
            order: vec!["Planned".parse().unwrap(), "Active".parse().unwrap()],
        })),
        request(RequestBody::DeleteStatus(DeleteStatusParams {
            board: board_ref(),
            kind: ItemKind::Task,
            status: status_ref(),
            move_to: Some("Done".parse().unwrap()),
        })),
        request(RequestBody::CreateLabel(CreateLabelParams {
            board: board_ref(),
            name: LabelName::parse("Protocol").unwrap(),
            color: Some(Color::parse("#abc").unwrap()),
            description: Some("Protocol work".to_owned()),
            group: None,
            applies_to: Some(LabelAppliesTo::Task),
        })),
        request(RequestBody::ListLabels(ListLabelsParams {
            board: board_ref(),
            limit: Some(50),
            after: None,
        })),
        request(RequestBody::UpdateLabel(UpdateLabelParams {
            board: board_ref(),
            label: label_ref(),
            name: Some(LabelName::parse("Wire Protocol").unwrap()),
            color: Some(None),
            description: Some(Some("Updated label".to_owned())),
            group: Some(None),
            applies_to: Some(LabelAppliesTo::Any),
        })),
        request(RequestBody::DeleteLabel(DeleteLabelParams {
            board: board_ref(),
            label: label_ref(),
        })),
        request(RequestBody::CreateItem(CreateItemParams {
            appearance: board_core::appearance::ProjectAppearance::default(),
            estimate: Some(board_core::Estimate::try_from(5).unwrap()),
            due: Some(board_core::DueDate::parse("2027-01-31").unwrap()),
            board: board_ref(),
            kind: ItemKind::Task,
            title: board_core::ItemTitle::parse("Ship the protocol").unwrap(),
            description: Some(Description::parse("Protocol detail.").unwrap()),
            status: Some(status_ref()),
            position: Some(PositionParam::Before(item_ref())),
            owner: Some("protocol-agent".parse().unwrap()),
            subscribers: vec!["subscriber-1".parse().unwrap()],
            priority: Some(Priority::High),
            labels: vec![label_ref()],
            create_missing: true,
            links: item_detail().links,
            fields: [("fleet.session", "ses_abc123")]
                .into_iter()
                .map(|(k, v)| {
                    (
                        board_core::FieldKey::parse(k).unwrap(),
                        board_core::FieldValue::parse(v).unwrap(),
                    )
                })
                .collect(),
            pull_requests: vec!["owner/repo#123".to_owned()],
            key: Some(ItemKey::parse("release/42").unwrap()),
            project: Some("web#7".parse().unwrap()),
            parent: Some("web#8".parse().unwrap()),
            dependencies: vec!["web#19".parse().unwrap()],
            creator_level: Some(board_core::CreatorLevel::Status),
        })),
        request(RequestBody::GetItem(GetItemParams { item: item_ref() })),
        request(RequestBody::Favorite(FavoriteParams { item: item_ref() })),
        request(RequestBody::Unfavorite(FavoriteParams {
            item: ItemRef::Id(ItemId::Task(task_id())),
        })),
        request(RequestBody::ListFavorites(ListFavoritesParams {
            item: None,
            limit: Some(1),
            after: Some(PageToken(project_id().to_string())),
        })),
        request(RequestBody::GetBoardOrder(GetBoardOrderParams {})),
        request(RequestBody::SetBoardOrder(SetBoardOrderParams {
            ids: vec![board_id()],
            if_revision: 2,
        })),
        request(RequestBody::ResolveItems(ResolveItemsParams {
            refs: vec![
                "web#42".to_owned(),
                "prj_00000000000000000000000000".to_owned(),
                "old-web#7".to_owned(),
                "not a ref".to_owned(),
            ],
        })),
        request(RequestBody::ListItems(ListItemsParams {
            board: board_ref(),
            kind: ItemKind::Task,
            status: Some(status_ref()),
            owner: Some("protocol-agent".parse().unwrap()),
            unowned: false,
            subscriber: Some("subscriber-1".parse().unwrap()),
            project: Some("web#7".parse().unwrap()),
            label: Some(label_ref()),
            parent: Some("web#8".parse().unwrap()),
            blocked: Some(true),
            pull_request: Some("owner/repo#123".to_owned()),
            repo: Some("owner/repo".to_owned()),
            field: vec!["fleet.session=ses_abc123".parse().unwrap()],
            stale_for_secs: Some(7_200),
            owner_state: Some(board_core::AgentState::Disabled),
            sort: board_core::ItemSort::Activity,
            limit: Some(30),
            after: Some(PageToken("items-next".to_owned())),
        })),
        // One example per method, carrying every criterion (they combine).
        request(RequestBody::FindItems(FindItemsParams {
            pull_request: Some("owner/repo#123".to_owned()),
            repo: None,
            field: vec!["brief=docs/brief.md".parse().unwrap()],
            link: Some("session=ses_abc123".parse().unwrap()),
            owner: Some("protocol-agent".parse().unwrap()),
            subscriber: Some("subscriber-1".parse().unwrap()),
            waiting_on: Some("waiting-agent".parse().unwrap()),
            category: Some(board_core::StatusCategory::Review),
            mentioned: Some("protocol-agent".parse().unwrap()),
            stale_for_secs: Some(5_400),
            owner_state: Some(board_core::AgentState::Active),
            title: Some("ship protocol".to_owned()),
            kind: Some(ItemKind::Task),
            prefer_board: None,
            sort: board_core::ItemSort::Activity,
            limit: Some(25),
            after: Some(PageToken("find-next".to_owned())),
        })),
        request(RequestBody::MentionsOf(MentionsOfParams {
            agent: Some("protocol-agent".parse().unwrap()),
            limit: Some(25),
            after: Some(PageToken("mentions-next".to_owned())),
        })),
        request(RequestBody::GetUnifiedColumn(GetUnifiedColumnParams {
            category: board_core::StatusCategory::Active,
            boards: vec![board_ref()],
            limit: Some(50),
            after: Some(PageToken("unified-next".to_owned())),
        })),
        request(RequestBody::ParseFilter(ParseFilterParams {
            text: r#"status:"In Progress" owner:@me label:bug,perf -label:wontfix priority>=high"#.to_owned(),
            boards: vec![board_ref()],
            all_boards: false,
        })),
        request(RequestBody::QueryItems(QueryItemsParams {
            boards: vec![board_ref()],
            all_boards: false,
            kind: ItemKind::Task,
            filter: Some("priority>=high (owner:@me OR owner:none) updated<7d".to_owned()),
            filter_expr: None,
            order: Some(board_core::filter::QueryOrder::Updated(
                board_core::filter::Direction::Desc,
            )),
            limit: Some(50),
            after: Some(PageToken("query-next".to_owned())),
            group_by: None,
            sub_group_by: None,
            group: None,
            sub_group: None,
            today: None,
        })),
        request(RequestBody::FacetCounts(FacetCountsParams {
            boards: Vec::new(),
            all_boards: true,
            kind: ItemKind::Task,
            filter: Some("status:Todo priority>=high".to_owned()),
            filter_expr: None,
            property: board_core::filter::GroupBy::Status,
            today: None,
        })),
        request(RequestBody::Stats(StatsParams {
            boards: vec![board_ref()],
            all_boards: false,
            projects: vec![item_ref()],
            owners: vec![AgentLookup::Name(AgentName::parse("protocol-agent").unwrap())],
            kind: None,
            from: board_core::DueDate::parse("2026-11-01").unwrap(),
            to: board_core::DueDate::parse("2026-11-02").unwrap(),
            tz_offset_min: Some(60),
        })),
        request(RequestBody::GetBoardView(GetBoardViewParams {
            board: board_ref(),
            kind: ItemKind::Project,
            per_status: Some(30),
        })),
        request(RequestBody::UpdateItem(UpdateItemParams {
            appearance: board_core::appearance::ProjectAppearancePatch::default(),
            // Null clears the estimate.
            estimate: Some(None),
            due: Some(Some(board_core::DueDate::parse("2026-12-01").unwrap())),
            item: item_ref(),
            kind: None,
            title: Some(board_core::ItemTitle::parse("Updated item").unwrap()),
            description: Some(Description::empty()),
            priority: Some(Priority::Urgent),
            add_labels: vec![label_ref()],
            remove_labels: vec!["obsolete".parse().unwrap()],
            create_missing: true,
            add_links: Vec::new(),
            remove_links: Vec::new(),
            set_fields: [("fleet.session", "ses_def456")]
                .into_iter()
                .map(|(k, v)| {
                    (
                        board_core::FieldKey::parse(k).unwrap(),
                        board_core::FieldValue::parse(v).unwrap(),
                    )
                })
                .collect(),
            unset_fields: [board_core::FieldKey::parse("brief").unwrap()].into(),
            add_pull_requests: vec!["owner/repo#124".to_owned()],
            remove_pull_requests: vec!["owner/repo#123".to_owned()],
            add_dependencies: vec!["web#9".parse().unwrap()],
            remove_dependencies: vec!["web#10".parse().unwrap()],
            project: Some(None),
            parent: Some(Some("web#9".parse().unwrap())),
            if_version: Some(7),
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::MoveItem(MoveItemParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
            to: MoveToParam {
                status: "In Review".parse().unwrap(),
                position: Some(PositionParam::Top),
            },
            message: Some("PR is up".parse().unwrap()),
            if_version: Some(7),
            if_status: Some(status_ref()),
            if_owner: Some(None),
        })),
        request(RequestBody::MoveItemBoard(MoveItemBoardParams {
            item: item_ref(),
            to_board: "intake".parse().unwrap(),
            status: Some("In Progress".parse().unwrap()),
            project: Some("intake#7".parse().unwrap()),
            message: Some("Routing to the owning team".parse().unwrap()),
            if_version: Some(8),
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::MarkDuplicate(MarkDuplicateParams {
            item: item_ref(),
            of: "web#7".parse().unwrap(),
            repoint_deps: true,
            message: Some("Consolidating duplicate work".parse().unwrap()),
            if_version: Some(7),
            if_status: Some(status_ref()),
            if_owner: Some(None),
        })),
        request(RequestBody::RelateItems(RelateItemsParams {
            a: item_ref(),
            b: "web#7".parse().unwrap(),
        })),
        request(RequestBody::UnrelateItems(RelateItemsParams {
            a: item_ref(),
            b: "web#7".parse().unwrap(),
        })),
        request(RequestBody::SetOwner(SetOwnerParams {
            item: item_ref(),
            kind: None,
            owner: None,
            steal: true,
            message: Some("Reassigning after review".parse().unwrap()),
            if_version: Some(7),
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::SetWaiting(SetWaitingParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
            agent: "waiting-agent".parse().unwrap(),
            question: WaitingQuestion::parse("### API shape\n\nWhich response API should we use?\n1. REST (recommended) — Use the existing endpoints\nContext: https://example.invalid/decision").unwrap(),
            questions: Some(wait_questions()),
            replace: true,
            replace_wait: None,
            if_version: Some(12),
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::ClearWaiting(ClearWaitingParams {
            item: item_ref(),
            kind: None,
            wait: Some(wait_id()),
            agent: None,
            asker: None,
            force: false,
            reason: None,
            if_version: Some(13),
            if_owner: Some(None),
        })),
        request(RequestBody::ReactivateWait(ReactivateWaitParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
            wait: Some(wait_id()),
            if_version: Some(14),
            if_owner: Some(None),
        })),
        request(RequestBody::GetWait(GetWaitParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
            wait: None,
            agent: None,
            asker: None,
        })),
        request(RequestBody::AnswerWait(AnswerWaitParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
            wait: Some(wait_id()),
            answers: vec![board_core::WaitAnswer {
                question_id: "api-shape".to_owned(),
                selected: vec![0],
                freeform: Some("Keep the existing endpoints.".to_owned()),
            }],
            if_version: Some(14),
        })),
        request(RequestBody::AddSubscribers(AddSubscribersParams {
            item: item_ref(),
            kind: None,
            agents: vec!["subscriber-1".parse().unwrap()],
            level: Some(board_core::SubscriptionLevel::All),
            if_version: Some(7),
            if_owner: Some(None),
        })),
        request(RequestBody::SetSubscriptionLevel(
            SetSubscriptionLevelParams {
                item: item_ref(),
                kind: Some(ItemKind::Task),
                agent: Some("subscriber-1".parse().unwrap()),
                level: board_core::SubscriptionLevel::Status,
                if_version: Some(8),
                if_owner: None,
            },
        )),
        request(RequestBody::RemoveSubscribers(RemoveSubscribersParams {
            item: item_ref(),
            kind: None,
            agents: vec!["subscriber-2".parse().unwrap()],
            if_version: Some(8),
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::ClaimItem(ClaimItemParams {
            item: item_ref(),
            kind: None,
            owner: None,
            to_status: Some(status_ref()),
            message: Some("Taking this".parse().unwrap()),
            steal: true,
            reopen: true,
            if_version: Some(9),
            if_status: None,
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::ClaimNextTask(ClaimNextTaskParams {
            board: board_ref(),
            owner: None,
            from: vec!["Queued".parse().unwrap()],
            to_status: Some(status_ref()),
            project: Some("web#7".parse().unwrap()),
            labels: vec![label_ref()],
            min_priority: Some(Priority::Medium),
            message: Some("Taking next".parse().unwrap()),
            reopen: true,
        })),
        request(RequestBody::ClaimNextOwnedTask(ClaimNextOwnedTaskParams {
            board: board_ref(),
            from: vec!["Backlog".parse().unwrap()],
            to_status: Some(status_ref()),
            project: Some("web#7".parse().unwrap()),
            labels: vec![label_ref()],
            min_priority: Some(Priority::Medium),
            message: Some("Starting assigned work".parse().unwrap()),
            reopen: false,
        })),
        request(RequestBody::ReleaseItem(ReleaseItemParams {
            item: item_ref(),
            kind: None,
            to_status: Some("Queued".parse().unwrap()),
            message: Some("Handing off".parse().unwrap()),
            if_status: Some(status_ref()),
            if_version: Some(10),
            steal: true,
            if_owner: Some(None),
        })),
        request(RequestBody::HeartbeatItem(HeartbeatItemParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
        })),
        request(RequestBody::DeleteItem(DeleteItemParams {
            item: item_ref(),
            kind: Some(ItemKind::Task),
            cascade: true,
            detach: false,
            if_version: Some(11),
            if_owner: Some(Some(agent_ref())),
        })),
        request(RequestBody::ItemHistory(ItemHistoryParams {
            item: item_ref(),
            since: Some(ActivitySince::Cursor(cursor())),
            limit: Some(50),
            after: Some(PageToken("history-next".to_owned())),
            newest_first: true,
        })),
        request(RequestBody::Activity(ActivityParams {
            all_boards: Some(true),
            board: None,
            project: None,
            item: None,
            source: Some("me".into()),
            boards: Some(vec![board_ref()]),
            projects: Some(vec![ItemRef::Id(ItemId::Project(project_id()))]),
            kinds: Some(vec![
                ActivityKind::Handoff,
                ActivityKind::Fields,
                ActivityKind::Attachments,
                ActivityKind::Relations,
            ]),
            since: Some(ActivitySince::Timestamp(timestamp())),
            limit: Some(25),
            after: Some(PageToken("activity-next".to_owned())),
        })),
        request(RequestBody::GetDescriptionRevision(
            GetDescriptionRevisionParams {
                item: item_ref(),
                revision: 3,
            },
        )),
        request(RequestBody::PurgeDescriptionRevisions(
            PurgeDescriptionRevisionsParams { item: item_ref() },
        )),
        request(RequestBody::AddComment(AddCommentParams {
            item: item_ref(),
            body: CommentBody::parse("A deterministic comment.").unwrap(),
            kind: Some(CommentKind::Progress),
            reply_to: Some(comment_id()),
            if_version: Some(4),
            if_owner: Some(Some(agent_ref())),
            mentions_members_only: true,
            clear_wait: None,
        })),
        request(RequestBody::ListComments(ListCommentsParams {
            item: item_ref(),
            limit: Some(20),
            after: Some(PageToken("comments-next".to_owned())),
            newest_first: true,
        })),
        request(RequestBody::GetComment(GetCommentParams {
            comment: comment_id(),
        })),
        request(RequestBody::ListThread(ListThreadParams {
            root: comment_id(),
            limit: Some(20),
            after: Some(PageToken("thread-next".to_owned())),
        })),
        request(RequestBody::ResolveThread(ResolveThreadParams {
            root: comment_id(),
            answer: Some(comment_id()),
        })),
        request(RequestBody::ReopenThread(ReopenThreadParams {
            root: comment_id(),
        })),
        request(RequestBody::EditComment(EditCommentParams {
            comment: comment_id(),
            body: CommentBody::parse("An edited comment for @reviewer.").unwrap(),
            if_revision: Some(1),
        })),
        request(RequestBody::ListCommentRevisions(ListCommentRevisionsParams {
            comment: comment_id(),
        })),
        request(RequestBody::DeleteComment(DeleteCommentParams {
            comment: comment_id(),
        })),
        request(RequestBody::PurgeCommentRevisions(DeleteCommentParams {
            comment: comment_id(),
        })),
        request(RequestBody::React(ReactParams {
            item: item_ref(),
            comment: Some(comment_id()),
            name: board_core::ReactionName::PlusOne,
        })),
        request(RequestBody::Unreact(ReactParams {
            item: item_ref(),
            comment: None,
            name: board_core::ReactionName::Rocket,
        })),
        request(RequestBody::ListReactions(ListReactionsParams {
            item: item_ref(),
            comment: Some(comment_id()),
        })),
        request(RequestBody::ListAttachments(ListAttachmentsParams {
            item: item_ref(),
            comment: Some(comment_id()),
            limit: Some(20),
            after: Some(PageToken("attachments-next".to_owned())),
        })),
        request(RequestBody::GetAttachment(GetAttachmentParams {
            attachment: attachment().id,
        })),
        request(RequestBody::DeleteAttachment(DeleteAttachmentParams {
            attachment: attachment().id,
            if_owner: Some(None),
        })),
        request(RequestBody::Backup(BackupParams {
            dir: "/tmp/fleet-board-backup".to_owned(),
        })),
        request(RequestBody::EventsAfter(EventsAfterParams {
            after: cursor(),
            boards: vec![board_ref()],
            item: Some(item_ref()),
            limit: Some(25),
            budgeted: true,
        })),
        request(RequestBody::SendMessage(SendMessageParams {
            recipients: vec![AgentLookup::Id(agent_id()), AgentLookup::Name(agent_name())],
            subject: Some(board_core::MessageSubject::parse("Hello").unwrap()),
            body: board_core::MessageBody::parse("A direct message.").unwrap(),
            about: Some(item_ref()),
            urgent: true,
        })),
        request(RequestBody::ListInbox(ListInboxParams {
            unread_only: true,
            topic: Some(board_core::Topic::Status),
            board: Some(board_ref()),
            sender: Some(AgentLookup::Id(agent_id())),
            limit: Some(20),
            after: Some(PageToken("inbox-next".to_owned())),
        })),
        request(RequestBody::ReadMessages(ReadMessagesParams {
            ids: vec![message_id()],
        })),
        request(RequestBody::MarkRead(MarkReadParams {
            ids: None,
            all: true,
        })),
        request(RequestBody::InboxCounts(InboxCountsParams {})),
        request(RequestBody::InboxAfter(InboxAfterParams {
            after: cursor(),
            limit: Some(100),
        })),
        request(RequestBody::TestDelivery(TestDeliveryParams {
            agent: None,
            channel: "chn-test".to_owned(),
        })),
        request(RequestBody::DeliveryReport(DeliveryReportParams {
            board: Some(board_ref()),
            since: Some(timestamp()),
        })),
        request(RequestBody::InboxHook(InboxHookParams {
            session: "session-123".to_owned(),
            harness: Some("codex".to_owned()),
            limit: Some(20),
        })),
        request(RequestBody::AckInboxHook(AckInboxHookParams {
            session: "session-123".to_owned(),
            through: Seq(1),
        })),
        request(RequestBody::GetSettings(GetSettingsParams {})),
        request(RequestBody::SetSettings(SetSettingsParams {
            settings: board_core::SettingsPatch {
                inbox: board_core::InboxSettingsPatch {
                    read_retention: Some(86_400),
                    notify_self: None,
                },
                delivery: board_core::DeliverySettingsPatch {
                    escalate_to: Some(Some(board_core::AgentName::parse("owner").unwrap())),
                    urgent_senders: Some(vec![board_core::AgentName::parse("orch").unwrap()]),
                },
                subscription: board_core::SubscriptionSettingsPatch {
                    creator_level: Some(board_core::CreatorLevel::Status),
                },
            },
        })),
        request(RequestBody::ListProjectMilestones(
            ListProjectMilestonesParams {
                project: item_ref(),
            },
        )),
        request(RequestBody::CreateProjectMilestone(
            CreateProjectMilestoneParams {
                project: item_ref(),
                name: milestone_name(),
            },
        )),
        request(RequestBody::RenameProjectMilestone(
            RenameProjectMilestoneParams {
                project: item_ref(),
                milestone: milestone_id(),
                name: MilestoneName::parse("Fast Follow").unwrap(),
            },
        )),
        request(RequestBody::ReorderProjectMilestones(
            ReorderProjectMilestonesParams {
                project: item_ref(),
                order: vec![second_milestone_id(), milestone_id()],
                if_order: Some(vec![milestone_id(), second_milestone_id()]),
            },
        )),
        request(RequestBody::DeleteProjectMilestone(
            DeleteProjectMilestoneParams {
                project: item_ref(),
                milestone: milestone_id(),
                detach: true,
            },
        )),
        request(RequestBody::SetTaskMilestone(SetTaskMilestoneParams {
            task: item_ref(),
            project: ItemRef::Id(ItemId::Project(project_id())),
            milestone: Some(milestone_id()),
            if_version: Some(5),
            if_status: Some(status_ref()),
            if_owner: Some(Some(agent_ref())),
        })),
    ]
}

fn event_envelopes() -> Vec<EventEnvelope> {
    let card = item_card();
    let board = board();
    let board_summary = board.summary();
    let status = status();
    let queued_status = StatusSnapshot {
        id: queued_status_id(),
        name: StatusName::parse("Queued").unwrap(),
        category: StatusCategory::Queued,
    };
    let active_status = StatusSnapshot {
        id: status_id(),
        name: StatusName::parse("In Progress").unwrap(),
        category: StatusCategory::Active,
    };
    let label = label();
    let comment = comment();
    let released_card = ItemCard {
        appearance: board_core::appearance::ProjectAppearance::default(),
        status_id: queued_status_id(),
        owner: None,
        claimed_at: None,
        owner_active_at: None,
        owner_assigned_at: None,
        ..card.clone()
    };
    let label_snapshot = LabelSnapshot {
        id: label_id(),
        name: LabelName::parse("Protocol").unwrap(),
        color: Some(Color::parse("#abc").unwrap()),
    };
    let project_snapshot = ItemSnapshot {
        id: ItemId::Project(project_id()),
        number: 7,
        title: board_core::ItemTitle::parse("Protocol project").unwrap(),
        board: None,
    };
    let parent_snapshot = ItemSnapshot {
        id: ItemId::Task(parent_task_id()),
        number: 8,
        title: board_core::ItemTitle::parse("Parent task").unwrap(),
        board: None,
    };
    let cross_board_snapshot = ItemSnapshot {
        id: ItemId::Task(task_id()),
        number: 9,
        title: board_core::ItemTitle::parse("Cross-board dependent").unwrap(),
        board: Some(board_core::ItemBoard {
            id: board_id(),
            slug: BoardSlug::parse("ops").unwrap(),
        }),
    };
    let bodies = vec![
        EventBody::BoardCreated {
            board: board_summary.clone(),
            fields: vec!["created".to_owned()],
            instructions_version: board.instructions_version,
        },
        EventBody::BoardUpdated {
            previous_slug: Some("previous-board".parse().unwrap()),
            released_alias: None,
            board: board_summary.clone(),
            fields: vec![
                "slug".to_owned(),
                "instructions".to_owned(),
                "move_policy".to_owned(),
                "estimate_scale".to_owned(),
                "icon".to_owned(),
                "color".to_owned(),
            ],
            changes: vec![
                BoardChange::MovePolicy {
                    from: MovePolicy::Any,
                    to: MovePolicy::Owner,
                },
                BoardChange::Icon {
                    from: None,
                    to: board.icon.clone(),
                },
                BoardChange::Color {
                    from: Some(Color::parse("#334455").unwrap()),
                    to: board.color.clone(),
                },
                BoardChange::EstimateScale {
                    from: board_core::EstimateScale::Off,
                    to: board_core::EstimateScale::Tshirt,
                },
            ],
            instructions_version: board.instructions_version + 1,
        },
        EventBody::BoardDeleted {
            board_id: board_id(),
        },
        EventBody::MemberJoined {
            board_id: board_id(),
            agent: agent_ref(),
            auto: true,
            admin: false,
            role: None,
        },
        EventBody::MemberLeft {
            board_id: board_id(),
            agent: agent_ref(),
            auto: false,
            admin: false,
            released: false,
        },
        EventBody::MemberRoleChanged {
            board_id: board_id(),
            agent: agent_ref(),
            role: BoardRole::Admin,
            previous_role: BoardRole::Member,
            auto: true,
        },
        EventBody::StatusCreated {
            status: status.clone(),
        },
        EventBody::StatusUpdated {
            status: status.clone(),
        },
        EventBody::StatusesReordered {
            kind: ItemKind::Task,
            statuses: vec![status.clone()],
        },
        EventBody::StatusDeleted {
            status_id: status_id(),
            kind: ItemKind::Task,
            moved_to: Some(project_status_id()),
            moved: 2,
        },
        EventBody::RelationsChanged {
            item_id: ItemId::Task(task_id()),
            item: Some(card.clone()),
            added: vec![Relation {
                kind: RelationKind::DuplicatedBy,
                item: related_item(),
            }],
            removed: Vec::new(),
            reason: RelationChangeReason::Marked,
            derived: false,
        },
        EventBody::ColumnReranked {
            status_id: status_id(),
        },
        EventBody::ItemCreated {
            item: card.clone(),
            fields: Vec::new(),
            changes: None,
        },
        EventBody::ItemUpdated {
            item: card.clone(),
            fields: vec![
                "title".to_owned(),
                "pull_requests".to_owned(),
                "labels".to_owned(),
            ],
            changes: Some(vec![
                ItemChange::Priority {
                    from: Priority::Medium,
                    to: Priority::High,
                },
                ItemChange::Estimate {
                    from: None,
                    to: Some(board_core::Estimate::try_from(3).unwrap()),
                },
                ItemChange::Due {
                    from: Some(board_core::DueDate::parse("2026-11-20").unwrap()),
                    to: None,
                },
                ItemChange::ProjectId {
                    from: None,
                    to: Some(project_snapshot.clone()),
                },
                ItemChange::ParentId {
                    from: Some(parent_snapshot.clone()),
                    to: None,
                },
                ItemChange::Title {
                    from: "Old title".to_owned(),
                    to: "New title".to_owned(),
                },
                ItemChange::Description { revision: 3 },
                ItemChange::Labels {
                    added: vec![label_snapshot.clone()],
                    removed: vec![label_snapshot],
                },
                ItemChange::PullRequests {
                    added: vec!["owner/repo#124".to_owned()],
                    removed: vec!["owner/repo#123".to_owned()],
                },
                ItemChange::Links {
                    added: vec!["blocks=tsk_0000000000000000000000000g".to_owned()],
                    removed: vec!["relates=prj_00000000000000000000000000".to_owned()],
                },
                ItemChange::Subscribers {
                    added: vec![agent_ref()],
                    removed: vec![AgentRef {
                        id: subscriber_agent_id(),
                        name: "subscriber-1".parse().unwrap(),
                        presence: None,
                    }],
                },
                ItemChange::Fields {
                    set: [
                        (
                            board_core::FieldKey::parse("fleet.session").unwrap(),
                            board_core::FieldValueChange {
                                from: Some(board_core::FieldValue::parse("ses_abc123").unwrap()),
                                to: board_core::FieldValue::parse("ses_def456").unwrap(),
                            },
                        ),
                        (
                            board_core::FieldKey::parse("model").unwrap(),
                            board_core::FieldValueChange {
                                from: None,
                                to: board_core::FieldValue::parse("opus").unwrap(),
                            },
                        ),
                    ]
                    .into(),
                    unset: [(
                        board_core::FieldKey::parse("brief").unwrap(),
                        board_core::FieldValue::parse("docs/brief.md").unwrap(),
                    )]
                    .into(),
                },
                ItemChange::SubscriptionLevel {
                    agent: AgentRef {
                        id: subscriber_agent_id(),
                        name: "subscriber-1".parse().unwrap(),
                        presence: None,
                    },
                    from: Some(board_core::SubscriptionLevel::Status),
                    to: Some(board_core::SubscriptionLevel::All),
                },
                ItemChange::WaitingOn {
                    from: Some(WaitingSnapshot {
                        agent: AgentRef {
                            id: subscriber_agent_id(),
                            name: "waiting-agent".parse().unwrap(),
                            presence: None,
                        },
                        question: "### API shape\n\nWhich response API should we use?\n1. REST (recommended) — Use the existing endpoints\nContext: https://example.invalid/decision".to_owned(),
                        wait_id: Some(wait_id()),
                        questions: Some(wait_questions().into_boxed_slice()),
                        asker: Some(Box::new(agent_ref())),
                    }),
                    to: None,
                    comment: Some(comment_id()),
                    answers: Some(resolved_wait_answers().into_boxed_slice()),
                    reactivated: false,
                    target_expired: false,
                    clear_kind: None,
                    forced: false,
                    reason: None,
                },
                ItemChange::WaitingOn {
                    from: None,
                    to: Some(WaitingSnapshot {
                        agent: AgentRef {
                            id: subscriber_agent_id(),
                            name: "waiting-agent".parse().unwrap(),
                            presence: None,
                        },
                        question: "Which response API should we use?".to_owned(),
                        wait_id: Some(wait_id()),
                        questions: Some(wait_questions().into_boxed_slice()),
                        asker: Some(Box::new(agent_ref())),
                    }),
                    comment: None,
                    answers: None,
                    reactivated: true,
                    target_expired: false,
                    clear_kind: None,
                    forced: false,
                    reason: None,
                },
                ItemChange::Dependents {
                    added: vec![cross_board_snapshot.clone()],
                    removed: Vec::new(),
                },
                ItemChange::WaitingOn {
                    from: Some(WaitingSnapshot {
                        agent: AgentRef {
                            id: subscriber_agent_id(),
                            name: "waiting-agent".parse().unwrap(),
                            presence: None,
                        },
                        question: "Which response API should we use?".to_owned(),
                        wait_id: Some(wait_id()),
                        questions: Some(wait_questions().into_boxed_slice()),
                        asker: Some(Box::new(agent_ref())),
                    }),
                    to: Some(WaitingSnapshot {
                        agent: AgentRef {
                            id: subscriber_agent_id(),
                            name: "waiting-agent".parse().unwrap(),
                            presence: None,
                        },
                        question: "Which response API should we use?".to_owned(),
                        wait_id: Some(wait_id()),
                        questions: Some(wait_questions().into_boxed_slice()),
                        asker: Some(Box::new(agent_ref())),
                    }),
                    comment: None,
                    answers: None,
                    reactivated: false,
                    target_expired: true,
                    clear_kind: None,
                    forced: false,
                    reason: None,
                },
                ItemChange::WaitingOn {
                    from: Some(WaitingSnapshot {
                        agent: AgentRef {
                            id: subscriber_agent_id(),
                            name: "waiting-agent".parse().unwrap(),
                            presence: None,
                        },
                        question: "Which response API should we use?".to_owned(),
                        wait_id: Some(wait_id()),
                        questions: None,
                        asker: Some(Box::new(agent_ref())),
                    }),
                    to: None,
                    comment: None,
                    answers: None,
                    reactivated: false,
                    target_expired: false,
                    clear_kind: Some(board_core::WaitClearKind::Forced),
                    forced: true,
                    reason: Some("Handled out of band.".to_owned()),
                },
            ]),
            dependency_recount_boards: Vec::new(),
        },
        EventBody::ItemMoved {
            item: ItemCard {
                owner_assigned_at: card.claimed_at,
                ..card.clone()
            },
            from_status: queued_status_id(),
            reason: MoveReason::Move,
            message: Some("PR opened".parse().unwrap()),
            changes: Some(vec![ItemChange::Status {
                from: queued_status.clone(),
                to: active_status.clone(),
            }]),
            cleared_relation: None,
        },
        EventBody::ItemClaimed {
            item: card.clone(),
            from_status: queued_status_id(),
            changes: Some(vec![ItemChange::Status {
                from: queued_status,
                to: active_status.clone(),
            }]),
            previous_owner: None,
            message: Some("Taking this".parse().unwrap()),
            reason: Some(HandOffReason::Claimed),
            cleared_relation: None,
        },
        EventBody::ItemReleased {
            item: released_card,
            from_status: status_id(),
            changes: Some(vec![ItemChange::Status {
                from: active_status,
                to: StatusSnapshot {
                    id: queued_status_id(),
                    name: StatusName::parse("Queued").unwrap(),
                    category: StatusCategory::Queued,
                },
            }]),
            previous_owner: agent_ref(),
            message: Some("Handing off".parse().unwrap()),
            reason: Some(HandOffReason::Released),
            detail: Some(board_core::ReleaseDetail::Expired),
            cleared_relation: None,
        },
        EventBody::OwnerChanged {
            item: card.clone(),
            previous_owner: None,
            reason: Some(HandOffReason::Stolen),
            message: Some("Reassigned after review".parse().unwrap()),
        },
        EventBody::SubscribersChanged {
            item: card.clone(),
            added: vec![agent_ref()],
            removed: Vec::new(),
        },
        EventBody::DescriptionRevisionsPurged { item: card.clone() },
        EventBody::ItemDeleted {
            item_id: ItemId::Task(task_id()),
            kind: ItemKind::Task,
            status_id: status_id(),
            version: 5,
            parent_id: Some(parent_task_id()),
            project_id: Some(project_id()),
        },
        EventBody::ItemCounters {
            item_id: ItemId::Task(task_id()),
            comment_count: 3,
            child_count: Some(1),
            open_child_count: Some(1),
            task_count: None,
            open_task_count: None,
        },
        EventBody::CommentAdded {
            comment: Comment {
                reply_to: Some(comment_id()),
                ..comment.clone()
            },
            comment_count: 3,
            reply_to: Some(comment_id()),
            changes: None,
        },
        EventBody::LabelCreated {
            label: label.clone(),
        },
        EventBody::LabelUpdated { label },
        EventBody::LabelDeleted {
            label_id: label_id(),
        },
        EventBody::SettingsChanged {
            key: "example".to_owned(),
            value: json!(true),
        },
        EventBody::AgentRegistered { agent: agent() },
        EventBody::AgentUpdated { agent: agent() },
        EventBody::OwnerActivity {
            item_id: card.id,
            owner: agent_ref(),
            at: timestamp(),
        },
        EventBody::AttachmentAdded {
            item: card.clone(),
            attachment: attachment(),
        },
        EventBody::AttachmentRemoved {
            item: card.clone(),
            attachment: attachment(),
        },
        EventBody::BoardWatchChanged {
            board_id: board_id(),
            agent: agent_ref(),
            level: Some(BoardWatchLevel::All),
        },
        EventBody::MemberJoined {
            board_id: board_id(),
            agent: agent_ref(),
            auto: false,
            admin: true,
            role: Some(BoardRole::Admin),
        },
        EventBody::MemberLeft {
            board_id: board_id(),
            agent: agent_ref(),
            auto: false,
            admin: true,
            released: true,
        },
        EventBody::ItemBoardChanged {
            item: ItemCard {
                appearance: board_core::appearance::ProjectAppearance::default(),
                board_id: "brd_00000000000000000000000004".parse().unwrap(),
                number: 42,
                ..card.clone()
            },
            departure: false,
            from: ItemBoardPosition {
                board_id: board_id(),
                slug: BoardSlug::parse("intake").unwrap(),
                number: 3,
            },
            to: ItemBoardPosition {
                board_id: "brd_00000000000000000000000004".parse().unwrap(),
                slug: BoardSlug::parse("web").unwrap(),
                number: 42,
            },
            message: Some("Routing to the owning team".parse().unwrap()),
            changes: vec![ItemChange::Board {
                from: ItemBoardPosition {
                    board_id: board_id(),
                    slug: BoardSlug::parse("intake").unwrap(),
                    number: 3,
                },
                to: ItemBoardPosition {
                    board_id: "brd_00000000000000000000000004".parse().unwrap(),
                    slug: BoardSlug::parse("web").unwrap(),
                    number: 42,
                },
            }],
        },
        EventBody::BoardUpdated {
            previous_slug: None,
            released_alias: Some(BoardSlug::parse("former-board").unwrap()),
            board: board_summary,
            fields: vec!["aliases".to_owned()],
            changes: Vec::new(),
            instructions_version: board.instructions_version,
        },
        EventBody::ThreadResolved {
            root: Comment {
                resolved_at: Some(timestamp()),
                resolved_by: Some(agent_ref()),
                resolved_by_comment: Some(comment_id()),
                ..comment.clone()
            },
        },
        EventBody::ThreadReopened {
            root: comment.clone(),
        },
        EventBody::CommentEdited {
            comment: Comment {
                revision: 2,
                edited_at: Some(timestamp()),
                ..comment.clone()
            },
            revision: 2,
            changes: None,
        },
        EventBody::CommentDeleted {
            comment_id: comment_id(),
            item_id: ItemId::Task(task_id()),
            reply_to: Some(comment_id()),
            deleted_by: Some(agent_ref()),
            at: timestamp(),
        },
        EventBody::CommentRevisionsPurged {
            comment_id: comment_id(),
            item_id: ItemId::Task(task_id()),
            purged: 2,
            purged_by: Some(agent_ref()),
            at: timestamp(),
        },
        EventBody::ReactionAdded {
            item_id: ItemId::Task(task_id()),
            comment_id: Some(comment_id()),
            name: board_core::ReactionName::PlusOne,
            agent: agent_ref(),
        },
        EventBody::ReactionRemoved {
            item_id: ItemId::Task(task_id()),
            comment_id: None,
            name: board_core::ReactionName::Eyes,
            agent: agent_ref(),
        },
        EventBody::WikiPageCreated {
            page_id: "wpg_00000000000000000000000000".parse().unwrap(),
            revision: 1,
        },
        EventBody::WikiPageUpdated {
            page_id: "wpg_00000000000000000000000000".parse().unwrap(),
            revision: 2,
        },
        EventBody::ProjectMilestoneCreated {
            project_id: project_id(),
            milestone: project_milestone(),
        },
        EventBody::ProjectMilestoneRenamed {
            project_id: project_id(),
            milestone: ProjectMilestone {
                name: MilestoneName::parse("Fast Follow").unwrap(),
                ..project_milestone()
            },
        },
        EventBody::ProjectMilestonesReordered {
            project_id: project_id(),
            order: vec![second_milestone_id(), milestone_id()],
        },
        EventBody::ProjectMilestoneDeleted {
            project_id: project_id(),
            milestone_id: milestone_id(),
        },
    ];
    bodies
        .into_iter()
        .enumerate()
        .map(|(index, body)| {
            let event = Event {
                seq: Seq(index as u64 + 1),
                tag: EventTag(u32::try_from(index).unwrap() + 1),
                at: timestamp(),
                actor: (!matches!(body, EventBody::AgentRegistered { .. })).then_some(agent_id()),
                actor_name: if matches!(body, EventBody::AgentRegistered { .. }) {
                    "local-admin".to_owned()
                } else {
                    agent_name().to_string()
                },
                actor_parent: (!matches!(body, EventBody::AgentRegistered { .. }))
                    .then_some(subscriber_agent_id()),
                via: matches!(
                    &body,
                    EventBody::MemberJoined { admin: true, .. }
                        | EventBody::MemberLeft { admin: true, .. }
                )
                .then_some(board_core::EventVia::LocalAdmin),
                // The client surface and session, shown on one kind so the goldens carry them.
                surface: matches!(body, EventBody::CommentAdded { .. })
                    .then_some(board_core::Surface::Web),
                client_session: matches!(body, EventBody::CommentAdded { .. })
                    .then(|| "ses_fixture1".to_owned()),
                board: match &body {
                    EventBody::ItemBoardChanged {
                        departure: true,
                        from,
                        ..
                    } => Some(from.board_id),
                    EventBody::ItemBoardChanged { to, .. } => Some(to.board_id),
                    EventBody::AgentRegistered { .. }
                    | EventBody::AgentUpdated { .. }
                    | EventBody::SettingsChanged { .. } => None,
                    _ => Some(board_id()),
                },
                item: match body.kind() {
                    EventKind::RelationsChanged
                    | EventKind::ItemCreated
                    | EventKind::ItemUpdated
                    | EventKind::ItemMoved
                    | EventKind::ItemBoardChanged
                    | EventKind::ItemClaimed
                    | EventKind::ItemReleased
                    | EventKind::OwnerChanged
                    | EventKind::OwnerActivity
                    | EventKind::SubscribersChanged
                    | EventKind::DescriptionRevisionsPurged
                    | EventKind::ItemDeleted
                    | EventKind::ItemCounters
                    | EventKind::CommentAdded
                    | EventKind::ThreadResolved
                    | EventKind::ThreadReopened
                    | EventKind::CommentEdited
                    | EventKind::CommentDeleted
                    | EventKind::CommentRevisionsPurged
                    | EventKind::ReactionAdded
                    | EventKind::ReactionRemoved
                    | EventKind::AttachmentAdded
                    | EventKind::AttachmentRemoved => Some(ItemId::Task(task_id())),
                    EventKind::ProjectMilestoneCreated
                    | EventKind::ProjectMilestoneRenamed
                    | EventKind::ProjectMilestonesReordered
                    | EventKind::ProjectMilestoneDeleted => Some(ItemId::Project(project_id())),
                    _ => None,
                },
                // One kind shows the comment-history redaction marker in the goldens.
                redacted: matches!(body, EventBody::CommentEdited { .. }),
                body,
            };
            EventEnvelope::from_event(store_id(), &event)
        })
        .collect()
}

#[test]
fn an_older_daemon_status_omits_delivery_counts() {
    let mut value = results()
        .into_iter()
        .find(|(method, _)| method == "daemon_status")
        .unwrap()
        .1;
    let status = value.as_object_mut().unwrap();
    status.remove("delivery_held");
    status.remove("delivery_unresolved");
    status.remove("delivery_skipped");
    let decoded: DaemonStatus = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), value);
}

fn results() -> Vec<(String, Value)> {
    let board = board();
    let board_info = BoardInfo {
        board: board.clone(),
        task_statuses: vec![status()],
        project_statuses: vec![project_status()],
        aliases: vec!["site".parse().unwrap(), "web".parse().unwrap()],
        cursor: cursor(),
    };
    let board_written = BoardWritten {
        board: board.clone(),
        task_statuses: vec![status()],
        project_statuses: vec![project_status()],
        aliases: vec!["web".parse().unwrap()],
        cursor: cursor(),
        replayed: false,
        inbox_cursor: None,
    };
    let card = item_card();
    let mut answered_card = card.clone();
    answered_card.comment_count = 3;
    let comment = comment();
    let event = event_envelopes().into_iter().next().unwrap();
    let inbox_message = inbox_message();
    let message_summary = board_core::MessageSummary::from(&inbox_message);
    let inbox_message_id = inbox_message.id;
    let private_event = InboxEventEnvelope::from_event(store_id(), &inbox_event());
    let private_cursor = private_event.cursor;
    let result_values = vec![
        (
            "daemon_status",
            serde_json::to_value(DaemonStatus {
                version: "0.1.0".to_owned(),
                build: "test-build".to_owned(),
                pid: 1234,
                started_at: timestamp(),
                store_id: store_id(),
                cursor: cursor(),
                http_url: Some("http://127.0.0.1:4740".to_owned()),
                subscribers: 2,
                delivery_held: Some(1),
                delivery_unresolved: Some(1),
                delivery_skipped: Some(2),
                fleet_bin: Some("/usr/local/bin/fleet".to_owned()),
            })
            .unwrap(),
        ),
        ("shutdown", serde_json::to_value(ShutdownAck {}).unwrap()),
        (
            "register_agent",
            serde_json::to_value(AgentRegistered {
                agent: agent(),
                token: "<test-token>".to_owned(),
                cursor: cursor(),
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "whoami",
            serde_json::to_value(AgentView { agent: agent() }).unwrap(),
        ),
        (
            "get_agent",
            serde_json::to_value(AgentView {
                agent: agent_with_delivery(),
            })
            .unwrap(),
        ),
        (
            "get_presence",
            serde_json::to_value(GetPresenceResult {
                items: vec![PresenceItem {
                    agent: agent_id(),
                    presence: presence(),
                }],
                presence_rev: PresenceRev {
                    incarnation: "daemon-test".to_owned(),
                    counter: 9,
                },
            })
            .unwrap(),
        ),
        (
            "list_agents",
            serde_json::to_value(Page {
                items: vec![AgentListRow {
                    agent: agent_with_delivery(),
                    presence: Some(presence()),
                }],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "update_agent",
            serde_json::to_value(AgentWritten {
                agent: agent(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "repoint_fleet_channel",
            serde_json::to_value(AgentWritten {
                agent: agent(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "rotate_agent_token",
            serde_json::to_value(TokenIssued {
                agent: agent(),
                token: "<test-token>".to_owned(),
                cursor: cursor(),
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "disable_agent",
            serde_json::to_value(AgentWritten {
                agent: agent(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "create_board",
            serde_json::to_value(board_written.clone()).unwrap(),
        ),
        (
            "list_boards",
            serde_json::to_value(Page {
                items: vec![board.clone()],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "get_board",
            serde_json::to_value(board_info.clone()).unwrap(),
        ),
        (
            "update_board",
            serde_json::to_value(board_written.clone()).unwrap(),
        ),
        (
            "release_board_alias",
            serde_json::to_value(board_written.clone()).unwrap(),
        ),
        (
            "delete_board",
            serde_json::to_value(Deleted {
                deleted: 1,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "join_board",
            serde_json::to_value(board_written.clone()).unwrap(),
        ),
        (
            "leave_board",
            serde_json::to_value(MutationAck {
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "watch_board",
            serde_json::to_value(BoardWatchWritten {
                watch: board_core::BoardWatch {
                    board_id: board_id(),
                    board_slug: BoardSlug::parse("web").unwrap(),
                    level: BoardWatchLevel::All,
                },
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "unwatch_board",
            serde_json::to_value(MutationAck {
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "list_board_watches",
            serde_json::to_value(Page {
                items: vec![board_core::BoardWatch {
                    board_id: board_id(),
                    board_slug: BoardSlug::parse("web").unwrap(),
                    level: BoardWatchLevel::All,
                }],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "list_members",
            serde_json::to_value(Page {
                items: vec![BoardMember {
                    agent: agent_ref_with_presence(),
                    parent: Some(parent_agent_ref()),
                    joined_at: timestamp(),
                    role: BoardRole::Admin,
                    delivery: Some(delivery_reach()),
                }],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "set_member_role",
            serde_json::to_value(BoardMemberWritten {
                member: BoardMember {
                    agent: agent_ref(),
                    parent: None,
                    joined_at: timestamp(),
                    role: BoardRole::Admin,
                    delivery: None,
                },
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "add_member",
            serde_json::to_value(BoardMemberWritten {
                member: BoardMember {
                    agent: agent_ref(),
                    parent: None,
                    joined_at: timestamp(),
                    role: BoardRole::Member,
                    delivery: None,
                },
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "remove_member",
            serde_json::to_value(MutationAck {
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "list_statuses",
            serde_json::to_value(StatusList {
                statuses: vec![status()],
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "create_status",
            serde_json::to_value(StatusWritten {
                status: status(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "update_status",
            serde_json::to_value(StatusWritten {
                status: status(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "reorder_statuses",
            serde_json::to_value(StatusesWritten {
                statuses: vec![status()],
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "delete_status",
            serde_json::to_value(StatusDeleted {
                moved: 2,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "create_label",
            serde_json::to_value(LabelWritten {
                label: label(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "list_labels",
            serde_json::to_value(Page {
                items: vec![label()],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "update_label",
            serde_json::to_value(LabelWritten {
                label: label(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "delete_label",
            serde_json::to_value(MutationAck {
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "create_item",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: true,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome {
                    mentioned: vec![agent_ref()],
                    unresolved_mentions: vec![board_core::UnresolvedMention {
                        name: "unknown-agent".parse().unwrap(),
                        reason: board_core::UnresolvedMentionReason::Unknown,
                    }],
                    unresolved_omitted: 3,
                    not_subscribed: vec![board_core::NotSubscribed {
                        agent: agent_ref(),
                        reason: board_core::NotSubscribedReason::SubscriberLimit,
                    }],
                    mention_notices: vec![board_core::MentionNotice {
                        agent: agent_ref(),
                        notice: board_core::MentionNoticeStatus::Sent,
                    }],
                },
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "get_item",
            serde_json::to_value(ItemInfo {
                item: item_detail(),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "favorite",
            round_trip(&MutationAck {
                cursor: cursor(),
                replayed: false,
                inbox_cursor: Some(private_cursor),
            }),
        ),
        (
            "unfavorite",
            round_trip(&MutationAck {
                cursor: cursor(),
                replayed: true,
                inbox_cursor: None,
            }),
        ),
        (
            "list_favorites",
            round_trip(&ListFavoritesResult {
                items: vec![ItemId::Task(task_id())],
                next: Some(PageToken(task_id().to_string())),
                inbox_cursor: private_cursor,
            }),
        ),
        (
            "get_board_order",
            round_trip(&board_core::board::BoardOrder {
                ids: vec![board_id()],
                revision: 2,
            }),
        ),
        ("set_board_order", round_trip(&BoardOrderSaved { revision: 3 })),
        (
            "resolve_items",
            round_trip(&ResolveItemsResult {
                items: vec![
                    board_core::ResolvedRef {
                        reference: "web#42".to_owned(),
                        item: board_core::RefItem {
                            appearance: board_core::appearance::ProjectAppearance::default(),
                            id: ItemId::Task(task_id()),
                            board_id: board_id(),
                            board_slug: BoardSlug::parse("web").unwrap(),
                            number: 42,
                            kind: ItemKind::Task,
                            title: board_core::ItemTitle::parse("Referenced task").unwrap(),
                            status_category: StatusCategory::Active,
                            status_role: None,
                        },
                    },
                    board_core::ResolvedRef {
                        reference: "prj_00000000000000000000000000".to_owned(),
                        item: board_core::RefItem {
                            appearance: board_core::appearance::ProjectAppearance {
                                icon: Some("folder".into()), color: Some(Color::parse("#aabbcc").unwrap()),
                            },
                            id: ItemId::Project(project_id()),
                            board_id: board_id(),
                            board_slug: BoardSlug::parse("web").unwrap(),
                            number: 3,
                            kind: ItemKind::Project,
                            title: board_core::ItemTitle::parse("Referenced project").unwrap(),
                            status_category: StatusCategory::Queued,
                            status_role: None,
                        },
                    },
                    board_core::ResolvedRef {
                        reference: "old-web#7".to_owned(),
                        item: board_core::RefItem {
                            appearance: board_core::appearance::ProjectAppearance::default(),
                            id: ItemId::Task(parent_task_id()),
                            board_id: board_id(),
                            board_slug: BoardSlug::parse("web").unwrap(),
                            number: 9,
                            kind: ItemKind::Task,
                            title: board_core::ItemTitle::parse("Moved task").unwrap(),
                            status_category: StatusCategory::Done,
                            status_role: Some(board_core::StatusRole::Duplicate),
                        },
                    },
                ],
                cursor: cursor(),
            }),
        ),
        (
            "list_items",
            serde_json::to_value(Page {
                items: vec![card.clone()],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "find_items",
            serde_json::to_value(FindItemsResult {
                items: vec![ItemCard {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    pull_requests: vec!["owner/repo#123".parse().unwrap()],
                    ..card.clone()
                }],
                next: Some(PageToken("find-next".to_owned())),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "mentions_of",
            serde_json::to_value(MentionsOfResult {
                items: vec![MentionListItem {
                    item: card.clone(),
                    source: board_core::MentionSource::Comment {
                        comment_id: comment_id(),
                    },
                    mentioned_by: agent_ref(),
                    at: timestamp(),
                }],
                next: Some(PageToken("mentions-next".to_owned())),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "parse_filter",
            serde_json::to_value({
                let filter = board_core::filter::parse(r#"status:"In Progress" (owner:@me OR owner:none) label:bug+perf title:login"#).unwrap();
                ParseFilterResult {
                    canonical: board_core::filter::print(&filter),
                    classes: filter.conditions().map(board_core::filter::Condition::class).collect(),
                    resolved: Some(board_core::filter::ResolvedFilter {
                        all: vec![board_core::filter::ResolvedTerm::Condition(board_core::filter::ResolvedCondition {
                            field: board_core::filter::FilterField::Status,
                            key: None,
                            op: board_core::filter::FilterOp::Is,
                            values: board_core::filter::ResolvedValues::Statuses(vec![card.status_id]),
                            class: board_core::filter::PredicateClass::Card,
                        })],
                    }),
                    filter,
                }
            })
            .unwrap(),
        ),
        (
            "query_items",
            serde_json::to_value(QueryItemsResult {
                today: Some(board_core::DueDate::parse("2026-11-16").unwrap()),
                ..QueryItemsResult::from(Page {
                    items: vec![card.clone()],
                    next: Some(PageToken("query-next".to_owned())),
                    cursor: cursor(),
                })
            })
            .unwrap(),
        ),
        (
            "facet_counts",
            serde_json::to_value(FacetCountsResult {
                values: vec![
                    board_core::filter::FacetValue {
                        key: card.status_id.to_string(),
                        name: Some("Todo".to_owned()),
                        count: 49,
                    },
                    board_core::filter::FacetValue {
                        key: "none".to_owned(),
                        name: None,
                        count: 0,
                    },
                ],
                total: 49,
                hidden_by_filters: 12,
                truncated: false,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "stats",
            serde_json::to_value(StatsResult {
                days: vec![
                    board_core::StatsDay {
                        day: board_core::DueDate::parse("2026-11-01").unwrap(),
                        created: 3,
                        completed: 1,
                        scope: 40,
                        done: 12,
                        comments: 9,
                        status_changes: 5,
                    },
                    board_core::StatsDay {
                        day: board_core::DueDate::parse("2026-11-02").unwrap(),
                        created: 0,
                        completed: 2,
                        scope: 40,
                        done: 14,
                        comments: 4,
                        status_changes: 2,
                    },
                ],
                waits_open_now: 2,
                truncated: Some(board_core::StatsTruncated {
                    reason: board_core::StatsTruncation::EventCap,
                    walked_until: Timestamp(1_793_620_800_000),
                }),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "get_unified_column",
            serde_json::to_value(UnifiedColumnResult {
                items: vec![card.clone()],
                next: Some(PageToken("unified-next".to_owned())),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "get_board_view",
            serde_json::to_value(BoardView {
                board: board.clone(),
                columns: vec![BoardColumn {
                    status: status(),
                    items: vec![card.clone()],
                    total: 1,
                    next: None,
                }],
                labels: vec![label()],
                cursor: cursor(),
                viewer_role: None,
            })
            .unwrap(),
        ),
        (
            "update_item",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "move_item",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: Some(cleared_relation()),
            })
            .unwrap(),
        ),
        (
            "move_item_board",
            serde_json::to_value(ItemBoardWritten {
                moved: board_core::ItemBoardMoved {
                    item: ItemCard {
                        appearance: board_core::appearance::ProjectAppearance::default(),
                        board_id: "brd_00000000000000000000000004".parse().unwrap(),
                        number: 42,
                        ..card.clone()
                    },
                    from: board_core::ItemBoardSource {
                        board_id: board_id(),
                        number: 3,
                    },
                    dropped_labels: Vec::new(),
                    cleared: board_core::ClearedItemAssociations::default(),
                    joined: Vec::new(),
                },
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "mark_duplicate",
            serde_json::to_value(DuplicateWritten {
                item: card.clone(),
                canonical: card.clone(),
                repointed: Vec::new(),
                not_repointed: vec![board_core::NotRepointed {
                    item: related_item(),
                    reason: board_core::RepointReason::NotAMember,
                }],
                subscribed: vec![agent_ref()],
                not_subscribed: Vec::new(),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "relate_items",
            serde_json::to_value(RelationWritten {
                relation: Some(relation_record()),
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "unrelate_items",
            serde_json::to_value(RelationWritten {
                relation: None,
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "set_owner",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "set_waiting",
            serde_json::to_value(ItemWritten {
                item: waiting_item_card(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: Some(board_core::wait::ReplacedWait {
                    wait_id: "wqt_00000000000000000000000008".parse().unwrap(),
                    question_preview: "Ready?".to_owned(),
                }),
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "clear_waiting",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "reactivate_wait",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "get_wait",
            serde_json::to_value(GetWaitResult {
                wait: Some(board_core::WaitView {
                    state: board_core::WaitState::Cleared,
                    wait_id: wait_id(),
                    agent: AgentRef {
                        id: subscriber_agent_id(),
                        name: "waiting-agent".parse().unwrap(),
                        presence: None,
                    },
                    asker: Some(agent_ref()),
                    question: "Which response API should we use?".to_owned(),
                    questions: Some(wait_questions()),
                    since: None,
                    ended_at: Some(Timestamp(1_700_000_000_000)),
                    comment: Some(comment_id()),
                    clear_kind: Some(board_core::WaitClearKind::Commented),
                    reason: None,
                    target_expired: false,
                }),
                waits: Vec::new(),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "answer_wait",
            serde_json::to_value(AnswerWaitWritten {
                item: answered_card.clone(),
                comment: Comment {
                    body: CommentBody::parse("### API shape\n\nWhich response API should we use?\n\nSelected: REST\n\nResponse: Keep the existing endpoints.").unwrap(),
                    mentions: Vec::new(),
                    structured: Some(board_core::StructuredWaitAnswers {
                        wait_id: wait_id(),
                        answers: resolved_wait_answers(),
                    }),
                    kind: board_core::CommentKind::Comment,
                    ..comment.clone()
                },
                comment_count: 3,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "add_subscribers",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "set_subscription_level",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "remove_subscribers",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "claim_item",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                replaced_wait: None,
                cleared_relation: Some(cleared_relation()),
                mentions: board_core::MentionOutcome::default(),
            })
            .unwrap(),
        ),
        (
            "claim_next_task",
            serde_json::to_value(Claimed {
                task: Some(card.clone()),
                cleared_relation: Some(cleared_relation()),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "claim_next_owned_task",
            serde_json::to_value(Claimed {
                task: Some(card.clone()),
                cleared_relation: None,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "release_item",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: Some(cleared_relation()),
            })
            .unwrap(),
        ),
        (
            "heartbeat_item",
            serde_json::to_value(ItemWritten {
                item: card.clone(),
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
        (
            "delete_item",
            serde_json::to_value(Deleted {
                deleted: 1,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "item_history",
            serde_json::to_value(EventPage {
                items: vec![event.clone()],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "activity",
            serde_json::to_value(EventPage {
                items: vec![event.clone()],
                next: Some(PageToken("activity-next".to_owned())),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "get_description_revision",
            serde_json::to_value(DescriptionRevision {
                item: ItemId::Task(task_id()),
                revision: 3,
                text: "Current description".to_owned(),
                author: Some(agent_ref()),
                at: timestamp(),
                previous_text: Some("Previous description".to_owned()),
            })
            .unwrap(),
        ),
        (
            "purge_description_revisions",
            serde_json::to_value(MutationAck {
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "add_comment",
            serde_json::to_value(CommentWritten {
                comment: comment.clone(),
                comment_count: 3,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
            })
            .unwrap(),
        ),
        (
            "list_comments",
            serde_json::to_value(Page {
                items: vec![
                    comment.clone(),
                    Comment {
                        id: "cmt_00000000000000000000000004".parse().unwrap(),
                        reply_to: Some(comment.id),
                        ..comment.clone()
                    },
                ],
                next: None,
                cursor: cursor(),
            })
            .unwrap(),
        ),
        ("get_comment", serde_json::to_value(&comment).unwrap()),
        (
            "list_thread",
            serde_json::to_value(Page {
                items: vec![Comment {
                    id: "cmt_00000000000000000000000004".parse().unwrap(),
                    reply_to: Some(comment.id),
                    ..comment.clone()
                }],
                next: Some(PageToken("thread-next".to_owned())),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "resolve_thread",
            serde_json::to_value(ThreadWritten {
                root: Some(Comment {
                    resolved_at: Some(timestamp()),
                    resolved_by: Some(agent_ref()),
                    resolved_by_comment: Some(comment_id()),
                    ..comment.clone()
                }),
                changed: Some(true),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "reopen_thread",
            serde_json::to_value(ThreadWritten {
                root: Some(comment.clone()),
                changed: Some(true),
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
            })
            .unwrap(),
        ),
        (
            "edit_comment",
            serde_json::to_value(CommentEditWritten {
                comment: Comment {
                    revision: 1,
                    edited_at: Some(timestamp()),
                    reactions: vec![reaction_summary()],
                    ..comment.clone()
                },
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
            })
            .unwrap(),
        ),
        (
            "list_comment_revisions",
            serde_json::to_value(CommentRevisions {
                revisions: vec![board_core::CommentRevision {
                    comment_id: comment.id,
                    revision: 1,
                    body: CommentBody::parse("The first text.").unwrap(),
                    mentions: Vec::new(),
                    author: agent_ref(),
                    at: timestamp(),
                }],
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "delete_comment",
            serde_json::to_value(CommentDeleteWritten {
                comment: Comment {
                    body: CommentBody::deleted(),
                    mentions: Vec::new(),
                    attachments: Vec::new(),
                    deleted_at: Some(timestamp()),
                    deleted_by: Some(agent_ref()),
                    ..comment.clone()
                },
                comment_count: 2,
                removed_attachments: vec![attachment().id],
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "purge_comment_revisions",
            serde_json::to_value(RevisionsPurged {
                purged: 2,
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "react",
            serde_json::to_value(ReactionsWritten {
                reactions: vec![reaction_summary()],
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "unreact",
            serde_json::to_value(ReactionsWritten {
                reactions: Vec::new(),
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "list_reactions",
            serde_json::to_value(Reactions {
                reactions: vec![reaction_summary()],
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "list_attachments",
            serde_json::to_value(Page {
                items: vec![attachment()],
                next: Some(PageToken("attachments-next".to_owned())),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "get_attachment",
            serde_json::to_value(AttachmentResult {
                attachment: attachment(),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "delete_attachment",
            serde_json::to_value(AttachmentDeleted {
                attachment: attachment(),
                cursor: cursor(),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "delivery_report",
            serde_json::to_value(board_core::DeliveryReport {
                acted_window_secs: 600,
                rows: vec![
                    board_core::DeliveryReportRow {
                        topic: None,
                        urgency: Some(board_core::Urgency::Immediate),
                        notices: 3,
                        with_item: 1,
                        acted: 1,
                    },
                    board_core::DeliveryReportRow {
                        topic: Some(board_core::Topic::Comment),
                        urgency: Some(board_core::Urgency::Digest),
                        notices: 12,
                        with_item: 12,
                        acted: 2,
                    },
                    board_core::DeliveryReportRow {
                        topic: Some(board_core::Topic::Status),
                        urgency: None,
                        notices: 4,
                        with_item: 4,
                        acted: 0,
                    },
                ],
            })
            .unwrap(),
        ),
        (
            "backup",
            serde_json::to_value(BackupResult {
                dir: "/tmp/fleet-board-backup".to_owned(),
                attachments: 2,
                bytes: 4096,
            })
            .unwrap(),
        ),
        (
            "events_after",
            serde_json::to_value(EventBatch {
                events: vec![event],
                cursor: cursor(),
                has_more: None,
                snapshot_required: Some(true),
            })
            .unwrap(),
        ),
        (
            "send_message",
            serde_json::to_value(MessageSent {
                thread: inbox_message.thread.unwrap_or(inbox_message.id),
                ids: vec![inbox_message_id],
                cursor: cursor(),
                inbox_cursor: Some(private_cursor),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "list_inbox",
            serde_json::to_value(InboxPage {
                items: vec![message_summary],
                next: None,
                cursor: private_cursor,
            })
            .unwrap(),
        ),
        (
            "read_messages",
            serde_json::to_value(ReadMessagesResult {
                messages: vec![inbox_message.clone()],
                cursor: cursor(),
                inbox_cursor: Some(private_cursor),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "mark_read",
            serde_json::to_value(MarkReadResult {
                ids: vec![inbox_message_id],
                cursor: cursor(),
                inbox_cursor: Some(private_cursor),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "inbox_counts",
            serde_json::to_value(InboxCounts {
                unread: 3,
                by_topic: BTreeMap::from([("status".to_owned(), 2), ("comment".to_owned(), 1)]),
            })
            .unwrap(),
        ),
        (
            "inbox_after",
            serde_json::to_value(InboxEventBatch {
                // The second event shows the comment-history marker of a rewritten
                // private event; the first has none.
                events: vec![private_event.clone(), {
                    let mut rewritten = private_event;
                    rewritten.redacted = true;
                    rewritten
                }],
                cursor: private_cursor,
                more: true,
            })
            .unwrap(),
        ),
        (
            "get_settings",
            serde_json::to_value(SettingsResult {
                settings: board_core::Settings::default(),
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "set_settings",
            serde_json::to_value(SettingsWritten {
                settings: board_core::Settings::default(),
                cursor: cursor(),
                inbox_cursor: None,
                replayed: false,
            })
            .unwrap(),
        ),
    ];
    let mut result_values = result_values;
    result_values.extend([
        (
            "test_delivery",
            serde_json::to_value(TestDeliveryResult {
                channel: "chn-test".to_owned(),
                outcome: crate::delivery::TestDeliveryOutcome::Dead,
                cursor: cursor(),
                replayed: false,
                fleet_bin: Some("/usr/local/bin/fleet".to_owned()),
                failure: Some(unauthorized_failure()),
            })
            .unwrap(),
        ),
        (
            "inbox_hook",
            serde_json::to_value(InboxHookResult {
                messages: vec![inbox_message],
                through: Seq(1),
            })
            .unwrap(),
        ),
        (
            "ack_inbox_hook",
            serde_json::to_value(AckInboxHookResult {
                through: Seq(1),
                cursor: cursor(),
                inbox_cursor: Some(private_cursor),
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "list_project_milestones",
            serde_json::to_value(ProjectMilestonesResult {
                milestones: vec![milestone_row()],
                unassigned: MilestoneCounts {
                    scope: 2,
                    started: 1,
                    completed: 0,
                },
                cursor: cursor(),
            })
            .unwrap(),
        ),
        (
            "create_project_milestone",
            serde_json::to_value(ProjectMilestoneWritten {
                milestone: project_milestone(),
                cursor: cursor(),
                inbox_cursor: None,
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "rename_project_milestone",
            serde_json::to_value(ProjectMilestoneWritten {
                milestone: ProjectMilestone {
                    name: MilestoneName::parse("Fast Follow").unwrap(),
                    ..project_milestone()
                },
                cursor: cursor(),
                inbox_cursor: None,
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "reorder_project_milestones",
            serde_json::to_value(ProjectMilestonesWritten {
                milestones: vec![
                    ProjectMilestone {
                        id: second_milestone_id(),
                        position: 1,
                        ..project_milestone()
                    },
                    ProjectMilestone {
                        position: 2,
                        ..project_milestone()
                    },
                ],
                cursor: cursor(),
                inbox_cursor: None,
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "delete_project_milestone",
            serde_json::to_value(ProjectMilestoneDeleted {
                milestone_id: milestone_id(),
                cursor: cursor(),
                inbox_cursor: None,
                replayed: false,
            })
            .unwrap(),
        ),
        (
            "set_task_milestone",
            serde_json::to_value(ItemWritten {
                item: ItemCard {
                    milestone: Some(Box::new(MilestoneRef {
                        id: milestone_id(),
                        name: milestone_name(),
                    })),
                    ..item_card()
                },
                created: false,
                cursor: cursor(),
                replayed: false,
                inbox_cursor: None,
                mentions: board_core::MentionOutcome::default(),
                replaced_wait: None,
                cleared_relation: None,
            })
            .unwrap(),
        ),
    ]);
    result_values
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

fn conflicts() -> Vec<(&'static str, ConflictReason)> {
    vec![
        (
            "version_mismatch",
            ConflictReason::VersionMismatch { current_version: 6 },
        ),
        (
            "board_appearance_mismatch",
            ConflictReason::BoardAppearanceMismatch,
        ),
        ("board_order_changed", ConflictReason::BoardOrderChanged),
        (
            "status_mismatch",
            ConflictReason::StatusMismatch {
                current_status: status_id(),
            },
        ),
        (
            "already_owned",
            ConflictReason::AlreadyOwned { owner: agent_ref() },
        ),
        ("item_done", ConflictReason::ItemDone),
        (
            "owner_mismatch",
            ConflictReason::OwnerMismatch {
                owner: Some(agent_ref()),
            },
        ),
        (
            "owner_mismatch_unowned",
            ConflictReason::OwnerMismatch { owner: None },
        ),
        (
            "owner_only",
            ConflictReason::OwnerOnly {
                owner: Some(agent_ref()),
            },
        ),
        (
            "last_admin",
            ConflictReason::LastAdmin { board: board_id() },
        ),
        (
            "not_a_member",
            ConflictReason::NotAMember { board: board_id() },
        ),
        (
            "inbox_full",
            ConflictReason::InboxFull {
                recipient: agent_id(),
            },
        ),
        ("wait_cleared", ConflictReason::WaitCleared),
        (
            "wait_context_other_item",
            ConflictReason::WaitContextOtherItem,
        ),
        (
            "wait_exists",
            ConflictReason::WaitExists {
                wait_id: wait_id(),
                agent: Box::new(agent_ref()),
                asker: Some(Box::new(parent_agent_ref())),
            },
        ),
        (
            "ambiguous_wait",
            ConflictReason::AmbiguousWait {
                count: 2,
                hint: None,
            },
        ),
        ("too_many_waits", ConflictReason::TooManyWaits { limit: 32 }),
        ("comment_deleted", ConflictReason::CommentDeleted),
        (
            "revision_mismatch",
            ConflictReason::RevisionMismatch {
                current_revision: 3,
            },
        ),
        (
            "wiki_revision_mismatch",
            ConflictReason::WikiRevisionMismatch {
                current_revision: 3,
            },
        ),
        (
            "wiki_vault_not_empty",
            ConflictReason::WikiVaultNotEmpty {
                board: board_id(),
                pages: 2,
            },
        ),
        (
            "key_exists",
            ConflictReason::KeyExists {
                item: ItemId::Task(task_id()),
            },
        ),
        (
            "idempotency_key_reused",
            ConflictReason::IdempotencyKeyReused,
        ),
        (
            "duplicate_chain",
            ConflictReason::DuplicateChain {
                canonical: ItemId::Task(parent_task_id()),
            },
        ),
        ("duplicate_status", ConflictReason::DuplicateStatus),
        (
            "too_many_relations",
            ConflictReason::TooManyRelations { limit: 64 },
        ),
        (
            "mark_duplicate_required",
            ConflictReason::MarkDuplicateRequired {
                status: status_id(),
            },
        ),
        ("not_empty", ConflictReason::NotEmpty { count: 3 }),
        ("last_status", ConflictReason::LastStatus),
        ("has_children", ConflictReason::HasChildren { count: 2 }),
        (
            "no_status_in_category",
            ConflictReason::NoStatusInCategory {
                category: StatusCategory::Active,
            },
        ),
        ("has_tasks", ConflictReason::HasTasks { count: 4 }),
        (
            "milestone_in_use",
            ConflictReason::MilestoneInUse { count: 2 },
        ),
        (
            "milestone_limit",
            ConflictReason::MilestoneLimit { limit: 64 },
        ),
        (
            "milestone_order_changed",
            ConflictReason::MilestoneOrderChanged,
        ),
        ("task_project_changed", ConflictReason::TaskProjectChanged),
        (
            "quota_exceeded",
            ConflictReason::QuotaExceeded {
                used: 1024,
                limit: 2048,
            },
        ),
        (
            "storage_full",
            ConflictReason::StorageFull {
                used: Some(4096),
                limit: 8192,
            },
        ),
        (
            "too_many_attachments",
            ConflictReason::TooManyAttachments { limit: 20 },
        ),
        ("slug_taken", ConflictReason::SlugTaken),
        (
            "slug_reserved",
            ConflictReason::SlugReserved { board: board_id() },
        ),
        ("name_taken", ConflictReason::NameTaken),
        ("unknown", ConflictReason::Unknown),
    ]
}

fn round_trip<T>(value: &T) -> Value
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let encoded = serde_json::to_value(value).unwrap();
    let decoded: T = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(&decoded, value);
    encoded
}

#[test]
fn wire_contract_golden_snapshots_and_round_trips() {
    let old_batch = json!({"events":[],"cursor":cursor()});
    let mut batch: EventBatch = serde_json::from_value(old_batch.clone()).unwrap();
    assert_eq!(batch.has_more, None);
    assert_eq!(batch.snapshot_required, None);
    assert_eq!(serde_json::to_value(&batch).unwrap(), old_batch);
    for has_more in [true, false] {
        batch.has_more = Some(has_more);
        let wire = serde_json::to_value(&batch).unwrap();
        assert_eq!(wire["has_more"], has_more);
        assert_eq!(serde_json::from_value::<EventBatch>(wire).unwrap(), batch);
    }
    // A newer client still accepts schema-32 mutation acknowledgements.
    let old_thread_ack: ThreadWritten = serde_json::from_value(json!({
        "cursor": cursor(), "replayed": false
    }))
    .unwrap();
    assert!(old_thread_ack.root.is_none());
    assert!(old_thread_ack.changed.is_none());
    let channels: Vec<board_core::DeliveryChannelRegistration> = serde_json::from_value(json!([
        {"kind":"exec","argv":["/usr/bin/relay","{agent}","{count}","{session}"],"cwd":"/tmp","env":["RELAY_CONFIG"],"timeout_secs":30,"content":"notice"},
        {"kind":"webhook","url":"http://127.0.0.1:4096/session/session_123/prompt_async","format":"opencode_v1","secret":"relay","content":"summary"},
        {"kind":"fleet","session":"ses_test","wake":["idle","parked"],"format":"json","quiet_secs":30}
    ])).unwrap();
    let channels = round_trip(&channels);
    let agent_channels = round_trip(&agent_delivery_channel_states());
    let failed = board_core::InboxEventBody::DeliveryFailed {
        channel: "chn-test".to_owned(),
        batch: "batch-test".to_owned(),
        message_ids: vec![message_id()],
    };
    let acknowledged = board_core::InboxEventBody::HookAcknowledged {
        session: "session-123".to_owned(),
        through: Seq(1),
    };
    let maybe_started = board_core::InboxEventBody::DeliveryMaybeStarted {
        channel: "chn-test".to_owned(),
        batch: "batch-test".to_owned(),
        attempt: 2,
        message_ids: vec![message_id()],
    };
    let changed = board_core::InboxEvent {
        body: board_core::InboxEventBody::FavoritesChanged {},
        ..inbox_event()
    };
    let mut ended = InboxEventEnvelope::from_event(store_id(), &changed);
    ended.kind = "board_access_ended".into();
    let ended_body = ended.body().unwrap().expect("access signal decodes");
    let ended = InboxEventEnvelope::from_event(
        store_id(),
        &board_core::InboxEvent {
            body: ended_body,
            ..inbox_event()
        },
    );
    let private_events = json!({
        "board_access_ended":round_trip(&ended),
        "favorites_changed":round_trip(&InboxEventEnvelope::from_event(store_id(), &changed)),
        "delivery_failed":round_trip(&failed),
        "delivery_maybe_started":round_trip(&maybe_started),
        "hook_acknowledged":round_trip(&acknowledged),
        "maybe_started_failure":round_trip(&board_core::DeliveryFailure::new(
            board_core::DeliveryFailureReason::MaybeStarted,
            timestamp(),
        )),
    });
    let handoff_reasons = [
        HandOffReason::Assigned,
        HandOffReason::Claimed,
        HandOffReason::Released,
        HandOffReason::Stolen,
        HandOffReason::Reopened,
        HandOffReason::AgentDisabled,
        HandOffReason::MemberRemoved,
        HandOffReason::Unknown,
    ]
    .into_iter()
    .map(|reason| round_trip(&reason))
    .collect::<Vec<_>>();

    let request_values = requests()
        .into_iter()
        .map(|request| {
            let name = request.body.name();
            (name.to_owned(), round_trip(&request))
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(request_values.len(), METHOD_NAMES.len());
    assert_eq!(
        request_values
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        {
            let mut names = METHOD_NAMES.to_vec();
            names.sort_unstable();
            names
        }
    );

    // A grouped `query_items` is an extra example: the request without a
    // grouping keeps its bytes.
    let mut request_values = request_values;
    request_values.insert(
        "query_items_grouped".to_owned(),
        round_trip(&request(RequestBody::QueryItems(QueryItemsParams {
            boards: Vec::new(),
            all_boards: true,
            kind: ItemKind::Task,
            filter: Some("priority>=high".to_owned()),
            filter_expr: None,
            order: Some(board_core::filter::QueryOrder::Updated(
                board_core::filter::Direction::Desc,
            )),
            limit: Some(25),
            after: Some(PageToken("group-next".to_owned())),
            group_by: Some(board_core::filter::GroupBy::Owner),
            sub_group_by: Some(board_core::filter::GroupBy::LabelGroup("area".to_owned())),
            group: Some(agent_id().to_string()),
            sub_group: Some("none".to_owned()),
            today: None,
        }))),
    );
    // The newest-first option is a field only when it is true: a request
    // without it carries no `newest_first` on the wire.
    request_values.insert(
        "item_history_default".to_owned(),
        round_trip(&request(RequestBody::ItemHistory(ItemHistoryParams {
            item: item_ref(),
            since: None,
            limit: Some(50),
            after: None,
            newest_first: false,
        }))),
    );
    request_values.insert(
        "list_comments_default".to_owned(),
        round_trip(&request(RequestBody::ListComments(ListCommentsParams {
            item: item_ref(),
            limit: Some(20),
            after: None,
            newest_first: false,
        }))),
    );
    // The due filter and order, with the caller's `today`.
    request_values.insert(
        "query_items_due".to_owned(),
        round_trip(&request(RequestBody::QueryItems(QueryItemsParams {
            boards: vec![board_ref()],
            all_boards: false,
            kind: ItemKind::Task,
            filter: Some("due:overdue,soon -due:none due<=2026-12-31".to_owned()),
            filter_expr: None,
            order: Some(board_core::filter::QueryOrder::Due(
                board_core::filter::Direction::Asc,
            )),
            limit: Some(50),
            after: None,
            group_by: None,
            sub_group_by: None,
            group: None,
            sub_group: None,
            today: Some(board_core::DueDate::parse("2026-11-16").unwrap()),
        }))),
    );
    // The waiting order, with the `waiting:` condition it
    // needs.
    request_values.insert(
        "query_items_waiting".to_owned(),
        round_trip(&request(RequestBody::QueryItems(QueryItemsParams {
            boards: vec![board_ref()],
            all_boards: false,
            kind: ItemKind::Task,
            filter: Some("waiting:@me".to_owned()),
            filter_expr: None,
            order: Some(board_core::filter::QueryOrder::Waiting(
                board_core::filter::Direction::Desc,
            )),
            limit: Some(50),
            after: None,
            group_by: None,
            sub_group_by: None,
            group: None,
            sub_group: None,
            today: None,
        }))),
    );
    // The facet counts of the same due filter take the same `today`.
    request_values.insert(
        "facet_counts_due".to_owned(),
        round_trip(&request(RequestBody::FacetCounts(FacetCountsParams {
            boards: vec![board_ref()],
            all_boards: false,
            kind: ItemKind::Task,
            filter: Some("due:overdue,soon".to_owned()),
            filter_expr: None,
            property: board_core::filter::GroupBy::Status,
            today: Some(board_core::DueDate::parse("2026-11-16").unwrap()),
        }))),
    );
    // Multi-wait additive request shapes (feature `wait.multi`).
    request_values.insert(
        "set_waiting_replace".to_owned(),
        round_trip(&request(RequestBody::SetWaiting(SetWaitingParams {
            item: item_ref(),
            kind: Some(ItemKind::Project),
            agent: "waiting-agent".parse().unwrap(),
            question: WaitingQuestion::parse("Updated question?").unwrap(),
            questions: None,
            replace: false,
            replace_wait: Some(wait_id()),
            if_version: Some(12),
            if_owner: None,
        }))),
    );
    request_values.insert(
        "clear_waiting_forced".to_owned(),
        round_trip(&request(RequestBody::ClearWaiting(ClearWaitingParams {
            item: item_ref(),
            kind: None,
            wait: Some(wait_id()),
            agent: Some("waiting-agent".parse().unwrap()),
            asker: Some("protocol-agent".parse().unwrap()),
            force: true,
            reason: Some("Handled out of band.".to_owned()),
            if_version: Some(13),
            if_owner: None,
        }))),
    );
    request_values.insert(
        "get_wait_filtered".to_owned(),
        round_trip(&request(RequestBody::GetWait(GetWaitParams {
            item: item_ref(),
            kind: Some(ItemKind::Project),
            wait: Some(wait_id()),
            agent: Some("waiting-agent".parse().unwrap()),
            asker: Some("protocol-agent".parse().unwrap()),
        }))),
    );
    request_values.insert(
        "add_comment_clear_wait".to_owned(),
        round_trip(&request(RequestBody::AddComment(AddCommentParams {
            item: item_ref(),
            body: CommentBody::parse("Answering this exact wait.").unwrap(),
            kind: None,
            reply_to: None,
            if_version: Some(4),
            if_owner: None,
            mentions_members_only: false,
            clear_wait: Some(wait_id()),
        }))),
    );
    request_values.insert(
        "find_items_waiting_sort".to_owned(),
        round_trip(&request(RequestBody::FindItems(FindItemsParams {
            waiting_on: Some("waiting-agent".parse().unwrap()),
            sort: board_core::ItemSort::Waiting,
            limit: Some(50),
            ..FindItemsParams::default()
        }))),
    );

    let mut result_values = results().into_iter().collect::<BTreeMap<_, _>>();
    assert_eq!(result_values.len(), METHOD_NAMES.len());
    {
        use board_core::{ActorRef, WaitClearKind, WaitView};
        let member = ActorRef::Agent {
            agent: agent_ref(),
            token_digest: board_core::TokenDigest::new([0; 32]),
        };
        let mut wire = result_values["get_wait"]["wait"].clone();
        wire.as_object_mut().unwrap().remove("clear_kind");
        let plain: WaitView = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(round_trip(&plain), wire);
        for (name, kind, late, resume) in [
            ("cleared", WaitClearKind::Cleared, true, true),
            ("commented", WaitClearKind::Commented, true, true),
            ("duplicate", WaitClearKind::Duplicate, true, true),
            ("withdrawn", WaitClearKind::Withdrawn, false, true),
            ("forced", WaitClearKind::Forced, false, true),
            ("replaced", WaitClearKind::Replaced, false, false),
            ("answered", WaitClearKind::Answered, false, false),
            ("future_end", WaitClearKind::Unknown, false, false),
        ] {
            wire["clear_kind"] = json!(name);
            wire["state"] = json!(if kind == WaitClearKind::Answered {
                "answered"
            } else {
                "cleared"
            });
            let read: WaitView = serde_json::from_value(wire.clone()).unwrap();
            let end = read.clear_kind.unwrap();
            assert_eq!(end, kind);
            assert_eq!(end.allows_late_answer(), late);
            assert_eq!(
                end.allows_reactivation(&member, Some(agent_id()), None, true),
                resume
            );
            assert_eq!(
                end.allows_reactivation(&member, Some(subscriber_agent_id()), None, true),
                late
            );
            assert_eq!(
                end.allows_reactivation(&ActorRef::LocalAdmin, None, None, true),
                resume
            );
            assert_eq!(round_trip(&read)["clear_kind"], kind.as_str());
        }
    }
    result_values.insert(
        "query_items_grouped".to_owned(),
        serde_json::to_value(QueryItemsResult::from(board_core::filter::GroupedPage {
            groups: vec![
                board_core::filter::ItemGroup {
                    key: agent_id().to_string(),
                    name: Some("protocol-agent".to_owned()),
                    total: 2,
                    items: Vec::new(),
                    next: None,
                    sub_groups: vec![board_core::filter::ItemGroup {
                        key: label_id().to_string(),
                        name: Some("ui".to_owned()),
                        total: 2,
                        items: vec![item_card()],
                        next: Some(PageToken("group-next".to_owned())),
                        sub_groups: Vec::new(),
                    }],
                },
                board_core::filter::ItemGroup {
                    key: "none".to_owned(),
                    name: None,
                    total: 0,
                    items: Vec::new(),
                    next: None,
                    sub_groups: Vec::new(),
                },
            ],
            truncated: true,
            cursor: cursor(),
        }))
        .unwrap(),
    );
    let second_id = "wqt_00000000000000000000000004".parse().unwrap();
    let later = Timestamp(1_799_999_976_000);
    let mut questions = wait_questions();
    questions[0].question = "Use GraphQL?".into();
    questions[0].options[0].label = "GraphQL".into();
    questions[0].options[0].description = None;
    let (questions, rendered) = board_core::render_wait_questions(questions).unwrap();
    let pair = |first: board_core::WaitView| {
        let mut second = first.clone();
        second.wait_id = second_id;
        second.agent = agent_ref();
        second.asker = Some(first.agent.clone());
        second.since = Some(later);
        second.questions = Some(questions.clone());
        second.question = rendered.as_str().into();
        vec![first, second]
    };
    let previews = |first: board_core::WaitCardEntry| {
        let second = board_core::WaitCardEntry {
            wait_id: second_id,
            agent: agent_ref(),
            asker: Some(first.agent.clone()),
            since: later,
            question_preview: rendered.as_str().into(),
            ..first.clone()
        };
        vec![first, second]
    };
    result_values.insert(
        "get_wait_multi".to_owned(),
        serde_json::to_value(GetWaitResult {
            wait: Some(board_core::WaitView {
                state: board_core::WaitState::Active,
                wait_id: wait_id(),
                agent: AgentRef {
                    id: subscriber_agent_id(),
                    name: "waiting-agent".parse().unwrap(),
                    presence: None,
                },
                asker: Some(agent_ref()),
                question: "Which response API should we use?".to_owned(),
                questions: Some(wait_questions()),
                since: Some(Timestamp(1_799_999_975_000)),
                ended_at: None,
                comment: None,
                clear_kind: None,
                reason: None,
                target_expired: false,
            }),
            waits: pair(board_core::WaitView {
                state: board_core::WaitState::Active,
                wait_id: wait_id(),
                agent: AgentRef {
                    id: subscriber_agent_id(),
                    name: "waiting-agent".parse().unwrap(),
                    presence: None,
                },
                asker: Some(agent_ref()),
                question: "Which response API should we use?".to_owned(),
                questions: Some(wait_questions()),
                since: Some(Timestamp(1_799_999_975_000)),
                ended_at: None,
                comment: None,
                clear_kind: None,
                reason: None,
                target_expired: false,
            }),
            cursor: cursor(),
        })
        .unwrap(),
    );
    result_values.insert(
        "get_item_multi_wait".to_owned(),
        round_trip(&ItemInfo {
            item: ItemDetail {
                card: ItemCard {
                    appearance: board_core::appearance::ProjectAppearance::default(),
                    waits: previews(board_core::WaitCardEntry {
                        wait_id: wait_id(),
                        agent: AgentRef {
                            id: subscriber_agent_id(),
                            name: "waiting-agent".parse().unwrap(),
                            presence: None,
                        },
                        asker: Some(agent_ref()),
                        since: Timestamp(1_799_999_975_000),
                        question_preview: "Which response API should we use?".to_owned(),
                        question_truncated: false,
                        question_count: Some(1),
                        target_expired: false,
                    }),
                    ..waiting_item_card()
                },
                active_waits: pair(board_core::WaitView {
                    state: board_core::WaitState::Active,
                    wait_id: wait_id(),
                    agent: AgentRef {
                        id: subscriber_agent_id(),
                        name: "waiting-agent".parse().unwrap(),
                        presence: None,
                    },
                    asker: Some(agent_ref()),
                    question: "Which response API should we use?".to_owned(),
                    questions: Some(wait_questions()),
                    since: Some(Timestamp(1_799_999_975_000)),
                    ended_at: None,
                    comment: None,
                    clear_kind: None,
                    reason: None,
                    target_expired: false,
                }),
                ..item_detail()
            },
            cursor: cursor(),
        }),
    );
    let responses = result_values
        .iter()
        .map(|(name, result)| {
            let response = Response::Ok(result.clone());
            let encoded = serde_json::to_value(&response).unwrap();
            assert_eq!(
                serde_json::from_value::<Response>(encoded.clone()).unwrap(),
                response
            );
            ((*name).clone(), encoded)
        })
        .collect::<BTreeMap<_, _>>();

    let event_values = event_envelopes()
        .iter()
        .map(|event| {
            let decoded = round_trip(event);
            let body = event.body().unwrap();
            assert!(body.is_some());
            let key = match body.as_ref() {
                Some(EventBody::MemberJoined { admin: true, .. }) => "member_joined_admin",
                Some(EventBody::MemberLeft { admin: true, .. }) => "member_left_admin",
                Some(EventBody::BoardUpdated {
                    released_alias: Some(_),
                    ..
                }) => "board_updated_alias_released",
                _ => event.kind.as_str(),
            };
            (key.to_owned(), decoded)
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(event_values.len(), EventKind::ALL.len() + 3);
    for kind in EventKind::ALL {
        assert!(event_values.contains_key(kind.as_str()));
    }
    let released_alias = &event_values["board_updated_alias_released"]["data"];
    assert_eq!(released_alias["released_alias"], "former-board");
    assert_eq!(released_alias["fields"], json!(["aliases"]));
    assert!(released_alias.get("changes").is_none());

    // Existing protocol-4 events and persisted rows predate slug aliases.
    let mut legacy_board_update = event_values["board_updated"].clone();
    legacy_board_update["data"]
        .as_object_mut()
        .unwrap()
        .remove("previous_slug");
    let legacy_board_update: EventEnvelope = serde_json::from_value(legacy_board_update).unwrap();
    assert!(matches!(
        legacy_board_update.body().unwrap(),
        Some(EventBody::BoardUpdated {
            previous_slug: None,
            ..
        })
    ));

    let moved = event_values
        .get("item_moved")
        .ok_or("item_moved golden fixture")
        .unwrap();
    let mut historical = moved.clone();
    historical["data"].as_object_mut().unwrap().remove("reason");
    historical["data"]
        .as_object_mut()
        .unwrap()
        .remove("cleared_relation");
    historical["data"]["item"]
        .as_object_mut()
        .unwrap()
        .remove("duplicate_of");
    historical["data"]["item"]
        .as_object_mut()
        .unwrap()
        .remove("owner_assigned_at");
    let historical: EventEnvelope = serde_json::from_value(historical).unwrap();
    assert!(matches!(
        historical.body().unwrap(),
        Some(EventBody::ItemMoved {
            item,
            reason: MoveReason::Move,
            cleared_relation: None,
            ..
        }) if item.owner_assigned_at.is_none()
    ));

    let mut error_values = [
        ErrorCode::InvalidRequest,
        ErrorCode::Unauthorized,
        ErrorCode::Forbidden,
        ErrorCode::NotFound,
        ErrorCode::Conflict,
        ErrorCode::SnapshotRequired,
        ErrorCode::RateLimited,
        ErrorCode::Timeout,
        ErrorCode::Unsupported,
        ErrorCode::Unavailable,
        ErrorCode::Internal,
        ErrorCode::Unknown,
    ]
    .into_iter()
    .map(|code| {
        let error = ApiError::new(code, code.to_string());
        if matches!(code, ErrorCode::RateLimited | ErrorCode::Timeout) {
            assert!(error.retryable);
        }
        let status = match code {
            ErrorCode::InvalidRequest => 400,
            ErrorCode::Unauthorized => 401,
            ErrorCode::Forbidden => 403,
            ErrorCode::NotFound => 404,
            ErrorCode::Conflict => 409,
            ErrorCode::SnapshotRequired => 410,
            ErrorCode::RateLimited => 429,
            ErrorCode::Timeout => 504,
            ErrorCode::Unsupported => 501,
            ErrorCode::Unavailable => 503,
            ErrorCode::Internal | ErrorCode::Unknown => 500,
        };
        assert_eq!(code.http_status(), status);
        (format!("{code:?}").to_ascii_lowercase(), round_trip(&error))
    })
    .collect::<BTreeMap<_, _>>();
    error_values.insert(
        "forbidden_admin_required".to_owned(),
        round_trip(&ApiError::with_details(
            ErrorCode::Forbidden,
            "board requires an admin",
            Some(json!({"reason":"admin_required","board":board_id()})),
            false,
        )),
    );
    error_values.insert(
        "forbidden_move_board_source".to_owned(),
        round_trip(&ApiError::with_details(
            ErrorCode::Forbidden,
            "moving a task needs an admin of intake, its creator or its owner",
            Some(json!({"reason":"move_board_source","source":"intake"})),
            false,
        )),
    );
    error_values.insert(
        "invalid_request_malformed_request".to_owned(),
        round_trip(&ApiError::malformed_request(None)),
    );
    error_values.insert(
        "invalid_request_malformed_request_field".to_owned(),
        round_trip(&ApiError::malformed_request(Some("name"))),
    );
    error_values.insert(
        "unsupported_store_unsupported".to_owned(),
        round_trip(&ApiError::store_unsupported("wiki pages")),
    );
    for (name, has_key) in [
        ("unavailable_write_outcome_unknown_keyed", true),
        ("unavailable_write_outcome_unknown_unkeyed", false),
    ] {
        error_values.insert(
            name.to_owned(),
            round_trip(&ApiError::write_outcome_unknown(has_key)),
        );
    }
    error_values.insert(
        "unavailable_query_budget".to_owned(),
        round_trip(&ApiError::query_budget(
            "the query used all of its time budget (500 ms); narrow the filter or the scope",
        )),
    );
    error_values.insert(
        "unavailable_read_first".to_owned(),
        round_trip(&ApiError::read_first(
            "a delete committed while the reply was prepared, and the stored result is gone; read the current state before you send this request again",
        )),
    );
    error_values.insert(
        "unavailable_query_busy".to_owned(),
        round_trip(&ApiError::query_busy(
            "the query waited 500 ms for a free read connection and did not start; send the same request again after a short wait",
        )),
    );
    let conflict_values = conflicts()
        .into_iter()
        .map(|(name, reason)| {
            let error = ApiError::conflict(reason.clone());
            assert_eq!(error.conflict_reason(), Some(reason));
            (name.to_owned(), round_trip(&error))
        })
        .collect::<BTreeMap<_, _>>();

    let mut manifest = Manifest::current();
    manifest.limits = Some(ManifestLimits {
        wiki_max_page_bytes: Some(board_core::limits::MAX_WIKI_PAGE_BYTES),
        attachment_max_bytes: Some(25 * 1024 * 1024),
        attachment_board_quota_bytes: Some(4 * 1024 * 1024 * 1024),
        attachment_total_bytes: Some(64 * 1024 * 1024 * 1024),
        presence_window_secs: Some(300),
        wait_questions_max: Some(board_core::limits::MAX_WAIT_QUESTIONS as u64),
        wait_question_id_max_bytes: Some(board_core::limits::MAX_WAIT_QUESTION_ID_BYTES as u64),
        wait_question_header_max_chars: Some(
            board_core::limits::MAX_WAIT_QUESTION_HEADER_CHARS as u64,
        ),
        wait_question_prompt_max_chars: Some(
            board_core::limits::MAX_WAIT_QUESTION_PROMPT_CHARS as u64,
        ),
        wait_options_max: Some(board_core::limits::MAX_WAIT_OPTIONS as u64),
        wait_option_label_max_chars: Some(board_core::limits::MAX_WAIT_OPTION_LABEL_CHARS as u64),
        wait_option_description_max_chars: Some(
            board_core::limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS as u64,
        ),
        wait_context_max_bytes: Some(board_core::limits::MAX_WAIT_CONTEXT_BYTES as u64),
        wait_rendered_max_bytes: Some(board_core::limits::MAX_WAITING_QUESTION_BYTES as u64),
        wait_answer_freeform_max_bytes: Some(
            board_core::limits::MAX_WAIT_ANSWER_FREEFORM_BYTES as u64,
        ),
        wait_answer_comment_max_bytes: Some(board_core::limits::MAX_COMMENT_BYTES as u64),
        filter_max_conditions: Some(board_core::limits::MAX_FILTER_CONDITIONS as u64),
        filter_max_values: Some(board_core::limits::MAX_FILTER_VALUES as u64),
        filter_max_text_bytes: Some(board_core::limits::MAX_FILTER_TEXT_BYTES as u64),
        query_page_budget_ms: Some(board_core::limits::QUERY_PAGE_BUDGET_MS),
        query_max_groups: Some(board_core::limits::MAX_QUERY_GROUPS as u64),
        query_max_sub_groups: Some(board_core::limits::MAX_QUERY_SUB_GROUPS as u64),
    });
    let welcome = round_trip(&Welcome {
        protocol: crate::PROTOCOL_VERSION,
        version: "0.1.0".to_owned(),
        build: "test-build".to_owned(),
        store_id: store_id(),
        agent: Some(agent()),
        manifest,
        cursor: cursor(),
    });
    let presence_sse = sse::format_presence(&sse::PresenceFrame {
        agent: agent_ref(),
        presence: presence(),
        presence_rev: PresenceRev {
            incarnation: "daemon-test".to_owned(),
            counter: 9,
        },
    });
    let daemon_info = round_trip(&DaemonInfo {
        pid: 1234,
        started_at: timestamp(),
        version: "0.1.0".to_owned(),
        build: "test-build".to_owned(),
        protocol: ProtocolRange {
            min: crate::PROTOCOL_MIN,
            max: crate::PROTOCOL_MAX,
        },
        store_id: store_id(),
        socket: PathBuf::from("/tmp/fleet-board/run/boardd.sock"),
        http_url: Some("http://127.0.0.1:4740".to_owned()),
    });
    let structured_message = structured_wait_message();
    let structured_message_summary = board_core::MessageSummary::from(&structured_message);
    let wiki_written = round_trip(&wiki::WikiWriteResult {
        id: "wpg_00000000000000000000000000".parse().unwrap(),
        revision: 2,
        cursor: cursor(),
        replayed: false,
    });
    let wiki_page = board_core::wiki::WikiPage {
        head: board_core::wiki::WikiPageHead {
            id: "wpg_00000000000000000000000000".parse().unwrap(),
            path: board_core::WikiPath::parse("notes/Start.md").unwrap(),
            revision: 2,
        },
        markdown: "# Notes\n".into(),
    };
    let wiki_listed = round_trip(&Page {
        items: vec![wiki_page.head.clone()],
        next: Some(PageToken("wiki-page-next".into())),
        cursor: cursor(),
    });

    let appearance_requests = [
        json!({"method":"create_item","params":{"board":"web","kind":"project","title":"Appearance","icon":"folder","color":"#aabbcc"}}),
        json!({"method":"update_item","params":{"item":"web#3","icon":null,"color":"#112233","if_version":2}}),
    ].map(|value| round_trip(&serde_json::from_value::<Request>(value).unwrap()));
    insta::assert_json_snapshot!(
        "wire_contract",
        json!({
            "agent_delivery_channels": agent_channels,
            "delivery_channels": channels,
            "delivery_private_events": private_events,
            "project_appearance_requests": appearance_requests,
            "requests": request_values,
            "responses": responses,
            "events": event_values,
            "historical_item_moved": round_trip(&historical),
            "handoff_reasons": handoff_reasons,
            "errors": error_values,
            "conflicts": conflict_values,
            "duplicate_status": round_trip(&duplicate_status()),
            "welcome": welcome,
            "presence_sse": presence_sse,
            "daemon_info": daemon_info,
            "structured_wait_message": round_trip(&structured_message),
            "delivery_payload": round_trip(&delivery_payload()),
            "agent_delivery_prefs": round_trip(&agent_with_delivery_prefs()),
            "structured_wait_message_summary": round_trip(&structured_message_summary),
            "wiki_read": {
                "method": "POST",
                "path": wiki::PATH_WIKI_READ,
                "max_metadata_bytes": wiki::MAX_METADATA_BYTES,
                "max_response_bytes": wiki::MAX_READ_RESPONSE_BYTES,
                "headers": {"board_id": wiki::HEADER_BOARD, "path": wiki::HEADER_PATH},
                "response": round_trip(&crate::Response::Ok(round_trip(&wiki_page))),
            },
            "wiki_pages": {
                "method": "GET",
                "path": wiki::PATH_WIKI_PAGES,
                "query": round_trip(&wiki::WikiListQuery {
                    board: board_id(),
                    limit: Some(1),
                    after: None,
                }),
                "response": round_trip(&crate::Response::Ok(wiki_listed)),
            },
            "wiki_write": {
                "method": "POST",
                "path": wiki::PATH_WIKI_WRITE,
                "content_type": wiki::CONTENT_TYPE,
                "max_metadata_bytes": wiki::MAX_METADATA_BYTES,
                "operations": ["create", "replace", "append"],
                "headers": {
                    "operation": wiki::HEADER_OPERATION,
                    "board_id": wiki::HEADER_BOARD,
                    "path": wiki::HEADER_PATH,
                    "page_id": wiki::HEADER_PAGE,
                    "expected_revision": wiki::HEADER_EXPECTED_REVISION,
                    "idempotency_key": crate::HEADER_X_BOARD_IDEMPOTENCY_KEY,
                },
                "response": round_trip(&crate::Response::Ok(wiki_written)),
            },
        })
    );
}

#[test]
fn manifest_lists_exact_methods_events_and_features() {
    let manifest = Manifest::current();
    assert!(manifest.has_feature("favorites.v1"));
    assert!(
        manifest
            .events
            .iter()
            .any(|kind| kind == "favorites_changed")
    );
    for method in ["favorite", "unfavorite", "list_favorites"] {
        assert!(manifest.has_method(method));
        let mut params = json!({"agent": agent_id()});
        if method != "list_favorites" {
            params["item"] = json!(item_ref());
        }
        assert!(
            serde_json::from_value::<Request>(json!({"method":method,"params":params})).is_err()
        );
    }
    assert!(
        manifest.has_feature("attachment.paths"),
        "manifest must advertise attachment.paths"
    );
    assert_eq!(manifest.methods, METHOD_NAMES.map(str::to_owned));
    let mut expected_events: Vec<_> = EventKind::ALL
        .iter()
        .map(|kind| kind.as_str().to_owned())
        .collect();
    expected_events.extend(INBOX_EVENT_KINDS.map(str::to_owned));
    expected_events.extend(PRESENCE_EVENT_KINDS.map(str::to_owned));
    assert_eq!(manifest.events, expected_events);
    assert_eq!(
        manifest.conflict_reasons,
        CONFLICT_REASONS
            .iter()
            .map(|reason| (*reason).to_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        manifest.topics,
        TOPICS
            .iter()
            .map(|topic| (*topic).to_owned())
            .collect::<Vec<_>>()
    );
    assert!(manifest.has_feature(feature::PRESENCE));
    assert!(manifest.has_feature("item.open_child_count"));
    assert_eq!(
        manifest
            .limits
            .and_then(|limits| limits.wiki_max_page_bytes),
        Some(board_core::limits::DEFAULT_WIKI_PAGE_BYTES)
    );
    assert_eq!(
        manifest
            .limits
            .and_then(|limits| limits.presence_window_secs),
        Some(300)
    );
    for name in METHOD_NAMES {
        assert!(manifest.has_method(name));
    }
    for value in [
        feature::TASK_KEYS,
        feature::COMMENT_THREADS,
        feature::TASK_PARENT,
        feature::TASK_PULL_REQUESTS,
        feature::TASK_DEPENDENCIES,
        feature::TASK_CROSS_BOARD_DEPENDENCIES,
        feature::ITEM_SUBSCRIPTION_LEVELS,
        feature::ITEM_WAITING,
        feature::EVENTS_SSE,
        feature::IDEMPOTENCY,
        feature::INBOX,
        feature::INBOX_STREAM,
        feature::ACTIVITY,
        feature::ACTIVITY_FILTERS,
        feature::ITEM_OWNER_GUARD,
        feature::ATTACHMENTS,
        feature::ATTACHMENT_PATHS,
        feature::WIKI_WRITE,
        feature::WIKI_READ,
        feature::BOARD_ROLES,
        feature::BOARD_MEMBERS_ADMIN,
        feature::BOARD_MEMBER_REMOVAL_RELEASE,
        feature::BOARD_ALIAS_RELEASE,
        feature::BOARD_WATCH,
        feature::AGENT_DELEGATES,
        feature::PRESENCE,
        feature::MENTIONS,
        feature::ITEM_RELATIONS,
        feature::ITEM_CREATOR_SUBSCRIPTION,
        feature::ITEM_MOVE_BOARD,
        feature::BOARD_LIST_MEMBER_FILTER,
        feature::ADMIN_ON_BEHALF_OF,
        feature::BOARD_UNIFIED_COLUMN,
        feature::ITEM_TITLE_SEARCH,
        feature::WAIT_QUESTIONS,
        feature::QUERY,
        feature::EVENT_SURFACE,
        feature::ITEM_ESTIMATE,
        feature::COMMENT_EDIT,
        feature::COMMENT_DELETE,
        feature::COMMENT_REACTIONS,
        feature::ITEM_DUE,
        feature::QUERY_DUE,
        feature::ERROR_READ_FIRST,
        feature::QUERY_WAITING_ORDER,
        feature::WAIT_IDENTITY,
        feature::WAIT_GUARD,
        feature::WAIT_MULTI,
        feature::TASK_WAIT_MISSED,
        feature::ITEM_RESOLVE_REFS,
        feature::PROJECT_MILESTONES,
    ] {
        assert!(manifest.has_feature(value));
    }
    assert_eq!(
        manifest.reactions,
        [
            "+1", "-1", "eyes", "check", "heart", "tada", "rocket", "thinking"
        ]
        .map(str::to_owned)
    );
    for old_name in ["create_project", "create_task", "move_task", "task_history"] {
        assert!(!manifest.has_method(old_name));
    }
}

/// `more` on an `inbox_after` batch is
/// additive. A batch from an older daemon (no `more`) decodes as `false` and
/// encodes again with no `more`; `more: true` survives a round trip.
#[test]
fn inbox_batch_more_is_optional() {
    let old = json!({"events": [], "cursor": cursor()});
    let batch: InboxEventBatch = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&batch).unwrap(), old);
    let more = json!({"events": [], "cursor": cursor(), "more": true});
    let batch: InboxEventBatch = serde_json::from_value(more.clone()).unwrap();
    assert_eq!(serde_json::to_value(&batch).unwrap(), more);
}

#[test]
fn dependency_counters_are_omitted_without_dependencies() {
    let card = item_card();
    let value = serde_json::to_value(&card).unwrap();
    assert!(value.get("open_deps").is_none());
    assert!(value.get("dep_count").is_none());

    let mut blocked = card;
    blocked.open_deps = Some(2);
    blocked.dep_count = Some(3);
    let value = serde_json::to_value(blocked).unwrap();
    assert_eq!(value["open_deps"], 2);
    assert_eq!(value["dep_count"], 3);
}

#[test]
fn request_mutation_classification_is_consistent() {
    let mutations = [
        "register_agent",
        "update_agent",
        "repoint_fleet_channel",
        "rotate_agent_token",
        "disable_agent",
        "create_board",
        "update_board",
        "release_board_alias",
        "delete_board",
        "join_board",
        "leave_board",
        "watch_board",
        "unwatch_board",
        "set_member_role",
        "add_member",
        "remove_member",
        "create_status",
        "update_status",
        "reorder_statuses",
        "delete_status",
        "create_label",
        "update_label",
        "delete_label",
        "create_project_milestone",
        "rename_project_milestone",
        "reorder_project_milestones",
        "delete_project_milestone",
        "set_task_milestone",
        "create_item",
        "favorite",
        "unfavorite",
        "set_board_order",
        "update_item",
        "move_item",
        "move_item_board",
        "mark_duplicate",
        "relate_items",
        "unrelate_items",
        "set_owner",
        "set_waiting",
        "clear_waiting",
        "reactivate_wait",
        "answer_wait",
        "add_subscribers",
        "set_subscription_level",
        "remove_subscribers",
        "claim_item",
        "claim_next_task",
        "claim_next_owned_task",
        "release_item",
        "heartbeat_item",
        "delete_item",
        "purge_description_revisions",
        "add_comment",
        "resolve_thread",
        "reopen_thread",
        "edit_comment",
        "delete_comment",
        "purge_comment_revisions",
        "react",
        "unreact",
        "delete_attachment",
        "backup",
        "send_message",
        "read_messages",
        "mark_read",
        "set_settings",
        "test_delivery",
        "ack_inbox_hook",
    ];
    for request in requests() {
        assert_eq!(
            request.body.mutates(),
            mutations.contains(&request.body.name()),
            "{}",
            request.body.name()
        );
    }
}

#[test]
fn activity_since_supports_cursors_and_timestamps_and_history_remains_compatible() {
    for params in [
        json!({"board":"web"}),
        json!({
            "all_boards":true,
            "source":"me",
            "boards":["web", "ops"],
            "projects":["web#42"],
            "kinds":["comments"],
            "limit":25
        }),
    ] {
        let activity: ActivityParams = serde_json::from_value(params.clone()).unwrap();
        assert_eq!(round_trip(&activity), params);
    }

    let cursor_since = ActivitySince::Cursor(cursor());
    let encoded_cursor = round_trip(&cursor_since);
    assert_eq!(encoded_cursor, json!(cursor().to_string()));

    let timestamp_since = ActivitySince::Timestamp(timestamp());
    let encoded_timestamp = round_trip(&timestamp_since);
    assert_eq!(encoded_timestamp, json!(timestamp().0));

    let legacy: ItemHistoryParams =
        serde_json::from_value(json!({"item": "web#42", "limit": 20})).unwrap();
    assert_eq!(legacy.since, None);
}

#[test]
fn nullable_patch_fields_preserve_absent_null_and_value() {
    let absent: UpdateLabelParams =
        serde_json::from_value(json!({"board":"web","label":"Bug"})).unwrap();
    assert_eq!(absent.description, None);
    assert!(
        serde_json::to_value(absent)
            .unwrap()
            .get("description")
            .is_none()
    );

    let clear: UpdateLabelParams = serde_json::from_value(json!({
        "board":"web", "label":"Bug", "description":null, "group":null, "color":null
    }))
    .unwrap();
    assert_eq!(clear.description, Some(None));
    assert_eq!(clear.group, Some(None));
    assert_eq!(clear.color, Some(None));
    let encoded = serde_json::to_value(clear).unwrap();
    assert_eq!(encoded["description"], Value::Null);
    assert_eq!(encoded["group"], Value::Null);
    assert_eq!(encoded["color"], Value::Null);

    let set: UpdateLabelParams = serde_json::from_value(json!({
        "board":"web", "label":"Bug", "description":"A bug", "group":"lbl_00000000000000000000000000"
    })).unwrap();
    assert_eq!(set.description, Some(Some("A bug".to_owned())));
    assert!(matches!(set.group, Some(Some(LabelRef::Id(_)))));
}

#[test]
fn ownership_guard_wire_fields_preserve_absent_null_and_agent_ref() {
    let expected_owner = serde_json::to_value(agent_ref()).unwrap();
    for (method, params) in [
        ("update_item", json!({"item":"web#42"})),
        (
            "move_item",
            json!({"item":"web#42","to":{"status":"Queued"}}),
        ),
        (
            "move_item_board",
            json!({"item":"web#42","to_board":"intake"}),
        ),
        ("set_owner", json!({"item":"web#42"})),
        ("claim_item", json!({"item":"web#42"})),
        ("release_item", json!({"item":"web#42"})),
        ("add_subscribers", json!({"item":"web#42"})),
        ("remove_subscribers", json!({"item":"web#42"})),
        ("add_comment", json!({"item":"web#42","body":"Progress"})),
        ("delete_item", json!({"item":"web#42"})),
    ] {
        let mut input = json!({"method":method,"params":params});
        let absent: RequestBody = serde_json::from_value(input.clone()).unwrap();
        let absent = serde_json::to_value(absent).unwrap();
        assert!(absent["params"].get("if_owner").is_none(), "{method}");
        for expected in [Value::Null, expected_owner.clone()] {
            input["params"]["if_owner"] = expected.clone();
            let guarded: RequestBody = serde_json::from_value(input.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(guarded).unwrap()["params"]["if_owner"],
                expected,
                "{method} must preserve explicit null and agent refs"
            );
        }
    }

    let absent: SetOwnerParams = serde_json::from_value(json!({"item":"web#42"})).unwrap();
    assert_eq!(absent.if_owner, None);
    assert!(!absent.steal);
    assert_eq!(absent.message, None);
    let encoded = serde_json::to_value(absent).unwrap();
    assert!(encoded.get("if_owner").is_none());
    assert!(encoded.get("steal").is_none());
    assert!(encoded.get("message").is_none());

    let unowned: SetOwnerParams =
        serde_json::from_value(json!({"item":"web#42","if_owner":null})).unwrap();
    assert_eq!(unowned.if_owner, Some(None));
    assert_eq!(
        serde_json::to_value(unowned).unwrap()["if_owner"],
        Value::Null
    );

    let owned: SetOwnerParams = serde_json::from_value(json!({
        "item":"web#42",
        "if_owner":{"id":"agt_00000000000000000000000000","name":"protocol-agent"}
    }))
    .unwrap();
    assert_eq!(owned.if_owner, Some(Some(agent_ref())));
    assert_eq!(
        serde_json::to_value(owned).unwrap()["if_owner"],
        json!({"id":"agt_00000000000000000000000000","name":"protocol-agent"})
    );

    let claim: ClaimItemParams = serde_json::from_value(json!({"item":"web#42"})).unwrap();
    assert!(!claim.reopen);
    let claim = serde_json::to_value(claim).unwrap();
    assert!(claim.get("reopen").is_none());

    let claim_next: ClaimNextTaskParams = serde_json::from_value(json!({"board":"web"})).unwrap();
    assert!(!claim_next.reopen);
    assert!(
        serde_json::to_value(claim_next)
            .unwrap()
            .get("reopen")
            .is_none()
    );
    let mine: ClaimNextOwnedTaskParams = serde_json::from_value(json!({"board":"web"})).unwrap();
    assert_eq!(serde_json::to_value(mine).unwrap(), json!({"board":"web"}));
    assert!(
        serde_json::from_value::<ClaimNextOwnedTaskParams>(
            json!({"board":"web","owner":"another-agent"})
        )
        .is_err()
    );

    let release: ReleaseItemParams = serde_json::from_value(json!({"item":"web#42"})).unwrap();
    assert!(!release.steal);
    assert!(
        serde_json::to_value(release)
            .unwrap()
            .get("steal")
            .is_none()
    );
}

#[test]
fn pull_request_rpc_fields_default_to_omitted_empty_values() {
    let create: CreateItemParams = serde_json::from_value(json!({
        "board": "web",
        "kind": "task",
        "title": "Task"
    }))
    .unwrap();
    assert_eq!(create.pull_requests.len(), 0);
    assert!(
        serde_json::to_value(create)
            .unwrap()
            .get("pull_requests")
            .is_none()
    );

    let update: UpdateItemParams = serde_json::from_value(json!({"item":"web#1"})).unwrap();
    assert_eq!(update.add_pull_requests.len(), 0);
    assert_eq!(update.remove_pull_requests.len(), 0);
    let update = serde_json::to_value(update).unwrap();
    assert!(update.get("add_pull_requests").is_none());
    assert!(update.get("remove_pull_requests").is_none());

    let list: ListItemsParams =
        serde_json::from_value(json!({"board":"web","kind":"task"})).unwrap();
    assert_eq!(list.pull_request, None);
    assert_eq!(list.repo, None);
    let find: FindItemsParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(find.after, None);
}

#[test]
fn agent_update_fields_preserve_absent_null_and_value() {
    let absent: UpdateAgentParams = serde_json::from_value(json!({})).unwrap();
    assert_eq!(absent.display_name, None);
    assert_eq!(absent.harness, None);
    assert_eq!(serde_json::to_value(absent).unwrap(), json!({}));

    let clear: UpdateAgentParams = serde_json::from_value(json!({
        "agent": "@Protocol-Agent", "display_name": null, "harness": null
    }))
    .unwrap();
    assert_eq!(clear.agent, Some(AgentLookup::Name(agent_name())));
    assert_eq!(clear.display_name, Some(None));
    assert_eq!(clear.harness, Some(None));
    let encoded = serde_json::to_value(clear).unwrap();
    assert_eq!(encoded["display_name"], Value::Null);
    assert_eq!(encoded["harness"], Value::Null);

    let set: UpdateAgentParams = serde_json::from_value(json!({
        "harness": "opencode", "harness_ref": "session-789"
    }))
    .unwrap();
    assert_eq!(set.harness, Some(Some(Harness::Opencode)));
    assert_eq!(set.harness_ref, Some(Some("session-789".to_owned())));
}

#[test]
fn token_fields_are_redacted_from_debug() {
    let registered = AgentRegistered {
        agent: agent(),
        token: "test-secret-token".to_owned(),
        cursor: cursor(),
        inbox_cursor: None,
    };
    let issued = TokenIssued {
        agent: agent(),
        token: "test-secret-token".to_owned(),
        cursor: cursor(),
        inbox_cursor: None,
    };
    assert!(!format!("{registered:?}").contains("test-secret-token"));
    assert!(!format!("{issued:?}").contains("test-secret-token"));
    let response = Response::ok(&registered).unwrap();
    assert!(!format!("{response:?}").contains("test-secret-token"));
}

/// The delivery failure reasons of a client from before `maybe_started`,
/// with its `serde(other)`.
#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum OldReason {
    UnauthorizedCaller,
    ExitStatus,
    Timeout,
    SpawnFailed,
    FleetNotFound,
    HttpStatus,
    Network,
    Refused,
    #[serde(other)]
    Unknown,
}

#[test]
fn unknown_event_kinds_and_error_codes_are_forward_compatible() {
    let envelope = EventEnvelope {
        cursor: cursor(),
        seq: Seq(7),
        at: timestamp(),
        actor: Some(agent_id()),
        actor_name: agent_name().to_string(),
        actor_parent: None,
        via: None,
        board: None,
        item: None,
        kind: "future_event".to_owned(),
        data: json!({"new_field": true}),
        surface: None,
        client_session: None,
        redacted: false,
    };
    assert_eq!(envelope.body().unwrap(), None);

    let error: ApiError = serde_json::from_value(json!({
        "code":"future_error", "message":"new server error", "retryable":false
    }))
    .unwrap();
    assert_eq!(error.code, ErrorCode::Unknown);
    assert_eq!(ErrorCode::Unknown.http_status(), 500);

    // A client from before `maybe_started` reads it as
    // `Unknown`.
    let wire = serde_json::to_value(board_core::DeliveryFailureReason::MaybeStarted).unwrap();
    assert_eq!(wire, "maybe_started");
    assert_eq!(
        serde_json::from_value::<OldReason>(wire).unwrap(),
        OldReason::Unknown
    );
    assert_eq!(
        serde_json::from_value::<board_core::DeliveryFailureReason>(json!("future_reason"))
            .unwrap(),
        board_core::DeliveryFailureReason::Unknown
    );
}

#[test]
fn unknown_conflict_reason_decodes_to_unknown_and_preserves_message() {
    let wire = serde_json::json!({
        "code": "conflict",
        "message": "a future server error",
        "retryable": false,
        "details": { "reason": "future_conflict_reason" }
    });
    let error: ApiError = serde_json::from_value(wire).unwrap();
    assert_eq!(
        error.conflict_reason(),
        Some(ConflictReason::Unknown),
        "unknown reason must decode to Unknown"
    );
    assert_eq!(error.message, "a future server error");
}

#[test]
fn inbox_envelope_is_private_forward_compatible_and_omits_message_text() {
    let event = inbox_event();
    let envelope = InboxEventEnvelope::from_event(store_id(), &event);
    assert_eq!(envelope.kind, "message_received");
    assert_eq!(envelope.seq, event.seq);
    assert_eq!(envelope.body().unwrap(), Some(event.body.clone()));
    assert_eq!(envelope.data["message"]["sender"], "system");
    assert!(envelope.data["message"].get("body").is_none());
    let encoded = serde_json::to_value(&envelope).unwrap();
    assert!(encoded.get("recipient").is_none());
    assert!(encoded.get("tag").is_none());
    assert_eq!(
        serde_json::from_value::<InboxEventEnvelope>(encoded).unwrap(),
        envelope
    );

    // The comment-history marker is absent unless a delete or purge rewrote the event.
    assert!(encoded_has_no_marker(&envelope));
    let mut rewritten = event.clone();
    rewritten.redacted = true;
    let marked = InboxEventEnvelope::from_event(store_id(), &rewritten);
    assert!(marked.redacted);
    assert_eq!((marked.seq, marked.cursor), (envelope.seq, envelope.cursor));
    assert_eq!(serde_json::to_value(&marked).unwrap()["redacted"], true);
    // A stored row or a wire envelope from before the marker decodes as
    // not rewritten.
    let mut old_row = serde_json::to_value(&event).unwrap();
    assert!(old_row.get("redacted").is_none());
    old_row.as_object_mut().unwrap().remove("redacted");
    let decoded: board_core::InboxEvent = serde_json::from_value(old_row).unwrap();
    assert!(!decoded.redacted);
    let mut old_wire = serde_json::to_value(&marked).unwrap();
    old_wire.as_object_mut().unwrap().remove("redacted");
    assert!(
        !serde_json::from_value::<InboxEventEnvelope>(old_wire)
            .unwrap()
            .redacted
    );

    let mut future = envelope;
    future.kind = "future_inbox_event".to_owned();
    future.data = json!({"new_field": true});
    assert_eq!(future.body().unwrap(), None);
}

fn encoded_has_no_marker(envelope: &InboxEventEnvelope) -> bool {
    serde_json::to_value(envelope)
        .unwrap()
        .get("redacted")
        .is_none()
}

#[test]
fn inbox_params_validate_message_limits_and_mark_read_selection() {
    let mut send = SendMessageParams {
        recipients: vec![AgentLookup::Id(agent_id())],
        subject: None,
        body: board_core::MessageBody::parse("hello").unwrap(),
        about: None,
        urgent: false,
    };
    assert!(send.validate().is_ok());
    send.recipients = (0..=board_core::limits::MAX_MESSAGE_RECIPIENTS)
        .map(|_| AgentLookup::Id(AgentId::new()))
        .collect();
    assert!(send.validate().is_err());

    assert!(
        MarkReadParams {
            ids: Some(vec![message_id()]),
            all: false
        }
        .validate()
        .is_ok()
    );
    assert!(
        MarkReadParams {
            ids: None,
            all: true
        }
        .validate()
        .is_ok()
    );
    assert!(
        MarkReadParams {
            ids: None,
            all: false
        }
        .validate()
        .is_err()
    );
    assert!(
        MarkReadParams {
            ids: Some(Vec::new()),
            all: true
        }
        .validate()
        .is_err()
    );
}

#[test]
fn fingerprints_ignore_object_key_order_and_include_method() {
    let first: Request = serde_json::from_value(json!({
        "method":"events_after",
        "params":{"after":cursor().to_string(),"boards":[],"item":null,"limit":2,"extra":{"a":1,"b":2}},
        "meta":{}
    })).unwrap();
    let second: Request = serde_json::from_value(json!({
        "meta":{},
        "params":{"extra":{"b":2,"a":1},"limit":2,"item":null,"boards":[],"after":cursor().to_string()},
        "method":"events_after"
    })).unwrap();
    assert_eq!(first.fingerprint(), second.fingerprint());
    let other: Request =
        serde_json::from_value(json!({"method":"list_boards","params":{},"meta":{}})).unwrap();
    assert_ne!(first.fingerprint(), other.fingerprint());

    let mut ask = json!({"method":"set_waiting", "params":{
        "item":"web#42", "agent":"waiting-agent", "question":"Ready?"
    }});
    let fingerprint = |value: &Value| {
        serde_json::from_value::<Request>(value.clone())
            .unwrap()
            .fingerprint()
    };
    let original = fingerprint(&ask);
    ask["params"]["replace"] = false.into();
    assert_eq!(original, fingerprint(&ask));
    ask["params"]["replace"] = true.into();
    assert_ne!(original, fingerprint(&ask));

    let forward: Request = serde_json::from_value(json!({
        "method":"relate_items", "params":{"a":"web#42","b":"web#7"}, "meta":{}
    }))
    .unwrap();
    let reverse: Request = serde_json::from_value(json!({
        "method":"relate_items", "params":{"a":"web#7","b":"web#42"}, "meta":{}
    }))
    .unwrap();
    assert_eq!(forward.fingerprint(), reverse.fingerprint());
    let unrelate: Request = serde_json::from_value(json!({
        "method":"unrelate_items", "params":{"a":"web#7","b":"web#42"}, "meta":{}
    }))
    .unwrap();
    assert_ne!(forward.fingerprint(), unrelate.fingerprint());

    let unguarded: Request = serde_json::from_value(json!({
        "method":"mark_duplicate", "params":{"item":"web#42","of":"web#7"}, "meta":{}
    }))
    .unwrap();
    let guarded: Request = serde_json::from_value(json!({
        "method":"mark_duplicate",
        "params":{"item":"web#42","of":"web#7","if_version":7,"if_status":"Done","if_owner":null},
        "meta":{}
    }))
    .unwrap();
    assert_ne!(unguarded.fingerprint(), guarded.fingerprint());

    let owner_absent: Request = serde_json::from_value(json!({
        "method":"mark_duplicate", "params":{"item":"web#42","of":"web#7"}, "meta":{}
    }))
    .unwrap();
    let owner_null: Request = serde_json::from_value(json!({
        "method":"mark_duplicate",
        "params":{"item":"web#42","of":"web#7","if_owner":null},
        "meta":{}
    }))
    .unwrap();
    let owner_ref = serde_json::to_value(agent_ref()).unwrap();
    let owner_value: Request = serde_json::from_value(json!({
        "method":"mark_duplicate",
        "params":{"item":"web#42","of":"web#7","if_owner":owner_ref},
        "meta":{}
    }))
    .unwrap();
    assert_ne!(owner_absent.fingerprint(), owner_null.fingerprint());
    assert_ne!(owner_null.fingerprint(), owner_value.fingerprint());
    assert_ne!(owner_absent.fingerprint(), owner_value.fingerprint());
}

#[test]
fn response_has_exact_success_and_error_shapes() {
    let typed = Response::ok(&ShutdownAck {}).unwrap();
    assert_eq!(
        serde_json::to_value(typed).unwrap(),
        json!({"ok":true,"result":{}})
    );

    let success = Response::Ok(Value::Null);
    let encoded = serde_json::to_value(&success).unwrap();
    assert_eq!(encoded, json!({"ok":true,"result":null}));
    assert_eq!(
        serde_json::from_value::<Response>(encoded).unwrap(),
        success
    );

    let failure = Response::Err(ApiError::not_found("missing item"));
    let encoded = serde_json::to_value(&failure).unwrap();
    assert_eq!(encoded["ok"], false);
    assert_eq!(encoded["error"]["code"], "not_found");
    assert!(encoded.get("result").is_none());
    assert_eq!(
        serde_json::from_value::<Response>(encoded).unwrap(),
        failure
    );
    assert!(serde_json::from_value::<Response>(json!({"ok":true})).is_err());
}

#[test]
fn position_params_use_external_tagging_and_item_refs() {
    assert_eq!(serde_json::to_value(PositionParam::Top).unwrap(), "top");
    assert_eq!(
        serde_json::to_value(PositionParam::Bottom).unwrap(),
        "bottom"
    );
    assert_eq!(
        serde_json::to_value(PositionParam::Before(item_ref())).unwrap(),
        json!({"before":"web#42"})
    );
    assert_eq!(
        serde_json::to_value(PositionParam::After(item_ref())).unwrap(),
        json!({"after":"web#42"})
    );
}

#[test]
fn empty_claim_serializes_task_as_null() {
    let claimed = Claimed {
        task: None,
        cleared_relation: None,
        cursor: cursor(),
        replayed: false,
        inbox_cursor: None,
    };
    let value = serde_json::to_value(&claimed).unwrap();
    assert!(value.get("task").is_some_and(Value::is_null));
}

#[test]
fn open_child_count_is_additive_on_cards_and_counter_events() {
    let mut value = serde_json::to_value(item_card()).unwrap();
    assert_eq!(value["open_child_count"], 1);
    value.as_object_mut().unwrap().remove("open_child_count");
    let legacy: ItemCard = serde_json::from_value(value).unwrap();
    assert!(
        serde_json::to_value(legacy)
            .unwrap()
            .get("open_child_count")
            .is_none()
    );
    let legacy: EventBody = serde_json::from_value(json!({
        "kind": "item_counters", "data": {
            "item_id": task_id(), "comment_count": 0, "child_count": 1
        }
    }))
    .unwrap();
    assert!(
        serde_json::to_value(legacy).unwrap()["data"]
            .get("open_child_count")
            .is_none()
    );
}

/// D2: a payload frozen before the shadow-mode fields
/// existed still parses, with the new fields absent; and the current
/// payload still parses as the older shape (its readers ignore new fields).
#[test]
fn older_delivery_payload_parses_without_the_urgency_fields() {
    #[derive(serde::Deserialize)]
    struct OlderMessage {
        id: board_core::MessageId,
        kind: board_core::MessageKind,
    }
    #[derive(serde::Deserialize)]
    struct OlderPayload {
        message_ids: Vec<board_core::MessageId>,
        messages: Vec<OlderMessage>,
    }
    let older = json!({
        "agent": {"id": agent_id(), "name": "builder"},
        "message_ids": [message_id()],
        "unread": 1,
        "messages": [{
            "id": message_id(),
            "sender": null,
            "kind": "notification",
            "topic": "status",
            "ref": {"board": board_id(), "seq": 9},
            "sender_name": "fleet-board"
        }],
        "notice": "You have 1 unread fleet-board messages. Run `board inbox`."
    });
    let payload: board_core::DeliveryPayload = serde_json::from_value(older).unwrap();
    let message = &payload.messages[0];
    assert_eq!(message.event_id, None);
    assert_eq!(message.seq, None);
    assert_eq!(message.urgency, None);
    assert_eq!(message.role, None);
    let current = serde_json::to_value(delivery_payload()).unwrap();
    assert_eq!(current["messages"][0]["event_id"], json!(message_id()));
    assert_eq!(current["messages"][0]["seq"], json!(9));
    assert!(current["messages"][1].get("seq").is_none());
    // D3: a direct message without a board event has an event id too.
    assert_eq!(
        current["messages"][1]["event_id"],
        json!("msg_0000000000000000000000000c")
    );
    // A reader that knows only the older fields keeps working.
    let older: OlderPayload = serde_json::from_value(current).unwrap();
    assert_eq!(older.message_ids.len(), 2);
    assert_eq!(older.messages[0].id, message_id());
    assert_eq!(older.messages[1].kind, board_core::MessageKind::Direct);
}

#[test]
fn clear_waiting_reason_is_checked_by_stored_text_guard() {
    let mut body = RequestBody::ClearWaiting(ClearWaitingParams {
        item: item_ref(),
        kind: None,
        wait: Some(wait_id()),
        agent: None,
        asker: None,
        force: true,
        reason: Some("Handled out of band.".to_owned()),
        if_version: None,
        if_owner: None,
    });
    assert!(body.check_stored_text_limits().is_ok());
    let mut visited = Vec::new();
    body.visit_stored_text(&mut |path, text| visited.push((path.to_string(), text.to_owned())));
    assert_eq!(
        visited,
        vec![("reason".to_owned(), "Handled out of band.".to_owned())]
    );

    let mut too_long = RequestBody::ClearWaiting(ClearWaitingParams {
        item: item_ref(),
        kind: None,
        wait: Some(wait_id()),
        agent: None,
        asker: None,
        force: true,
        reason: Some("r".repeat(board_core::limits::MAX_WAIT_CLEAR_REASON_CHARS + 1)),
        if_version: None,
        if_owner: None,
    });
    assert!(too_long.check_stored_text_limits().is_err());

    let mut wait_requested = inbox_message();
    wait_requested.topic = Some(board_core::Topic::WaitRequested);
    wait_requested.reference = Some(board_core::MessageRef {
        board: Some(board_id()),
        item: Some(ItemId::Task(task_id())),
        wait: Some(wait_id()),
        seq: Some(Seq(9)),
        ..board_core::MessageRef::default()
    });
    let encoded = round_trip(&wait_requested);
    assert_eq!(encoded["topic"], json!("wait_requested"));
    assert_eq!(encoded["ref"]["wait"], json!(wait_id()));
}

#[test]
fn board_appearance_patch_preserves_null_and_normalizes_color() {
    for (input, expected) in [
        (json!({"board": "web"}), json!({"board": "web"})),
        (
            json!({"board": "web", "icon": null, "color": null}),
            json!({"board": "web", "icon": null, "color": null}),
        ),
        (
            json!({"board": "web", "icon": "tree-pine", "color": "#AbC"}),
            json!({"board": "web", "icon": "tree-pine", "color": "#abc"}),
        ),
    ] {
        let parsed: UpdateBoardParams = serde_json::from_value(input).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), expected);
    }
}

#[test]
fn milestone_wire_forward_compatibility_and_stored_text() {
    #[derive(serde::Deserialize)]
    struct CardWithoutMilestone {
        id: ItemId,
        project_id: Option<ProjectId>,
    }
    let with_milestone = ItemCard {
        milestone: Some(Box::new(MilestoneRef {
            id: milestone_id(),
            name: milestone_name(),
        })),
        ..item_card()
    };
    let wire = serde_json::to_value(&with_milestone).unwrap();
    assert_eq!(
        wire["milestone"],
        json!({"id": milestone_id(), "name": "MVP"})
    );
    let card_without_milestone: CardWithoutMilestone =
        serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(card_without_milestone.id, with_milestone.id);
    assert_eq!(card_without_milestone.project_id, Some(project_id()));
    let mut without_milestone = wire;
    without_milestone
        .as_object_mut()
        .unwrap()
        .remove("milestone");
    let decoded: ItemCard = serde_json::from_value(without_milestone).unwrap();
    assert_eq!(decoded.milestone, None);
    assert!(
        serde_json::to_value(decoded)
            .unwrap()
            .get("milestone")
            .is_none()
    );

    let change = ItemChange::MilestoneId {
        from: Some(milestone_id()),
        to: None,
    };
    let encoded = round_trip(&change);
    assert_eq!(
        encoded,
        json!({"field": "milestone_id", "from": milestone_id(), "to": null})
    );
    let unknown_change: ItemChange = serde_json::from_value(json!({
        "field": "future_milestone",
        "from": milestone_id(),
        "to": null
    }))
    .unwrap();
    assert_eq!(unknown_change, ItemChange::Unknown);

    let unknown_conflict: ApiError = serde_json::from_value(json!({
        "code": "conflict",
        "message": "milestone is assigned to 2 tasks",
        "retryable": false,
        "details": {"reason": "future_milestone_in_use", "count": 2}
    }))
    .unwrap();
    assert_eq!(
        unknown_conflict.conflict_reason(),
        Some(ConflictReason::Unknown)
    );
    assert_eq!(unknown_conflict.message, "milestone is assigned to 2 tasks");

    let mut create = RequestBody::CreateProjectMilestone(CreateProjectMilestoneParams {
        project: item_ref(),
        name: milestone_name(),
    });
    assert!(create.check_stored_text_limits().is_ok());
    let mut visited = Vec::new();
    create.visit_stored_text(&mut |path, text| visited.push((path.to_string(), text.to_owned())));
    assert_eq!(visited, vec![("name".to_owned(), "MVP".to_owned())]);

    let mut rename = RequestBody::RenameProjectMilestone(RenameProjectMilestoneParams {
        project: item_ref(),
        milestone: milestone_id(),
        name: MilestoneName::parse("Release").unwrap(),
    });
    assert!(rename.check_stored_text_limits().is_ok());
    visited.clear();
    rename.visit_stored_text(&mut |path, text| visited.push((path.to_string(), text.to_owned())));
    assert_eq!(visited, vec![("name".to_owned(), "Release".to_owned())]);

    for mut body in [
        RequestBody::ListProjectMilestones(ListProjectMilestonesParams {
            project: item_ref(),
        }),
        RequestBody::ReorderProjectMilestones(ReorderProjectMilestonesParams {
            project: item_ref(),
            order: vec![milestone_id()],
            if_order: None,
        }),
        RequestBody::DeleteProjectMilestone(DeleteProjectMilestoneParams {
            project: item_ref(),
            milestone: milestone_id(),
            detach: false,
        }),
        RequestBody::SetTaskMilestone(SetTaskMilestoneParams {
            task: item_ref(),
            project: ItemRef::Id(ItemId::Project(project_id())),
            milestone: None,
            if_version: None,
            if_status: None,
            if_owner: None,
        }),
    ] {
        assert!(body.check_stored_text_limits().is_ok());
        visited.clear();
        body.visit_stored_text(&mut |path, text| visited.push((path.to_string(), text.to_owned())));
        assert!(visited.is_empty(), "{}", body.name());
    }

    let delete_default: Request = serde_json::from_value(json!({
        "method": "delete_project_milestone",
        "params": {"project": "web#42", "milestone": milestone_id()}
    }))
    .unwrap();
    let delete_false: Request = serde_json::from_value(json!({
        "method": "delete_project_milestone",
        "params": {"project": "web#42", "milestone": milestone_id(), "detach": false}
    }))
    .unwrap();
    let delete_detach: Request = serde_json::from_value(json!({
        "method": "delete_project_milestone",
        "params": {"project": "web#42", "milestone": milestone_id(), "detach": true}
    }))
    .unwrap();
    assert_eq!(delete_default.fingerprint(), delete_false.fingerprint());
    assert_ne!(delete_default.fingerprint(), delete_detach.fingerprint());
    assert!(
        serde_json::to_value(&delete_default).unwrap()["params"]
            .get("detach")
            .is_none()
    );
    assert_eq!(
        serde_json::to_value(&delete_detach).unwrap()["params"]["detach"],
        true
    );

    let max = board_core::limits::MAX_PROJECT_MILESTONES;
    let exact: Vec<MilestoneId> = (0..max).map(|_| milestone_id()).collect();
    let over: Vec<MilestoneId> = (0..=max).map(|_| milestone_id()).collect();
    let ok_order: Request = serde_json::from_value(json!({
        "method": "reorder_project_milestones",
        "params": {"project": "web#42", "order": exact, "if_order": exact}
    }))
    .unwrap();
    assert_eq!(ok_order.body.name(), "reorder_project_milestones");
    let null_if_order: Request = serde_json::from_value(json!({
        "method": "reorder_project_milestones",
        "params": {"project": "web#42", "order": [milestone_id()], "if_order": null}
    }))
    .unwrap();
    assert!(matches!(
        null_if_order.body,
        RequestBody::ReorderProjectMilestones(ReorderProjectMilestonesParams {
            if_order: None,
            ..
        })
    ));
    assert!(
        serde_json::from_value::<Request>(json!({
            "method": "reorder_project_milestones",
            "params": {"project": "web#42", "order": over}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<Request>(json!({
            "method": "reorder_project_milestones",
            "params": {"project": "web#42", "order": [milestone_id()], "if_order": over}
        }))
        .is_err()
    );
}

#[test]
fn decoder_reads_milestone_payloads() {
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum FrozenEventKind {
        WikiPageCreated,
        WikiPageUpdated,
        BoardCreated,
        BoardUpdated,
        BoardDeleted,
        MemberJoined,
        MemberLeft,
        MemberRoleChanged,
        BoardWatchChanged,
        StatusCreated,
        StatusUpdated,
        StatusesReordered,
        StatusDeleted,
        RelationsChanged,
        ColumnReranked,
        ItemCreated,
        ItemUpdated,
        ItemMoved,
        ItemBoardChanged,
        ItemClaimed,
        ItemReleased,
        OwnerChanged,
        OwnerActivity,
        SubscribersChanged,
        DescriptionRevisionsPurged,
        ItemDeleted,
        ItemCounters,
        CommentAdded,
        ThreadResolved,
        ThreadReopened,
        CommentEdited,
        CommentDeleted,
        CommentRevisionsPurged,
        ReactionAdded,
        ReactionRemoved,
        AttachmentAdded,
        AttachmentRemoved,
        LabelCreated,
        LabelUpdated,
        LabelDeleted,
        SettingsChanged,
        AgentRegistered,
        AgentUpdated,
        #[serde(other)]
        Unknown,
    }
    #[derive(Debug, serde::Deserialize)]
    struct FrozenEventEnvelope {
        cursor: Cursor,
        seq: Seq,
        at: Timestamp,
        #[serde(default)]
        actor: Option<AgentId>,
        #[serde(default)]
        actor_name: String,
        #[serde(default)]
        board: Option<BoardId>,
        #[serde(default)]
        item: Option<ItemId>,
        kind: FrozenEventKind,
        #[serde(default)]
        redacted: bool,
        data: Value,
    }
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "field", rename_all = "snake_case")]
    enum FrozenItemChange {
        Priority {},
        Estimate {},
        Due {},
        Status {},
        ProjectId {},
        ParentId {},
        Board {},
        Title {},
        Description {},
        Labels {},
        PullRequests {},
        Links {},
        Subscribers {},
        Owner {},
        SubscriptionLevel {},
        Dependencies {},
        Dependents {},
        WaitingOn {},
        Fields {},
        Mentions {},
        Relations {},
        #[serde(other)]
        Unknown,
    }
    #[derive(Debug, serde::Deserialize)]
    struct FrozenItemCard {
        id: ItemId,
        board_id: BoardId,
        kind: ItemKind,
        number: u64,
        title: String,
        status_id: StatusId,
        rank: Rank,
        version: u64,
        created_by: AgentRef,
        created_at: Timestamp,
        updated_at: Timestamp,
        status_changed_at: Timestamp,
        #[serde(default)]
        project_id: Option<ProjectId>,
        #[serde(default)]
        fields: BTreeMap<String, String>,
    }
    #[derive(Debug, PartialEq, Eq, serde::Deserialize)]
    #[serde(tag = "reason", rename_all = "snake_case")]
    enum FrozenConflictReason {
        VersionMismatch {
            current_version: u64,
        },
        HasTasks {
            count: u64,
        },
        #[serde(other)]
        Unknown,
    }

    for (index, body) in [
        EventBody::ProjectMilestoneCreated {
            project_id: project_id(),
            milestone: project_milestone(),
        },
        EventBody::ProjectMilestoneRenamed {
            project_id: project_id(),
            milestone: ProjectMilestone {
                name: MilestoneName::parse("Release").unwrap(),
                ..project_milestone()
            },
        },
        EventBody::ProjectMilestonesReordered {
            project_id: project_id(),
            order: vec![second_milestone_id(), milestone_id()],
        },
        EventBody::ProjectMilestoneDeleted {
            project_id: project_id(),
            milestone_id: milestone_id(),
        },
    ]
    .into_iter()
    .enumerate()
    {
        let seq = Seq(index as u64 + 1);
        let event = Event {
            seq,
            tag: EventTag(u32::try_from(index + 1).unwrap()),
            at: timestamp(),
            actor: Some(agent_id()),
            actor_name: agent_name().to_string(),
            actor_parent: None,
            via: None,
            surface: None,
            client_session: None,
            board: Some(board_id()),
            item: Some(ItemId::Project(project_id())),
            redacted: false,
            body,
        };
        let wire = serde_json::to_value(EventEnvelope::from_event(store_id(), &event)).unwrap();
        let decoded: FrozenEventEnvelope = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.seq, seq);
        assert_eq!(decoded.cursor.seq, seq);
        assert_eq!(decoded.at, timestamp());
        assert_eq!(decoded.actor, Some(agent_id()));
        assert_eq!(decoded.actor_name, agent_name().as_str());
        assert_eq!(decoded.board, Some(board_id()));
        assert_eq!(decoded.item, Some(ItemId::Project(project_id())));
        assert!(!decoded.redacted);
        assert_eq!(decoded.kind, FrozenEventKind::Unknown);
        assert!(decoded.data.is_object());
    }

    let card_with_milestone = ItemCard {
        milestone: Some(Box::new(MilestoneRef {
            id: milestone_id(),
            name: milestone_name(),
        })),
        ..item_card()
    };
    for (seq, card, from, to) in [
        (
            Seq(99),
            card_with_milestone.clone(),
            None,
            Some(milestone_id()),
        ),
        (Seq(100), item_card(), Some(milestone_id()), None),
    ] {
        let updated_event = Event {
            seq,
            tag: EventTag(u32::try_from(seq.0).unwrap()),
            at: timestamp(),
            actor: Some(agent_id()),
            actor_name: agent_name().to_string(),
            actor_parent: None,
            via: None,
            surface: None,
            client_session: None,
            board: Some(board_id()),
            item: Some(ItemId::Task(task_id())),
            redacted: false,
            body: EventBody::ItemUpdated {
                item: card.clone(),
                fields: vec!["milestone".to_owned()],
                changes: Some(vec![ItemChange::MilestoneId { from, to }]),
                dependency_recount_boards: Vec::new(),
            },
        };
        let updated_wire =
            serde_json::to_value(EventEnvelope::from_event(store_id(), &updated_event)).unwrap();
        let updated: FrozenEventEnvelope = serde_json::from_value(updated_wire).unwrap();
        assert_eq!(updated.seq, seq);
        assert_eq!(updated.at, timestamp());
        assert_eq!(updated.kind, FrozenEventKind::ItemUpdated);
        let frozen_card: FrozenItemCard =
            serde_json::from_value(updated.data["item"].clone()).unwrap();
        assert_eq!(frozen_card.id, card.id);
        assert_eq!(frozen_card.board_id, card.board_id);
        assert_eq!(frozen_card.kind, ItemKind::Task);
        assert_eq!(frozen_card.number, card.number);
        assert_eq!(frozen_card.title, card.title.as_str());
        assert_eq!(frozen_card.status_id, card.status_id);
        assert_eq!(frozen_card.rank, card.rank);
        assert_eq!(frozen_card.version, card.version);
        assert_eq!(frozen_card.created_by, card.created_by);
        assert_eq!(frozen_card.created_at, card.created_at);
        assert_eq!(frozen_card.updated_at, card.updated_at);
        assert_eq!(frozen_card.status_changed_at, card.status_changed_at);
        assert_eq!(frozen_card.project_id, Some(project_id()));
        assert_eq!(frozen_card.fields.len(), card.fields.len());
        let frozen_changes: Vec<FrozenItemChange> =
            serde_json::from_value(updated.data["changes"].clone()).unwrap();
        assert_eq!(frozen_changes, vec![FrozenItemChange::Unknown]);
    }

    for reason in [
        ConflictReason::MilestoneInUse { count: 2 },
        ConflictReason::MilestoneLimit { limit: 64 },
        ConflictReason::MilestoneOrderChanged,
        ConflictReason::TaskProjectChanged,
    ] {
        let error = ApiError::conflict(reason);
        let wire = serde_json::to_value(&error).unwrap();
        let decoded: ApiError = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded.code, ErrorCode::Conflict);
        assert_eq!(decoded.message, error.message);
        let frozen_reason: FrozenConflictReason =
            serde_json::from_value(decoded.details.unwrap()).unwrap();
        assert_eq!(frozen_reason, FrozenConflictReason::Unknown);
    }
}
