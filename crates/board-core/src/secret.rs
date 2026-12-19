//! Agent tokens in caller text. No I/O.
//!
//! boardd refuses a write that would store an agent token in caller text
//! (ARCHITECTURE §9). [`holds_token`] is the matcher. The web UI has the
//! same rules, and both sides run the shared vectors in
//! `crates/board-core/tests/vectors/token-shape.json`.
//!
//! **The shape.** `bat_` and exactly 52 characters of `[a-z2-7]` (any ASCII
//! case), with no `[a-z0-9]` as written right after the 52nd character: a
//! letter or digit there that starts what a reference or an escape made (a
//! page can show that construct as written), or that starts the NFKC form of
//! a character that NFKC changes (a page can show that character as written:
//! an expansion such as a ligature, or a one-to-one compatibility form such
//! as a fullwidth letter or digit; #173 review run 4), ends the token. A
//! character that goes on a construct or a form begun inside the run does
//! not. What comes before `bat_` does not matter (a letter, a digit or a
//! word before it still matches): a decoding can put a letter or digit
//! there, and a reader still sees the token (#173 review run 2; the web keeps a left edge
//! for now). A token as `board` issues it (`bat_` and the base32 of 32
//! bytes) always has this shape. A bare `bat_`, a placeholder (`bat_xxx`,
//! `bat_<token>`), or a run of 51 or 53 characters does not match.
//!
//! **Normalization.** The text is looked at as a reader reads it:
//! 1. A reference pass decodes HTML character references once: numeric
//!    ones (`&#116;`, `&#x74;`, with or without the `;`) and every named
//!    one, with or without the `;` as HTML lists them, to its raw value (the
//!    steps below read it; some names expand to several characters). The table is generated from
//!    the WHATWG list (`scripts/gen-token-entities.py`, [`entities`]). In a
//!    deeper pass, `&amp;` before more reference text is decoded one level
//!    more (an encoded ampersand before a reference). An `&` that a reference decoded to
//!    never starts another reference.
//! 2. An escape pass decodes `%XX` escapes once: an ASCII byte, or a
//!    well-formed UTF-8 sequence. An overlong UTF-8 form of an invisible
//!    character reads as that invisible character; an overlong form of a
//!    visible character stays as written.
//!
//!    **Decodings.** A reader can decode either layer, both, or neither, so
//!    the text is read in ten decodings, each on its own: as written;
//!    escapes; references; escapes then references; references then
//!    escapes; and references, escapes, then the references that the
//!    escapes revealed. Each decoding with references
//!    comes twice, with reference passes once and deeper. Each pass sees
//!    what the passes before it decoded, and each runs once, so the work
//!    stays linear. Steps 3 to 6 and the shape (both edges) are the same in
//!    each decoding: a reference or escape that one decoding turns into a
//!    letter or digit next to a token, or that takes a letter of it, is an
//!    `&` or `%` in a decoding that keeps it as written (#173 review run 3).
//!    The first character that each construct made keeps a mark, so the
//!    right edge holds also in a decoding that decodes the construct.
//! 3. Invisible characters are left out ([`is_ignored`]), but where one was
//!    left out still ends a token (a token, U+200B, then a letter matches).
//! 4. Each other character is replaced by its NFKC form (fullwidth and
//!    mathematical letters, ligatures such as U+FB01 `fi`). The first
//!    character of the form of a character that NFKC changes keeps the same
//!    mark as a construct's (the rest of the form goes on from it). In the
//!    body, a changed character is a body character as any other.
//! 5. One line break (CR, LF or CRLF, after an optional `\`) can come
//!    between two token characters, and the next line's continuation (blanks,
//!    `>`) after it. Blanks between the `\` and the break are left out
//!    before the hard break is read, as the web's parser trims each line's
//!    end first (#173 review run 4). Two breaks (a blank line) never join
//!    two blocks. In the Markdown reading, a shown backslash right before a
//!    break is a hard break too, and a CR and an LF with only omitted
//!    characters between them are one break. As the web reads it: blanks right
//!    before a line break are left out (they hang unseen), and U+2028 and
//!    U+2029 are left out like invisible characters (any number), with a line
//!    start after each.
//! 6. The underscore can be Markdown-escaped (`bat\_`). ASCII case is folded.
//!    In the Markdown reading, an escaped character is shown as itself, so an
//!    escaped backslash before the underscore (`bat\\_`, shown as `bat\_`)
//!    reads as `bat_` too.
//!
//! **Two readings.** The plain reading is the text as above. The Markdown
//! reading also leaves out runs of inline marks (`` ` ``, `*`, `_`, `~`)
//! between two characters, as a rendered view shows them: `bat` and a mark
//! run that holds an underscore reads as `bat_`. Where a mark run was left
//! out is an edge, as where an invisible character was. A text holds a token
//! when either reading of any decoding has one.
//!
//! The work is linear in the length of the text, and a text with nothing
//! that can start a token returns at once ([`may_hold_token`]).

use std::borrow::Cow;

mod entities;

use icu_normalizer::ComposingNormalizerBorrowed;
use icu_properties::props::{DefaultIgnorableCodePoint, GeneralCategory};
use icu_properties::{
    CodePointMapData, CodePointMapDataBorrowed, CodePointSetData, CodePointSetDataBorrowed,
};

/// The number of base32 characters after `bat_` in a token.
const BODY_LEN: u8 = 52;

/// The most kept backslashes read between the prefix and the body.
const MAX_SLOT_BACKSLASHES: usize = 4;

const CATEGORY: CodePointMapDataBorrowed<'static, GeneralCategory> =
    CodePointMapData::<GeneralCategory>::new();
const DEFAULT_IGNORABLE: CodePointSetDataBorrowed<'static> =
    CodePointSetData::new::<DefaultIgnorableCodePoint>();
const NFKC: ComposingNormalizerBorrowed<'static> = ComposingNormalizerBorrowed::new_nfkc();

#[derive(Clone, Copy)]
enum TokenRule {
    Text,
    AttachmentName,
}

/// Whether `text` holds an agent token in some decoding and either reading
/// (module docs).
pub fn holds_token(text: &str) -> bool {
    matches_token(text, TokenRule::Text)
}

/// Attachment names protect the full credential regardless of the file
/// suffix, so the match needs no right boundary.
pub fn holds_attachment_token(name: &str) -> bool {
    matches_token(name, TokenRule::AttachmentName)
}

fn matches_token(text: &str, rule: TokenRule) -> bool {
    if !may_hold_token(text) {
        return false;
    }
    let source = if text.contains(DECODED_AMP) {
        Cow::Owned(text.replace(DECODED_AMP, "\u{FFFD}"))
    } else {
        Cow::Borrowed(text)
    };
    // Each decoding is read on its own text, with the same matcher: a
    // reference or escape that one decoding turns into a letter or digit is
    // an `&` or `%` in a decoding that keeps it (#173 review runs 1 to 3).
    let mut seen: Vec<Decoded<'_>> = Vec::with_capacity(DECODINGS.len());
    DECODINGS.iter().any(|passes| {
        let decoded = decode(&source, passes);
        if seen.contains(&decoded) {
            return false;
        }
        let symbols = to_symbols(&decoded);
        seen.push(decoded);
        [Reading::Plain, Reading::Markdown]
            .into_iter()
            .any(|reading| reading_holds_token(&symbols, reading, rule))
    })
}

