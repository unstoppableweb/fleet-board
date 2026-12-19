//! The canonical text form of a filter, parsed in one place:
//!
//! ```text
//! status:"In Progress" owner:@me label:bug,perf -label:wontfix
//! priority>=high board:fleet-* updated<7d stale:4h
//! ```
//!
//! - `field:value` is `is`; `field:a,b` is `any_of`; a leading `-` negates
//!   (`is_not`, `none_of`). `field:none` is `empty`; `-field:none` is
//!   `not_empty`.
//! - A negated condition also matches an item with no value, as Linear's
//!   "is not" does: `-owner:bob` and `-owner-state:active` match an item
//!   with no owner.
//! - Labels: `label:a,b` includes any, `label:a+b` includes all,
//!   `-label:a,b` includes none.
//! - `board:prefix*` matches a slug prefix. A prefix stands alone: it is
//!   not negated and not in a list.
//! - `priority>=v` and `priority<=v` compare over none < low < medium <
//!   high < urgent.
//! - `estimate:3` is an estimate of 3 points; `estimate>=3` and
//!   `estimate<=5` compare points, and an item with no estimate matches
//!   neither; `estimate:none` is "not estimated". Values are whole numbers
//!   from 0 to 64: a T-shirt size is a board's label, not a filter value.
//! - `due:2026-11-20` is that due date; `due>=` and `due<=` compare
//!   dates, and an item with no due date matches neither. `due:overdue` is
//!   a due date before the reference date ("today", the caller's local date)
//!   and `due:soon` one from today to 7 days after it; both skip completed
//!   items. `due:none` is "no due date".
//! - Times: `field<7d` is within the last 7 days (after now − 7d), `field>7d`
//!   older; with a date, `<` is before and `>` is after.
//! - `stale:4h`: the owner inactive for longer than 4 hours.
//! - `owner-state:active` or `owner-state:disabled` is the owner's stored
//!   agent state. Presence (`inactive`) is not a value: use `stale:`.
//! - `is:blocked`, `has:pr`, `has:attachments`, `has:subtasks`, each
//!   negatable with `-`.
//! - `field.KEY:value` matches a free-form field.
//! - A bare word or a quoted phrase matches title text.
//! - `(a OR b)` groups conditions, one level deep.
//!
//! [`parse`] validates every value's syntax for its field and [`print`]
//! writes the canonical text, so text, then structure, then text round-trips.

use super::ast::{Condition, FilterExpr, FilterField, FilterOp, Term};
use crate::limits::{MAX_FILTER_CONDITIONS, MAX_FILTER_TEXT_BYTES, MAX_FILTER_VALUES};

/// A filter that does not parse: where, and what was expected there.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} (at byte {position})")]
pub struct FilterParseError {
    /// Byte offset in the input where the problem starts.
    pub position: usize,
    /// What the parser expected there, for clients to show.
    pub expected: String,
    /// One sentence for a person.
    pub message: String,
}

fn error(position: usize, expected: &str, message: impl Into<String>) -> FilterParseError {
    FilterParseError {
        position,
        expected: expected.to_owned(),
        message: message.into(),
    }
}

/// The field names of the text form, with their structure field.
const FIELDS: &[(&str, FilterField)] = &[
    ("status", FilterField::Status),
    ("status-category", FilterField::StatusCategory),
    ("category", FilterField::StatusCategory),
    ("owner", FilterField::Owner),
    ("creator", FilterField::Creator),
    ("subscriber", FilterField::Subscriber),
    ("waiting", FilterField::WaitingOn),
    ("mentioned", FilterField::Mentioned),
    ("favorite", FilterField::Favorite),
    ("project", FilterField::Project),
    ("parent", FilterField::Parent),
    ("board", FilterField::Board),
    ("priority", FilterField::Priority),
    ("estimate", FilterField::Estimate),
    ("due", FilterField::Due),
    ("label", FilterField::Label),
    ("pr", FilterField::Pr),
    ("repo", FilterField::Repo),
    ("title", FilterField::Title),
    ("created", FilterField::Created),
    ("updated", FilterField::Updated),
    ("status-changed", FilterField::StatusChanged),
    ("completed", FilterField::Completed),
    ("stale", FilterField::Stale),
    ("owner-state", FilterField::OwnerState),
];

