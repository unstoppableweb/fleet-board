//! The web renderer's block structure, so the daemon finds mentions only
//! where the UI renders them as text.
//!
//! A port of `blocks` in `crates/board-ui/web/src/markdown.ts`: ATX headings,
//! thematic breaks, fenced code (three or more backticks or tildes; an unclosed fence runs to the
//! end), block quotes and lists (nested to [`MAX_BLOCK_DEPTH`]), and
//! paragraphs. There are no indented code blocks. What comes out is each
//! paragraph's and heading's inline text, line by line, with the source
//! offset each line's text maps from. Fenced code is dropped. A change to the
//! renderer's block rules changes this module in the same change.
//!
//! Offsets are UTF-8 bytes; the markers and indentation compared are ASCII,
//! so they agree with the renderer's UTF-16 indexes. Every step is linear in
//! the input, and the recursion is bounded by [`MAX_BLOCK_DEPTH`].

/// Deepest block nesting (quotes and lists); deeper markers stay text.
const MAX_BLOCK_DEPTH: usize = 8;

/// A line as the block parser sees it: leading tabs expanded to four spaces
/// each. `text[k..]` is `source[base + k..]` for every `k` past the expanded
/// tabs; blocks only ever strip prefixes, so this holds for what they keep.
#[derive(Debug, Clone)]
struct Line {
    text: String,
    base: isize,
}

/// One line of a paragraph or heading: its kept text and where it starts in
/// the source.
#[derive(Debug, Clone)]
pub(super) struct Part {
    pub(super) text: String,
    base: isize,
}

/// A paragraph's or heading's inline text: its parts joined with `\n`, as
/// the renderer's inline parser reads them.
#[derive(Debug, Default)]
pub(super) struct Run {
    pub(super) parts: Vec<Part>,
}

impl Run {
    /// The text the inline parser sees.
    pub(super) fn text(&self) -> String {
        let mut text = String::new();
        for (index, part) in self.parts.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            text.push_str(&part.text);
        }
        text
    }

    /// Where each part starts in [`Run::text`], for [`Run::source_offset`].
    pub(super) fn part_starts(&self) -> Vec<usize> {
        let mut starts = Vec::with_capacity(self.parts.len());
        let mut at = 0;
        for part in &self.parts {
            starts.push(at);
            at += part.text.len() + 1;
        }
        starts
    }

    /// The source offset of `run_text[at..at + len]`, when it lies inside one
    /// part and the source holds the same text there.
    pub(super) fn source_offset(
        &self,
        source: &str,
        starts: &[usize],
        at: usize,
        len: usize,
    ) -> Option<usize> {
        let index = starts
            .partition_point(|start| *start <= at)
            .checked_sub(1)?;
        let part = &self.parts[index];
        let within = at - starts[index];
        let piece = part.text.get(within..within + len)?;
        let start = usize::try_from(part.base + isize::try_from(within).ok()?).ok()?;
        (source.get(start..start + len)? == piece).then_some(start)
    }
}

/// The inline runs of `source`, in order.
pub(super) fn inline_runs(source: &str) -> Vec<Run> {
    let mut runs = Vec::new();
    blocks(&split_lines(source), 0, &mut runs);
    runs
}

/// Splits on `\n`, `\r\n` and `\r`, expanding leading tabs to four spaces each.
fn split_lines(source: &str) -> Vec<Line> {
    let bytes = source.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut k = 0;
    loop {
        if k < bytes.len() && bytes[k] != b'\n' && bytes[k] != b'\r' {
            k += 1;
            continue;
        }
        let raw = &source[start..k];
        let tabs = raw.bytes().take_while(|byte| *byte == b'\t').count();
        let text = if tabs == 0 {
            raw.to_owned()
        } else {
            let mut text = "    ".repeat(tabs);
            text.push_str(&raw[tabs..]);
            text
        };
        lines.push(Line {
            text,
            base: offset(start) - 3 * offset(tabs),
        });
        if k >= bytes.len() {
            break;
        }
        if bytes[k] == b'\r' && bytes.get(k + 1) == Some(&b'\n') {
            k += 1;
        }
        k += 1;
        start = k;
    }
    lines
}

/// A byte count as a signed offset (texts are far below `isize::MAX`).
fn offset(value: usize) -> isize {
    isize::try_from(value).unwrap_or(isize::MAX)
}

fn is_blank(line: &str) -> bool {
    line.bytes().all(|byte| byte == b' ' || byte == b'\t')
}

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|byte| *byte == b' ').count()
}

/// Up to three spaces of indentation, or `None` for four or more.
fn indent_of(line: &str) -> Option<usize> {
    let spaces = leading_spaces(line);
    (spaces <= 3).then_some(spaces)
}