/// The fixed text that replaces an agent token in stored text. It holds no
/// token.
pub const TOKEN_REMOVED: &str = "(agent token removed)";

/// `text` with each block (lines between blank lines) that holds an agent
/// token replaced by [`TOKEN_REMOVED`]. [`holds_token`] gives no span, and a
/// blank line never joins two blocks in it, so the other blocks stay as they
/// are. If a token still matches after that, the whole text is the marker.
/// Text with no token comes back unchanged. Deterministic: every copy of one
/// text gets the same result.
pub fn redact_tokens(text: &str) -> Cow<'_, str> {
    redact_blocks(text, |line| {
        line.chars().all(|c| is_blank(c) || is_break(c))
    })
}

/// [`redact_tokens`] with `separates` saying which lines are blank lines.
fn redact_blocks(text: &str, separates: impl Fn(&str) -> bool) -> Cow<'_, str> {
    if !holds_token(text) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut block = String::new();
    let flush = |block: &mut String, out: &mut String| {
        if holds_token(block) {
            out.push_str(TOKEN_REMOVED);
            // Keep the block's last line end, so the blank line after it stays blank.
            out.push_str(&block[block.trim_end_matches(is_break).len()..]);
        } else {
            out.push_str(block);
        }
        block.clear();
    };
    for line in lines(text) {
        if separates(line) {
            flush(&mut block, &mut out);
            out.push_str(line);
        } else {
            block.push_str(line);
        }
    }
    flush(&mut block, &mut out);
    if holds_token(&out) {
        return Cow::Borrowed(TOKEN_REMOVED);
    }
    Cow::Owned(out)
}

/// `text` cut after each line end: LF, CRLF or a bare CR, as [`is_break`]
/// reads them. Each line keeps its line end.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .find(is_break)
            .map_or(rest.len(), |at| at + line_end_len(&rest[at..]));
        let (line, tail) = rest.split_at(end);
        rest = tail;
        Some(line)
    })
}

/// The length of the line end that `from` starts with (its first character is
/// a break): CRLF is one, and so is a bare CR with only blanks before an LF, as
/// the matcher reads it (an LF joins an open CR across blanks).
fn line_end_len(from: &str) -> usize {
    if from.starts_with("\r\n") {
        return 2;
    }
    if let Some(after) = from.strip_prefix('\r') {
        let rest = after.trim_start_matches(is_blank);
        if rest.starts_with('\n') {
            return from.len() - rest.len() + 1;
        }
    }
    1
}

/// For a short field (a name, a key, a label, a subject): the whole
/// [`TOKEN_REMOVED`] marker when `text` holds an agent token, else `text`.
pub fn redact_short(text: &str) -> Cow<'_, str> {
    if holds_token(text) {
        Cow::Borrowed(TOKEN_REMOVED)
    } else {
        Cow::Borrowed(text)
    }
}

/// One decoding pass (module docs, step 1).
#[derive(Debug, Clone, Copy)]
enum Pass {
    /// HTML character references, once; `deeper`: `&amp;` before more
    /// reference text is decoded one level more.
    References { deeper: bool },
    /// `%XX` escapes, once.
    Escapes,
}

const REFERENCES: Pass = Pass::References { deeper: false };
const DEEPER: Pass = Pass::References { deeper: true };

/// The decodings (module docs): none, escapes, references, both in each
/// order, and references after the escapes again; each with references
/// once and one level more after `&amp;`.
const DECODINGS: [&[Pass]; 10] = [
    &[],
    &[Pass::Escapes],
    &[REFERENCES],
    &[DEEPER],
    &[Pass::Escapes, REFERENCES],
    &[Pass::Escapes, DEEPER],
    &[REFERENCES, Pass::Escapes],
    &[DEEPER, Pass::Escapes],
    &[REFERENCES, Pass::Escapes, REFERENCES],
    &[DEEPER, Pass::Escapes, DEEPER],
];

/// The cheap test before the normalized view is built: ASCII text with no
/// `%` and no `&` holds a token only if it has a `b` (or `B`) and a `_`.
fn may_hold_token(text: &str) -> bool {
    let (mut letter, mut underscore) = (false, false);
    for byte in text.bytes() {
        match byte {
            b'%' | b'&' | 0x80.. => return true,
            b'b' | b'B' => letter = true,
            b'_' => underscore = true,
            _ => {}
        }
    }
    letter && underscore
}

/// One reading of the text (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// The normalized text.
    Plain,
    /// The normalized text, with inline Markdown marks left out.
    Markdown,
}

/// One position of the normalized text: a character, or where one or more
/// invisible characters were left out. A character's flag says that it is
/// the first character that a construct (a reference or an escape) made, or
/// that NFKC made from a character it changes: a page can show something
/// other than a plain letter or digit there. The other characters of the
/// same construct or form are not flagged: they go on from the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Symbol {
    Char(char, bool),
    Gap,
}

/// The characters a reader reads a token through: format characters
/// (category Cf: zero-width spaces and joiners, the soft hyphen, bidi
/// controls, tag characters, the byte order mark), default ignorables
/// (variation selectors, Hangul fillers), combining marks (Mn, Me: they show
/// as nothing or only change the look of the character before them, as
/// U+0336 strikes it through), and U+FFFC. The same set as `IGNORED` in the
/// web's `crates/board-ui/web/src/safeLinks.ts` (on main at #148), plus
/// U+FFFC. No ASCII character is one.
fn is_ignored(character: char) -> bool {
    !character.is_ascii()
        && (character == '\u{FFFC}'
            || matches!(
                CATEGORY.get(character),
                GeneralCategory::Format
                    | GeneralCategory::NonspacingMark
                    | GeneralCategory::EnclosingMark
            )
            || DEFAULT_IGNORABLE.contains(character))
}

/// A line break that can come inside a token.
const fn is_break(character: char) -> bool {
    matches!(character, '\n' | '\r')
}

/// A line or paragraph separator (U+2028, U+2029): left out like an
/// invisible character, any number of them, and a line starts after it
/// (as the web reads it since #164: Chromium draws nothing there and
/// breaks no line).
const fn is_line_separator(character: char) -> bool {
    matches!(character, '\u{2028}' | '\u{2029}')
}

/// A blank: any white space but a line break (the web's `BLANK`).
fn is_blank(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\u{B}' | '\u{C}')
        || (!character.is_ascii() && CATEGORY.get(character) == GeneralCategory::SpaceSeparator)
}

/// Continuation syntax at the start of a line: blanks and quote markers.
fn is_continuation(character: char) -> bool {
    character == '>' || is_blank(character)
}

/// An inline Markdown mark that the Markdown reading leaves out.
const fn is_mark(character: char) -> bool {
    matches!(character, '`' | '*' | '_' | '~')
}

const fn is_body(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'2'..=b'7')
}

const fn is_word(byte: u8) -> bool {
    matches!(byte, b'a'..=b'z' | b'0'..=b'9')
}

/// Stands for an `&` that a reference decoded to (`&amp;`, `&#38;`) until
/// the passes end, so a later pass never reads it as the start of another
/// reference. U+FDD0 is a noncharacter: one in the text itself reads as
/// U+FFFD.
const DECODED_AMP: char = '\u{FDD0}';