/// The canonical text name of a field (the first alias above).
fn field_name(field: FilterField) -> &'static str {
    FIELDS
        .iter()
        .find(|(_, f)| *f == field)
        .map_or("?", |(name, _)| name)
}

const FLAGS: &[(&str, &str, FilterField)] = &[
    ("is", "blocked", FilterField::Blocked),
    ("has", "pr", FilterField::HasPr),
    ("has", "attachments", FilterField::HasAttachments),
    ("has", "subtasks", FilterField::HasSubtasks),
];

const PRIORITIES: &[&str] = &["none", "low", "medium", "high", "urgent"];
const CATEGORIES: &[&str] = &["backlog", "queued", "active", "review", "blocked", "done"];
const OWNER_STATES: &[&str] = &["active", "disabled"];

/// Whether `value` is a relative duration (`30m`, `12h`, `7d`, `2w`).
pub fn is_relative_duration(value: &str) -> bool {
    duration_secs(value).is_some()
}

/// Seconds in a relative duration, or `None` when it isn't one.
pub fn duration_secs(value: &str) -> Option<u64> {
    // Split off the last character, not the last byte: the text is
    // untrusted and can end in a multi-byte character.
    let unit = value.chars().next_back()?;
    let digits = &value[..value.len() - unit.len_utf8()];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.len() > 6 {
        return None;
    }
    let n: u64 = digits.parse().ok()?;
    let unit = match unit {
        'm' | 'M' => 60,
        'h' | 'H' => 3_600,
        'd' | 'D' => 86_400,
        'w' | 'W' => 604_800,
        _ => return None,
    };
    Some(n * unit)
}

/// Milliseconds since the epoch for `YYYY-MM-DD` (UTC midnight) or
/// `YYYY-MM-DDTHH:MM[:SS]Z`, or `None`.
pub fn absolute_millis(value: &str) -> Option<i64> {
    let (date, time) = match value.split_once(['T', 't']) {
        Some((date, time)) => (date, Some(time.strip_suffix(['Z', 'z'])?)),
        None => (value, None),
    };
    // Each part is ASCII digits only: a sign (`-1`, `+1`) is not a date.
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    let mut parts = date.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return None;
    }
    if !(digits(year) && digits(month) && digits(day)) {
        return None;
    }
    let (year, month, day): (i64, u32, u32) =
        (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let days_in_month = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let month_days = usize::try_from(month)
        .ok()
        .and_then(|m| m.checked_sub(1))
        .and_then(|m| days_in_month.get(m))?;
    if day == 0 || day > *month_days {
        return None;
    }
    let mut secs = days_from_civil(year, month, day) * 86_400;
    if let Some(time) = time {
        let mut clock = time.split(':');
        let (hours, minutes) = (clock.next()?, clock.next()?);
        let seconds = clock.next().unwrap_or("00");
        if clock.next().is_some() || hours.len() != 2 || minutes.len() != 2 || seconds.len() != 2 {
            return None;
        }
        if !(digits(hours) && digits(minutes) && digits(seconds)) {
            return None;
        }
        let (hours, minutes, seconds): (i64, i64, i64) = (
            hours.parse().ok()?,
            minutes.parse().ok()?,
            seconds.parse().ok()?,
        );
        if hours > 23 || minutes > 59 || seconds > 59 {
            return None;
        }
        secs += hours * 3_600 + minutes * 60 + seconds;
    }
    secs.checked_mul(1_000)
}

/// Days from 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    /// A run of non-space text; `raw` keeps its quotes, `quoted` whether it starts with one.
    Word {
        raw: String,
        quoted: bool,
    },
}