/// JavaScript's `trim` whitespace (`WhiteSpace` and `LineTerminator`), which
/// the renderer's `trim`, `trimStart` and `trimEnd` strip. Rust's `str::trim`
/// differs: it keeps U+FEFF and strips U+0085, so it would read a line ending
/// in either differently from the renderer.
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

fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

fn js_trim_start(text: &str) -> &str {
    text.trim_start_matches(is_js_space)
}

fn js_trim_end(text: &str) -> &str {
    text.trim_end_matches(is_js_space)
}

/// Whether `text` holds U+2028 or U+2029. The renderer's `FENCE` and `LIST`
/// patterns end in `(.*)$`, and JavaScript's `.` matches neither, so a line
/// holding one is not a fence or a list item there, and must not be here.
fn has_line_separator(text: &str) -> bool {
    text.contains(['\u{2028}', '\u{2029}'])
}

/// A fence opener's indentation, marker byte and marker length.
fn fence_open(line: &str) -> Option<(usize, u8, usize)> {
    let indent = indent_of(line)?;
    let rest = &line[indent..];
    let marker = *rest.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let len = rest.bytes().take_while(|byte| *byte == marker).count();
    if len < 3 {
        return None;
    }
    if has_line_separator(&rest[len..]) || (marker == b'`' && js_trim(&rest[len..]).contains('`')) {
        return None;
    }
    Some((indent, marker, len))
}

fn is_fence_close(line: &str, marker: u8, len: usize) -> bool {
    let trimmed = js_trim(line);
    leading_spaces(line) <= 3 && trimmed.len() >= len && trimmed.bytes().all(|byte| byte == marker)
}

fn is_thematic_break(line: &str) -> bool {
    let Some(indent) = indent_of(line) else {
        return false;
    };
    let rest = &line[indent..];
    let Some(&first) = rest.as_bytes().first() else {
        return false;
    };
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    rest.bytes()
        .all(|byte| byte == first || byte == b' ' || byte == b'\t')
        && rest.bytes().filter(|byte| *byte == first).count() >= 3
}

/// A quote line's content, after `>` and one optional space.
fn quote_content(line: &str) -> Option<&str> {
    let indent = indent_of(line)?;
    let rest = line[indent..].strip_prefix('>')?;
    Some(rest.strip_prefix(' ').unwrap_or(rest))
}

/// An ATX heading's `#` count.
fn heading_level(line: &str) -> Option<usize> {
    let indent = indent_of(line)?;
    let rest = &line[indent..];
    let hashes = rest.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    matches!(rest.as_bytes().get(hashes), None | Some(b' ' | b'\t')).then_some(hashes)
}

/// A heading's text, and where it starts in `line`.
fn heading_text(line: &str, hashes: usize) -> (&str, usize) {
    let trimmed = js_trim_start(line);
    let after = &trimmed[hashes..];
    let content = js_trim_start(after);
    let start = line.len() - trimmed.len() + hashes + (after.len() - content.len());
    let mut rest = js_trim_end(content);
    // A closing run of `#`, when separated by a space, is not content.
    let end = rest.trim_end_matches('#').len();
    if end == 0 {
        rest = "";
    } else if end < rest.len() && matches!(rest.as_bytes()[end - 1], b' ' | b'\t') {
        rest = js_trim_end(&rest[..end]);
    }
    (rest, start)
}

struct ListMarker {
    /// Where the item's content starts (marker plus its spacing).
    offset: usize,
    ordered: bool,
    /// `-`, `*`, `+`, `.` or `)`: a different one starts a new list.
    delimiter: u8,
    start: u64,
    rest: String,
}

fn list_marker(line: &str) -> Option<ListMarker> {
    let indent = indent_of(line)?;
    let rest = &line[indent..];
    let bytes = rest.as_bytes();
    let first = *bytes.first()?;
    let (marker_len, ordered, delimiter, start) = if matches!(first, b'-' | b'*' | b'+') {
        (1, false, first, 1)
    } else {
        let digits = bytes
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if !(1..=9).contains(&digits) {
            return None;
        }
        let delimiter = *bytes.get(digits)?;
        if !matches!(delimiter, b'.' | b')') {
            return None;
        }
        (digits + 1, true, delimiter, rest[..digits].parse().ok()?)
    };
    let after = &rest[marker_len..];
    let spacing = after
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count();
    if (spacing == 0 && !after.is_empty()) || has_line_separator(after) {
        return None;
    }
    // Five or more spaces after the marker: content starts after one of them.
    let gap = if spacing == 0 || spacing > 4 {
        1
    } else {
        spacing
    };
    let content = if spacing > 4 {
        after[1..].to_owned()
    } else {
        after[spacing..].to_owned()
    };
    Some(ListMarker {
        offset: indent + marker_len + gap,
        ordered,
        delimiter,
        start,
        rest: content,
    })
}