/// One decoding of the text, and for each of its bytes whether it starts
/// what a reference or an escape made.
#[derive(Debug, PartialEq, Eq)]
struct Decoded<'a> {
    text: Cow<'a, str>,
    made: Vec<bool>,
}

/// Steps 1 and 2 of the normalization for one decoding (module docs): its
/// passes in order, each linear. A pass sees what the passes before it
/// decoded, but an `&` that a reference decoded to never starts another
/// reference. `source` holds no [`DECODED_AMP`].
fn decode<'a>(source: &'a str, passes: &[Pass]) -> Decoded<'a> {
    let mut decoded = Decoded {
        text: Cow::Borrowed(source),
        made: vec![false; source.len()],
    };
    for pass in passes {
        let next = match pass {
            Pass::References { deeper } => decode_entities(&decoded, *deeper),
            Pass::Escapes => decode_percent(&decoded),
        };
        if let Some((text, made)) = next {
            decoded = Decoded {
                text: Cow::Owned(text),
                made,
            };
        }
    }
    decoded
}

/// Steps 3 and 4 of the normalization, on the decoded text.
fn to_symbols(decoded: &Decoded<'_>) -> Vec<Symbol> {
    let mut out = Vec::with_capacity(decoded.text.len());
    for (at, character) in decoded.text.char_indices() {
        push_char(
            &mut out,
            if character == DECODED_AMP {
                '&'
            } else {
                character
            },
            decoded.made[at],
        );
    }
    out
}

/// `%XX` escapes decoded once (step 2), or `None` when there is no `%`.
fn decode_percent(decoded: &Decoded<'_>) -> Option<(String, Vec<bool>)> {
    let text = &*decoded.text;
    if !text.contains('%') {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut made = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some((character, taken)) = percent_at(bytes, at)
        {
            out.push(if character == DECODED_AMP {
                '\u{FFFD}'
            } else {
                character
            });
            made.push(true);
            made.resize(out.len(), false);
            at += taken;
            continue;
        }
        let Some(character) = text[at..].chars().next() else {
            break;
        };
        out.push(character);
        made.extend_from_slice(&decoded.made[at..at + character.len_utf8()]);
        at += character.len_utf8();
    }
    Some((out, made))
}

fn push_gap(out: &mut Vec<Symbol>) {
    if out.last() != Some(&Symbol::Gap) {
        out.push(Symbol::Gap);
    }
}

/// Pushes one decoded character (`made`: it starts what a construct made):
/// left out when invisible, else its NFKC form (each character on its own,
/// as the web maps it). The first character of the form of a character that
/// NFKC changes is flagged too: a page can show the character as written.
fn push_char(out: &mut Vec<Symbol>, character: char, made: bool) {
    if character.is_ascii() {
        out.push(Symbol::Char(character, made));
    } else if is_ignored(character) {
        push_gap(out);
    } else {
        let mut made = made
            || !NFKC
                .normalize_iter(std::iter::once(character))
                .eq(std::iter::once(character));
        for mapped in NFKC.normalize_iter(std::iter::once(character)) {
            if is_ignored(mapped) {
                push_gap(out);
            } else {
                out.push(Symbol::Char(mapped, made));
                made = false;
            }
        }
    }
}

/// The `%XX` escape (or UTF-8 sequence of escapes) at `at` in `bytes`: the
/// decoded character and the escapes' length, or `None` when the `%` stays
/// as written.
fn percent_at(bytes: &[u8], at: usize) -> Option<(char, usize)> {
    let byte = |k: usize| -> Option<u8> {
        let start = at + 3 * k;
        if bytes.get(start) != Some(&b'%') {
            return None;
        }
        let high = char::from(*bytes.get(start + 1)?).to_digit(16)?;
        let low = char::from(*bytes.get(start + 2)?).to_digit(16)?;
        u8::try_from(high * 16 + low).ok()
    };
    let lead = byte(0)?;
    if lead.is_ascii() {
        return Some((char::from(lead), 3));
    }
    let count = match lead {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => return None,
    };
    let mut raw = [lead, 0, 0, 0];
    let mut point = u32::from(lead & (0xFF >> (count + 1)));
    for (k, slot) in raw.iter_mut().enumerate().take(count).skip(1) {
        match byte(k) {
            Some(next @ 0x80..=0xBF) => {
                *slot = next;
                point = (point << 6) | u32::from(next & 0x3F);
            }
            _ => return None,
        }
    }
    if let Some(character) = std::str::from_utf8(&raw[..count])
        .ok()
        .and_then(|decoded| decoded.chars().next())
    {
        return Some((character, 3 * count));
    }
    // Overlong (or otherwise lax) UTF-8: only an invisible character counts
    // (it is left out later, as one written as itself).
    char::from_u32(point)
        .filter(|character| is_ignored(*character))
        .map(|character| (character, 3 * count))
}