fn tokenize(input: &str) -> Result<Vec<(usize, Token)>, FilterParseError> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'(' {
            tokens.push((i, Token::Open));
            i += 1;
            continue;
        }
        if c == b')' {
            tokens.push((i, Token::Close));
            i += 1;
            continue;
        }
        let start = i;
        let mut in_quote = false;
        while i < bytes.len() {
            let c = bytes[i];
            if in_quote {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == b'"' {
                    in_quote = false;
                }
                i += 1;
                continue;
            }
            if c == b'"' {
                in_quote = true;
                i += 1;
                continue;
            }
            if c.is_ascii_whitespace() || c == b'(' || c == b')' {
                break;
            }
            i += 1;
        }
        if in_quote {
            return Err(error(
                input.len(),
                "a closing \"",
                "This quote is never closed.",
            ));
        }
        let raw = input[start..i.min(bytes.len())].to_owned();
        tokens.push((
            start,
            Token::Word {
                quoted: raw.starts_with('"'),
                raw,
            },
        ));
    }
    Ok(tokens)
}

/// Splits `raw` on `sep` outside quotes, unquoting each part.
fn split_values(
    raw: &str,
    seps: &[u8],
    position: usize,
) -> Result<(Vec<String>, Option<u8>), FilterParseError> {
    let mut values = Vec::new();
    let mut current = String::new();
    let mut used: Option<u8> = None;
    let mut chars = raw.char_indices().peekable();
    let mut in_quote = false;
    let mut was_quoted = false;
    while let Some((offset, c)) = chars.next() {
        if in_quote {
            match c {
                '\\' => {
                    if let Some((_, next)) = chars.next() {
                        current.push(next);
                    }
                }
                '"' => in_quote = false,
                _ => current.push(c),
            }
            continue;
        }
        if c == '"' {
            in_quote = true;
            was_quoted = true;
            continue;
        }
        if c.is_ascii() && seps.contains(&(c as u8)) {
            if used.is_some_and(|sep| sep != c as u8) {
                return Err(error(
                    position + offset,
                    "one kind of separator",
                    "Use either , (any) or + (all), not both.",
                ));
            }
            used = Some(c as u8);
            if current.is_empty() && !was_quoted {
                return Err(error(
                    position + offset,
                    "a value",
                    "A value is missing here.",
                ));
            }
            values.push(std::mem::take(&mut current));
            was_quoted = false;
            continue;
        }
        current.push(c);
    }
    if current.is_empty() && !was_quoted {
        return Err(error(
            position + raw.len(),
            "a value",
            "A value is missing here.",
        ));
    }
    values.push(current);
    Ok((values, used))
}

/// Parses the canonical text form (any spacing, aliases and case) into the
/// structure, validating each value's syntax for its field.
pub fn parse(input: &str) -> Result<FilterExpr, FilterParseError> {
    if input.len() > MAX_FILTER_TEXT_BYTES {
        return Err(error(
            MAX_FILTER_TEXT_BYTES,
            "a shorter filter",
            format!("A filter is at most {MAX_FILTER_TEXT_BYTES} bytes."),
        ));
    }
    let tokens = tokenize(input)?;
    let mut all = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let (position, token) = &tokens[i];
        match token {
            Token::Close => {
                return Err(error(*position, "a condition", "This ) has no matching (."));
            }
            Token::Open => {
                let mut any = Vec::new();
                i += 1;
                loop {
                    let Some((position, token)) = tokens.get(i) else {
                        return Err(error(input.len(), ")", "This group is never closed."));
                    };
                    match token {
                        Token::Open => {
                            return Err(error(
                                *position,
                                "a condition",
                                "Groups go one level deep.",
                            ));
                        }
                        Token::Close if any.is_empty() => {
                            return Err(error(
                                *position,
                                "a condition",
                                "A group needs conditions.",
                            ));
                        }
                        Token::Close => {
                            i += 1;
                            break;
                        }
                        Token::Word { raw, quoted } => {
                            if any.is_empty() {
                                any.push(condition(raw, *quoted, *position)?);
                            } else {
                                if raw != "OR" || *quoted {
                                    return Err(error(
                                        *position,
                                        "OR",
                                        "Conditions in a group are joined by OR.",
                                    ));
                                }
                                i += 1;
                                let Some((position, Token::Word { raw, quoted })) = tokens.get(i)
                                else {
                                    return Err(error(
                                        tokens.get(i).map_or(input.len(), |t| t.0),
                                        "a condition",
                                        "OR needs a condition after it.",
                                    ));
                                };
                                any.push(condition(raw, *quoted, *position)?);
                            }
                            i += 1;
                        }
                    }
                }
                if any.len() < 2 {
                    return Err(error(
                        *position,
                        "OR",
                        "A group needs at least two conditions joined by OR.",
                    ));
                }
                all.push(Term::Any { any });
            }
            Token::Word { raw, quoted } => {
                if raw == "OR" && !quoted {
                    return Err(error(
                        *position,
                        "a condition",
                        "OR joins conditions inside ( ).",
                    ));
                }
                all.push(Term::Condition(condition(raw, *quoted, *position)?));
                i += 1;
            }
        }
    }
    let expr = FilterExpr { all };
    let count = expr.conditions().count();
    if count > MAX_FILTER_CONDITIONS {
        return Err(error(
            0,
            "fewer conditions",
            format!("A filter has at most {MAX_FILTER_CONDITIONS} conditions."),
        ));
    }
    // The limit holds for the canonical text too: printing can add bytes (an
    // `@` before each agent name, quotes). So a text that parses always
    // prints to a text that parses again, and its structure is accepted.
    let canonical = print(&expr).len();
    if canonical > MAX_FILTER_TEXT_BYTES {
        return Err(error(
            input.len(),
            "a shorter filter",
            format!(
                "The filter's canonical text is {canonical} bytes. A canonical text is at most {MAX_FILTER_TEXT_BYTES} bytes."
            ),
        ));
    }
    Ok(expr)
}

