//! The caller text a request stores.
//!
//! [`RequestBody::visit_stored_text`] names every free-text field that a
//! request writes into the store, so the daemon can refuse an agent token in
//! any of them before it calls the store (ARCHITECTURE §9). Its `match`
//! has no wildcard arm: a new method does not compile until it says which of
//! its fields are stored text, or that it has none.
//! [`RequestBody::check_stored_text_limits`] runs first: it checks the size
//! and count limits of those fields, so each text the guard reads is within
//! its size limit. A label or pull-request list stays as sent, duplicates
//! included, so only the request body size cap bounds how many entries the
//! guard reads. Its work stays linear in the size of the request.

use std::fmt;

use board_core::{CoreError, LabelRef, Link, PullRequestRef, StatusMessage};

use crate::rpc::{NewStatusParam, RequestBody};

/// The most segments a path has (`questions[2].options[0].label`).
const MAX_SEGMENTS: usize = 3;

/// Where a stored text field is in a request's params, by schema position
/// only: field names and list positions (`questions[2].options[0].label`).
/// A map field is named by its position in key order (`set_fields[3].key`),
/// so a path never repeats caller text.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FieldPath {
    segments: [(&'static str, Option<usize>); MAX_SEGMENTS],
    len: usize,
}

impl FieldPath {
    /// A top-level field.
    pub const fn new(name: &'static str) -> Self {
        Self {
            segments: [(name, None), ("", None), ("", None)],
            len: 1,
        }
    }

    /// This path, at position `index` of its last field (a list or a map).
    #[must_use]
    pub const fn at(mut self, index: usize) -> Self {
        self.segments[self.len - 1].1 = Some(index);
        self
    }

    /// This path, then the field `name` inside it. A path stays at most
    /// three fields deep: a deeper field replaces the last one.
    #[must_use]
    pub const fn then(mut self, name: &'static str) -> Self {
        if self.len < MAX_SEGMENTS {
            self.len += 1;
        }
        self.segments[self.len - 1] = (name, None);
        self
    }
}

impl fmt::Display for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, (name, index)) in self.segments[..self.len].iter().enumerate() {
            if position > 0 {
                f.write_str(".")?;
            }
            f.write_str(name)?;
            if let Some(index) = index {
                write!(f, "[{index}]")?;
            }
        }
        Ok(())
    }
}

impl fmt::Debug for FieldPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FieldPath({self})")
    }
}

/// The visitor's callback: a field's path and its text.
type Visit<'a> = dyn FnMut(FieldPath, &str) + 'a;

fn optional(visit: &mut Visit<'_>, path: FieldPath, text: Option<&str>) {
    if let Some(text) = text {
        visit(path, text);
    }
}

fn each<'t>(visit: &mut Visit<'_>, path: FieldPath, texts: impl IntoIterator<Item = &'t str>) {
    for (index, text) in texts.into_iter().enumerate() {
        visit(path.at(index), text);
    }
}

fn message(visit: &mut Visit<'_>, message: Option<&StatusMessage>) {
    optional(
        visit,
        FieldPath::new("message"),
        message.map(StatusMessage::as_str),
    );
}

fn links(visit: &mut Visit<'_>, path: FieldPath, links: &[Link]) {
    for (index, link) in links.iter().enumerate() {
        visit(path.at(index).then("target"), link.target.as_str());
        optional(visit, path.at(index).then("title"), link.title.as_deref());
    }
}

fn fields(visit: &mut Visit<'_>, path: FieldPath, fields: &board_core::ItemFields) {
    for (index, (key, value)) in fields.iter().enumerate() {
        visit(path.at(index).then("key"), key.as_str());
        visit(path.at(index).then("value"), value.as_str());
    }
}

/// Only a label name is caller text: a label id is not.
fn labels(visit: &mut Visit<'_>, path: FieldPath, labels: &[LabelRef]) {
    for (index, label) in labels.iter().enumerate() {
        if let LabelRef::Name(name) = label {
            visit(path.at(index), name.as_str());
        }
    }
}