/// The value of a character reference.
#[derive(Clone, Copy)]
enum Entity {
    Text(&'static str),
    Char(char),
}

/// Step 1 of the normalization: HTML character references decoded once
/// (`deeper`: one level more after `&amp;`), or `None` when there is no `&`.
fn decode_entities(decoded: &Decoded<'_>, deeper: bool) -> Option<(String, Vec<bool>)> {
    let text = &*decoded.text;
    if !text.contains('&') {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut made = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(found) = rest.find('&') {
        let start = text.len() - rest.len();
        out.push_str(&rest[..found]);
        made.extend_from_slice(&decoded.made[start..start + found]);
        let after = &rest[found + 1..];
        let taken = if let Some((value, taken, is_amp)) = entity_at(after) {
            // `&amp;` before more reference text: one level more
            // (`&amp;lowbar;` reads as `_`, `&amp;amp;lowbar;` as `&lowbar;`).
            if let Some((inner, inner_taken, _)) = (deeper && is_amp)
                .then(|| entity_at(&after[taken..]))
                .flatten()
            {
                push_entity(&mut out, inner);
                taken + inner_taken
            } else {
                push_entity(&mut out, value);
                taken
            }
        } else {
            out.push('&');
            made.push(decoded.made[start + found]);
            0
        };
        // The value of a reference: its first byte starts what it made.
        if made.len() < out.len() {
            made.push(true);
            made.resize(out.len(), false);
        }
        rest = &after[taken..];
    }
    out.push_str(rest);
    made.extend_from_slice(&decoded.made[text.len() - rest.len()..]);
    Some((out, made))
}

/// Pushes a reference's value; a decoded `&` as [`DECODED_AMP`].
fn push_entity(out: &mut String, value: Entity) {
    let held = |character: char| {
        if character == '&' {
            DECODED_AMP
        } else {
            character
        }
    };
    match value {
        Entity::Text(text) => out.extend(text.chars().map(held)),
        Entity::Char(character) => out.push(held(character)),
    }
}

/// The reference whose `&` comes right before `after`: its value, the
/// length it takes in `after`, and whether it is `&amp;`.
fn entity_at(after: &str) -> Option<(Entity, usize, bool)> {
    let bytes = after.as_bytes();
    if bytes.first() == Some(&b'#') {
        let (radix, start) = match bytes.get(1) {
            Some(b'x' | b'X') => (16, 2),
            _ => (10, 1),
        };
        let digits = bytes
            .get(start..)?
            .iter()
            .take_while(|byte| char::from(**byte).is_digit(radix))
            .count();
        if digits == 0 {
            return None;
        }
        let value = bytes[start..start + digits]
            .iter()
            .fold(0_u32, |value, byte| {
                value
                    .saturating_mul(radix)
                    .saturating_add(char::from(*byte).to_digit(radix).unwrap_or(0))
            });
        let mut taken = start + digits;
        if bytes.get(taken) == Some(&b';') {
            taken += 1;
        }
        return Some((Entity::Char(numeric_reference(value)), taken, false));
    }
    let name_len = bytes
        .iter()
        .take(entities::MAX_NAME + 1)
        .take_while(|byte| byte.is_ascii_alphanumeric())
        .count();
    let name = &after[..name_len];
    if bytes.get(name_len) == Some(&b';')
        && let Ok(found) = entities::NAMED.binary_search_by(|(known, _)| (*known).cmp(name))
    {
        let (known, value) = entities::NAMED[found];
        return Some((
            Entity::Text(value),
            name_len + 1,
            matches!(known, "amp" | "AMP"),
        ));
    }
    // The references HTML also reads without a `;` (`&shy`, `&amp`): the
    // longest that starts the name.
    entities::LEGACY
        .iter()
        .find(|(legacy, _)| name.starts_with(legacy))
        .map(|&(legacy, value)| {
            (
                Entity::Text(value),
                legacy.len(),
                matches!(legacy, "amp" | "AMP"),
            )
        })
}

/// The character of a numeric reference, as HTML decodes it: no character
/// (0, a surrogate, past U+10FFFF) is U+FFFD, and 0x80–0x9F are the
/// windows-1252 characters (`&#153;` is `™`, which NFKC reads as `TM`).
fn numeric_reference(value: u32) -> char {
    const WINDOWS_1252: [u32; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013,
        0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let value = match value {
        0x80..=0x9F => usize::try_from(value - 0x80)
            .ok()
            .and_then(|index| WINDOWS_1252.get(index))
            .copied()
            .unwrap_or(value),
        _ => value,
    };
    match char::from_u32(value) {
        Some('\0') | None => '\u{FFFD}',
        Some(character) => character,
    }
}

/// What lies between two kept characters of a reading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Separator {
    /// Line breaks (saturating).
    breaks: u8,
    /// Whether an invisible character was left out.
    gap: bool,
    /// Whether the Markdown reading left out a mark other than `_`.
    marks: bool,
    /// Underscores the Markdown reading left out (saturating).
    underscores: u8,
    /// Whether two line breaks have nothing between them but blanks and
    /// invisible characters: a blank line.
    blank: bool,
}

impl Separator {
    /// Whether a token can go on across it: at most one line break.
    const fn joins(self) -> bool {
        self.breaks <= 1
    }

    /// Whether the characters on its two sides are next to each other, so a
    /// letter or digit right after a run of 52 makes it no token. Anything
    /// left out between them is an edge: an invisible character, a line
    /// break, and (in the Markdown reading) a mark run, where a rendered
    /// piece such as a code span starts or ends (#173 review run 1, R1-D01;
    /// the web keeps such an edge too).
    fn adjacent(self) -> bool {
        self == Self::default()
    }
}

/// The kept characters of a reading (ASCII folded to lowercase, any other
/// character as 0xFF), the separator before each of them, and whether each
/// starts what a construct made or the form of a character that NFKC changes.
fn kept(symbols: &[Symbol], reading: Reading) -> (Vec<u8>, Vec<Separator>, Vec<bool>) {
    let markdown = reading == Reading::Markdown;
    let mut chars = Vec::with_capacity(symbols.len());
    let mut separators = Vec::with_capacity(symbols.len());
    let mut made = Vec::with_capacity(symbols.len());
    let mut separator = Separator::default();
    let mut line_start = false;
    // Whether an unmatched CR is open before the next kept character: omitted
    // classes keep it open so a following LF joins it as one break.
    let mut cr_open = false;
    // Whether the last thing read was a line break (blanks and invisible
    // characters do not change that).
    let mut after_break = false;
    // Blanks held back, each with the separator before it: left out before a
    // line break or a line separator (they hang unseen at a line's end, the
    // web's rule since #164), else kept as characters. Each blank is held
    // once, so the work stays linear.
    let mut held: Vec<Separator> = Vec::new();
    // The next character after `from`, past at most one gap (gaps are
    // collapsed), with its index.
    let next_char = |from: usize| -> Option<(usize, char, bool)> {
        symbols[from..]
            .iter()
            .take(2)
            .enumerate()
            .find_map(|(offset, symbol)| match symbol {
                Symbol::Char(character, made) => Some((from + offset, *character, *made)),
                Symbol::Gap => None,
            })
    };
    let mut at = 0;
    while at < symbols.len() {
        let Symbol::Char(mut character, mut character_made) = symbols[at] else {
            separator.gap = true;
            at += 1;
            continue;
        };
        at += 1;
        let next = next_char(at);
        // A Markdown escape: the escaped character is shown as text.
        let mut literal = false;
        if character == '\\' {
            // A hard break: the break is read next. Blanks between the `\`
            // and the break hang at the line's end and are left out first, as
            // the web's parser trims each line's end before it reads a hard
            // break. Blanks held before the `\` hang at
            // the line's end too, so they are left out. Applies only with no
            // prior break in `separator`; after a break, the `\` stays kept so
            // a prefix slot can match it.
            if separator.breaks == 0
                && let Some(index) = break_after_blanks(symbols, at)
            {
                drop_held(&mut held, &mut separator);
                separator.gap |= index > at;
                at = index;
                continue;
            }
            // An escaped underscore is an underscore mark.
            if markdown && let Some((index, '_', _)) = next {
                separator.gap |= index > at;
                separator.underscores = separator.underscores.saturating_add(1);
                line_start = false;
                after_break = false;
                at = index + 1;
                continue;
            }
            // Any other escaped ASCII punctuation is shown as itself: `\\`
            // is one backslash (`bat\\_` reads as `bat\_`, which the web
            // redacts since #110), and `\*` is a visible star, no mark.
            if markdown
                && let Some((index, escaped, escaped_made)) = next
                && escaped.is_ascii_punctuation()
            {
                separator.gap |= index > at;
                at = index + 1;
                character = escaped;
                character_made = escaped_made;
                literal = true;
            }
        }
        if is_break(character) {
            drop_held(&mut held, &mut separator);
            // An LF joins an open CR separated only by omitted characters.
            if character == '\n' && cr_open {
                cr_open = false;
                after_break = true;
                line_start = true;
                continue;
            }
            if character == '\r'
                && let Some((index, '\n', _)) = next
            {
                separator.gap |= index > at;
                at = index + 1;
                cr_open = false;
            } else {
                cr_open = character == '\r';
            }
            separator.blank |= after_break;
            after_break = true;
            separator.breaks = separator.breaks.saturating_add(1);
            line_start = true;
            continue;
        }
        if is_line_separator(character) {
            drop_held(&mut held, &mut separator);
            separator.gap = true;
            line_start = true;
            continue;
        }
        if !literal && line_start && is_continuation(character) {
            continue;
        }
        if is_blank(character) {
            held.push(separator);
            separator = Separator::default();
            continue;
        }
        if !literal && markdown && is_mark(character) {
            if character == '_' {
                separator.underscores = separator.underscores.saturating_add(1);
            } else {
                separator.marks = true;
            }
            line_start = false;
            after_break = false;
            continue;
        }
        keep_held(&mut held, &mut chars, &mut separators, &mut made);
        made.push(character_made);
        chars.push(
            u8::try_from(character)
                .ok()
                .filter(u8::is_ascii)
                .map_or(0xFF, |byte| byte.to_ascii_lowercase()),
        );
        separators.push(separator);
        separator = Separator::default();
        line_start = false;
        cr_open = false;
        after_break = false;
    }
    keep_held(&mut held, &mut chars, &mut separators, &mut made);
    (chars, separators, made)
}

/// The index of the line break that comes next from `from`, past blanks and
/// gaps only, or `None`. Linear: the blanks after a `\` are read once here.
fn break_after_blanks(symbols: &[Symbol], from: usize) -> Option<usize> {
    let offset = symbols[from..].iter().position(|symbol| match symbol {
        Symbol::Gap => false,
        Symbol::Char(character, _) => !is_blank(*character),
    })?;
    matches!(symbols[from + offset], Symbol::Char(character, _) if is_break(character))
        .then_some(from + offset)
}

/// Held blanks that a shown character follows: kept, as spaces.
fn keep_held(
    held: &mut Vec<Separator>,
    chars: &mut Vec<u8>,
    separators: &mut Vec<Separator>,
    made: &mut Vec<bool>,
) {
    for before in held.drain(..) {
        chars.push(b' ');
        separators.push(before);
        made.push(false);
    }
}

/// Held blanks before a line break: left out, what lay around them joining
/// the separator.
fn drop_held(held: &mut Vec<Separator>, separator: &mut Separator) {
    for before in held.drain(..) {
        separator.breaks = separator.breaks.saturating_add(before.breaks);
        separator.gap |= before.gap;
        separator.marks |= before.marks;
        separator.underscores = separator.underscores.saturating_add(before.underscores);
        separator.blank |= before.blank;
    }
}

/// Whether one reading of the normalized text holds a token.
fn reading_holds_token(symbols: &[Symbol], reading: Reading, rule: TokenRule) -> bool {
    let (chars, separators, made) = kept(symbols, reading);
    let len = chars.len();
    let markdown = reading == Reading::Markdown;
    // One optional break after `pos`: at most one break in `separators[pos + 1]`.
    let plain_join = |pos: usize| -> Option<usize> {
        (pos + 1 < len && separators[pos + 1].joins()).then_some(pos + 1)
    };
    // In the Markdown reading, a kept `\` with no break before it and one break
    // after it is a hard break that joins `pos` to `pos + 2`.
    let hard_break = |pos: usize| -> Option<usize> {
        (markdown
            && pos + 2 < len
            && chars[pos + 1] == b'\\'
            && separators[pos + 1].breaks == 0
            && separators[pos + 2].breaks == 1)
            .then_some(pos + 2)
    };
    // The kept indices one optional break (plain or Markdown hard break) can
    // reach after `pos`.
    let step_break = |pos: usize| [plain_join(pos), hard_break(pos)];
    // The next kept `byte` after `pos` across one optional break.
    let step_char = |pos: usize, byte: u8| -> Option<usize> {
        plain_join(pos)
            .filter(|&next| chars[next] == byte)
            .or_else(|| hard_break(pos).filter(|&next| chars[next] == byte))
    };
    // The next kept body character after `pos` across one optional break.
    let next_body = |pos: usize| -> Option<usize> {
        plain_join(pos)
            .filter(|&next| is_body(chars[next]))
            .or_else(|| hard_break(pos).filter(|&next| is_body(chars[next])))
    };
    // `run[j]`: how many body characters go on from `j` (at most 53).
    let mut run = vec![0_u8; len];
    for j in (0..len).rev() {
        if is_body(chars[j]) {
            let next = next_body(j).map_or(0, |k| run[k]);
            run[j] = next.saturating_add(1).min(BODY_LEN + 1);
        }
    }
    let joined = |at: usize, byte: u8| chars.get(at) == Some(&byte) && separators[at].joins();
    (0..len).any(|start| {
        if chars[start] != b'b' {
            return false;
        }
        let Some(a_idx) = step_char(start, b'a') else {
            return false;
        };
        let Some(t_idx) = step_char(a_idx, b't') else {
            return false;
        };
        let body = match reading {
            Reading::Plain => {
                let mut at = t_idx + 1;
                if joined(at, b'\\') {
                    at += 1;
                }
                if !joined(at, b'_') {
                    return false;
                }
                if at + 1 >= len || !separators[at + 1].joins() {
                    return false;
                }
                at + 1
            }
            Reading::Markdown => {
                // After `t`, match an optional `(break, kept backslash)` slot
                // and a break before the first body character. Kept characters
                // between `t_idx` and `body` are backslashes, so `body` is unique.
                // The page also reads a break on each side of the underscore, so
                // a run of kept backslashes with at most two breaks in all is read
                // too (more than the web reads, never less).
                let exact = next_body(t_idx).or_else(|| {
                    step_break(t_idx)
                        .into_iter()
                        .flatten()
                        .filter(|&slot| chars[slot] == b'\\')
                        .find_map(next_body)
                });
                let body = if let Some(body) = exact {
                    body
                } else {
                    let run = chars[t_idx + 1..]
                        .iter()
                        .take(MAX_SLOT_BACKSLASHES)
                        .take_while(|&&byte| byte == b'\\')
                        .count();
                    let body = t_idx + 1 + run;
                    let gaps = &separators[t_idx + 1..=body.min(len - 1)];
                    let breaks: usize = gaps
                        .iter()
                        .map(|separator| usize::from(separator.breaks))
                        .sum();
                    // A blank line never joins: no two breaks side by side.
                    if run == 0
                        || body >= len
                        || !is_body(chars[body])
                        || breaks > 2
                        || gaps.iter().any(|separator| separator.blank)
                    {
                        return false;
                    }
                    body
                };
                // At least one omitted underscore must sit between `t` and `body`.
                if !separators[t_idx + 1..=body]
                    .iter()
                    .any(|separator| separator.underscores > 0)
                {
                    return false;
                }
                body
            }
        };
        if run[body] < BODY_LEN {
            return false;
        }
        if matches!(rule, TokenRule::AttachmentName) {
            return true;
        }
        // Walk 51 body steps to find the 52nd body character; kept hard-break
        // backslashes shift its index past `body + 51`.
        let mut last = body;
        for _ in 1..BODY_LEN {
            let Some(next) = next_body(last) else {
                return false;
            };
            last = next;
        }
        let end = last + 1;
        // The shape's edges, the same in each decoding: none at the start
        // (what comes before `bat_` does not matter, #173 review run 2), and
        // no letter or digit as written right after the 52nd character. One
        // that starts what a construct made, or the form of a character that
        // NFKC changes, ends the token: a page can show the construct or the
        // character as written there (the spec's right edge).
        end >= len || !separators[end].adjacent() || !is_word(chars[end]) || made[end]
    })
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use serde::Deserialize;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::*;

    #[derive(Deserialize)]
    struct Vectors {
        comment: String,
        builder: String,
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Case {
        name: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        steps: Option<Vec<Value>>,
        #[serde(default)]
        sha256: Option<String>,
        expect: bool,
        kind: String,
        #[serde(default)]
        reading: Option<String>,
        #[serde(default)]
        applies: Option<Vec<String>>,
        #[serde(default)]
        note: Option<String>,
    }

    impl Case {
        /// The case's text: as written, or built from its steps and checked
        /// against its `sha256` first.
        fn text(&self) -> Cow<'_, str> {
            match (&self.text, &self.steps, &self.sha256) {
                (Some(text), None, None) => Cow::Borrowed(text),
                (None, Some(steps), Some(sha256)) => {
                    let built = build(steps).unwrap_or_else(|why| panic!("{}: {why}", self.name));
                    let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(built.as_bytes()));
                    assert_eq!(&digest, sha256, "{}: the built text's sha256", self.name);
                    Cow::Owned(built)
                }
                _ => panic!("{}: either text, or steps and sha256", self.name),
            }
        }

        /// Whether the daemon runs the case (`applies` absent: both sides).
        fn applies_to_daemon(&self) -> bool {
            self.applies.as_ref().is_none_or(|sides| {
                for side in sides {
                    assert!(
                        matches!(side.as_str(), "daemon" | "web"),
                        "{}: applies {side}",
                        self.name
                    );
                }
                sides.iter().any(|side| side == "daemon")
            })
        }
    }

    const KINDS: [&str; 17] = [
        "plain",
        "case",
        "break",
        "invisible",
        "percent",
        "markdown_escape",
        "entity",
        "boundary",
        "continuation",
        "blank",
        "separator",
        "object",
        "overlong",
        "edge",
        "markup",
        "nfkc",
        "false_positive",
    ];

    const RAW: &str = include_str!("../tests/vectors/token-shape.json");

    /// The shared vectors: every case builds to
    /// its `sha256`, and the daemon refuses exactly the cases that apply to
    /// it and expect a token, in every reading, and no false positive.
    #[test]
    fn shared_vectors() {
        let vectors: Vectors = serde_json::from_str(RAW).unwrap();
        assert_ne!(vectors.comment, "");
        assert_ne!(vectors.builder, "");
        assert!(vectors.cases.len() >= 40, "at least 40 cases");
        let mut failures = Vec::new();
        for case in &vectors.cases {
            assert!(
                KINDS.contains(&case.kind.as_str()),
                "{}: kind {}",
                case.name,
                case.kind
            );
            let reading = case.reading.as_deref().unwrap_or("both");
            assert!(
                matches!(reading, "plain" | "markdown" | "both"),
                "{}: reading {reading}",
                case.name
            );
            assert!(
                case.applies.is_none() || case.note.is_some(),
                "{}: a case for one side needs a note",
                case.name
            );
            // Every case builds, also one the daemon does not run.
            let text = case.text();
            if case.applies_to_daemon() && holds_token(&text) != case.expect {
                failures.push(case.name.as_str());
            }
        }
        assert_eq!(failures, Vec::<&str>::new(), "cases that disagree");
        // Every required false positive is there (plan §3.4).
        for kind in [
            "false_positive",
            "boundary",
            "blank",
            "separator",
            "overlong",
        ] {
            assert!(
                vectors
                    .cases
                    .iter()
                    .any(|case| case.kind == kind && !case.expect),
                "a {kind} case that expects no token"
            );
        }
    }

    #[test]
    fn attachment_matcher_covers_shared_text_matches() {
        let vectors: Vectors = serde_json::from_str(RAW).unwrap();
        let missed: Vec<_> = vectors
            .cases
            .iter()
            .filter(|case| {
                let text = case.text();
                holds_token(&text) && !holds_attachment_token(&text)
            })
            .map(|case| case.name.as_str())
            .collect();
        assert_eq!(
            missed,
            Vec::<&str>::new(),
            "shared text matches missed in attachment names"
        );
    }

    /// Whether `text` holds `bat_` and 52 base32 characters (any ASCII
    /// case) with no letter or digit right after: what a reader would show.
    fn shows_token(text: &str) -> bool {
        let bytes = text.as_bytes();
        (0..bytes.len()).any(|at| {
            let body = at + 4;
            let end = body + usize::from(BODY_LEN);
            bytes
                .get(at..body)
                .is_some_and(|start| start.eq_ignore_ascii_case(b"bat_"))
                && bytes
                    .get(body..end)
                    .is_some_and(|run| run.iter().all(|byte| is_body(byte.to_ascii_lowercase())))
                && !bytes.get(end).is_some_and(u8::is_ascii_alphanumeric)
        })
    }

    /// A limit named in ARCHITECTURE §9: an escape fragment that takes the
    /// token's first letter when decoded, with an escaped underscore, is not
    /// refused, because no reader then shows a working token. This row fails
    /// if a later change makes any decoding, or the raw text, show one.
    #[test]
    fn split_escape_with_escaped_underscore_shows_no_token() {
        let escape = |byte: u8| format!("%{byte:02X}");
        let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
        let body: String = (0..usize::from(BODY_LEN))
            .map(|k| char::from(alphabet[(k * 7) % alphabet.len()]))
            .collect();
        // Half an escape that takes the token's first letter when decoded.
        let fragment = format!("{}%2", escape(b'&'));
        let text = format!("{fragment}bat{}{body}", escape(b'_'));
        assert!(
            !shows_token(&format!("bat_{body}x")),
            "the checker matches a longer run"
        );
        assert!(
            shows_token(&format!("bat_{body}")),
            "the checker misses the shape"
        );
        assert!(!shows_token(&text), "the raw text shows a token");
        for passes in DECODINGS {
            let decoded = decode(&text, passes);
            assert!(
                !shows_token(&decoded.text),
                "decoding {passes:?} shows a token"
            );
        }
        assert!(!holds_token(&text), "refused, but no reader shows a token");
        // The right edge acts only where a decoding holds the whole token, so
        // a construct or a plain letter after the body changes nothing here.
        for after in edge_suffixes() {
            assert!(!holds_token(&format!("{text}{after}")), "suffix {after:?}");
        }
    }

    /// The text that `steps` build, as the vector file's `builder` says: each
    /// step appends a piece or rewrites the last one. An unknown step, kind
    /// or option is an error, never skipped.
    fn build(steps: &[Value]) -> Result<String, String> {
        const BASE32: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
        let mut pieces: Vec<String> = Vec::new();
        for step in steps {
            let parts = step.as_array().ok_or_else(|| format!("step {step}"))?;
            let word = |at: usize| {
                parts
                    .get(at)
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("step {step}"))
            };
            let number = |at: usize| {
                parts
                    .get(at)
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or_else(|| format!("step {step}"))
            };
            let arity = |len: usize| {
                if parts.len() == len {
                    Ok(())
                } else {
                    Err(format!("step {step}"))
                }
            };
            let piece = match word(0)? {
                "text" => {
                    arity(2)?;
                    word(1)?.to_owned()
                }
                "prefix" => {
                    arity(1)?;
                    ["bat", "_"].concat()
                }
                "gap" => {
                    arity(2)?;
                    match word(1)? {
                        "zwsp" => "\u{200B}",
                        "zwj" => "\u{200D}",
                        "soft-hyphen" => "\u{AD}",
                        "word-joiner" => "\u{2060}",
                        "bom" => "\u{FEFF}",
                        "object" => "\u{FFFC}",
                        "line-separator" => "\u{2028}",
                        "paragraph-separator" => "\u{2029}",
                        other => return Err(format!("gap kind {other}")),
                    }
                    .to_owned()
                }
                "mark" => {
                    arity(2)?;
                    match word(1)? {
                        "star" => "*",
                        "underscore" => "_",
                        "backtick" => "`",
                        "tilde" => "~",
                        "backslash" => "\\",
                        other => return Err(format!("mark kind {other}")),
                    }
                    .to_owned()
                }
                "linebreak" => {
                    arity(2)?;
                    match word(1)? {
                        "lf" => "\n",
                        "crlf" => "\r\n",
                        "cr" => "\r",
                        "hard" => "\\\n",
                        "quote" => "\n> ",
                        "indent" => "\n   ",
                        "blank-before" => " \n",
                        other => return Err(format!("line-break kind {other}")),
                    }
                    .to_owned()
                }
                "body" => {
                    arity(3)?;
                    let seed = number(2)?;
                    (0..number(1)?)
                        .map(|i| char::from(BASE32[(i * 7 + seed) % BASE32.len()]))
                        .collect()
                }
                kind @ ("case" | "encode" | "layer" | "deeper") => {
                    let last = pieces
                        .pop()
                        .ok_or_else(|| format!("step {step} has no piece"))?;
                    match kind {
                        "case" => {
                            arity(2)?;
                            let upper_at: fn(usize) -> bool = match word(1)? {
                                "upper" => |_| true,
                                "lower" => |_| false,
                                "mixed" => |i| i % 2 == 0,
                                other => return Err(format!("case mode {other}")),
                            };
                            last.chars()
                                .enumerate()
                                .map(|(i, c)| {
                                    if upper_at(i) {
                                        c.to_ascii_uppercase()
                                    } else {
                                        c.to_ascii_lowercase()
                                    }
                                })
                                .collect()
                        }
                        "encode" => {
                            let options = match parts.len() {
                                2 => &serde_json::Map::new(),
                                3 => parts[2].as_object().ok_or_else(|| format!("step {step}"))?,
                                _ => return Err(format!("step {step}")),
                            };
                            encode(&last, word(1)?, options)?
                        }
                        "layer" => {
                            arity(2)?;
                            let none = &serde_json::Map::new();
                            let numeric = encode(&last, "numeric", none)?;
                            let percent = encode(&last, "percent", none)?;
                            match word(1)? {
                                "escapes" => percent,
                                "references" => numeric,
                                "escapes-then-references" => numeric.replace('&', "%26"),
                                "references-then-escapes" => percent.replace('%', "&#37;"),
                                "references-escapes-references" => {
                                    numeric.replace('&', "%26").replace('%', "&#37;")
                                }
                                other => return Err(format!("layer order {other}")),
                            }
                        }
                        "deeper" => {
                            arity(1)?;
                            last.replace('&', "&amp;")
                        }
                        _ => unreachable!("the outer match names each kind"),
                    }
                }
                other => return Err(format!("step kind {other}")),
            };
            pieces.push(piece);
        }
        Ok(pieces.concat())
    }