/// Finds the first operator outside quotes: `:`, `>=`, `<=`, `<` or `>`.
fn split_operator(raw: &str) -> Option<(usize, &'static str)> {
    let bytes = raw.as_bytes();
    let mut in_quote = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_quote {
            if c == b'\\' {
                i += 2;
                continue;
            }
            in_quote = c != b'"';
            i += 1;
            continue;
        }
        match c {
            b'"' => in_quote = true,
            b':' => return Some((i, ":")),
            b'>' if bytes.get(i + 1) == Some(&b'=') => return Some((i, ">=")),
            b'<' if bytes.get(i + 1) == Some(&b'=') => return Some((i, "<=")),
            b'>' => return Some((i, ">")),
            b'<' => return Some((i, "<")),
            _ => {}
        }
        i += 1;
    }
    None
}

fn unquote(raw: &str, position: usize) -> Result<String, FilterParseError> {
    let (values, _) = split_values(raw, &[], position)?;
    Ok(values.into_iter().next().unwrap_or_default())
}

fn condition(raw: &str, quoted: bool, position: usize) -> Result<Condition, FilterParseError> {
    // A quoted phrase, or a word with no operator, is title text.
    let operator = if quoted { None } else { split_operator(raw) };
    let Some((at, op_text)) = operator else {
        let text = unquote(raw, position)?;
        crate::TitleQuery::parse(&text)
            .map_err(|e| error(position, "text", format!("Title text, {e}.")))?;
        return Ok(Condition {
            field: FilterField::Title,
            key: None,
            op: FilterOp::Contains,
            values: vec![text],
        });
    };
    let (negated, name_start) = match raw.strip_prefix('-') {
        Some(_) => (true, 1),
        None => (false, 0),
    };
    let name = raw[name_start..at].to_ascii_lowercase();
    let value_raw = &raw[at + op_text.len()..];
    let value_position = position + at + op_text.len();

    // Flags: is:blocked, has:pr, …
    if op_text == ":" && (name == "is" || name == "has") {
        let flag = unquote(value_raw, value_position)?.to_ascii_lowercase();
        let Some((_, _, field)) = FLAGS
            .iter()
            .find(|(kind, f, _)| *kind == name && *f == flag)
        else {
            let options: Vec<&str> = FLAGS
                .iter()
                .filter(|(kind, _, _)| *kind == name)
                .map(|(_, f, _)| *f)
                .collect();
            return Err(error(
                value_position,
                &options.join(", "),
                format!("Unknown {name}: flag."),
            ));
        };
        return Ok(Condition {
            field: *field,
            key: None,
            op: if negated {
                FilterOp::False
            } else {
                FilterOp::True
            },
            values: Vec::new(),
        });
    }

    // Free-form fields: field.KEY:value
    if let Some(key) = name.strip_prefix("field.") {
        if op_text != ":" {
            return Err(error(
                position + at,
                ":",
                "A field filter is field.KEY:value.",
            ));
        }
        let _ = key;
        let key = raw[name_start + 6..at].to_owned();
        crate::FieldKey::parse(&key)
            .map_err(|e| error(position + name_start + 6, "a field key", e.to_string()))?;
        let (values, _) = split_values(value_raw, b",", value_position)?;
        return finish(
            FilterField::Field,
            Some(key),
            negated,
            values,
            None,
            value_position,
        );
    }

    let Some((_, field)) = FIELDS.iter().find(|(n, _)| *n == name) else {
        return Err(error(
            position + name_start,
            "a field",
            format!("Unknown field \"{name}\"."),
        ));
    };
    let field = *field;
    match op_text {
        ":" => {
            let seps: &[u8] = if field == FilterField::Label {
                b",+"
            } else {
                b","
            };
            let (values, sep) = split_values(value_raw, seps, value_position)?;
            finish(field, None, negated, values, sep, value_position)
        }
        ">=" | "<=" => {
            if !matches!(
                field,
                FilterField::Priority | FilterField::Estimate | FilterField::Due
            ) || negated
            {
                return Err(error(
                    position + at,
                    ":",
                    "Only priority, estimate and due compare with >= and <=.",
                ));
            }
            let value = unquote(value_raw, value_position)?.to_ascii_lowercase();
            let value = validate_value(field, &value, value_position)?;
            if field == FilterField::Due && crate::DueDate::parse(&value).is_err() {
                return Err(error(
                    value_position,
                    "a date YYYY-MM-DD",
                    format!("\"{value}\": due compares only with a date."),
                ));
            }
            Ok(Condition {
                field,
                key: None,
                op: if op_text == ">=" {
                    FilterOp::AtLeast
                } else {
                    FilterOp::AtMost
                },
                values: vec![value],
            })
        }
        _ => {
            let is_time = matches!(
                field,
                FilterField::Created
                    | FilterField::Updated
                    | FilterField::StatusChanged
                    | FilterField::Completed
            );
            if !is_time || negated {
                return Err(error(
                    position + at,
                    ":",
                    "Only times compare with < and >.",
                ));
            }
            let value = unquote(value_raw, value_position)?;
            let relative = duration_secs(&value).is_some();
            if !relative && absolute_millis(&value).is_none() {
                return Err(error(
                    value_position,
                    "a duration (7d) or a date (2026-11-01)",
                    "Not a duration or a date.",
                ));
            }
            // `<7d` is within 7 days (after); `<date` is before; and the reverse for `>`.
            let op = match (op_text, relative) {
                ("<", true) | (">", false) => FilterOp::After,
                _ => FilterOp::Before,
            };
            Ok(Condition {
                field,
                key: None,
                op,
                values: vec![normalize_duration(&value)],
            })
        }
    }
}