impl RequestBody {
    /// Calls `visit` with each free-text field that this request stores,
    /// with its path (by schema position, never by caller text).
    ///
    /// Not visited, by design (ARCHITECTURE §9): delivery channel specs
    /// (`delivery_channels`, set only by the local administrator and never
    /// shown to other agents); ids, refs, enums and numbers; text a request
    /// only looks up (a status or label ref, a filter) or only reads (a
    /// harness hook fetch's session); and a backup directory.
    pub fn visit_stored_text(&self, visit: &mut dyn FnMut(FieldPath, &str)) {
        match self {
            Self::RegisterAgent(params) => {
                visit(FieldPath::new("name"), params.name.as_str());
                optional(visit, FieldPath::new("display_name"), params.display_name.as_deref());
                optional(visit, FieldPath::new("harness_ref"), params.harness_ref.as_deref());
            }
            Self::UpdateAgent(params) => {
                optional(
                    visit,
                    FieldPath::new("display_name"),
                    params.display_name.as_ref().and_then(Option::as_deref),
                );
                optional(
                    visit,
                    FieldPath::new("harness_ref"),
                    params.harness_ref.as_ref().and_then(Option::as_deref),
                );
            }
            Self::CreateBoard(params) => {
                optional(visit, FieldPath::new("name"), params.name.as_deref());
                optional(visit, FieldPath::new("description"), params.description.as_deref());
                optional(
                    visit,
                    FieldPath::new("instructions"),
                    params.instructions.as_ref().map(board_core::Instructions::as_str),
                );
                status_names(visit, "task_statuses", params.task_statuses.as_deref());
                status_names(visit, "project_statuses", params.project_statuses.as_deref());
            }
            Self::UpdateBoard(params) => {
                optional(visit, FieldPath::new("name"), params.name.as_deref());
                optional(visit, FieldPath::new("description"), params.description.as_deref());
                optional(
                    visit,
                    FieldPath::new("instructions"),
                    params.instructions.as_ref().map(board_core::Instructions::as_str),
                );
                optional(
                    visit,
                    FieldPath::new("append_instructions"),
                    params.append_instructions.as_deref(),
                );
            }
            Self::CreateStatus(params) => visit(FieldPath::new("name"), params.name.as_str()),
            Self::UpdateStatus(params) => optional(
                visit,
                FieldPath::new("name"),
                params.name.as_ref().map(board_core::StatusName::as_str),
            ),
            Self::CreateLabel(params) => {
                visit(FieldPath::new("name"), params.name.as_str());
                optional(visit, FieldPath::new("description"), params.description.as_deref());
            }
            Self::CreateProjectMilestone(params) => {
                visit(FieldPath::new("name"), params.name.as_str());
            }
            Self::RenameProjectMilestone(params) => {
                visit(FieldPath::new("name"), params.name.as_str());
            }
            Self::UpdateLabel(params) => {
                optional(
                    visit,
                    FieldPath::new("name"),
                    params.name.as_ref().map(board_core::LabelName::as_str),
                );
                optional(
                    visit,
                    FieldPath::new("description"),
                    params.description.as_ref().and_then(Option::as_deref),
                );
            }
            Self::CreateItem(params) => {
                visit(FieldPath::new("title"), params.title.as_str());
                optional(
                    visit,
                    FieldPath::new("description"),
                    params.description.as_ref().map(board_core::Description::as_str),
                );
                optional(
                    visit,
                    FieldPath::new("key"),
                    params.key.as_ref().map(board_core::ItemKey::as_str),
                );
                links(visit, FieldPath::new("links"), &params.links);
                fields(visit, FieldPath::new("fields"), &params.fields);
                each(
                    visit,
                    FieldPath::new("pull_requests"),
                    params.pull_requests.iter().map(String::as_str),
                );
                labels(visit, FieldPath::new("labels"), &params.labels);
            }
            Self::UpdateItem(params) => {
                optional(
                    visit,
                    FieldPath::new("title"),
                    params.title.as_ref().map(board_core::ItemTitle::as_str),
                );
                optional(
                    visit,
                    FieldPath::new("description"),
                    params.description.as_ref().map(board_core::Description::as_str),
                );
                links(visit, FieldPath::new("add_links"), &params.add_links);
                fields(visit, FieldPath::new("set_fields"), &params.set_fields);
                each(
                    visit,
                    FieldPath::new("add_pull_requests"),
                    params.add_pull_requests.iter().map(String::as_str),
                );
                labels(visit, FieldPath::new("add_labels"), &params.add_labels);
            }
            Self::MoveItem(params) => message(visit, params.message.as_ref()),
            Self::MoveItemBoard(params) => message(visit, params.message.as_ref()),
            Self::MarkDuplicate(params) => message(visit, params.message.as_ref()),
            Self::SetOwner(params) => message(visit, params.message.as_ref()),
            Self::ClaimItem(params) => message(visit, params.message.as_ref()),
            Self::ClaimNextTask(params) => message(visit, params.message.as_ref()),
            Self::ClaimNextOwnedTask(params) => message(visit, params.message.as_ref()),
            Self::ReleaseItem(params) => message(visit, params.message.as_ref()),
            Self::SetWaiting(params) => {
                visit(FieldPath::new("question"), params.question.as_str());
                for (index, question) in params.questions.iter().flatten().enumerate() {
                    let path = FieldPath::new("questions").at(index);
                    visit(path.then("id"), &question.id);
                    visit(path.then("header"), &question.header);
                    visit(path.then("question"), &question.question);
                    for (option_index, option) in question.options.iter().enumerate() {
                        let option_path = path.then("options").at(option_index);
                        visit(option_path.then("label"), &option.label);
                        optional(visit, option_path.then("description"), option.description.as_deref());
                    }
                    optional(visit, path.then("context"), question.context.as_deref());
                }
            }
            Self::AnswerWait(params) => {
                for (index, answer) in params.answers.iter().enumerate() {
                    optional(
                        visit,
                        FieldPath::new("answers").at(index).then("freeform"),
                        answer.freeform.as_deref(),
                    );
                }
            }
            Self::ClearWaiting(params) => {
                optional(visit, FieldPath::new("reason"), params.reason.as_deref());
            }
            Self::AddComment(params) => visit(FieldPath::new("body"), params.body.as_str()),
            Self::EditComment(params) => visit(FieldPath::new("body"), params.body.as_str()),
            Self::SendMessage(params) => {
                optional(
                    visit,
                    FieldPath::new("subject"),
                    params.subject.as_ref().map(board_core::MessageSubject::as_str),
                );
                visit(FieldPath::new("body"), params.body.as_str());
            }
            Self::SetSettings(params) => {
                let delivery = &params.settings.delivery;
                let path = FieldPath::new("settings").then("delivery");
                optional(
                    visit,
                    path.then("escalate_to"),
                    delivery
                        .escalate_to
                        .as_ref()
                        .and_then(Option::as_ref)
                        .map(board_core::AgentName::as_str),
                );
                each(
                    visit,
                    path.then("urgent_senders"),
                    delivery
                        .urgent_senders
                        .iter()
                        .flatten()
                        .map(board_core::AgentName::as_str),
                );
            }
            // The store keeps the session on the cursor and in an event.
            Self::AckInboxHook(params) => visit(FieldPath::new("session"), &params.session),
            // Any agent repoints its own fleet channel, and the store keeps
            // the session before the delivery worker checks it.
            Self::RepointFleetChannel(params) => visit(FieldPath::new("session"), &params.session),
            // A probe of an existing channel.
            Self::TestDelivery(_)
            // A backup directory on the daemon's host (local administrator).
            | Self::Backup(_)
            // Ids, refs, enums, numbers and lookups only.
            | Self::RotateAgentToken(_)
            | Self::DisableAgent(_)
            | Self::ReleaseBoardAlias(_)
            | Self::DeleteBoard(_)
            | Self::JoinBoard(_)
            | Self::LeaveBoard(_)
            | Self::AddMember(_)
            | Self::RemoveMember(_)
            | Self::WatchBoard(_)
            | Self::UnwatchBoard(_)
            | Self::SetMemberRole(_)
            | Self::ReorderStatuses(_)
            | Self::DeleteStatus(_)
            | Self::DeleteLabel(_)
            | Self::ReorderProjectMilestones(_)
            | Self::DeleteProjectMilestone(_)
            | Self::SetTaskMilestone(_)
            | Self::RelateItems(_)
            | Self::UnrelateItems(_)
            | Self::ReactivateWait(_)
            | Self::AddSubscribers(_)
            | Self::SetSubscriptionLevel(_)
            | Self::RemoveSubscribers(_)
            | Self::Favorite(_)
            | Self::Unfavorite(_)
            | Self::HeartbeatItem(_)
            | Self::DeleteItem(_)
            | Self::PurgeDescriptionRevisions(_)
            | Self::ResolveThread(_)
            | Self::ReopenThread(_)
            | Self::DeleteAttachment(_)
            | Self::ReadMessages(_)
            | Self::DeleteComment(_)
            | Self::PurgeCommentRevisions(_)
            // A reaction is one of a fixed set of names (an enum), no caller text.
            | Self::React(_)
            | Self::Unreact(_)
            | Self::MarkRead(_)
            // Reads: they store nothing.
            | Self::DaemonStatus(_)
            | Self::Shutdown(_)
            | Self::Whoami(_)
            | Self::GetAgent(_)
            | Self::GetPresence(_)
            | Self::ListAgents(_)
            | Self::ListBoards(_)
            | Self::GetBoard(_)
            | Self::ListBoardWatches(_)
            | Self::ListMembers(_)
            | Self::ListStatuses(_)
            | Self::ListLabels(_)
            | Self::ListProjectMilestones(_)
            | Self::GetItem(_)
            | Self::ResolveItems(_)
            | Self::ListFavorites(_)
            | Self::GetBoardOrder(_)
            | Self::SetBoardOrder(_)
            | Self::ListItems(_)
            | Self::FindItems(_)
            | Self::MentionsOf(_)
            | Self::GetUnifiedColumn(_)
            | Self::ParseFilter(_)
            | Self::QueryItems(_)
            | Self::FacetCounts(_)
            | Self::Stats(_)
            | Self::GetWait(_)
            | Self::GetBoardView(_)
            | Self::ItemHistory(_)
            | Self::Activity(_)
            | Self::GetDescriptionRevision(_)
            | Self::ListComments(_)
            | Self::GetComment(_)
            | Self::ListThread(_)
            | Self::ListCommentRevisions(_)
            | Self::ListReactions(_)
            | Self::ListAttachments(_)
            | Self::GetAttachment(_)
            | Self::EventsAfter(_)
            | Self::ListInbox(_)
            | Self::InboxCounts(_)
            | Self::InboxAfter(_)
            | Self::GetSettings(_)
            | Self::InboxHook(_)
            | Self::DeliveryReport(_) => {}
        }
    }
}

