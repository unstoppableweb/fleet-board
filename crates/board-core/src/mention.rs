//! @mention parsing and wire values. Parsing is bounded, pure text work; name
//! resolution and every side effect belong to the store transaction.

use std::collections::HashSet;

mod blocks;
mod inline;

use serde::{Deserialize, Serialize};

use crate::{AgentName, AgentRef, CommentId, CoreError, ItemCard, Timestamp};

/// Maximum number of distinct agent handles recognized in one text value.
pub const MAX_DISTINCT_MENTIONS: usize = 20;

/// Maximum number of occurrences recognized in one text value. Later repeats
/// of an allowed handle stay plain text, and a handle first seen past the
/// cap is reported with reason `limit`, so what a save stores, and what
/// rides in each comment and event, stays small however a text repeats one
/// name.
pub const MAX_MENTION_OCCURRENCES: usize = 64;

/// Maximum number of unresolved names a write reports; the rest are counted
/// in [`MentionOutcome::unresolved_omitted`].
pub const MAX_REPORTED_UNRESOLVED: usize = 20;

/// A candidate mention parsed from text, before the store resolves its handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionCandidate {
    /// Normalized immutable agent handle.
    pub name: AgentName,
    /// UTF-8 byte offset of the `@` in the source text.
    pub start: usize,
    /// UTF-8 byte length of `@name`, excluding trimmed trailing punctuation.
    pub len: usize,
}

/// Parsed handles and distinct handles beyond the per-text limit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMentions {
    /// Candidates that can be resolved by the store.
    pub candidates: Vec<MentionCandidate>,
    /// First-seen names beyond the distinct-name or occurrence limit.
    pub limited: Vec<AgentName>,
}

/// One resolved occurrence in a stored text source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionOccurrence {
    /// Resolved agent at the time this text was saved.
    pub agent: AgentRef,
    /// UTF-8 byte offset of the whole `@name` span.
    pub start: usize,
    /// UTF-8 byte length of the whole `@name` span.
    pub len: usize,
}

/// Which mutable text source carries a mention change.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MentionSource {
    /// Item title.
    Title,
    /// Item description.
    Description,
    /// Immutable comment body.
    Comment {
        /// Comment containing the occurrences.
        comment_id: CommentId,
    },
}

/// An occurrence in an item's current title or description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemMention {
    /// Current text source.
    pub source: MentionSource,
    /// Resolved agent at the time this text was saved.
    pub agent: AgentRef,
    /// UTF-8 byte offset of the whole `@name` span.
    pub start: usize,
    /// UTF-8 byte length of the whole `@name` span.
    pub len: usize,
}

/// One current source carrying a mention of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionListItem {
    /// Item carrying the occurrence.
    pub item: ItemCard,
    /// Current source in the item.
    pub source: MentionSource,
    /// Agent who most recently saved this source.
    pub mentioned_by: AgentRef,
    /// Time the source carrying this occurrence was saved.
    pub at: Timestamp,
}

/// A structured mention change in item history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionChange {
    /// Text source whose current occurrences changed.
    pub source: MentionSource,
    /// Agents added to the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<AgentRef>,
    /// Agents removed from the source.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<AgentRef>,
}

/// Why a parsed mention was left unresolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedMentionReason {
    /// No registered handle matches.
    Unknown,
    /// The registered agent is disabled or expired.
    Disabled,
    /// The text exceeded its distinct-name or occurrence limit.
    Limit,
}

/// A name that did not resolve to an active agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedMention {
    /// Normalized handle in the text.
    pub name: AgentName,
    /// Resolution outcome.
    pub reason: UnresolvedMentionReason,
}

/// Why a resolved mention was not subscribed to the item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotSubscribedReason {
    /// The item already has its maximum number of subscribers.
    SubscriberLimit,
    /// The board already has its maximum number of members.
    MembershipLimit,
}

/// A mention recipient who could not be subscribed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotSubscribed {
    /// Resolved agent.
    pub agent: AgentRef,
    /// Why the automatic subscription was omitted.
    pub reason: NotSubscribedReason,
}

/// Result of the addressed-notice rate check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionNoticeStatus {
    /// A `mentioned` inbox notice was inserted.
    Sent,
    /// The same pair and item was notified within the last minute.
    Coalesced,
    /// An hourly pair or sender limit stopped the `mentioned` notice.
    RateLimited,
}