fn normalize_duration(value: &str) -> String {
    if duration_secs(value).is_some() {
        value.to_ascii_lowercase()
    } else {
        value.to_owned()
    }
}

fn check_keyword(
    value: &str,
    allowed: &[&str],
    expected: &str,
    position: usize,
) -> Result<(), FilterParseError> {
    if allowed.contains(&value) {
        Ok(())
    } else {
        Err(error(
            position,
            expected,
            format!("\"{value}\" is not {expected}: use {}.", allowed.join(", ")),
        ))
    }
}

fn finish(
    field: FilterField,
    key: Option<String>,
    negated: bool,
    values: Vec<String>,
    sep: Option<u8>,
    position: usize,
) -> Result<Condition, FilterParseError> {
    if values.len() > MAX_FILTER_VALUES {
        return Err(error(
            position,
            "fewer values",
            format!("A condition has at most {MAX_FILTER_VALUES} values."),
        ));
    }
    if field == FilterField::Favorite {
        let condition = Condition {
            field,
            key,
            op: FilterOp::Is,
            values,
        };
        return if !negated && condition.is_favorite_me() {
            Ok(condition)
        } else {
            Err(favorite_error(position))
        };
    }
    let none = values.len() == 1 && values[0].eq_ignore_ascii_case("none");
    let empty_ok = !matches!(
        field,
        FilterField::Title
            | FilterField::Stale
            | FilterField::OwnerState
            | FilterField::Pr
            | FilterField::Repo
            | FilterField::Board
            | FilterField::Creator
            | FilterField::Status
            | FilterField::StatusCategory
            // Every item has a priority (`none` is a level) and these times.
            | FilterField::Priority
            | FilterField::Created
            | FilterField::Updated
            | FilterField::StatusChanged
    );
    if none && empty_ok {
        return Ok(Condition {
            field,
            key,
            op: if negated {
                FilterOp::NotEmpty
            } else {
                FilterOp::Empty
            },
            values: Vec::new(),
        });
    }
    let mut values = values;
    for value in &mut values {
        *value = validate_value(field, value, position)?;
    }
    let op = match field {
        FilterField::Label => match (negated, sep) {
            (true, Some(b'+')) => {
                return Err(error(
                    position,
                    "label:a,b",
                    "Negate a list of labels with , (none of them).",
                ));
            }
            (true, _) => FilterOp::IncludesNone,
            (false, Some(b'+')) => FilterOp::IncludesAll,
            (false, _) => FilterOp::IncludesAny,
        },
        FilterField::Title => {
            if negated || values.len() > 1 {
                return Err(error(
                    position,
                    "title:\"text\"",
                    "Title text takes one phrase, not negated.",
                ));
            }
            // The one title criterion: not blank, and within its length.
            crate::TitleQuery::parse(&values[0])
                .map_err(|e| error(position, "text", format!("Title text, {e}.")))?;
            FilterOp::Contains
        }
        FilterField::Stale => {
            if negated || values.len() > 1 {
                return Err(error(position, "stale:4h", "stale takes one duration."));
            }
            FilterOp::LongerThan
        }
        FilterField::Board if values.len() > 1 && values.iter().any(|v| v.ends_with('*')) => {
            return Err(error(
                position,
                "board:prefix*",
                "A board prefix stands alone: use (board:fleet-* OR board:web).",
            ));
        }
        FilterField::Board if values.len() == 1 && values[0].ends_with('*') => {
            if negated {
                return Err(error(
                    position,
                    "board:prefix*",
                    "A board prefix can't be negated.",
                ));
            }
            values[0].pop();
            FilterOp::Prefix
        }
        _ if field_is_time(field) => {
            return Err(error(
                position,
                "< or >",
                "Times compare with < and >, for example updated<7d.",
            ));
        }
        _ => match (negated, values.len()) {
            (false, 1) => FilterOp::Is,
            (false, _) => FilterOp::AnyOf,
            (true, 1) => FilterOp::IsNot,
            (true, _) => FilterOp::NoneOf,
        },
    };
    Ok(Condition {
        field,
        key,
        op,
        values,
    })
}

