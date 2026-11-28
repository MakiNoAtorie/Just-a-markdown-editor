use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ropey::Rope;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub link: bool,
    pub dim: bool,
    pub heading: u8,
    /// Monospace without the code background; used by table cells.
    pub mono: bool,
    /// A table column separator, drawn as a line instead of text.
    pub border: bool,
}
#[derive(Clone, Debug)]
pub struct Span {
    pub bytes: Range<usize>,
    pub style: Style,
}

/// The map is in characters; cosmic-text hits are UTF-8 byte indices.
#[derive(Default)]
pub struct Presentation {
    pub text: String,
    pub spans: Vec<Span>,
    pub source: Vec<(usize, usize)>,
    pub tasks: Vec<(usize, usize, bool)>,
    pub rules: Vec<usize>,
    pub quote: bool,
    pub row: Option<RowKind>,
    pub start: usize,
    pub end: usize,
}
impl Presentation {
    pub fn source_at(&self, byte: usize) -> usize {
        let index = self
            .source
            .partition_point(|(b, _)| *b <= byte)
            .saturating_sub(1);
        self.source
            .get(index)
            .map_or(self.start, |(_, source)| *source)
    }
    pub fn byte_at(&self, source: usize) -> usize {
        let index = self.source.partition_point(|(_, c)| *c < source);
        self.source
            .get(index)
            .map_or(self.text.len(), |(byte, _)| *byte)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockLine {
    pub before: Option<(char, usize)>,
    pub after: Option<(char, usize)>,
    pub heading: Option<(u8, String)>,
    prefix: String,
}
#[derive(Clone, Default)]
pub struct BlockIndex {
    pub lines: im::Vector<BlockLine>,
    pub headings: im::OrdMap<usize, (u8, String)>,
    pub levels: [im::OrdMap<usize, String>; 6],
}
impl BlockIndex {
    /// Only prefixes affect fence state. A 10 MiB physical line is never flattened.
    pub fn update(&mut self, rope: &Rope, from_line: usize) {
        self.update_range(rope, from_line..from_line + 1);
    }
    pub fn update_range(&mut self, rope: &Rope, dirty: Range<usize>) {
        let count = rope.len_lines();
        let initial = self.lines.is_empty();
        let from = dirty.start.min(count.saturating_sub(1));
        let structural = count != self.lines.len();
        if structural && !initial {
            let delta = count as isize - self.lines.len() as isize;
            self.headings = self
                .headings
                .iter()
                .filter_map(|(&line, value)| {
                    if line < from {
                        Some((line, value.clone()))
                    } else if delta < 0 && line < from + (-delta as usize) + 1 {
                        None
                    } else {
                        Some(((line as isize + delta).max(0) as usize, value.clone()))
                    }
                })
                .collect();
            self.levels = std::array::from_fn(|i| {
                self.headings
                    .iter()
                    .filter(|(_, (level, _))| *level as usize == i + 1)
                    .map(|(&line, (_, name))| (line, name.clone()))
                    .collect()
            });
        }
        if self.lines.is_empty() {
            self.lines = std::iter::repeat_n(BlockLine::default(), count).collect();
        } else if structural {
            let position = (from + 1).min(self.lines.len());
            if count > self.lines.len() {
                let added = count - self.lines.len();
                for _ in 0..added {
                    self.lines.insert(position, BlockLine::default());
                }
            } else {
                let removed = self.lines.len() - count;
                for _ in 0..removed {
                    self.lines.remove(position.min(self.lines.len() - 1));
                }
            }
        }
        let mut state = if from == 0 {
            None
        } else {
            self.lines.get(from - 1).and_then(|l| l.after)
        };
        for line in from..count {
            let prefix: String = rope.line(line).chars().take(512).collect();
            // A byte order mark is not indentation.
            let body = prefix.strip_prefix('\u{FEFF}').unwrap_or(&prefix);
            let trimmed = body.trim_start_matches(' ');
            let indentation = body.len() - trimmed.len();
            let before = state;
            state = fence_after(state, body);
            let level = trimmed.chars().take_while(|c| *c == '#').count();
            // With 4 or more spaces of indentation, a "#" line is indented code.
            let heading = if before.is_none()
                && indentation <= 3
                && (1..=6).contains(&level)
                && trimmed.as_bytes().get(level) == Some(&b' ')
            {
                // Closing hashes count only after a space, so "# C#" keeps its name.
                let text = trimmed[level..].trim();
                let stripped = text.trim_end_matches('#');
                let text = if stripped.is_empty() || stripped.ends_with(' ') {
                    stripped.trim()
                } else {
                    text
                };
                Some((level as u8, text.to_owned()))
            } else {
                None
            };
            let entry = BlockLine {
                before,
                after: state,
                heading,
                prefix,
            };
            if !initial && line >= dirty.end && self.lines.get(line) == Some(&entry) {
                break;
            }
            for level in &mut self.levels {
                level.remove(&line);
            }
            if let Some(heading) = &entry.heading {
                self.headings.insert(line, heading.clone());
                self.levels[heading.0 as usize - 1].insert(line, heading.1.clone());
            } else {
                self.headings.remove(&line);
            }
            self.lines.set(line, entry);
        }
    }
    pub fn in_code(&self, line: usize) -> bool {
        self.lines.get(line).is_some_and(|l| l.before.is_some())
    }
}

/// A code fence line: at most 3 spaces, then 3 or more backticks or tildes.
/// Returns the marker character, the marker length and the text after the marker.
fn fence_marker(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let length = trimmed.chars().take_while(|c| *c == marker).count();
    // The marker is ASCII, so its length in bytes is the same as in characters.
    (length >= 3).then(|| (marker, length, &trimmed[length..]))
}
/// The fence that is open after `line`, given the fence that is open before it.
/// A fence line always changes the state; other lines keep it.
fn fence_after(open: Option<(char, usize)>, line: &str) -> Option<(char, usize)> {
    match (open, fence_marker(line)) {
        // The info string of a backtick fence can't hold a backtick: "```x```" is inline code.
        (None, Some((marker, length, info))) if marker == '~' || !info.contains('`') => {
            Some((marker, length))
        }
        // A closing fence uses the same marker, is at least as long, and has no info string.
        (Some((open, size)), Some((marker, length, rest)))
            if marker == open && length >= size && rest.trim().is_empty() =>
        {
            None
        }
        _ => open,
    }
}
/// A fence that no line can close, used when the open fence is not known.
const UNKNOWN_FENCE: (char, usize) = ('`', usize::MAX);

/// The length in bytes of a list marker ("-", "*", "+", "1.", "1)") at the start of `text`.
/// The marker must be followed by a space, a tab or the end of the line.
fn list_marker(text: &str) -> Option<usize> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).take(10).count();
    let length = match text.as_bytes().get(digits) {
        Some(b'-' | b'*' | b'+') if digits == 0 => 1,
        Some(b'.' | b')') if (1..=9).contains(&digits) => digits + 1,
        _ => return None,
    };
    matches!(text.as_bytes().get(length), None | Some(b' ' | b'\t' | b'\r' | b'\n')).then_some(length)
}