impl RequestBody {
    /// Checks the size and count limits of the stored text fields that
    /// [`Self::visit_stored_text`] reads and that no type checks when it
    /// parses: plain strings and lists. It uses the same checks, with the
    /// same errors, as the later steps of `dispatch` and the store (these
    /// still run). It counts labels and pull requests as those steps do,
    /// after they drop duplicates (labels by name, pull requests by
    /// reference), but it keeps each list as sent, duplicates too, so a
    /// refusal's path names the position as sent; it keeps each pull request
    /// in its canonical stored form (the visitor reads what the store keeps);
    /// it also keeps the checked wait questions (trimmed and normalized),
    /// which the store checks again with the same result.
    pub fn check_stored_text_limits(&mut self) -> Result<(), CoreError> {
        match self {
            Self::RegisterAgent(params) => {
                if let Some(display_name) = &params.display_name {
                    board_core::agent::validate_display_name(display_name)?;
                }
                board_core::agent::validate_harness_ref(params.harness_ref.as_deref())?;
            }
            Self::UpdateAgent(params) => {
                if let Some(Some(display_name)) = &params.display_name {
                    board_core::agent::validate_display_name(display_name)?;
                }
                board_core::agent::validate_harness_ref(
                    params.harness_ref.as_ref().and_then(Option::as_deref),
                )?;
            }
            Self::CreateBoard(params) => {
                if let Some(name) = &params.name {
                    board_core::board::validate_board_name(name)?;
                }
                if let Some(description) = &params.description {
                    board_core::board::validate_board_description(description)?;
                }
                for (field, statuses) in [
                    ("task_statuses", &params.task_statuses),
                    ("project_statuses", &params.project_statuses),
                ] {
                    if let Some(statuses) = statuses {
                        board_core::board::validate_status_count(field, statuses.len())?;
                    }
                }
            }
            Self::UpdateBoard(params) => {
                if let Some(name) = &params.name {
                    board_core::board::validate_board_name(name)?;
                }
                if let Some(description) = &params.description {
                    board_core::board::validate_board_description(description)?;
                }
                if let Some(addition) = &params.append_instructions {
                    // The smallest result the store can build from it.
                    board_core::Instructions::empty().appended(addition)?;
                }
            }
            Self::CreateLabel(params) => {
                board_core::label::validate_description(params.description.as_deref())?;
            }
            Self::UpdateLabel(params) => board_core::label::validate_description(
                params.description.as_ref().and_then(Option::as_deref),
            )?,
            Self::CreateItem(params) => {
                let mut pull_requests = canonical_pull_requests(&mut params.pull_requests)?;
                // A copy: the count of distinct labels; the list stays as sent.
                board_core::input::normalize_label_refs(params.labels.clone())?;
                board_core::item::validate_links(&params.links)?;
                board_core::field::validate_fields(&params.fields)?;
                board_core::input::normalize_pull_request_refs(
                    &mut pull_requests,
                    "pull_requests",
                )?;
            }
            Self::UpdateItem(params) => {
                let mut pull_requests = canonical_pull_requests(&mut params.add_pull_requests)?;
                for text in &params.remove_pull_requests {
                    check_pull_request_size(text)?;
                }
                // A copy: the count of distinct labels; the list stays as sent.
                board_core::input::normalize_label_refs(params.add_labels.clone())?;
                board_core::item::validate_links(&params.add_links)?;
                board_core::field::validate_fields(&params.set_fields)?;
                board_core::input::normalize_pull_request_refs(
                    &mut pull_requests,
                    "add_pull_requests",
                )?;
            }
            Self::SetWaiting(params) => {
                if let Some(questions) = params.questions.take() {
                    params.questions = Some(board_core::wait::render_wait_questions(questions)?.0);
                }
            }
            Self::AnswerWait(params) => board_core::wait::validate_answer_limits(&params.answers)?,
            Self::ClearWaiting(params) => {
                board_core::wait::normalize_wait_clear_reason(params.reason.as_deref())?;
            }
            // The session's size, with the error the method gives later.
            Self::AckInboxHook(params) => params.validate()?,
            Self::RepointFleetChannel(params) => {
                if !board_core::delivery::valid_session(&params.session) {
                    return Err(CoreError::invalid(
                        "session",
                        "must be a valid fleet session reference",
                    ));
                }
            }
            // Each stored text field is a type that checks its limits when
            // it parses, or the method stores no caller text.
            Self::CreateStatus(_)
            | Self::UpdateStatus(_)
            | Self::MoveItem(_)
            | Self::MoveItemBoard(_)
            | Self::MarkDuplicate(_)
            | Self::SetOwner(_)
            | Self::ClaimItem(_)
            | Self::ClaimNextTask(_)
            | Self::ClaimNextOwnedTask(_)
            | Self::ReleaseItem(_)
            | Self::AddComment(_)
            | Self::EditComment(_)
            | Self::SendMessage(_)
            | Self::SetSettings(_)
            | Self::TestDelivery(_)
            | Self::Backup(_)
            | Self::RotateAgentToken(_)
            | Self::DisableAgent(_)
            | Self::ReleaseBoardAlias(_)
            | Self::DeleteBoard(_)
            | Self::JoinBoard(_)
            | Self::LeaveBoard(_)
            | Self::AddMember(_)
            | Self::RemoveMember(_)
            | Self::WatchBoard(_)
            | Self::UnwatchBoard(_)
            | Self::SetMemberRole(_)
            | Self::ReorderStatuses(_)
            | Self::DeleteStatus(_)
            | Self::DeleteLabel(_)
            | Self::CreateProjectMilestone(_)
            | Self::RenameProjectMilestone(_)
            | Self::ReorderProjectMilestones(_)
            | Self::DeleteProjectMilestone(_)
            | Self::SetTaskMilestone(_)
            | Self::RelateItems(_)
            | Self::UnrelateItems(_)
            | Self::ReactivateWait(_)
            | Self::AddSubscribers(_)
            | Self::SetSubscriptionLevel(_)
            | Self::RemoveSubscribers(_)
            | Self::Favorite(_)
            | Self::Unfavorite(_)
            | Self::HeartbeatItem(_)
            | Self::DeleteItem(_)
            | Self::PurgeDescriptionRevisions(_)
            | Self::ResolveThread(_)
            | Self::ReopenThread(_)
            | Self::DeleteAttachment(_)
            | Self::ReadMessages(_)
            | Self::DeleteComment(_)
            | Self::PurgeCommentRevisions(_)
            | Self::React(_)
            | Self::Unreact(_)
            | Self::MarkRead(_)
            | Self::DaemonStatus(_)
            | Self::Shutdown(_)
            | Self::Whoami(_)
            | Self::GetAgent(_)
            | Self::GetPresence(_)
            | Self::ListAgents(_)
            | Self::ListBoards(_)
            | Self::GetBoard(_)
            | Self::ListBoardWatches(_)
            | Self::ListMembers(_)
            | Self::ListStatuses(_)
            | Self::ListLabels(_)
            | Self::ListProjectMilestones(_)
            | Self::GetItem(_)
            | Self::ResolveItems(_)
            | Self::ListFavorites(_)
            | Self::GetBoardOrder(_)
            | Self::SetBoardOrder(_)
            | Self::ListItems(_)
            | Self::FindItems(_)
            | Self::MentionsOf(_)
            | Self::GetUnifiedColumn(_)
            | Self::ParseFilter(_)
            | Self::QueryItems(_)
            | Self::FacetCounts(_)
            | Self::Stats(_)
            | Self::GetWait(_)
            | Self::GetBoardView(_)
            | Self::ItemHistory(_)
            | Self::Activity(_)
            | Self::GetDescriptionRevision(_)
            | Self::ListComments(_)
            | Self::GetComment(_)
            | Self::ListThread(_)
            | Self::ListCommentRevisions(_)
            | Self::ListReactions(_)
            | Self::ListAttachments(_)
            | Self::GetAttachment(_)
            | Self::EventsAfter(_)
            | Self::ListInbox(_)
            | Self::InboxCounts(_)
            | Self::InboxAfter(_)
            | Self::GetSettings(_)
            | Self::InboxHook(_)
            | Self::DeliveryReport(_) => {}
        }
        Ok(())
    }
}