fn favorite_error(position: usize) -> FilterParseError {
    error(
        position,
        "favorite:me",
        "Favorites accept only favorite:me.",
    )
}

fn field_is_time(field: FilterField) -> bool {
    matches!(
        field,
        FilterField::Created
            | FilterField::Updated
            | FilterField::StatusChanged
            | FilterField::Completed
    )
}

/// Validates and normalizes one value's syntax for its field.
fn validate_value(
    field: FilterField,
    value: &str,
    position: usize,
) -> Result<String, FilterParseError> {
    let bad = |expected: &str, e: &dyn std::fmt::Display| {
        error(position, expected, format!("\"{value}\": {e}"))
    };
    match field {
        FilterField::Priority => {
            let v = value.to_ascii_lowercase();
            check_keyword(&v, PRIORITIES, "a priority", position)?;
            Ok(v)
        }
        FilterField::Due => {
            let v = value.to_ascii_lowercase();
            if v == "overdue" || v == "soon" || crate::DueDate::parse(&v).is_ok() {
                Ok(v)
            } else {
                Err(error(
                    position,
                    "a due date (YYYY-MM-DD, overdue or soon)",
                    format!("\"{value}\": expected a date YYYY-MM-DD, overdue or soon."),
                ))
            }
        }
        FilterField::Estimate => crate::Estimate::parse(value)
            .map(|estimate| estimate.to_string())
            .map_err(|_| {
                error(
                    position,
                    "an estimate (0 to 64)",
                    format!("\"{value}\": expected a whole number from 0 to 64."),
                )
            }),
        FilterField::StatusCategory => {
            let v = value.to_ascii_lowercase();
            check_keyword(&v, CATEGORIES, "a status category", position)?;
            Ok(v)
        }
        FilterField::OwnerState => {
            let v = value.to_ascii_lowercase();
            check_keyword(&v, OWNER_STATES, "an owner state", position)?;
            Ok(v)
        }
        FilterField::Owner
        | FilterField::Creator
        | FilterField::Subscriber
        | FilterField::WaitingOn
        | FilterField::Mentioned => {
            if value.eq_ignore_ascii_case("@me") {
                return Ok("@me".to_owned());
            }
            let lookup: crate::AgentLookup = value
                .parse()
                .map_err(|e: crate::CoreError| bad("an agent (@name, @me)", &e))?;
            Ok(lookup.to_string())
        }
        FilterField::Status => {
            value
                .parse::<crate::refs::StatusRef>()
                .map_err(|e: crate::CoreError| bad("a status", &e))?;
            Ok(value.to_owned())
        }
        FilterField::Label => {
            crate::label::LabelRef::parse(value).map_err(|e| bad("a label", &e))?;
            Ok(value.to_owned())
        }
        FilterField::Board => {
            // Slugs are lowercase, so the canonical value is too.
            let value = value.to_ascii_lowercase();
            let slug = value.strip_suffix('*').unwrap_or(&value);
            if value.ends_with('*') {
                if slug.is_empty()
                    || !slug
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Err(error(
                        position,
                        "a slug prefix",
                        format!("\"{value}\" is not a slug prefix."),
                    ));
                }
                return Ok(value);
            }
            let board = value
                .parse::<crate::refs::BoardRef>()
                .map_err(|e: crate::CoreError| bad("a board", &e))?;
            Ok(board.to_string())
        }
        FilterField::Project | FilterField::Parent => {
            let ok = value
                .strip_prefix('#')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                || value.parse::<crate::refs::ItemRef>().is_ok();
            if !ok {
                return Err(error(
                    position,
                    "an item (#12, web#12)",
                    format!("\"{value}\" is not an item reference."),
                ));
            }
            Ok(value.to_owned())
        }
        FilterField::Pr => {
            let pr = crate::refs::PullRequestRef::parse(value)
                .map_err(|e| bad("a pull request (owner/repo#12)", &e))?;
            Ok(pr.to_string())
        }
        FilterField::Repo => {
            let repo = crate::refs::RepoRef::parse(value)
                .map_err(|e| bad("a repository (owner/repo)", &e))?;
            Ok(repo.to_string())
        }
        FilterField::Field => {
            crate::FieldValue::parse(value).map_err(|e| bad("a field value", &e))?;
            Ok(value.to_owned())
        }
        FilterField::Stale => {
            if duration_secs(value).is_none() {
                return Err(error(
                    position,
                    "a duration (4h)",
                    format!("\"{value}\" is not a duration."),
                ));
            }
            Ok(value.to_ascii_lowercase())
        }
        _ => Ok(value.to_owned()),
    }
}