/// A newly mentioned agent's notice outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionNotice {
    /// Resolved recipient.
    pub agent: AgentRef,
    /// Whether the normal inbox notification path admitted the notice.
    pub notice: MentionNoticeStatus,
}

/// Side effects reported by an item or comment write.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionOutcome {
    /// Distinct resolved agents mentioned by the saved text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentioned: Vec<AgentRef>,
    /// Names that could not be resolved or exceeded the text limits, the
    /// first [`MAX_REPORTED_UNRESOLVED`] of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_mentions: Vec<UnresolvedMention>,
    /// How many more unresolved names the write did not list.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unresolved_omitted: u64,
    /// Resolved agents who could not be subscribed automatically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_subscribed: Vec<NotSubscribed>,
    /// Addressed-notice outcome for each newly mentioned agent except the author.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mention_notices: Vec<MentionNotice>,
}

impl MentionOutcome {
    /// The outcome as a write reports it: at most
    /// [`MAX_REPORTED_UNRESOLVED`] unresolved names, the rest counted.
    #[must_use]
    pub fn reported(mut self) -> Self {
        if self.unresolved_mentions.len() > MAX_REPORTED_UNRESOLVED {
            let omitted = self.unresolved_mentions.len() - MAX_REPORTED_UNRESOLVED;
            self.unresolved_mentions.truncate(MAX_REPORTED_UNRESOLVED);
            self.unresolved_omitted = self
                .unresolved_omitted
                .saturating_add(u64::try_from(omitted).unwrap_or(u64::MAX));
        }
        self
    }
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if signature"
)]
fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Parses mentions according to the phase 15 boundary table.
///
/// Only text the web renderer shows as text is read: the block structure is
/// the renderer's (`blocks`), so fenced code (an unclosed fence runs to the
/// end, as in the UI) is skipped inside quotes and list items too, and code
/// spans and link destinations pair within one paragraph or heading.
pub fn parse_mentions(text: &str) -> Result<ParsedMentions, CoreError> {
    let mut parsed = ParsedMentions::default();
    let mut names = HashSet::new();
    let mut allowed_names = HashSet::new();
    for run in blocks::inline_runs(text) {
        let run_text = run.text();
        let starts = run.part_starts();
        for (name, at, len) in scan_run(&run_text) {
            // A span the source does not hold verbatim (it never happens for
            // kept text) is not a mention: its offsets would not render.
            let Some(start) = run.source_offset(text, &starts, at, len) else {
                continue;
            };
            let room = parsed.candidates.len() < MAX_MENTION_OCCURRENCES;
            if names.insert(name.clone()) {
                if room && names.len() <= MAX_DISTINCT_MENTIONS {
                    allowed_names.insert(name.clone());
                    parsed
                        .candidates
                        .push(MentionCandidate { name, start, len });
                } else {
                    parsed.limited.push(name);
                }
            } else if room && allowed_names.contains(&name) {
                parsed
                    .candidates
                    .push(MentionCandidate { name, start, len });
            }
        }
    }
    Ok(parsed)
}

/// The `@name` spans in one paragraph's or heading's inline text, as
/// `(name, offset, length)` into it.
fn scan_run(text: &str) -> Vec<(AgentName, usize, usize)> {
    // What the renderer's inline scan never reaches as text: escapes, code
    // spans, link destinations, autolinks and bare URLs, found in its order.
    // A run the port cannot judge as the renderer does holds no mentions.
    let Some(unreached) = inline::inline_unreached(text) else {
        return Vec::new();
    };
    let protected = merge_ranges(unreached);

    let mut found = Vec::new();
    let mut range_index = 0;
    let mut at = 0;
    while at < text.len() {
        while range_index < protected.len() && protected[range_index].1 <= at {
            range_index += 1;
        }
        if let Some(&(start, end)) = protected.get(range_index)
            && start <= at
        {
            at = end;
            continue;
        }

        if let Some(end) = url_end(text, at) {
            at = end;
            continue;
        }

        let Some(ch) = text[at..].chars().next() else {
            break;
        };
        if ch != '@' {
            at += ch.len_utf8();
            continue;
        }
        let after = at + ch.len_utf8();
        if is_escaped(text, at) || !valid_left_boundary(text, at) || is_email_address(text, at) {
            at = after;
            continue;
        }

        let mut token_end = after;
        while token_end < text.len() {
            let Some(next) = text[token_end..].chars().next() else {
                break;
            };
            if !is_name_character(next) {
                break;
            }
            token_end += next.len_utf8();
        }
        let run_len = token_end - after;
        if run_len == 0
            || run_len > crate::limits::MAX_AGENT_NAME_LEN
            || !valid_right_boundary(text, token_end)
            || starts_bare_url_inside(&text[after..token_end], &text[token_end..])
        {
            at = token_end.max(after);
            continue;
        }

        let mut name_end = token_end;
        while name_end > after && matches!(text.as_bytes()[name_end - 1], b'.' | b'-') {
            name_end -= 1;
        }
        if let Ok(name) = AgentName::parse(&text[after..name_end]) {
            found.push((name, at, name_end - at));
        }
        at = token_end.max(after);
    }
    found
}