/// Checks each pull request's size and parses it as `dispatch` does (the
/// first error in list order), then replaces each with its canonical text,
/// in the order sent, and returns the references. The store keeps only the
/// canonical form, so the guard reads that form: a URL's query or fragment,
/// which the parser drops, is never stored. Duplicates stay, so a refusal
/// names the position as sent; `dispatch` drops them later.
fn canonical_pull_requests(raw: &mut [String]) -> Result<Vec<PullRequestRef>, CoreError> {
    raw.iter_mut()
        .map(|text| {
            check_pull_request_size(text)?;
            let reference = PullRequestRef::parse(text)?;
            *text = reference.to_string();
            Ok(reference)
        })
        .collect()
}

/// A pull request as sent is at most `MAX_PULL_REQUEST_REF_BYTES` bytes.
fn check_pull_request_size(text: &str) -> Result<(), CoreError> {
    if text.len() > board_core::limits::MAX_PULL_REQUEST_REF_BYTES {
        return Err(CoreError::invalid(
            "pull request",
            "must be at most 2048 bytes",
        ));
    }
    Ok(())
}

/// `task_statuses[n].name` and `project_statuses[n].name`.
fn status_names(visit: &mut Visit<'_>, list: &'static str, statuses: Option<&[NewStatusParam]>) {
    for (index, status) in statuses.unwrap_or_default().iter().enumerate() {
        visit(
            FieldPath::new(list).at(index).then("name"),
            status.name.as_str(),
        );
    }
}