/// Quotes a value when it needs it to read back as one value.
fn quote(value: &str, extra: &[char]) -> String {
    let needs = value.is_empty()
        || value == "OR"
        || value.chars().any(|c| {
            c.is_whitespace() || matches!(c, '"' | '(' | ')' | ',' | '\\') || extra.contains(&c)
        })
        || value.starts_with('-');
    if !needs {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn print_condition(condition: &Condition) -> String {
    let neg = |negated: bool| if negated { "-" } else { "" };
    let join = |values: &[String], sep: &str, extra: &[char]| {
        values
            .iter()
            .map(|v| quote(v, extra))
            .collect::<Vec<_>>()
            .join(sep)
    };
    let name = match (condition.field, &condition.key) {
        (FilterField::Field, Some(key)) => format!("field.{key}"),
        (field, _) => field_name(field).to_owned(),
    };
    let flag = |condition: &Condition| {
        FLAGS
            .iter()
            .find(|(_, _, f)| *f == condition.field)
            .map(|(kind, flag, _)| format!("{}{kind}:{flag}", neg(condition.op == FilterOp::False)))
    };
    match condition.op {
        FilterOp::True | FilterOp::False => flag(condition).unwrap_or_default(),
        FilterOp::Contains if condition.field == FilterField::Title => {
            let text = condition.values.first().map_or("", String::as_str);
            // A bare word unless it would read as a field, an operator or OR.
            if split_operator(text).is_some() || text.contains(['"', '(', ')']) {
                quote_always(text)
            } else {
                quote(text, &[])
            }
        }
        FilterOp::Empty => format!("{name}:none"),
        FilterOp::NotEmpty => format!("-{name}:none"),
        FilterOp::Prefix => format!(
            "{name}:{}*",
            condition.values.first().map_or("", String::as_str)
        ),
        FilterOp::AtLeast => format!("{name}>={}", join(&condition.values, ",", &[])),
        FilterOp::AtMost => format!("{name}<={}", join(&condition.values, ",", &[])),
        FilterOp::Before | FilterOp::After => {
            let value = condition.values.first().map_or("", String::as_str);
            let relative = duration_secs(value).is_some();
            let sign = match (condition.op, relative) {
                (FilterOp::After, true) | (FilterOp::Before, false) => "<",
                _ => ">",
            };
            format!("{name}{sign}{}", quote(value, &[]))
        }
        FilterOp::IncludesAny
        | FilterOp::Is
        | FilterOp::AnyOf
        | FilterOp::LongerThan
        | FilterOp::Contains => format!("{name}:{}", join(&condition.values, ",", &['+'])),
        FilterOp::IncludesAll => format!("{name}:{}", join(&condition.values, "+", &['+'])),
        FilterOp::IncludesNone | FilterOp::IsNot | FilterOp::NoneOf => {
            format!("-{name}:{}", join(&condition.values, ",", &['+']))
        }
    }
}

fn quote_always(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The canonical text of a filter: one space between terms, canonical field
/// names and keyword case, values quoted only where needed.
pub fn print(expr: &FilterExpr) -> String {
    expr.all
        .iter()
        .map(|term| match term {
            Term::Condition(condition) => print_condition(condition),
            Term::Any { any } => format!(
                "({})",
                any.iter()
                    .map(print_condition)
                    .collect::<Vec<_>>()
                    .join(" OR ")
            ),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Checks a structure (`filter_expr`) through the one grammar: its canonical
/// text must parse, and parse back to the same shape (terms, OR groups,
/// fields, keys, operators and value counts). The text form can't express
/// some structures, such as `owner` with `true` or `title` with two values;
/// such a structure is refused rather than run as a weaker filter.
///
/// `is` and `any_of` (and `is_not` and `none_of`) count as one operator: a
/// one-value `any_of` is the same filter as `is`. The result is the parsed,
/// canonical structure.
pub fn from_structure(expr: &FilterExpr) -> Result<FilterExpr, FilterParseError> {
    if expr
        .conditions()
        .any(|condition| condition.field == FilterField::Favorite && !condition.is_favorite_me())
    {
        return Err(favorite_error(0));
    }
    let text = print(expr);
    let parsed = parse(&text)?;
    if shape(expr) != shape(&parsed) {
        return Err(error(
            0,
            "a condition the text form can express",
            format!(
                "The structure has a condition that the filter language can't express; its canonical text is \"{text}\"."
            ),
        ));
    }
    Ok(parsed)
}

/// One condition's shape: what a print and parse must keep.
type Shape = (FilterField, Option<String>, FilterOp, usize);

fn shape(expr: &FilterExpr) -> Vec<Vec<Shape>> {
    let one = |c: &Condition| {
        let op = match c.op {
            FilterOp::AnyOf => FilterOp::Is,
            FilterOp::NoneOf => FilterOp::IsNot,
            op => op,
        };
        let key = c.key.as_deref().map(str::to_ascii_lowercase);
        (c.field, key, op, c.values.len())
    };
    expr.all
        .iter()
        .map(|term| match term {
            Term::Condition(c) => vec![one(c)],
            Term::Any { any } => any.iter().map(one).collect(),
        })
        .collect()
}
