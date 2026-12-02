//! Where the web renderer's inline scan never looks for a mention.
//!
//! A port of the scan in `parseInline` (`crates/board-ui/web/src/markdown.ts`)
//! for what it consumes without reaching each character as text: a backslash
//! escape (`\` before ASCII punctuation: the escaped character is literal and
//! opens nothing), a code span, a link's destination, an autolink and a bare
//! URL. The scan is the renderer's, in its order, so escapes change code
//! detection exactly as they do there: `` \` `` opens no code span but can
//! close one (backslashes are literal inside code), `\\` before a backtick
//! leaves the backtick live, and an escaped `[`, `]` or `<` forms no link or
//! autolink. Emphasis and mentions in link text do not hide a mention, so
//! they are not ported. A change to the renderer's inline scan changes this
//! module in the same change.
//!
//! Offsets are UTF-8 bytes; the characters compared are ASCII, except the
//! whitespace classes, which follow JavaScript's `\s`.

use std::collections::HashMap;

/// The renderer's `ESCAPABLE`: ASCII punctuation.
fn is_escapable(ch: char) -> bool {
    ch.is_ascii_punctuation()
}

/// JavaScript's `\s` (`WhiteSpace` and `LineTerminator`).
fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\u{B}' | '\u{C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The renderer's `UNSAFE_CHAR`: C0 controls, space and DEL.
fn is_unsafe_url_char(ch: char) -> bool {
    ch <= ' ' || ch == '\u{7F}'
}

/// The renderer's `safeHref`: an `http:`, `https:` or `mailto:` target with
/// no control or whitespace character that `new URL` parses. A `mailto:`
/// URL always parses; an `http(s):` one is checked by [`special_url_parses`].
/// `None` when only IDNA could tell (not ported; the caller fails closed).
fn is_safe_href(raw: &str) -> Option<bool> {
    let href = raw.trim_matches(is_js_space);
    if href.chars().any(is_unsafe_url_char) {
        return Some(false);
    }
    let lower = href.get(..8).unwrap_or(href).to_ascii_lowercase();
    if lower.starts_with("mailto:") {
        return Some(true);
    }
    let scheme = if lower.starts_with("https://") {
        "https:".len()
    } else if lower.starts_with("http://") {
        "http:".len()
    } else {
        return Some(false);
    };
    special_url_parses(&href[scheme..])
}

/// Whether the WHATWG URL parser accepts an `http(s):` URL whose text after
/// the scheme's `:` is `rest` (no whitespace or control character here). It
/// fails only on the authority: leading `/` and `\` are skipped, the
/// authority ends at `/`, `\`, `?` or `#`, its last `@` ends the userinfo,
/// and what follows is a non-empty host with an optional numeric port.
fn special_url_parses(rest: &str) -> Option<bool> {
    let rest = rest.trim_start_matches(['/', '\\']);
    let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // The port starts at the first `:` outside an IPv6 literal's brackets.
    let split = if host_port.starts_with('[') {
        host_port.find(']').map(|close| close + 1)
    } else {
        Some(host_port.find(':').unwrap_or(host_port.len()))
    };
    let Some(split) = split else {
        return Some(false);
    };
    let (host, port) = host_port.split_at(split);
    let port_ok = match port.strip_prefix(':') {
        None => port.is_empty(),
        Some(digits) => {
            digits.bytes().all(|byte| byte.is_ascii_digit())
                && (digits.is_empty() || digits.parse::<u32>().is_ok_and(|value| value <= 65_535))
        }
    };
    if !port_ok {
        return Some(false);
    }
    host_parses(host)
}

/// The WHATWG host parser for a special URL: an IPv6 literal, or a domain
/// that percent-decodes to UTF-8 with no forbidden domain code point and,
/// when it ends in a number, parses as IPv4. `None` for a domain only IDNA
/// could judge (a non-ASCII label, or an `xn--` one, which IDNA decodes and
/// validates): IDNA's tables are not ported.
fn host_parses(host: &str) -> Option<bool> {
    if host.is_empty() {
        return Some(false);
    }
    if let Some(inner) = host.strip_prefix('[') {
        return Some(
            inner
                .strip_suffix(']')
                .is_some_and(|address| address.parse::<std::net::Ipv6Addr>().is_ok()),
        );
    }
    let Some(decoded) = percent_decode(host) else {
        return Some(false);
    };
    if !decoded.is_ascii()
        || decoded.split('.').any(|label| {
            label
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("xn--"))
        })
    {
        return None;
    }
    let domain = decoded.to_ascii_lowercase();
    let forbidden = |ch: char| {
        ch <= ' '
            || ch == '\u{7F}'
            || matches!(
                ch,
                '#' | '%' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '|'
            )
    };
    if domain.is_empty() || domain.chars().any(forbidden) {
        return Some(false);
    }
    Some(!ends_in_number(&domain) || ipv4_parses(&domain))
}