/// Parse a bounded viewport chunk. Raw source remains on the cursor's physical line.
///
/// `initial_code` tells that a code fence is open before the chunk, but not which one. The
/// first line then closes the block if it is a bare fence line. Use `present_in` when the
/// open fence is known.
pub fn present(
    source: &str,
    start: usize,
    cursor_line: Option<usize>,
    show_markers: bool,
    initial_code: bool,
) -> Presentation {
    let open = initial_code.then(|| {
        let first = source.split_inclusive('\n').next().unwrap_or("");
        let first = first.strip_prefix('\u{FEFF}').unwrap_or(first);
        match fence_marker(first) {
            Some((marker, length, rest)) if rest.trim().is_empty() => (marker, length),
            _ => UNKNOWN_FENCE,
        }
    });
    present_with(source, start, cursor_line, show_markers, open, false)
}
/// Like `present`, but with the fence that is open before the chunk (`BlockLine::before`).
/// When `initial_code` is true and `open_fence` is `None`, the code block stays open to the
/// end of the chunk; this is the case for a later chunk of a long fence line.
pub fn present_in(
    source: &str,
    start: usize,
    cursor_line: Option<usize>,
    show_markers: bool,
    initial_code: bool,
    open_fence: Option<(char, usize)>,
) -> Presentation {
    let open = initial_code.then(|| open_fence.unwrap_or(UNKNOWN_FENCE));
    present_with(source, start, cursor_line, show_markers, open, false)
}
/// `open_fence` is the code fence open before the chunk. A `table_cell` has no code fences, and
/// its `|` characters are text; other lines that contain `|` stay monospace source.
fn present_with(
    source: &str,
    start: usize,
    cursor_line: Option<usize>,
    show_markers: bool,
    open_fence: Option<(char, usize)>,
    table_cell: bool,
) -> Presentation {
    let mut output = Presentation {
        start,
        end: start + source.chars().count(),
        ..Default::default()
    };
    let mut char_offset = start;
    let mut open = open_fence;
    for (line_i, line) in source.split_inclusive('\n').enumerate() {
        // A byte order mark stays in the file but is parsed and drawn as absent.
        let bom = if line.starts_with('\u{FEFF}') { 3 } else { 0 };
        let trimmed = line[bom..].trim_start();
        let before = open;
        if !table_cell {
            open = fence_after(open, &line[bom..]);
        }
        // Only an opening or closing fence changes the state.
        let fence = open != before;
        let is_code = before.is_some() || fence;
        let raw = show_markers || cursor_line == Some(line_i);
        let mut styles = vec![
            Style {
                code: is_code,
                ..Default::default()
            };
            line.len()
        ];
        let mut keep = vec![is_code && !fence; line.len()];
        let mut task_ranges = Vec::new();
        if !is_code {
            // Lists keep their bullets, numbering and indentation as layout cues.
            let leading = line.len() - trimmed.len();
            // Each line is parsed alone, so a nested list item or quote indented by 4 or more
            // columns would be indented code. Such lines are parsed without their indentation.
            let parse_from = if list_marker(trimmed).is_some() || trimmed.starts_with('>') {
                leading
            } else {
                bom
            };
            // Bytes of the list markers ("- ", "1. ") the parser found on this line.
            let mut markers: Vec<Range<usize>> = Vec::new();
            // `style.bold` is strong emphasis only. A heading is drawn bold as a whole.
            let mut style = Style::default();
            let shown = |style: Style| Style {
                bold: style.bold || style.heading > 0,
                ..style
            };
            for (event, range) in Parser::new_ext(
                &line[parse_from..],
                Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
            )
            .into_offset_iter()
            {
                let range = range.start + parse_from..range.end + parse_from;
                match event {
                    Event::Start(tag) => match tag {
                        Tag::Strong => style.bold = true,
                        Tag::Emphasis => style.italic = true,
                        Tag::Strikethrough => style.strike = true,
                        Tag::Heading { level, .. } => style.heading = level as u8,
                        Tag::Link { .. } => style.link = true,
                        Tag::BlockQuote(_) => {
                            style.dim = true;
                            output.quote = true;
                        }
                        Tag::Item => {
                            let rest = &line[range.start..];
                            if let Some(length) = list_marker(rest) {
                                let space = rest[length..]
                                    .bytes()
                                    .take_while(|b| matches!(b, b' ' | b'\t'))
                                    .count();
                                let marker = range.start..range.start + length + space;
                                styles[marker.clone()].fill(style);
                                markers.push(marker);
                            }
                        }
                        _ => {}
                    },
                    Event::End(tag) => match tag {
                        TagEnd::Strong => style.bold = false,
                        TagEnd::Emphasis => style.italic = false,
                        TagEnd::Strikethrough => style.strike = false,
                        TagEnd::Heading(_) => style.heading = 0,
                        TagEnd::Link => style.link = false,
                        TagEnd::BlockQuote(_) => style.dim = false,
                        _ => {}
                    },
                    Event::Text(_) | Event::Html(_) | Event::InlineHtml(_) => {
                        for i in range {
                            if i < line.len() {
                                keep[i] = true;
                                styles[i] = shown(style);
                            }
                        }
                    }
                    Event::Code(_) => {
                        let raw_code = &line[range.clone()];
                        let ticks = raw_code.chars().take_while(|c| *c == '`').count();
                        for i in range.start + ticks..range.end.saturating_sub(ticks) {
                            keep[i] = true;
                            styles[i] = Style {
                                code: true,
                                ..shown(style)
                            };
                        }
                    }
                    Event::TaskListMarker(checked) => {
                        // A task box replaces the bullet of its list item.
                        markers.pop();
                        task_ranges.push((range.clone(), checked));
                        output.tasks.push((
                            output.text.len(),
                            char_offset + line[..range.start].chars().count() + 1,
                            checked,
                        ));
                        for i in range {
                            if i < line.len() {
                                keep[i] = true;
                                styles[i] = Style { dim: true, ..shown(style) };
                            }
                        }
                    }
                    Event::Rule => output.rules.push(output.text.len()),
                    Event::SoftBreak | Event::HardBreak => {
                        for i in range {
                            if i < line.len() {
                                keep[i] = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            keep[..leading].fill(true);
            for marker in markers {
                keep[marker].fill(true);
            }
            // A table cell is inline text, so a cell that would open a fence is shown as it is.
            if table_cell && fence_after(None, &line[bom..]).is_some() {
                keep.fill(true);
            }
            // Pipe lines that are not drawn as a table stay tidy monospace source.
            if !table_cell && line.contains('|') {
                keep.fill(true);
                styles.fill(Style {
                    code: true,
                    ..Default::default()
                });
            }
        }
        for (index, character) in line.char_indices() {
            let task = if raw {
                None
            } else {
                task_ranges.iter().find(|(range, _)| range.contains(&index))
            };
            let visible = index >= bom
                && (raw || (task.is_none() && keep[index]) || matches!(character, '\r' | '\n'));
            if let Some((range, checked)) = task {
                if index == range.start {
                    let position = output.text.len();
                    output.source.push((position, char_offset + 1));
                    // U+2611 has emoji presentation and draws in color; U+1F5F9 stays a text glyph.
                    output.text.push(if *checked { '\u{1F5F9}' } else { '☐' });
                    output.text.push(' ');
                    output.spans.push(Span {
                        bytes: position..output.text.len(),
                        style: Style::default(),
                    });
                }
            }
            if visible {
                let position = output.text.len();
                output.source.push((position, char_offset));
                output.text.push(character);
                let mut style = styles[index];
                if raw && !keep[index] {
                    style.dim = true;
                }
                if let Some(span) = output
                    .spans
                    .last_mut()
                    .filter(|s| s.style == style && s.bytes.end == position)
                {
                    span.bytes.end = output.text.len();
                } else {
                    output.spans.push(Span {
                        bytes: position..output.text.len(),
                        style,
                    });
                }
            }
            char_offset += 1;
        }
    }
    output.source.push((output.text.len(), output.end));
    output
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowKind {
    Header,
    Delimiter,
    Body,
    Last,
}
/// Where a table row's cells and pipes sit in the line, as byte offsets.
struct Row {
    cells: Vec<Range<usize>>,
    /// Pipe before each cell; `None` for the first cell of a row without a leading pipe.
    left: Vec<Option<usize>>,
    /// Closing pipe, if the row has one.
    right: Option<usize>,
    /// Length of the line without its line ending.
    body: usize,
}
fn split_row(line: &str) -> Option<Row> {
    let body = line.trim_end_matches(['\r', '\n']);
    let pipes: Vec<usize> = body
        .char_indices()
        .filter(|&(i, c)| c == '|' && !body[..i].ends_with('\\'))
        .map(|(i, _)| i)
        .collect();
    if pipes.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    let mut from = 0;
    for &pipe in &pipes {
        segments.push((from, pipe));
        from = pipe + 1;
    }
    segments.push((from, body.len()));
    let blank = |(a, b): (usize, usize)| body[a..b].trim().is_empty();
    let lead = blank(segments[0]);
    let trail = segments.len() > 1 && blank(segments[segments.len() - 1]);
    let mut row = Row {
        cells: Vec::new(),
        left: Vec::new(),
        right: trail.then(|| pipes[pipes.len() - 1]),
        body: body.len(),
    };
    for k in usize::from(lead)..segments.len() - usize::from(trail) {
        let (a, b) = segments[k];
        let text = &body[a..b];
        let start = a + text.len() - text.trim_start().len();
        row.cells.push(start..start.max(b - (text.len() - text.trim_end().len())));
        row.left.push((k > 0).then(|| pipes[k - 1]));
    }
    Some(row)
}
/// The `|---|:--:|` line that turns the line above it into a table header.
pub fn is_delimiter(line: &str) -> bool {
    split_row(line).is_some_and(|row| {
        !row.cells.is_empty()
            && row.cells.iter().all(|cell| {
                let cell = &line[cell.clone()];
                cell.contains('-') && cell.chars().all(|c| matches!(c, '-' | ':'))
            })
    })
}
/// Width in characters of each column, measured on what is shown (inline markers hidden).
pub fn column_widths<'a>(rows: impl Iterator<Item = &'a str>) -> Vec<usize> {
    let mut widths: Vec<usize> = Vec::new();
    for line in rows {
        let Some(row) = split_row(line) else { continue };
        for (k, cell) in row.cells.iter().enumerate() {
            let width = present_with(&line[cell.clone()], 0, None, false, None, true).text.chars().count();
            if k == widths.len() {
                widths.push(width);
            } else {
                widths[k] = widths[k].max(width);
            }
        }
    }
    widths.iter_mut().for_each(|w| *w = (*w).max(3));
    widths
}
fn push(out: &mut Presentation, text: &str, style: Style, source: Option<usize>) {
    let at = out.text.len();
    if let Some(char_index) = source {
        out.source.push((at, char_index));
    }
    out.text.push_str(text);
    match out.spans.last_mut() {
        Some(span) if span.style == style && span.bytes.end == at => span.bytes.end = out.text.len(),
        _ => out.spans.push(Span { bytes: at..out.text.len(), style }),
    }
}
/// One table row as padded monospace cells. Column separators are blank border characters, which
/// the editor replaces with drawn lines. Every character maps back to the source line.
pub fn present_table_row(line: &str, start: usize, kind: RowKind, widths: &[usize]) -> Presentation {
    let Some(row) = split_row(line) else {
        return present(line, start, None, false, false);
    };
    let mut out = Presentation {
        start,
        end: start + line.chars().count(),
        row: Some(kind),
        ..Default::default()
    };
    let at = |byte: usize| start + line[..byte].chars().count();
    let (border, plain) = (
        Style { border: true, mono: true, ..Default::default() },
        Style { mono: true, ..Default::default() },
    );
    let close = row.right.unwrap_or(row.body);
    for k in 0..widths.len().max(row.cells.len()) {
        let cell = row.cells.get(k).cloned().unwrap_or(close..close);
        let left = match row.left.get(k) {
            Some(pipe) => pipe.unwrap_or(0),
            None => close,
        };
        push(&mut out, " ", border, Some(at(left)));
        push(&mut out, " ", plain, None);
        let mut used = 0;
        if kind != RowKind::Delimiter && !cell.is_empty() {
            let shown = present_with(&line[cell.clone()], at(cell.start), None, false, None, true);
            let base = out.text.len();
            out.source.extend(shown.source[..shown.source.len() - 1].iter().map(|&(b, c)| (b + base, c)));
            for span in &shown.spans {
                out.spans.push(Span {
                    bytes: span.bytes.start + base..span.bytes.end + base,
                    style: Style { mono: true, bold: span.style.bold || kind == RowKind::Header, ..span.style },
                });
            }
            out.text.push_str(&shown.text);
            used = shown.text.chars().count();
        }
        let pad = widths.get(k).map_or(0, |w| w.saturating_sub(used)) + 1;
        push(&mut out, &" ".repeat(pad), plain, Some(at(cell.end)));
    }
    push(&mut out, " ", border, Some(at(close)));
    for (i, c) in line[row.body..].chars().enumerate() {
        push(&mut out, &c.to_string(), plain, Some(at(row.body) + i));
    }
    out.source.push((out.text.len(), out.end));
    out
}

/// The link under character column `col` of a line: `[text](url)` or a bare http(s) address.
pub fn link_at(line: &str, col: usize) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let text = |from: usize, to: usize| chars[from..to].iter().collect::<String>();
    // The first position after `from` that holds a `stop` character or a `)` with no `(`
    // before it, so "wiki/Rust_(language)" stays whole.
    let end_at = |from: usize, stop: fn(char) -> bool| {
        let mut depth = 0usize;
        (from..chars.len()).find(|&k| match chars[k] {
            '(' => {
                depth += 1;
                false
            }
            ')' if depth == 0 => true,
            ')' => {
                depth -= 1;
                false
            }
            c => stop(c),
        })
    };
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] == ']' && chars[i + 1] == '(' {
            let open = chars[..i].iter().rposition(|c| *c == '[');
            let close = end_at(i + 2, |_| false);
            if let (Some(open), Some(close)) = (open, close) {
                if (open..=close).contains(&col) {
                    let inside = text(i + 2, close);
                    let inside = inside.trim();
                    // "<url>" may hold spaces; otherwise a space starts the title.
                    let url = match inside.strip_prefix('<') {
                        Some(angle) => angle.split('>').next().unwrap_or(""),
                        None => inside.split_whitespace().next().unwrap_or(""),
                    };
                    return Some(url.trim().to_owned()).filter(|u| !u.is_empty());
                }
                i = close;
            }
        }
        i += 1;
    }
    let mut start = 0;
    while start < chars.len() {
        let rest = text(start, chars.len().min(start + 8));
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let stop = |c: char| c.is_whitespace() || matches!(c, ']' | '>' | '<' | '"');
            let mut end = end_at(start, stop).unwrap_or(chars.len());
            // Sentence punctuation after an address is not part of it: "see https://x.y."
            while end > start && matches!(chars[end - 1], '.' | ',' | ';' | ':' | '!' | '?') {
                end -= 1;
            }
            if (start..end).contains(&col) || col == end {
                return Some(text(start, end));
            }
            start = end;
        }
        start += 1;
    }
    None
}

/// Formatting that applies at the cursor, used to light up toolbar buttons.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub struct Format {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub bullet: bool,
    pub numbered: bool,
    pub heading: u8,
}
/// `line` is the cursor's line (possibly a window of a very long one) and `col` the cursor column in it.
pub fn format_at(line: &str, col: usize) -> Format {
    let mut format = Format::default();
    let trimmed = line.trim_start();
    let hashes = trimmed.chars().take_while(|c| *c == '#').count();
    if (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ') {
        format.heading = hashes as u8;
    }
    let list = ["- ", "* ", "+ "].iter().any(|m| trimmed.starts_with(m));
    format.bullet = list;
    let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
    format.numbered = digits > 0 && trimmed[digits..].starts_with(". ");
    let chars: Vec<char> = line.chars().collect();
    let mut i = chars.iter().take_while(|c| c.is_whitespace()).count();
    if list {
        i += 1; // the list marker is not emphasis
    }
    while i < chars.len().min(col) {
        let two = chars.get(i + 1).map(|n| (chars[i], *n));
        match (chars[i], two) {
            ('\\', _) => i += 1,
            ('`', _) => format.code = !format.code,
            _ if format.code => {}
            ('*', Some(('*', '*'))) => {
                format.bold = !format.bold;
                i += 1;
            }
            ('~', Some(('~', '~'))) => {
                format.strike = !format.strike;
                i += 1;
            }
            ('*', _) => format.italic = !format.italic,
            _ => {}
        }
        i += 1;
    }
    format
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn table_rows_survive_hostile_lines() {
        let alphabet = ["|", "|", "-", ":", " ", "a", "é", "漢", "\\", "`", "*", "[", "](", "\t", "😀"];
        let mut seed = 12345u64;
        for _ in 0..20000 {
            let mut line = String::new();
            for _ in 0..(seed % 14) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                line.push_str(alphabet[(seed >> 33) as usize % alphabet.len()]);
            }
            line.push_str(["", "\n", "\r\n"][(seed >> 20) as usize % 3]);
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let _ = is_delimiter(&line);
            let _ = column_widths([line.as_str()].into_iter());
            for kind in [RowKind::Header, RowKind::Delimiter, RowKind::Body, RowKind::Last] {
                let p = present_table_row(&line, 7, kind, &[3, 5, 3]);
                let covered: String = p.spans.iter().map(|s| &p.text[s.bytes.clone()]).collect();
                assert_eq!(covered, p.text, "spans must cover the text of {line:?}");
                assert!(p.source.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].1 <= w[1].1), "{line:?} {:?}", p.source);
                assert_eq!(p.source.last(), Some(&(p.text.len(), p.end)), "{line:?}");
                assert!(p.source.iter().all(|&(b, c)| b <= p.text.len() && (p.start..=p.end).contains(&c)), "{line:?}");
            }
        }
    }
    #[test]
    fn table_rows_share_column_widths_and_map_back_to_source() {
        assert!(is_delimiter("|:--|---:|") && !is_delimiter("a|b") && !is_delimiter("| a | b |"));
        let widths = column_widths(["| a | bbb |", "|**cc**|d|"].into_iter());
        assert_eq!(widths, [3, 3]);
        let widths = [5, 3];
        let a = present_table_row("| **ab** | c |\r\n", 10, RowKind::Body, &widths);
        let b = present_table_row("x|yy\n", 0, RowKind::Body, &widths);
        assert_eq!(a.text.chars().count(), b.text.chars().count() + 1);
        assert!(a.text.contains("ab") && !a.text.contains('*'));
        let escaped = present_table_row("| a \\| b | c |\n", 0, RowKind::Body, &widths);
        assert!(escaped.text.contains("a | b") && escaped.spans.iter().all(|s| !s.style.code));
        // A click on the "c" cell lands on the "c" in the source line.
        let c = a.text.find('c').unwrap();
        assert_eq!(a.source_at(c), 10 + "| **ab** | ".len());
    }
    #[test]
    fn links_and_formatting_are_found_at_the_cursor() {
        let line = "see [docs](https://a.b/c) and https://x.y now";
        assert_eq!(link_at(line, 6).as_deref(), Some("https://a.b/c"));
        assert_eq!(link_at(line, 35).as_deref(), Some("https://x.y"));
        assert_eq!(link_at(line, 1), None);
        let f = format_at("## a **bold *it* x** `c`", 15);
        assert!(f.bold && f.italic && !f.code && f.heading == 2);
        assert!(format_at("- item ~~gone~~", 12).strike);
        assert!(format_at("- item", 3).bullet && format_at("12. item", 4).numbered);
        assert_eq!(format_at("plain text", 5), Format::default());
    }
    #[test]
    fn preview_hides_markers_and_maps_unicode_hits_to_source() {
        let source = "# Café\n**日本語** and `code`\n- [ ] task\n";
        let preview = present(source, 0, Some(0), false, false);
        assert!(preview.text.starts_with("# Café\n日本語 and code"));
        assert!(preview.spans.iter().any(|s| s.style.bold));
        let byte = preview.text.find('日').unwrap();
        assert_eq!(
            preview.source_at(byte),
            source[..source.find('日').unwrap()].chars().count()
        );
        assert!(preview.text.contains('☐'));
        assert_eq!(present(source, 0, None, true, false).text, source);
    }
    #[test]
    fn incremental_fence_scan_propagates_and_does_not_flatten_long_lines() {
        let mut text = Rope::from_str("# title\n```\n# not heading\n```\n# final\n");
        let mut index = BlockIndex::default();
        index.update(&text, 0);
        assert!(index.lines[2].heading.is_none());
        assert!(index.lines[4].heading.is_some());
        text.remove(8..11);
        index.update(&text, 1);
        assert!(index.lines[2].heading.is_some());
        assert!(index.lines[4].heading.is_none());
        let long = Rope::from_str(&"x".repeat(1024 * 1024));
        index.update(&long, 0);
        assert_eq!(index.lines[0].prefix.len(), 512);
    }
    #[test]
    fn incremental_heading_index_matches_a_fresh_scan_after_line_insertions() {
        let mut rope = Rope::from_str("# first\n\n## second\n```\n# code\n```\n# final\n");
        let mut index = BlockIndex::default();
        index.update(&rope, 0);
        for (start, end, value) in [(8, 8, "\n# inserted\n"), (0, 2, "### "), (16, 19, "")] {
            let line = rope.char_to_line(start);
            rope.remove(start..end);
            rope.insert(start, value);
            let to = rope.char_to_line(start + value.chars().count()) + 1;
            index.update_range(&rope, line..to);
            let mut fresh = BlockIndex::default();
            fresh.update(&rope, 0);
            assert_eq!(index.headings, fresh.headings);
            assert_eq!(index.lines, fresh.lines);
        }
    }
    #[test]
    fn headings_keep_inner_hashes_and_ignore_a_byte_order_mark() {
        let text = Rope::from_str("\u{FEFF}# Title\n# C#\n## Done ##\n");
        let mut index = BlockIndex::default();
        index.update(&text, 0);
        let names: Vec<_> = index.headings.values().map(|h| h.1.as_str()).collect();
        assert_eq!(names, ["Title", "C#", "Done"]);
        let preview = present("\u{FEFF}# Title", 0, None, false, false);
        assert_eq!(preview.text, "Title");
        let task = present("- [x] done", 0, None, false, false);
        assert!(!task.text.starts_with('-'));
        assert!(format_at("\u{3000}**b**", 3).bold);
    }

    fn index(text: &str) -> BlockIndex {
        let mut index = BlockIndex::default();
        index.update(&Rope::from_str(text), 0);
        index
    }
    fn shown(line: &str) -> String {
        present(line, 0, None, false, false).text
    }
    #[test]
    fn inline_code_with_three_backticks_does_not_open_a_fence() {
        let blocks = index("```x``` more\n# head\n~~~a`b\n# code\n");
        assert_eq!(blocks.lines[0].after, None);
        assert!(blocks.lines[1].heading.is_some());
        // A tilde fence may have a backtick in its info string.
        assert_eq!(blocks.lines[2].after, Some(('~', 3)));
        assert!(blocks.lines[3].heading.is_none());
        assert_eq!(shown("```x``` more\n"), "x more\n");
    }
    #[test]
    fn indented_hash_lines_are_not_headings_and_a_byte_order_mark_is_not_indentation() {
        let blocks = index("    # comment\n   # three\n\t# tab\n");
        let names: Vec<_> = blocks.headings.values().map(|h| h.1.as_str()).collect();
        assert_eq!(names, ["three"]);
        assert!(blocks.levels[0].values().eq(["three"].iter()));
        let blocks = index("\u{FEFF}   ```\ncode\n```\n# after\n");
        assert!(blocks.in_code(1) && !blocks.in_code(3));
        assert!(blocks.lines[3].heading.is_some());
    }
    #[test]
    fn a_heading_stays_bold_after_strong_text() {
        let preview = present("# Release **2.0** notes", 0, None, false, false);
        assert_eq!(preview.text, "Release 2.0 notes");
        assert!(preview.spans.iter().all(|s| s.style.bold && s.style.heading == 1));
        let plain = present("a **b** c", 0, None, false, false);
        let c = plain.text.find('c').unwrap();
        assert!(plain.spans.iter().any(|s| s.bytes.contains(&c) && !s.style.bold));
    }
    #[test]
    fn list_markers_come_from_the_parser() {
        // Thematic breaks are rules, not list items.
        for rule in ["* * *\n", "- - -\n"] {
            let preview = present(rule, 0, None, false, false);
            assert_eq!(preview.text, "\n", "{rule:?}");
            assert_eq!(preview.rules.len(), 1);
        }
        // Lists in quotes, ")" numbers and empty items keep their markers.
        assert_eq!(shown("> - item"), "- item");
        assert_eq!(shown("> 1. step"), "1. step");
        assert_eq!(shown("1) first"), "1) first");
        assert_eq!(shown("-\n"), "-\n");
        assert_eq!(shown("2.\n"), "2.\n");
        assert_eq!(shown("  - item"), "  - item");
        assert_eq!(shown("- **a**"), "- a");
        // The marker is not emphasis, and a task box replaces only its own bullet.
        assert_eq!(shown("**a** b"), "a b");
        assert!(shown("- [ ] task").starts_with('☐'));
        let quoted = present("> - item", 0, None, false, false);
        assert!(quoted.quote && quoted.spans.iter().all(|s| s.style.dim));
    }
    #[test]
    fn nested_list_items_with_deep_indentation_keep_their_formatting() {
        let source = "    - [ ] child\n";
        let preview = present(source, 0, None, false, false);
        assert_eq!(preview.text, "    ☐ child\n");
        assert_eq!(preview.tasks.len(), 1);
        // The task points inside the "[ ]" box of the source.
        assert_eq!(source.chars().nth(preview.tasks[0].1), Some(' '));
        assert_eq!(source.chars().nth(preview.tasks[0].1 - 1), Some('['));
        let bold = present("\t- **bold** child", 0, None, false, false);
        assert_eq!(bold.text, "\t- bold child");
        assert!(bold.spans.iter().any(|s| s.style.bold && &bold.text[s.bytes.clone()] == "bold"));
        assert_eq!(shown("     > quoted *x*"), "     quoted x");
        // Other indented lines stay indented code.
        assert_eq!(shown("    code **x**"), "    code **x**");
    }
    #[test]
    fn links_with_parentheses_titles_angle_brackets_and_punctuation() {
        let wiki = "[w](https://en.wikipedia.org/wiki/Rust_(language)) after";
        assert_eq!(link_at(wiki, 1).as_deref(), Some("https://en.wikipedia.org/wiki/Rust_(language)"));
        assert_eq!(link_at(wiki, 52), None);
        assert_eq!(link_at("[a](http://x \"title\")", 1).as_deref(), Some("http://x"));
        assert_eq!(link_at("[a](<http://x/a b>)", 1).as_deref(), Some("http://x/a b"));
        assert_eq!(link_at("[a]()", 1), None);
        assert_eq!(link_at("see https://x.y.", 6).as_deref(), Some("https://x.y"));
        assert_eq!(link_at("go https://x.y/?a=1!?", 5).as_deref(), Some("https://x.y/?a=1"));
        assert_eq!(link_at("(see https://x.y/a_(b))", 7).as_deref(), Some("https://x.y/a_(b)"));
        assert_eq!(link_at("(https://x.y/a)", 3).as_deref(), Some("https://x.y/a"));
    }
    #[test]
    fn only_real_fences_are_hidden_in_the_preview() {
        // Inner fences of a longer or other fence are code, and stay visible.
        for text in ["````md\n```js\nx\n```\n````\n", "~~~\n```\nx\n~~~\n", "```\n```js\nx\n```\n"] {
            let blocks = index(text);
            let mut joined = String::new();
            for (i, line) in text.split_inclusive('\n').enumerate() {
                let before = blocks.lines[i].before;
                joined += &present_in(line, 0, None, false, before.is_some(), before).text;
            }
            let inner = text.split_inclusive('\n').skip(1).collect::<Vec<_>>();
            let inner: String = inner[..inner.len() - 1].concat();
            assert_eq!(joined, format!("\n{inner}\n"), "{text:?}");
            assert_eq!(present(text, 0, None, false, false).text, joined, "{text:?}");
        }
        // Without the open marker, a bare fence line still closes the block.
        assert_eq!(present("~~~\n", 0, None, false, true).text, "\n");
        assert_eq!(present("```js\n", 0, None, false, true).text, "```js\n");
        assert_eq!(present_in("x```\n", 0, None, false, true, None).text, "x```\n");
        // A tab makes the indentation 4 columns: not a fence.
        assert_eq!(shown("\t```js\n"), "\t```js\n");
        // A table cell is never a fence.
        assert_eq!(column_widths(["| ```js | b |"].into_iter()), [5, 3]);
        let row = present_table_row("| ```js | b |", 0, RowKind::Body, &[5, 3]);
        assert!(row.text.contains("```js"));
    }
    #[test]
    fn preview_and_block_index_agree_on_code_lines() {
        let alphabet = ["```", "~~~", "````", "`", "~", " ", "    ", "\t", "x", "# h", "- ", "\n", "\n", "\u{FEFF}"];
        let mut seed = 99u64;
        for _ in 0..3000 {
            let mut text = String::new();
            for _ in 0..(seed % 24) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                text.push_str(alphabet[(seed >> 33) as usize % alphabet.len()]);
            }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let blocks = index(&text);
            let mut joined = String::new();
            for (i, line) in text.split_inclusive('\n').enumerate() {
                let before = blocks.lines[i].before;
                joined += &present_in(line, 0, None, false, before.is_some(), before).text;
            }
            assert_eq!(present(&text, 0, None, false, false).text, joined, "{text:?}");
        }
    }
}