/// Whether a bare URL starts inside the handle `token` (followed by `rest`):
/// the renderer starts one at `http://` or `https://` after `_`, which a name
/// can contain (`@x_https://…`). A mention span is atomic there, so marking
/// this one would stop the renderer from seeing that URL, and code after it
/// would read differently; such a handle is not a mention.
fn starts_bare_url_inside(token: &str, rest: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    rest.starts_with("://") && (lower.ends_with("_http") || lower.ends_with("_https"))
}

/// A handle followed by `@` (`@user@host.social`, a fediverse address) or
/// `/` (`@types/node`, a package or a path) is not a mention.
fn valid_right_boundary(text: &str, end: usize) -> bool {
    !matches!(text.as_bytes().get(end), Some(b'@' | b'/'))
}

fn is_name_character(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
}

fn valid_left_boundary(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(|ch| !ch.is_alphanumeric() && !matches!(ch, '_' | '.' | '-' | '@'))
}

fn is_escaped(text: &str, at: usize) -> bool {
    let slashes = text[..at]
        .bytes()
        .rev()
        .take_while(|byte| *byte == b'\\')
        .count();
    slashes % 2 == 1
}

fn is_email_address(text: &str, at: usize) -> bool {
    let local_start = text[..at]
        .char_indices()
        .rev()
        .take_while(|(_, ch)| is_email_local(*ch))
        .last()
        .map_or(at, |(start, _)| start);
    if local_start == at {
        return false;
    }
    let domain = &text[at + 1..];
    let domain_end = domain
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-'))
        .last()
        .map_or(0, |(index, ch)| index + ch.len_utf8());
    let candidate = &domain[..domain_end];
    let Some((host, suffix)) = candidate.rsplit_once('.') else {
        return false;
    };
    !host.is_empty() && !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_alphabetic())
}

fn is_email_local(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '.' | '!'
                | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '-'
                | '/'
                | '='
                | '?'
                | '^'
                | '_'
                | '`'
                | '{'
                | '|'
                | '}'
                | '~'
        )
}

fn url_end(text: &str, at: usize) -> Option<usize> {
    let rest = text.get(at..)?;
    let starts_url = ["http://", "https://", "www."].iter().any(|prefix| {
        rest.get(..prefix.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(prefix))
    });
    if !valid_left_boundary(text, at) {
        return None;
    }
    if starts_url {
        return Some(url_text_end(text, at));
    }
    bare_url_end(text, at)
}

fn url_text_end(text: &str, start: usize) -> usize {
    text[start..]
        .char_indices()
        .find(|(_, ch)| ch.is_whitespace())
        .map_or(text.len(), |(offset, _)| start + offset)
}

/// The most bytes a bare URL's authority (`userinfo@host:port`) may span. A
/// host is at most 253 bytes; the bound keeps the check, which runs at every
/// candidate position, from rescanning the rest of a text without
/// delimiters, so parsing stays linear (a longer run is not a bare URL).
const MAX_BARE_URL_AUTHORITY: usize = 512;

fn bare_url_end(text: &str, at: usize) -> Option<usize> {
    let first = text[at..].chars().next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let mut end = None;
    for (offset, ch) in text[at..].char_indices() {
        if ch.is_whitespace() || matches!(ch, '/' | '?' | '#') {
            end = Some(at + offset);
            break;
        }
        if offset >= MAX_BARE_URL_AUTHORITY {
            return None;
        }
    }
    let end = end.unwrap_or(text.len());
    if end - at > MAX_BARE_URL_AUTHORITY {
        return None;
    }
    let authority = &text[at..end];
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host_port.split(':').next().unwrap_or_default();
    let host = host.trim_end_matches(['.', ',', ';', '!', '?', ')', ']', '}']);
    if valid_url_host(host) {
        Some(url_text_end(text, at))
    } else {
        None
    }
}

