//! Structured question groups and resolved answers for item waits.

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::{
    AgentRef, CommentId, CoreError, Cursor, Timestamp, WaitId,
    item::WaitingQuestion,
    limits,
    text::{multi_line, single_line},
};

/// One prompt in a structured wait.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitQuestion {
    /// Stable id unique within this question group: 1–64 printable ASCII
    /// characters without spaces or control characters.
    pub id: String,
    /// Short heading shown above the prompt.
    pub header: String,
    /// Markdown prompt.
    pub question: String,
    /// Selectable answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<WaitOption>,
    /// Whether more than one option may be selected.
    #[serde(default, skip_serializing_if = "is_false")]
    pub multi_select: bool,
    /// Recommended option index, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<usize>,
    /// HTTP(S) context URL or attachment id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

/// One selectable option on a structured wait question.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOption {
    /// Option label shown to the answerer.
    pub label: String,
    /// Optional supporting detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One submitted answer, using zero-based option indexes.
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitAnswer {
    /// Id of the question being answered.
    pub question_id: String,
    /// Selected option indexes, in the answerer's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<usize>,
    /// Additional freeform explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform: Option<String>,
}

/// A selected option with its stable index and resolved display label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedWaitOption {
    /// Zero-based option index from the question.
    pub index: usize,
    /// Label captured at answer time.
    pub label: String,
}

/// An answer with selected labels resolved from the original question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedWaitAnswer {
    /// Id of the answered question.
    pub question_id: String,
    /// Selected labels and indexes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub selected: Vec<ResolvedWaitOption>,
    /// Additional freeform explanation, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform: Option<String>,
}

/// Structured answer data stored on the answer comment and wait-clear event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredWaitAnswers {
    /// The wait group answered by this comment.
    pub wait_id: WaitId,
    /// Resolved answers in the original question order.
    pub answers: Vec<ResolvedWaitAnswer>,
}

/// How a wait ended. This determines eligibility independently of `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitClearKind {
    /// The recipient answered all structured questions via `answer_wait`.
    Answered,
    /// The recipient cleared the wait by commenting.
    Commented,
    /// The recipient cleared their own wait explicitly.
    Cleared,
    /// The asker withdrew their own wait.
    Withdrawn,
    /// A third party cleared the wait with `force: true`.
    Forced,
    /// The same asker replaced their own wait with a new wait.
    Replaced,
    /// Marking the item as a duplicate cleared the wait.
    Duplicate,
    /// A clear kind this build does not know.
    #[serde(other)]
    Unknown,
}

impl WaitClearKind {
    pub const fn allows_late_answer(self) -> bool {
        matches!(self, Self::Cleared | Self::Commented | Self::Duplicate)
    }

    pub fn allows_reactivation(
        self,
        actor: &crate::ActorRef,
        asker: Option<crate::AgentId>,
        ended_by: Option<crate::AgentId>,
        explicit: bool,
    ) -> bool {
        let own = actor.is_local_admin() || asker.is_some_and(|id| actor.id() == Some(id));
        match self {
            Self::Forced => explicit && (own || ended_by.is_some_and(|id| actor.id() == Some(id))),
            Self::Withdrawn => own,
            _ => self.allows_late_answer(),
        }
    }

    /// Stable wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Answered => "answered",
            Self::Commented => "commented",
            Self::Cleared => "cleared",
            Self::Withdrawn => "withdrawn",
            Self::Forced => "forced",
            Self::Replaced => "replaced",
            Self::Duplicate => "duplicate",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacedWait {
    pub wait_id: WaitId,
    pub question_preview: String,
}

/// Compact summary of one active wait carried on an [`crate::ItemCard`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitCardEntry {
    /// Stable identity of this wait.
    pub wait_id: WaitId,
    /// Recipient expected to respond.
    pub agent: AgentRef,
    /// Asker who created this wait, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<AgentRef>,
    /// When this wait became active.
    pub since: Timestamp,
    /// Plain-text preview of the question (at most 500 Unicode characters).
    pub question_preview: String,
    /// True when `question_preview` was truncated from the full question.
    #[serde(default, skip_serializing_if = "is_false")]
    pub question_truncated: bool,
    /// Number of structured questions, omitted for plain waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_count: Option<u32>,
    /// True when the recipient's credential expired while this wait stayed active.
    #[serde(default, skip_serializing_if = "is_false")]
    pub target_expired: bool,
}