/// Whether `line` starts a block that interrupts a paragraph.
fn interrupts(line: &str, depth: usize) -> bool {
    if heading_level(line).is_some() || is_thematic_break(line) || fence_open(line).is_some() {
        return true;
    }
    if depth >= MAX_BLOCK_DEPTH {
        return false;
    }
    if quote_content(line).is_some() {
        return true;
    }
    // As in CommonMark: an empty item, or an ordered list not starting at 1,
    // does not interrupt a paragraph ("2026. was a good year").
    list_marker(line).is_some_and(|marker| {
        !js_trim(&marker.rest).is_empty() && (!marker.ordered || marker.start == 1)
    })
}

fn blocks(lines: &[Line], depth: usize, out: &mut Vec<Run>) {
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i].text;
        if is_blank(line) {
            i += 1;
            continue;
        }
        if let Some((_, marker, len)) = fence_open(line) {
            i += 1;
            while i < lines.len() && !is_fence_close(&lines[i].text, marker, len) {
                i += 1;
            }
            // The closing fence, or past the end.
            i += 1;
            continue;
        }
        if let Some(level) = heading_level(line) {
            let (text, start) = heading_text(line, level);
            out.push(Run {
                parts: vec![Part {
                    text: text.to_owned(),
                    base: lines[i].base + offset(start),
                }],
            });
            i += 1;
            continue;
        }
        if is_thematic_break(line) {
            i += 1;
            continue;
        }
        if depth < MAX_BLOCK_DEPTH && quote_content(line).is_some() {
            let mut inner = Vec::new();
            let mut lazy = false;
            while i < lines.len() {
                let next = &lines[i];
                if let Some(content) = quote_content(&next.text) {
                    inner.push(Line {
                        text: content.to_owned(),
                        base: next.base + offset(next.text.len() - content.len()),
                    });
                    lazy = !is_blank(content);
                } else if lazy && !is_blank(&next.text) && !interrupts(&next.text, depth) {
                    inner.push(next.clone());
                } else {
                    break;
                }
                i += 1;
            }
            blocks(&inner, depth + 1, out);
            continue;
        }
        if let Some(first) = (depth < MAX_BLOCK_DEPTH)
            .then(|| list_marker(line))
            .flatten()
        {
            i = list(lines, i, first, depth, out);
            continue;
        }
        // A paragraph: lines up to a blank line or a block that interrupts it.
        let mut run = Run::default();
        keep(&mut run, &lines[i]);
        i += 1;
        while i < lines.len() && !is_blank(&lines[i].text) && !interrupts(&lines[i].text, depth) {
            keep(&mut run, &lines[i]);
            i += 1;
        }
        out.push(run);
    }
}

/// A list starting at `lines[i]`; returns the index after it.
fn list(
    lines: &[Line],
    mut i: usize,
    first: ListMarker,
    depth: usize,
    out: &mut Vec<Run>,
) -> usize {
    let mut current = Some(first);
    while let Some(marker) = current.take() {
        let mut item = vec![Line {
            text: marker.rest.clone(),
            base: lines[i].base + offset(marker.offset),
        }];
        let mut blank_run = false;
        let mut lazy = !js_trim(&marker.rest).is_empty();
        i += 1;
        while i < lines.len() {
            let text = &lines[i].text;
            if is_blank(text) {
                item.push(Line {
                    text: String::new(),
                    base: 0,
                });
                blank_run = true;
                lazy = false;
                i += 1;
                continue;
            }
            if leading_spaces(text) >= marker.offset {
                item.push(Line {
                    text: text[marker.offset..].to_owned(),
                    base: lines[i].base + offset(marker.offset),
                });
                blank_run = false;
                lazy = true;
                i += 1;
                continue;
            }
            if let Some(sibling) = list_marker(text)
                && sibling.ordered == marker.ordered
                && sibling.delimiter == marker.delimiter
                && !is_thematic_break(text)
            {
                current = Some(sibling);
                break;
            }
            if !blank_run && lazy && !interrupts(text, depth) {
                item.push(lines[i].clone());
                i += 1;
                continue;
            }
            break;
        }
        while item.last().is_some_and(|line| is_blank(&line.text)) {
            item.pop();
        }
        blocks(&item, depth + 1, out);
    }
    i
}

fn keep(run: &mut Run, line: &Line) {
    let start = js_trim_start(&line.text);
    run.parts.push(Part {
        text: js_trim_end(start).to_owned(),
        base: line.base + offset(line.text.len() - start.len()),
    });
}