fn valid_url_host(host: &str) -> bool {
    let Some((name, suffix)) = host.rsplit_once('.') else {
        return host.eq_ignore_ascii_case("localhost");
    };
    if name.is_empty() || suffix.is_empty() {
        return false;
    }
    suffix.chars().all(|ch| ch.is_ascii_alphabetic())
        || host
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn merge_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable_by_key(|range| range.0);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    fn spans(text: &str) -> Vec<(String, usize, usize)> {
        parse_mentions(text)
            .unwrap()
            .candidates
            .into_iter()
            .map(|mention| (mention.name.to_string(), mention.start, mention.len))
            .collect()
    }

    #[test]
    fn frozen_mention_boundaries_are_respected() {
        let text = "@alice x@no a@no ( @bob ),@carol @dave_ @erin. @fay-";
        assert_eq!(
            spans(text)
                .iter()
                .map(|(name, _, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["alice", "bob", "carol", "dave_", "erin", "fay"]
        );
        let unicode = "é@blocked Ω @valid";
        assert_eq!(spans(unicode)[0].0, "valid");
    }

    #[test]
    fn code_emails_links_urls_and_escapes_are_ignored() {
        let text = concat!(
            "email a@b.com and user+tag@host.example; ",
            "`@inline` ``@double `tick``\n",
            "```rust\n@fenced\n```\n~~~\n@tilde\n~~~\n",
            "[link](https://host/@destination) ",
            "https://host/@url www.host/@www bare.example/@bare ",
            "https://user@host.example/@userinfo \\@escaped and @visible"
        );
        assert_eq!(
            spans(text).iter().map(|v| v.0.as_str()).collect::<Vec<_>>(),
            ["visible"]
        );
    }

    #[test]
    fn unmatched_code_delimiters_are_plain_text() {
        assert_eq!(
            spans("` @one and `` @two")
                .iter()
                .map(|v| v.0.as_str())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
        // An unclosed fence runs to the end, as the web renderer shows it.
        assert_eq!(names("```no close\n@one"), Vec::<&str>::new());
    }

    fn names(text: &str) -> Vec<String> {
        parse_mentions(text)
            .unwrap()
            .candidates
            .into_iter()
            .map(|mention| mention.name.to_string())
            .collect()
    }

    /// Rows of the parsing table that follow the web renderer's block rules
    /// (`markdown.ts`): code is code wherever the UI renders it as code.
    #[test]
    fn block_structure_matches_the_web_renderer() {
        let rows: &[(&str, &[&str])] = &[
            // A fence inside a quote, and one inside a list item.
            ("> ```\n> @quoted\n> ```\n\n@after", &["after"]),
            ("- item\n\n  ```\n  @listed\n  ```\n- @next", &["next"]),
            // An unclosed fence in a quote runs to the end of the quote.
            ("> ```\n> @quoted\n\n@after", &["after"]),
            // Four spaces of indentation: not a fence (no indented code).
            ("    ```\n@indented", &["indented"]),
            // A code span pairs within one paragraph, never across two.
            ("`a\n\n@bob `", &["bob"]),
            ("`a\n@inside` @outside", &["outside"]),
            // Headings are inline text; a closing fence of another marker is not.
            ("# Ping @bob ##", &["bob"]),
            ("~~~\n```\n@still\n~~~\n@after", &["after"]),
            // CRLF and leading tabs, as the renderer splits and expands them.
            ("```\r\n@code\r\n```\r\n\t@tabbed", &["tabbed"]),
            // U+2028 and U+2029 do not split lines, and a line holding one is
            // neither a fence nor a list item (JavaScript's `.` matches neither).
            ("```\u{2028}\n@shown\n```", &["shown"]),
            // One paragraph: its backtick runs pair, as in the renderer.
            ("- a\u{2029}\n    ```\n    @code\n    ```", &[]),
            ("- a\u{2029}\n    ```\n    @shown", &["shown"]),
            ("a\u{2028}@shown", &["shown"]),
            // Trimming is JavaScript's: U+FEFF is whitespace, U+0085 is not.
            ("```\n@code\n```\u{FEFF}\n@after", &["after"]),
            ("```\n@code\n```\u{85}\n@hidden", &[]),
        ];
        for (text, expected) in rows {
            assert_eq!(names(text), *expected, "{text:?}");
        }
        // Offsets still point at the source, inside containers too.
        let text = "> quote\n>  - item @Bob.";
        let mention = &parse_mentions(text).unwrap().candidates[0];
        assert_eq!(&text[mention.start..mention.start + mention.len], "@Bob");
    }

    /// Rows of the parsing table for the renderer's inline scan
    /// (`parseInline`): backslash escapes change code and link detection
    /// exactly as they do there. Each was checked against the renderer.
    #[test]
    fn escapes_and_inline_constructs_match_the_web_renderer() {
        let rows: &[(&str, &[&str])] = &[
            // An escaped backtick is text and opens no code span...
            ("\\`@bob`", &["bob"]),
            // ...so the backtick after it opens one, closed by the next run of
            // its length.
            ("\\``@bob`", &[]),
            // An escaped backtick can close a span (backslashes are literal in code).
            ("`a\\` @bob", &["bob"]),
            // An escaped backslash leaves the backtick after it live.
            ("\\\\`@bob`", &[]),
            // An escaped bracket forms no link, so no destination is hidden.
            ("\\[x](@bob)", &["bob"]),
            ("[x\\](@bob)", &["bob"]),
            // Autolinks and bare URLs consume their backticks; an escaped `<`
            // forms no autolink.
            ("<http://x/`> @bob `", &["bob"]),
            ("\\<http://x/`> @bob `", &[]),
            ("https://x.io/`a @bob `", &["bob"]),
            ("<a`b@x.co> @bob `", &["bob"]),
            // A bare URL is one only when the browser's URL parser accepts it;
            // otherwise its backtick opens a code span (`safeHref`).
            ("http://1.2.3.4:80/`x @bob `", &["bob"]),
            ("http://0x7f.1/`a @bob `", &["bob"]),
            ("http://ex%41mple.com/`a @bob `", &["bob"]),
            ("http://a:b/`x @bob `", &[]),
            ("http://:80/`x @bob `", &[]),
            ("http://1.2.3.256/`x @bob `", &[]),
            ("http://x:65536/`a @bob `", &[]),
            ("http://user@/`a @bob `", &[]),
            ("http://ex%2Fa.com/`a @bob `", &[]),
            // The bare-URL run stops at `[`: no IPv6 literal.
            ("http://[::1]/`a @bob `", &[]),
            // A valid inner link deactivates the outer brackets, so `(@bob)`
            // is text; an invalid one does not, and the outer link hides it.
            // An angle-bracket destination is kept as written.
            ("[[a](http://x/)](@bob)", &["bob"]),
            ("[[a](<http://x\\:a>)](@bob)", &["bob"]),
            ("[[a](http://:80/)](@bob)", &[]),
            // A bare URL starting inside a handle (`_https://`) is the
            // renderer's, not a mention: its backtick is the URL's.
            ("@x_https://a/`b @bob `", &["bob"]),
            ("@x_HTTP://a/`b @bob `", &["bob"]),
            ("[[a](http://x\\:a)](@bob)", &[]),
        ];
        for (text, expected) in rows {
            assert_eq!(names(text), *expected, "{text:?}");
        }
    }

    /// What the inline port cannot decide as the renderer does fails closed:
    /// the paragraph holds no mentions, so nothing the UI might show as code
    /// is notified.
    #[test]
    fn undecidable_inline_constructs_fail_closed() {
        // Hosts only IDNA could judge (not ported).
        assert_eq!(names("http://xn--/`a @bob `"), Vec::<String>::new());
        assert_eq!(
            names("http://bücher.example/`a @bob `"),
            Vec::<String>::new()
        );
        // Link text that could reach the renderer's nesting limit.
        let deep = format!("[{}](http://x/) @bob", "*a* ".repeat(8));
        assert_eq!(names(&deep), Vec::<String>::new());
        // One run of 32 `*` nests 16 levels in the renderer: the inner link is
        // text there, so the outer one hides `(@bob)`.
        let stars = "*".repeat(32);
        let nested = format!("[[{stars}a{stars}](http://x/)](@bob)");
        assert_eq!(names(&nested), Vec::<String>::new());
        assert_eq!(names("[*a* *b*](http://x/) @bob"), ["bob"]);
        // Link targets whose scans overlap (each `]` after a bare URL ending in
        // `\\` starts a title scan to the end): past the linear budget.
        let overlapping = format!(
            "{}{} @bob",
            "[".repeat(2_000),
            " http://a\\](b (".repeat(2_000)
        );
        assert_eq!(names(&overlapping), Vec::<String>::new());
        // Other paragraphs are judged on their own.
        assert_eq!(names("http://xn--/`a`\n\n@carol"), ["carol"]);
    }

    #[test]
    fn occurrences_are_capped_per_text() {
        let text = format!("{}@late", "@qa ".repeat(MAX_MENTION_OCCURRENCES + 10));
        let parsed = parse_mentions(&text).unwrap();
        assert_eq!(parsed.candidates.len(), MAX_MENTION_OCCURRENCES);
        assert!(
            parsed
                .candidates
                .iter()
                .all(|mention| mention.name.as_str() == "qa")
        );
        // A handle first seen past the cap is reported, not dropped silently.
        assert_eq!(
            parsed
                .limited
                .iter()
                .map(AgentName::as_str)
                .collect::<Vec<_>>(),
            ["late"]
        );
        // The reported outcome lists at most 20 unresolved names and counts the rest.
        let outcome = MentionOutcome {
            unresolved_mentions: (0..25)
                .map(|index| UnresolvedMention {
                    name: AgentName::parse(&format!("n{index}")).unwrap(),
                    reason: UnresolvedMentionReason::Limit,
                })
                .collect(),
            ..MentionOutcome::default()
        }
        .reported();
        assert_eq!(outcome.unresolved_mentions.len(), MAX_REPORTED_UNRESOLVED);
        assert_eq!(outcome.unresolved_omitted, 5);
    }

    #[test]
    fn a_handle_followed_by_at_or_slash_is_not_a_mention() {
        assert_eq!(
            names("@user@host.social, @types/node, @alice/ and @bob."),
            ["bob"]
        );
    }

    #[test]
    fn mention_offsets_are_utf8_bytes_and_punctuation_is_trimmed() {
        let text = "é, @Alice.-!";
        let mention = &parse_mentions(text).unwrap().candidates[0];
        assert_eq!(mention.name.as_str(), "alice");
        assert_eq!(&text[mention.start..mention.start + mention.len], "@Alice");
    }

    #[test]
    fn distinct_name_limit_does_not_prefix_match_long_runs() {
        let mut text = String::new();
        for index in 0..22 {
            write!(&mut text, "@agent{index} ").unwrap();
        }
        let parsed = parse_mentions(&text).unwrap();
        assert_eq!(parsed.candidates.len(), MAX_DISTINCT_MENTIONS);
        assert_eq!(parsed.limited.len(), 2);
        let mut repeated_after_limit = String::new();
        for index in 0..21 {
            write!(&mut repeated_after_limit, "@agent{index} ").unwrap();
        }
        repeated_after_limit.push_str("@agent0");
        let parsed = parse_mentions(&repeated_after_limit).unwrap();
        assert_eq!(parsed.candidates.len(), MAX_DISTINCT_MENTIONS + 1);
        assert_eq!(parsed.limited.len(), 1);
        assert_eq!(parsed.candidates.last().unwrap().name.as_str(), "agent0");
        assert_eq!(
            spans("@abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghijklm"),
            Vec::new()
        );
        assert_eq!(
            spans("@alice @alice")
                .iter()
                .map(|value| value.0.as_str())
                .collect::<Vec<_>>(),
            ["alice", "alice"]
        );
    }

    #[test]
    fn parsing_stays_linear_without_whitespace() {
        // Every `a` after a `!` is a bare-URL candidate; an unbounded
        // authority scan made this quadratic (seconds of writer time). The
        // scan is bounded (`MAX_BARE_URL_AUTHORITY`); no wall-clock assert,
        // which a loaded machine would turn into a flake.
        let text = "a!".repeat(32 * 1024);
        let parsed = parse_mentions(&text).expect("parse");
        assert_eq!(parsed.candidates, []);
        // A long run still ends a real bare URL at its delimiter.
        let spans = parse_mentions("see example.com/@bob and @carol").expect("parse");
        assert_eq!(
            spans
                .candidates
                .iter()
                .map(|candidate| candidate.name.as_str())
                .collect::<Vec<_>>(),
            ["carol"]
        );
    }
}