/// Truncates a wait question to [`limits::MAX_WAIT_PREVIEW_CHARS`] Unicode
/// characters and reports whether truncation occurred.
#[must_use]
pub fn wait_question_preview(question: &str) -> (String, bool) {
    let mut chars = question.chars();
    let preview: String = chars
        .by_ref()
        .take(limits::MAX_WAIT_PREVIEW_CHARS)
        .collect();
    let truncated = chars.next().is_some();
    (preview, truncated)
}

/// Validates and normalizes an optional deliberate wait-clear reason.
pub fn normalize_wait_clear_reason(raw: Option<&str>) -> Result<Option<String>, CoreError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.trim().chars().count() > limits::MAX_WAIT_CLEAR_REASON_CHARS {
        return Err(CoreError::invalid(
            "reason",
            format!(
                "must be at most {} characters",
                limits::MAX_WAIT_CLEAR_REASON_CHARS
            ),
        ));
    }
    let normalized = multi_line("reason", raw, usize::MAX)?;
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > limits::MAX_WAIT_CLEAR_REASON_CHARS {
        return Err(CoreError::invalid(
            "reason",
            format!(
                "must be at most {} characters",
                limits::MAX_WAIT_CLEAR_REASON_CHARS
            ),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// The state of a wait as exposed on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitState {
    /// The item waits now.
    Active,
    /// The wait ended without an answer. Check [`WaitView::clear_kind`]
    /// for late answers and reactivation.
    Cleared,
    /// The questions were answered. The wait is done.
    Answered,
}

/// The latest wait of an item, as `get_wait` reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitView {
    /// Where the wait is.
    pub state: WaitState,
    /// The identity of the wait. It does not change when the wait is
    /// re-activated.
    pub wait_id: WaitId,
    /// The agent that the wait is on.
    pub agent: AgentRef,
    /// The agent that asked, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asker: Option<AgentRef>,
    /// The question text.
    pub question: String,
    /// The structured questions, when there are some.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub questions: Option<Vec<WaitQuestion>>,
    /// When an active wait began (its last activation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Timestamp>,
    /// When a cleared or answered wait ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<Timestamp>,
    /// The comment that ended the wait (a clearing comment or the answer).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<CommentId>,
    /// A recipient clear, comment or duplicate end after reopening allows
    /// a late answer and reactivation. Only the asker or local administrator
    /// can reactivate a withdrawal. Forced clears need an explicit ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear_kind: Option<WaitClearKind>,
    /// Optional reason recorded on a deliberate clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// True when the recipient's credential expired while this wait stayed active.
    #[serde(default, skip_serializing_if = "is_false")]
    pub target_expired: bool,
}

/// The result of `get_wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitRead {
    /// The latest wait. Absent when the item never had a wait that can be
    /// named, or the wait is older than the lookup bound
    /// ([`limits::WAIT_LOOKUP_EVENTS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<WaitView>,
    /// Active waits on the item (or matching the request's filter), ordered
    /// oldest first (`(since, wait_id)`). Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waits: Vec<WaitView>,
    /// The cursor that the read is consistent with.
    pub cursor: Cursor,
}