/// `host` with `%XX` sequences decoded, or `None` when the bytes are not
/// UTF-8 (the parser decodes them to U+FFFD, which IDNA rejects).
fn percent_decode(host: &str) -> Option<String> {
    let bytes = host.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut k = 0;
    while k < bytes.len() {
        if bytes[k] == b'%'
            && let (Some(&high), Some(&low)) = (bytes.get(k + 1), bytes.get(k + 2))
            && high.is_ascii_hexdigit()
            && low.is_ascii_hexdigit()
        {
            // Both are ASCII hex digits, so the pair is one byte.
            let pair = [high, low];
            let value = std::str::from_utf8(&pair)
                .ok()
                .and_then(|digits| u8::from_str_radix(digits, 16).ok());
            let value = value?;
            out.push(value);
            k += 3;
        } else {
            out.push(bytes[k]);
            k += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The domain's last label (a trailing empty one dropped) is a number: digits,
/// or an IPv4 number in hex or octal form.
fn ends_in_number(domain: &str) -> bool {
    let mut labels = domain.split('.').collect::<Vec<_>>();
    if labels.last() == Some(&"") {
        if labels.len() == 1 {
            return false;
        }
        labels.pop();
    }
    let last = labels.last().copied().unwrap_or("");
    !last.is_empty()
        && (last.bytes().all(|byte| byte.is_ascii_digit()) || ipv4_number(last).is_some())
}

/// One IPv4 part: `0x` hex (empty means 0), a leading `0` octal, else decimal.
fn ipv4_number(part: &str) -> Option<u64> {
    if part.is_empty() {
        return None;
    }
    let (digits, radix) =
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (hex, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (&part[1..], 8)
        } else {
            (part, 10)
        };
    if digits.is_empty() {
        return Some(0);
    }
    if !digits.chars().all(|ch| ch.is_digit(radix)) {
        return None;
    }
    // Saturate: any value this large already fails the range check.
    Some(u64::from_str_radix(digits, radix).unwrap_or(u64::MAX))
}

/// The WHATWG IPv4 parser: up to four numeric parts, each but the last at
/// most 255, the last below 256^(5 - parts).
fn ipv4_parses(domain: &str) -> bool {
    let mut parts = domain.split('.').collect::<Vec<_>>();
    if parts.last() == Some(&"") && parts.len() > 1 {
        parts.pop();
    }
    if parts.len() > 4 {
        return false;
    }
    let Some(numbers) = parts
        .iter()
        .map(|part| ipv4_number(part))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let (last, rest) = numbers.split_last().unwrap_or((&0, &[]));
    let exponent = u32::try_from(5 - numbers.len()).unwrap_or(0);
    rest.iter().all(|value| *value <= 255) && *last < 256_u64.pow(exponent)
}

/// Maximal backtick runs by length, each with a cursor that only moves on:
/// a code span's closer is the next run of the same length.
struct Runs {
    by_len: HashMap<usize, (Vec<usize>, usize)>,
}

impl Runs {
    fn new(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut by_len: HashMap<usize, (Vec<usize>, usize)> = HashMap::new();
        let mut k = 0;
        while k < bytes.len() {
            if bytes[k] != b'`' {
                k += 1;
                continue;
            }
            let start = k;
            while k < bytes.len() && bytes[k] == b'`' {
                k += 1;
            }
            by_len.entry(k - start).or_default().0.push(start);
        }
        Self { by_len }
    }

    /// The start of the first run of exactly `len` backticks at or after `from`.
    fn closer(&mut self, from: usize, len: usize) -> Option<usize> {
        let (starts, at) = self.by_len.get_mut(&len)?;
        while *at < starts.len() && starts[*at] < from {
            *at += 1;
        }
        starts.get(*at).copied()
    }
}

/// The renderer's `MAX_INLINE_DEPTH`: a link whose text nests deeper is text.
const MAX_INLINE_DEPTH: usize = 16;

/// The ranges the renderer's inline scan of `text` consumes without reaching
/// their characters as text, in order; `None` when the scan cannot decide a
/// construct exactly as the renderer does, and the run then holds no
/// mentions (it fails closed: a mention is never notified that the UI might
/// show as code). That is a host only IDNA could judge, link text that could
/// reach the renderer's nesting limit (emphasis depth is not ported), or link
/// targets whose scans would pass a linear work budget (escaped brackets the
/// main scan still reaches can make them overlap).
pub(super) fn inline_unreached(text: &str) -> Option<Vec<(usize, usize)>> {
    let bytes = text.as_bytes();
    let mut runs = Runs::new(text);
    let mut out = Vec::new();
    // Each open bracket, with how many nesting units (emphasis delimiters,
    // links, autolinks, bare URLs) came before it; a link's depth is at most
    // one more than the units inside it.
    let mut brackets: Vec<usize> = Vec::new();
    let mut units = 0_usize;
    let mut inactive_below = 0_usize;
    let mut no_url_before = 0_usize;
    let budget = 2 * bytes.len() + 4_096;
    let mut steps = 0_usize;
    let mut pos = 0;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                if text[pos + 1..].chars().next().is_some_and(is_escapable) {
                    out.push((pos, pos + 2));
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            b'`' => {
                let mut end = pos;
                while end < bytes.len() && bytes[end] == b'`' {
                    end += 1;
                }
                let len = end - pos;
                if let Some(closer) = runs.closer(end, len) {
                    out.push((pos, closer + len));
                    pos = closer + len;
                } else {
                    pos = end;
                }
            }
            b'*' | b'_' | b'~' => {
                // Every delimiter can add a level (a run of 32 `*` nests 16
                // strong spans), so each counts.
                let ch = bytes[pos];
                while pos < bytes.len() && bytes[pos] == ch {
                    pos += 1;
                    units += 1;
                }
            }
            b'!' if bytes.get(pos + 1) == Some(&b'[') => {
                brackets.push(units);
                pos += 2;
            }
            b'[' => {
                brackets.push(units);
                pos += 1;
            }
            b']' => {
                // The top opener may form a link unless a link above
                // deactivated it (the renderer's `inactiveBelow`).
                let target = (brackets.len() > inactive_below)
                    .then(|| link_target(text, pos + 1, &mut steps))
                    .flatten();
                if steps > budget {
                    return None;
                }
                if let Some((end, safe)) = target {
                    out.push((pos + 1, end));
                    let opened_at = brackets.pop().unwrap_or(units);
                    // Each nesting level needs a unit, so fewer than
                    // `MAX_INLINE_DEPTH` units keep the link within the limit.
                    if units - opened_at >= MAX_INLINE_DEPTH {
                        return None;
                    }
                    // A link deactivates the brackets below it (no links in links).
                    match safe {
                        None => return None,
                        Some(true) => {
                            inactive_below = brackets.len();
                            units += 1;
                        }
                        Some(false) => inactive_below = inactive_below.min(brackets.len()),
                    }
                    pos = end;
                } else {
                    if brackets.pop().is_some() {
                        inactive_below = inactive_below.min(brackets.len());
                    }
                    pos += 1;
                }
            }
            b'<' => {
                if let Some(len) = autolink_len(text, pos) {
                    out.push((pos, pos + len));
                    units += 1;
                    pos += len;
                } else {
                    pos += 1;
                }
            }
            b'h' | b'H' => match bare_url(text, pos, no_url_before) {
                BareUrl::Url(end) => {
                    out.push((pos, end));
                    units += 1;
                    pos = end;
                }
                BareUrl::NotFrom(run) => {
                    no_url_before = run;
                    pos += 1;
                }
                BareUrl::Unsure => return None,
                BareUrl::None => pos += 1,
            },
            _ => pos += text[pos..].chars().next().map_or(1, char::len_utf8),
        }
    }
    Some(out)
}

/// The renderer's `linkTarget`: `(dest "title")` at `start` (just after
/// `]`), as its end and whether its destination is a safe link target
/// (`None`: only IDNA could tell). `steps` counts the bytes it scans.
fn link_target(text: &str, start: usize, steps: &mut usize) -> Option<(usize, Option<bool>)> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'(') {
        return None;
    }
    let skip_space = |mut k: usize, steps: &mut usize| {
        while matches!(bytes.get(k), Some(b' ' | b'\t' | b'\n')) {
            k += 1;
            *steps += 1;
        }
        k
    };
    let mut k = skip_space(start + 1, steps);
    let href;
    if bytes.get(k) == Some(&b'<') {
        let from = k + 1;
        k = from;
        while k < bytes.len() && !matches!(bytes[k], b'>' | b'<' | b'\n' | b'[' | b']') {
            k += 1;
            *steps += 1;
        }
        if bytes.get(k) != Some(&b'>') {
            return None;
        }
        // The renderer keeps an angle-bracket destination as written.
        href = text[from..k].to_owned();
        k += 1;
    } else {
        let from = k;
        let mut parens = 0_u32;
        while k < bytes.len() {
            *steps += 1;
            let ch = text[k..].chars().next()?;
            if ch == '[' || ch == ']' || is_js_space(ch) || u32::from(ch) < 32 {
                break;
            }
            if ch == '\\' && text[k + 1..].chars().next().is_some_and(is_escapable) {
                k += 2;
                continue;
            }
            if ch == '(' {
                parens += 1;
                if parens > 32 {
                    return None;
                }
            } else if ch == ')' {
                if parens == 0 {
                    break;
                }
                parens -= 1;
            }
            k += ch.len_utf8();
        }
        if parens != 0 {
            return None;
        }
        href = unescape(&text[from..k]);
    }
    let before_title = k;
    k = skip_space(k, steps);
    if let Some(&quote) = bytes.get(k)
        && k > before_title
        && matches!(quote, b'"' | b'\'' | b'(')
    {
        let closer = if quote == b'(' { b')' } else { quote };
        k += 1;
        while k < bytes.len() && bytes[k] != closer {
            *steps += 1;
            if matches!(bytes[k], b'[' | b']') {
                return None;
            }
            if bytes[k] == b'\\' {
                k += 1;
            }
            k += 1;
        }
        if bytes.get(k) != Some(&closer) {
            return None;
        }
        k = skip_space(k + 1, steps);
    }
    if bytes.get(k) != Some(&b')') {
        return None;
    }
    Some((k + 1, is_safe_href(&href)))
}