    /// Each character of `piece` in `form` (`percent`, `numeric`, `hex` or
    /// `named`), with the options that form takes.
    fn encode(
        piece: &str,
        form: &str,
        options: &serde_json::Map<String, Value>,
    ) -> Result<String, String> {
        let allowed: &[&str] = match form {
            "percent" => &["hexcase"],
            "numeric" => &["semicolon", "zeros"],
            "hex" => &["semicolon", "zeros", "hexcase"],
            "named" => &["semicolon"],
            other => return Err(format!("encode form {other}")),
        };
        let mut semicolon = ";";
        let mut zeros = String::new();
        let mut lower = false;
        for (key, value) in options {
            if !allowed.contains(&key.as_str()) {
                return Err(format!("option {key} for {form}"));
            }
            match (key.as_str(), value) {
                ("semicolon", Value::Bool(true)) => {}
                ("semicolon", Value::Bool(false)) => semicolon = "",
                ("zeros", Value::Number(n)) => {
                    let count = n
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n <= 64)
                        .ok_or_else(|| format!("option zeros: {n}"))?;
                    zeros = "0".repeat(count);
                }
                ("hexcase", Value::String(case)) if case == "lower" => lower = true,
                _ => return Err(format!("option {key}: {value}")),
            }
        }
        piece
            .chars()
            .map(|c| {
                let code = u32::from(c);
                Ok(match form {
                    "percent" => c
                        .encode_utf8(&mut [0; 4])
                        .bytes()
                        .map(|byte| {
                            if lower {
                                format!("%{byte:02x}")
                            } else {
                                format!("%{byte:02X}")
                            }
                        })
                        .collect(),
                    "numeric" => format!("&#{zeros}{code}{semicolon}"),
                    "hex" if lower => format!("&#x{zeros}{code:x}{semicolon}"),
                    "hex" => format!("&#x{zeros}{code:X}{semicolon}"),
                    // The smallest name (byte order) whose value is the character.
                    _ => {
                        let name = entities::NAMED
                            .iter()
                            .filter(|(_, value)| value.chars().eq([c]))
                            .map(|(name, _)| *name)
                            .min()
                            .ok_or_else(|| format!("no name for {c:?}"))?;
                        format!("&{name}{semicolon}")
                    }
                })
            })
            .collect()
    }

    /// The construct forms, each as the steps that write a piece in it.
    fn forms() -> [Vec<Value>; 8] {
        [
            vec![json!(["encode", "percent"])],
            vec![json!(["encode", "numeric"])],
            vec![json!(["encode", "hex"])],
            vec![json!(["encode", "named"])],
            vec![json!(["layer", "escapes-then-references"])],
            vec![json!(["layer", "references-then-escapes"])],
            vec![json!(["layer", "references-escapes-references"])],
            vec![json!(["encode", "numeric"]), json!(["deeper"])],
        ]
    }

    /// A letter for `form`: one that has a name where the form is named.
    fn letter(form: &[Value]) -> &'static str {
        if form == [json!(["encode", "named"])].as_slice() {
            "\u{1D4B6}"
        } else {
            "a"
        }
    }

    /// `bat`, the underscore in `form`, `len` body characters, then `after`
    /// in `after_form`.
    fn edge(
        form: &[Value],
        len: usize,
        seed: usize,
        after: &str,
        after_form: &[Value],
    ) -> Vec<Value> {
        let mut steps = vec![json!(["text", "bat"]), json!(["text", "_"])];
        steps.extend_from_slice(form);
        steps.push(json!(["body", len, seed]));
        steps.push(json!(["text", after]));
        steps.extend_from_slice(after_form);
        steps
    }

    /// A letter in each construct form.
    fn edge_suffixes() -> Vec<String> {
        forms()
            .iter()
            .map(|form| {
                let mut steps = vec![json!(["text", letter(form)])];
                steps.extend_from_slice(form);
                build(&steps).unwrap()
            })
            .collect()
    }

    /// The right-edge rows (label, steps, whether a token): the underscore
    /// and a letter or digit right after the 52nd character in the same
    /// form, a character that NFKC changes right after the body, the same
    /// with a plain letter or digit after the body, and 51 and 53 controls.
    fn edge_cases() -> Vec<(String, Vec<Value>, bool)> {
        let percent = [json!(["encode", "percent"])];
        let mut cases = Vec::new();
        for (k, form) in forms().iter().enumerate() {
            let seed = [101, 102, 103, 104, 106, 107, 108, 109][k];
            cases.push((
                format!("form {k}, letter in the form"),
                edge(form, 52, seed, letter(form), form),
                true,
            ));
            cases.push((
                format!("form {k}, plain letter"),
                edge(form, 52, seed, "a", &[]),
                false,
            ));
            cases.push((
                format!("form {k}, plain digit"),
                edge(form, 52, seed, "7", &[]),
                false,
            ));
        }
        cases.push((
            "form 0, digit in the form".to_owned(),
            edge(&percent, 52, 105, "7", &percent),
            true,
        ));
        for (label, seed, after) in [
            ("ligature", 110, "\u{FB01}"),
            ("care-of", 111, "\u{2105}"),
            ("care-of, shared", 41, "\u{2105}"),
        ] {
            cases.push((
                format!("{label} after the body"),
                vec![
                    json!(["prefix"]),
                    json!(["body", 52, seed]),
                    json!(["text", after]),
                ],
                true,
            ));
        }
        cases.push((
            "51, letter in the form".to_owned(),
            edge(&percent, 51, 112, "a", &percent),
            true,
        ));
        cases.push((
            "53, letter in the form".to_owned(),
            edge(&percent, 53, 113, "a", &percent),
            false,
        ));
        cases
    }

    /// The spec's right edge: a token also ends where a page can show a
    /// construct as written, and at a character that NFKC changes. A plain
    /// letter or digit after the 52nd character still
    /// blocks, and 51 or 53 characters as written do not match.
    #[test]
    fn a_construct_or_an_expansion_after_the_body_ends_a_token() {
        let failures: Vec<String> = edge_cases()
            .into_iter()
            .filter(|(_, steps, expect)| holds_token(&build(steps).unwrap()) != *expect)
            .map(|(label, ..)| label)
            .collect();
        assert!(failures.is_empty(), "rows that disagree: {failures:?}");
    }

    /// The file has only printable ASCII: invisible and non-ASCII characters
    /// are written as `\u` escapes, never as themselves.
    #[test]
    fn vectors_are_escaped() {
        let bad = RAW
            .bytes()
            .position(|byte| !(byte == b'\n' || (b' '..=b'~').contains(&byte)));
        assert_eq!(bad, None, "a raw byte that is not printable ASCII");
        assert!(!RAW.contains("\\n") && !RAW.contains("\\r") && !RAW.contains("\\t"));
    }

    /// A token as `board` issues it, built at run time (no token in the source).
    fn issued_token(seed: usize) -> String {
        let alphabet = b"abcdefghijklmnopqrstuvwxyz234567";
        let body: String = (0..usize::from(BODY_LEN))
            .map(|k| char::from(alphabet[(k * 7 + seed) % alphabet.len()]))
            .collect();
        format!("bat_{body}")
    }

    #[test]
    fn attachment_and_text_length_rules() {
        let names = [51, 52, 53].map(|len| format!("bat_{}", "a".repeat(len)));
        let text = names.each_ref().map(|name| holds_token(name));
        assert_eq!(text, [false, true, false], "text keeps its length rule");
        let changed = names
            .each_ref()
            .map(|name| crate::AttachmentName::sanitize(name).as_str() != name.as_str());
        assert_eq!(
            changed,
            [false, true, true],
            "attachment names must protect every complete pattern"
        );
    }

    #[test]
    fn redact_tokens_replaces_only_the_block_that_holds_a_token() {
        let token = issued_token(0);
        let text = format!("first part\nline two\n\nsee {token} here\nmore\n\n \nlast part");
        // Label-only asserts: a failure must not print the token fixture.
        assert!(
            redact_tokens(&text)
                == format!("first part\nline two\n\n{TOKEN_REMOVED}\n\n \nlast part"),
            "LF blocks are not replaced one by one"
        );
        let crlf = format!("keep\r\n\r\n{token}\r\n\r\nkeep");
        assert!(
            redact_tokens(&crlf) == format!("keep\r\n\r\n{TOKEN_REMOVED}\r\n\r\nkeep"),
            "CRLF blocks are not replaced one by one"
        );
        // A bare CR is a line break too, as the matcher reads it.
        let cr = format!("keep\rthis\r\rsee {token}\r\rkeep");
        assert!(
            redact_tokens(&cr) == format!("keep\rthis\r\r{TOKEN_REMOVED}\r\rkeep"),
            "a bare CR blank line does not split two blocks"
        );
        // A CR, blanks and an LF are one line end in the matcher, so they are
        // no blank line: the token's block stays whole and the others stay.
        let (head, tail) = token.split_at(20);
        for blanks in [" ", "  ", "\t"] {
            let split = format!("keep one\n\nsee {head}\r{blanks}\n{tail} here\n\nkeep two");
            assert!(
                holds_token(&split),
                "the matcher joins a CR, blanks and an LF"
            );
            assert!(
                redact_tokens(&split) == format!("keep one\n\n{TOKEN_REMOVED}\n\nkeep two"),
                "a CR, blanks and an LF split a block"
            );
        }
    }

    #[test]
    fn redact_tokens_reads_a_token_across_one_line_break_as_one_block() {
        let token = issued_token(1);
        let (head, tail) = token.split_at(20);
        let text = format!("keep\n\nbefore {head}\n{tail} after\n\nkeep too");
        assert!(holds_token(&text), "the matcher joins one line break");
        assert!(
            redact_tokens(&text) == format!("keep\n\n{TOKEN_REMOVED}\n\nkeep too"),
            "the split token's block is not replaced"
        );
    }

    #[test]
    fn redact_tokens_falls_back_to_the_whole_text_when_a_token_remains() {
        let token = issued_token(2);
        let (head, tail) = token.split_at(20);
        let text = format!("keep\n\nbefore {head}\n{tail} after");
        // No blank line joins two blocks in the matcher (the rows below), so
        // with the real split the block step leaves no token. A split rule
        // that cuts at every line break leaves the token in no block: the
        // re-check finds it and replaces the whole text.
        assert!(
            redact_blocks(&text, |_| true) == TOKEN_REMOVED,
            "the re-check does not replace the whole text"
        );
        for separator in ["\n\n", "\n \n", "\\\n\n", "\r\n\r\n", "\n\u{3000}\n"] {
            let split = format!("{head}{separator}{tail}");
            assert!(!holds_token(&split), "{separator:?} joins two blocks");
        }
    }

    #[test]
    fn the_marker_holds_no_token_and_clean_text_is_unchanged() {
        assert!(!holds_token(TOKEN_REMOVED));
        for text in [
            "",
            "no token here",
            "bat_ alone\n\n\nbat_xxx",
            "\n\n",
            "one\r \ntwo",
        ] {
            assert!(matches!(redact_tokens(text), Cow::Borrowed(same) if same == text));
            assert!(matches!(redact_short(text), Cow::Borrowed(same) if same == text));
        }
        let token = issued_token(3);
        assert!(
            redact_short(&format!("name-{token}")) == TOKEN_REMOVED,
            "a short text with a token is not replaced"
        );
        // A second run changes nothing.
        let once = redact_tokens(&format!("a\n\n{token}")).into_owned();
        assert!(matches!(redact_tokens(&once), Cow::Borrowed(_)));
    }
}