impl WaitQuestion {
    /// Validates and normalizes this question against the public limits.
    pub fn validate(mut self) -> Result<Self, CoreError> {
        if self.id.is_empty()
            || self.id.len() > limits::MAX_WAIT_QUESTION_ID_BYTES
            || !self.id.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(CoreError::invalid(
                "question.id",
                "must contain 1-64 printable ASCII characters (no spaces or control characters)",
            ));
        }
        self.header = single_line(
            "question.header",
            &self.header,
            limits::MAX_WAIT_QUESTION_HEADER_CHARS,
        )?;
        self.question = multi_line("question.question", &self.question, usize::MAX)?;
        if self.question.trim().is_empty()
            || self.question.chars().count() > limits::MAX_WAIT_QUESTION_PROMPT_CHARS
        {
            return Err(CoreError::invalid(
                "question.question",
                "must be nonempty and at most 2000 characters",
            ));
        }
        if self.options.len() > limits::MAX_WAIT_OPTIONS {
            return Err(CoreError::invalid("question.options", "at most 8 options"));
        }
        for option in &mut self.options {
            option.label = single_line(
                "question.option.label",
                &option.label,
                limits::MAX_WAIT_OPTION_LABEL_CHARS,
            )?;
            if let Some(description) = option.description.as_mut() {
                *description = multi_line("question.option.description", description, usize::MAX)?;
                if description.chars().count() > limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS {
                    return Err(CoreError::invalid(
                        "question.option.description",
                        "must be at most 500 characters",
                    ));
                }
            }
        }
        if self
            .recommended
            .is_some_and(|index| index >= self.options.len())
        {
            return Err(CoreError::invalid(
                "question.recommended",
                "must name an existing option index",
            ));
        }
        if let Some(context) = self.context.as_mut() {
            // Check the raw value before trimming or URL parsing, which can
            // otherwise discard control characters silently.
            if context.chars().any(char::is_control) {
                return Err(CoreError::invalid(
                    "question.context",
                    "must be a single line without control characters",
                ));
            }
            *context = context.trim().to_owned();
            if context.is_empty() || context.len() > limits::MAX_WAIT_CONTEXT_BYTES {
                return Err(CoreError::invalid(
                    "question.context",
                    "must be a nonempty URL or attachment id of at most 2048 bytes",
                ));
            }
            if context.parse::<crate::AttachmentId>().is_err() {
                let url = url::Url::parse(context)
                    .ok()
                    .filter(|url| {
                        matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
                    })
                    .ok_or_else(|| {
                        CoreError::invalid(
                            "question.context",
                            "must be an HTTP(S) URL or attachment id",
                        )
                    })?;
                url.as_str().clone_into(context);
                if context.len() > limits::MAX_WAIT_CONTEXT_BYTES {
                    return Err(CoreError::invalid(
                        "question.context",
                        "normalized URL must be at most 2048 bytes",
                    ));
                }
            }
        }
        Ok(self)
    }
}

/// Validates a complete group and renders the legacy single-question field.
pub fn render_wait_questions(
    questions: Vec<WaitQuestion>,
) -> Result<(Vec<WaitQuestion>, WaitingQuestion), CoreError> {
    if questions.is_empty() || questions.len() > limits::MAX_WAIT_QUESTIONS {
        return Err(CoreError::invalid(
            "questions",
            "must contain 1 to 10 questions",
        ));
    }
    let mut validated = Vec::with_capacity(questions.len());
    let mut ids = std::collections::BTreeSet::new();
    for question in questions {
        let question = question.validate()?;
        if !ids.insert(question.id.clone()) {
            return Err(CoreError::invalid(
                "questions",
                "question ids must be unique",
            ));
        }
        validated.push(question);
    }
    let mut rendered = String::new();
    for (index, question) in validated.iter().enumerate() {
        if index > 0 {
            rendered.push_str("\n\n");
        }
        rendered.push_str("### ");
        rendered.push_str(&escape_generated_text(&question.header));
        rendered.push_str("\n\n");
        rendered.push_str(&question.question);
        for (option_index, option) in question.options.iter().enumerate() {
            let _ = write!(
                rendered,
                "\n{}. {}",
                option_index + 1,
                escape_generated_text(&option.label)
            );
            if Some(option_index) == question.recommended {
                rendered.push_str(" (recommended)");
            }
            if let Some(description) = &option.description {
                rendered.push_str(" — ");
                rendered.push_str(description);
            }
        }
        if let Some(context) = &question.context {
            rendered.push_str("\nContext: ");
            rendered.push_str(context);
        }
    }
    if rendered.len() > limits::MAX_WAITING_QUESTION_BYTES {
        return Err(CoreError::invalid(
            "questions",
            "rendered question group must be at most 16384 bytes",
        ));
    }
    let legacy = WaitingQuestion::parse(&rendered)?;
    Ok((validated, legacy))
}