/// A destination with its backslash escapes removed (`\X` for ASCII punctuation).
fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next) = chars.peek()
            && is_escapable(next)
        {
            out.push(next);
            chars.next();
        } else {
            out.push(ch);
        }
    }
    out
}

/// The length of an `<…>` autolink (`AUTOLINK`) or email autolink (`EMAIL`) at `pos`.
fn autolink_len(text: &str, pos: usize) -> Option<usize> {
    let rest = &text.as_bytes()[pos..];
    if rest.first() != Some(&b'<') {
        return None;
    }
    // `<scheme:…>`: a letter, then 1–31 of [A-Za-z0-9+.-], `:`, no `<`, `>`,
    // control or space, then `>`.
    if rest.get(1).is_some_and(u8::is_ascii_alphabetic) {
        let scheme = rest[2..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
            .count();
        if (1..=31).contains(&scheme) && rest.get(2 + scheme) == Some(&b':') {
            let body = &rest[3 + scheme..];
            let len = body
                .iter()
                .take_while(|byte| !matches!(byte, b'<' | b'>') && **byte > b' ')
                .count();
            if body.get(len) == Some(&b'>') {
                return Some(3 + scheme + len + 1);
            }
        }
    }
    email_autolink_len(rest)
}

/// `<local@label(.label)*>` as the renderer's `EMAIL` matches it.
fn email_autolink_len(rest: &[u8]) -> Option<usize> {
    let is_local =
        |byte: &u8| byte.is_ascii_alphanumeric() || b".!#$%&'*+/=?^_`{|}~-".contains(byte);
    let local = rest[1..].iter().take_while(|byte| is_local(byte)).count();
    if local == 0 || rest.get(1 + local) != Some(&b'@') {
        return None;
    }
    let mut k = 2 + local;
    loop {
        // A label: alphanumeric ends, up to 63 characters, hyphens inside.
        let label = rest[k..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'-')
            .count();
        let mut len = label.min(63);
        while len > 0 && rest[k + len - 1] == b'-' {
            len -= 1;
        }
        if len == 0 || !rest[k].is_ascii_alphanumeric() {
            return None;
        }
        k += len;
        match rest.get(k) {
            Some(b'>') => return Some(k + 1),
            Some(b'.') if rest.get(k + 1).is_some_and(u8::is_ascii_alphanumeric) => k += 1,
            _ => return None,
        }
    }
}

enum BareUrl {
    /// A bare URL ending at this offset.
    Url(usize),
    /// Not a URL; no candidate before this offset is tried again.
    NotFrom(usize),
    /// Only IDNA could tell whether it is a URL.
    Unsure,
    None,
}

/// A bare `http(s)://` URL at `pos`, as the renderer's `BARE_URL` case reads it.
fn bare_url(text: &str, pos: usize, no_url_before: usize) -> BareUrl {
    let before_ok = text[..pos]
        .chars()
        .next_back()
        .is_none_or(|ch| is_js_space(ch) || matches!(ch, '(' | '*' | '_' | '~'));
    let rest = &text[pos..];
    let scheme = ["https://", "http://"]
        .iter()
        .find(|prefix| {
            rest.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        })
        .map(|prefix| prefix.len());
    let Some(scheme) = scheme.filter(|_| pos >= no_url_before && before_ok) else {
        return BareUrl::None;
    };
    let run = pos
        + rest
            .char_indices()
            .find(|(_, ch)| is_js_space(*ch) || matches!(ch, '<' | '>' | '[' | ']'))
            .map_or(rest.len(), |(offset, _)| offset);
    let mut parens: i64 = 0;
    for byte in text[pos..run].bytes() {
        if byte == b'(' {
            parens += 1;
        } else if byte == b')' {
            parens -= 1;
        }
    }
    let mut end = run;
    while end > pos {
        let last = text.as_bytes()[end - 1];
        if matches!(
            last,
            b'.' | b',' | b':' | b';' | b'!' | b'?' | b'\'' | b'"' | b'*' | b'_' | b'~'
        ) {
            end -= 1;
        } else if last == b')' && parens < 0 {
            end -= 1;
            parens += 1;
        } else {
            break;
        }
    }
    if pos + scheme >= end {
        return BareUrl::NotFrom(run);
    }
    match is_safe_href(&text[pos..end]) {
        Some(true) => BareUrl::Url(end),
        Some(false) => BareUrl::NotFrom(run),
        None => BareUrl::Unsure,
    }
}