/// Resolves and validates a complete submitted answer set.
pub fn resolve_wait_answers(
    questions: &[WaitQuestion],
    answers: Vec<WaitAnswer>,
) -> Result<Vec<ResolvedWaitAnswer>, CoreError> {
    if answers.len() != questions.len() {
        return Err(answer_count_error());
    }
    let mut indexed = std::collections::BTreeMap::new();
    for answer in answers {
        if indexed.insert(answer.question_id.clone(), answer).is_some() {
            return Err(CoreError::invalid("answers", "question ids must be unique"));
        }
    }
    let mut resolved = Vec::with_capacity(questions.len());
    for question in questions {
        let answer = indexed.remove(&question.id).ok_or_else(|| {
            CoreError::invalid(
                "answers",
                format!("missing answer for question {}", question.id),
            )
        })?;
        if answer.selected.len() > question.options.len() {
            return Err(CoreError::invalid(
                "answers.selected",
                "contains an invalid option index",
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut selected = Vec::with_capacity(answer.selected.len());
        for index in answer.selected {
            if !seen.insert(index) {
                return Err(CoreError::invalid(
                    "answers.selected",
                    "option indexes must be unique",
                ));
            }
            let option = question.options.get(index).ok_or_else(|| {
                CoreError::invalid("answers.selected", "contains an invalid option index")
            })?;
            selected.push(ResolvedWaitOption {
                index,
                label: option.label.clone(),
            });
        }
        if !question.multi_select && selected.len() > 1 {
            return Err(CoreError::invalid(
                "answers.selected",
                "single-select questions allow at most one option",
            ));
        }
        let freeform = answer
            .freeform
            .map(|value| freeform_text(&value).map(|value| value.trim().to_owned()))
            .transpose()?
            .filter(|value| !value.is_empty());
        if selected.is_empty() && freeform.is_none() {
            return Err(CoreError::invalid(
                "answers",
                "each answer needs a selection or nonblank freeform text",
            ));
        }
        resolved.push(ResolvedWaitAnswer {
            question_id: question.id.clone(),
            selected,
            freeform,
        });
    }
    if !indexed.is_empty() {
        return Err(CoreError::invalid(
            "answers",
            "contains an unknown question id",
        ));
    }
    Ok(resolved)
}

/// The size and count limits of a submitted answer set that need no stored
/// wait: at most `MAX_WAIT_QUESTIONS` answers (a wait group never has more
/// questions), each freeform text within its limit. The same errors as
/// [`resolve_wait_answers`].
pub fn validate_answer_limits(answers: &[WaitAnswer]) -> Result<(), CoreError> {
    if answers.len() > limits::MAX_WAIT_QUESTIONS {
        return Err(answer_count_error());
    }
    for freeform in answers
        .iter()
        .filter_map(|answer| answer.freeform.as_deref())
    {
        freeform_text(freeform)?;
    }
    Ok(())
}

fn answer_count_error() -> CoreError {
    CoreError::invalid("answers", "must contain exactly one answer per question")
}

fn freeform_text(value: &str) -> Result<String, CoreError> {
    multi_line(
        "answers.freeform",
        value,
        limits::MAX_WAIT_ANSWER_FREEFORM_BYTES,
    )
}

/// Creates readable Markdown for the resolved answer comment.
pub fn render_wait_answers(
    questions: &[WaitQuestion],
    answers: &[ResolvedWaitAnswer],
) -> Result<String, CoreError> {
    let answers_by_id = answers
        .iter()
        .map(|answer| (answer.question_id.as_str(), answer))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut rendered = String::new();
    for (index, question) in questions.iter().enumerate() {
        let answer = answers_by_id.get(question.id.as_str()).ok_or_else(|| {
            CoreError::invalid(
                "answers",
                format!("missing answer for question {}", question.id),
            )
        })?;
        if index > 0 {
            rendered.push_str("\n\n");
        }
        rendered.push_str("### ");
        rendered.push_str(&escape_generated_text(&question.header));
        if !answer.selected.is_empty() {
            rendered.push_str("\nSelected: ");
            for (selected_index, option) in answer.selected.iter().enumerate() {
                if selected_index > 0 {
                    rendered.push_str(", ");
                }
                rendered.push_str(&escape_generated_text(&option.label));
            }
        }
        if let Some(freeform) = &answer.freeform {
            rendered.push_str("\nResponse: ");
            rendered.push_str(freeform);
        }
    }
    if rendered.len() > limits::MAX_COMMENT_BYTES {
        let excess = rendered.len() - limits::MAX_COMMENT_BYTES;
        return Err(CoreError::invalid(
            "answers",
            format!(
                "answer comment is {excess} bytes over the {}-byte (16 KiB) limit",
                limits::MAX_COMMENT_BYTES
            ),
        ));
    }
    Ok(rendered)
}

fn escape_generated_text(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_ascii_punctuation() {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if predicates take a reference"
)]
fn is_false(value: &bool) -> bool {
    !value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(id: &str) -> WaitQuestion {
        WaitQuestion {
            id: id.to_owned(),
            header: "Decision".to_owned(),
            question: "Which option should we choose?".to_owned(),
            options: vec![
                WaitOption {
                    label: "First".to_owned(),
                    description: None,
                },
                WaitOption {
                    label: "Second".to_owned(),
                    description: None,
                },
            ],
            multi_select: false,
            recommended: None,
            context: None,
        }
    }

    #[test]
    fn wait_question_limits_accept_their_inclusive_bounds() {
        let prefix = "https://example.test/";
        let context = format!(
            "{prefix}{}",
            "a".repeat(limits::MAX_WAIT_CONTEXT_BYTES - prefix.len())
        );
        let value = WaitQuestion {
            id: "i".repeat(limits::MAX_WAIT_QUESTION_ID_BYTES),
            header: "é".repeat(limits::MAX_WAIT_QUESTION_HEADER_CHARS),
            question: "q".repeat(limits::MAX_WAIT_QUESTION_PROMPT_CHARS),
            options: (0..limits::MAX_WAIT_OPTIONS)
                .map(|index| WaitOption {
                    label: format!(
                        "{}{}",
                        index,
                        "é".repeat(limits::MAX_WAIT_OPTION_LABEL_CHARS - 1)
                    ),
                    description: Some("d".repeat(limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS)),
                })
                .collect(),
            multi_select: false,
            recommended: Some(limits::MAX_WAIT_OPTIONS - 1),
            context: Some(context),
        };

        let (questions, rendered) = render_wait_questions(vec![value]).expect("boundary accepted");
        assert_eq!(questions[0].id.len(), limits::MAX_WAIT_QUESTION_ID_BYTES);
        assert_eq!(
            questions[0].header.chars().count(),
            limits::MAX_WAIT_QUESTION_HEADER_CHARS
        );
        assert_eq!(
            questions[0].question.chars().count(),
            limits::MAX_WAIT_QUESTION_PROMPT_CHARS
        );
        assert_eq!(questions[0].options.len(), limits::MAX_WAIT_OPTIONS);
        assert_eq!(
            questions[0].options[0].label.chars().count(),
            limits::MAX_WAIT_OPTION_LABEL_CHARS
        );
        assert_eq!(
            questions[0].options[0]
                .description
                .as_ref()
                .map(|description| description.chars().count()),
            Some(limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS)
        );
        assert_eq!(
            questions[0].context.as_ref().map(String::len),
            Some(limits::MAX_WAIT_CONTEXT_BYTES)
        );
        assert!(rendered.as_str().len() <= limits::MAX_WAITING_QUESTION_BYTES);
    }

    #[test]
    fn wait_question_and_group_limits_reject_values_over_bounds() {
        assert!(question("q.1/decision").validate().is_ok());
        for id in ["q\0", "q\x1b", "q\n", "q\x7f", "q space"] {
            assert!(
                question(id).validate().is_err(),
                "invalid question id: {id:?}"
            );
        }
        for context in [
            "https://a.test/x\n\n### Fake section",
            "https://a.test/\t",
            "https://a.test/\n",
        ] {
            let mut value = question("context-control");
            value.context = Some(context.to_owned());
            assert!(
                value.validate().is_err(),
                "context controls must be rejected"
            );
        }
        let mut value = question("normalized-context");
        value.context = Some("HTTPS://EXAMPLE.TEST".to_owned());
        assert_eq!(
            value.validate().expect("valid URL").context.as_deref(),
            Some("https://example.test/")
        );
        let cases = [
            {
                let mut value = question(&"i".repeat(limits::MAX_WAIT_QUESTION_ID_BYTES + 1));
                value.id = "i".repeat(limits::MAX_WAIT_QUESTION_ID_BYTES + 1);
                value
            },
            {
                let mut value = question("header");
                value.header = "h".repeat(limits::MAX_WAIT_QUESTION_HEADER_CHARS + 1);
                value
            },
            {
                let mut value = question("prompt");
                value.question = "q".repeat(limits::MAX_WAIT_QUESTION_PROMPT_CHARS + 1);
                value
            },
            {
                let mut value = question("options");
                value
                    .options
                    .resize_with(limits::MAX_WAIT_OPTIONS + 1, || WaitOption {
                        label: "Option".to_owned(),
                        description: None,
                    });
                value
            },
            {
                let mut value = question("label");
                value.options[0].label = "l".repeat(limits::MAX_WAIT_OPTION_LABEL_CHARS + 1);
                value
            },
            {
                let mut value = question("description");
                value.options[0].description =
                    Some("d".repeat(limits::MAX_WAIT_OPTION_DESCRIPTION_CHARS + 1));
                value
            },
            {
                let mut value = question("context");
                let prefix = "https://example.test/";
                value.context = Some(format!(
                    "{prefix}{}",
                    "a".repeat(limits::MAX_WAIT_CONTEXT_BYTES + 1 - prefix.len())
                ));
                value
            },
            {
                let mut value = question("recommended");
                value.recommended = Some(value.options.len());
                value
            },
        ];
        for value in cases {
            assert!(value.validate().is_err());
        }
        let duplicated = vec![question("same"), question("same")];
        assert!(render_wait_questions(duplicated).is_err());
        assert!(
            render_wait_questions(vec![question("one"); limits::MAX_WAIT_QUESTIONS + 1]).is_err()
        );
        assert!(
            render_wait_questions(vec![
                WaitQuestion {
                    id: "first".to_owned(),
                    question: "q".repeat(limits::MAX_WAIT_QUESTION_PROMPT_CHARS),
                    ..question("first")
                };
                limits::MAX_WAIT_QUESTIONS
            ])
            .is_err()
        );
    }

    #[test]
    fn generated_wait_segments_are_literal_markdown() {
        let labels = [
            "[open](https://attacker.test)",
            "![x](https://t.test/p.png)",
            "`code`",
            "*em* **strong** ~~del~~",
            "<https://auto.test>",
            "https://bare.test",
            r"@name \@name",
            "# h - x",
        ];
        let question = WaitQuestion {
            header: "`code` *em* @name".to_owned(),
            question: "*Prompt* @name".to_owned(),
            options: labels
                .into_iter()
                .map(|label| WaitOption {
                    label: label.to_owned(),
                    description: None,
                })
                .collect(),
            multi_select: true,
            context: Some("https://context.test/".to_owned()),
            ..question("literal")
        };
        let (questions, legacy) = render_wait_questions(vec![question]).expect("valid group");
        let resolved = resolve_wait_answers(
            &questions,
            vec![WaitAnswer {
                question_id: "literal".to_owned(),
                selected: (0..8).collect(),
                freeform: None,
            }],
        )
        .expect("valid answer");
        // markdown.test.ts pins these same answer bytes through the web parser.
        assert_eq!(
            render_wait_answers(&questions, &resolved).expect("rendered answer"),
            r"### \`code\` \*em\* \@name
Selected: \[open\]\(https\:\/\/attacker\.test\), \!\[x\]\(https\:\/\/t\.test\/p\.png\), \`code\`, \*em\* \*\*strong\*\* \~\~del\~\~, \<https\:\/\/auto\.test\>, https\:\/\/bare\.test, \@name \\\@name, \# h \- x"
        );
        assert_eq!(
            legacy.as_str(),
            r"### \`code\` \*em\* \@name

*Prompt* @name
1. \[open\]\(https\:\/\/attacker\.test\)
2. \!\[x\]\(https\:\/\/t\.test\/p\.png\)
3. \`code\`
4. \*em\* \*\*strong\*\* \~\~del\~\~
5. \<https\:\/\/auto\.test\>
6. https\:\/\/bare\.test
7. \@name \\\@name
8. \# h \- x
Context: https://context.test/"
        );
    }

    #[test]
    fn wait_answers_validate_selection_and_freeform_limits() {
        let questions = vec![
            question("single"),
            WaitQuestion {
                multi_select: true,
                ..question("multiple")
            },
        ];
        let valid = resolve_wait_answers(
            &questions,
            vec![
                WaitAnswer {
                    question_id: "single".to_owned(),
                    selected: vec![0],
                    freeform: Some("extra explanation".to_owned()),
                },
                WaitAnswer {
                    question_id: "multiple".to_owned(),
                    selected: vec![0, 1],
                    freeform: None,
                },
            ],
        )
        .expect("selection plus explanation is valid");
        assert_eq!(valid[0].selected[0].label, "First");
        assert_eq!(valid[0].freeform.as_deref(), Some("extra explanation"));

        let invalid = [
            vec![WaitAnswer {
                question_id: "single".to_owned(),
                selected: vec![0],
                freeform: None,
            }],
            vec![
                WaitAnswer {
                    question_id: "single".to_owned(),
                    selected: vec![0, 1],
                    freeform: None,
                },
                WaitAnswer {
                    question_id: "multiple".to_owned(),
                    selected: vec![0],
                    freeform: None,
                },
            ],
            vec![
                WaitAnswer {
                    question_id: "single".to_owned(),
                    selected: vec![2],
                    freeform: None,
                },
                WaitAnswer {
                    question_id: "multiple".to_owned(),
                    selected: vec![0],
                    freeform: None,
                },
            ],
            vec![
                WaitAnswer {
                    question_id: "single".to_owned(),
                    selected: vec![0, 0],
                    freeform: None,
                },
                WaitAnswer {
                    question_id: "multiple".to_owned(),
                    selected: vec![0],
                    freeform: None,
                },
            ],
            vec![
                WaitAnswer {
                    question_id: "single".to_owned(),
                    selected: Vec::new(),
                    freeform: Some(" \n".to_owned()),
                },
                WaitAnswer {
                    question_id: "multiple".to_owned(),
                    selected: vec![0],
                    freeform: None,
                },
            ],
            vec![
                WaitAnswer {
                    question_id: "single".to_owned(),
                    selected: vec![0],
                    freeform: Some("a".repeat(limits::MAX_WAIT_ANSWER_FREEFORM_BYTES + 1)),
                },
                WaitAnswer {
                    question_id: "multiple".to_owned(),
                    selected: vec![0],
                    freeform: None,
                },
            ],
        ];
        for answers in invalid {
            assert!(resolve_wait_answers(&questions, answers).is_err());
        }
    }

    #[test]
    fn rendered_wait_and_answer_bodies_obey_aggregate_limits() {
        let questions = (0..limits::MAX_WAIT_QUESTIONS)
            .map(|index| WaitQuestion {
                id: format!("q{index}"),
                question: "q".repeat(1_000),
                options: Vec::new(),
                ..question(&format!("q{index}"))
            })
            .collect::<Vec<_>>();
        assert!(render_wait_questions(questions.clone()).is_ok());
        let answers = questions
            .iter()
            .map(|question| WaitAnswer {
                question_id: question.id.clone(),
                selected: Vec::new(),
                freeform: Some("a".repeat(limits::MAX_WAIT_ANSWER_FREEFORM_BYTES)),
            })
            .collect();
        let resolved =
            resolve_wait_answers(&questions, answers).expect("each answer is within its bound");
        let error = render_wait_answers(&questions, &resolved).expect_err("aggregate is too long");
        assert!(error.to_string().contains("16 KiB"));
        assert!(error.to_string().contains("over"));
    }
}
