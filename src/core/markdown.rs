use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ropey::Rope;
use std::{
    borrow::Cow,
    fmt,
    ops::Range,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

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

/// An open code fence: its marker, the marker length and the container that holds it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fence {
    marker: char,
    length: usize,
    /// Content column of the list item that holds an indented fence; 0 for other fences.
    indent: usize,
    /// Count of `>` quote markers before the fence.
    quotes: usize,
}
/// The block state between two lines: the open code fence, and the list item that an indented
/// line can still belong to, as its quote depth and content column.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Context {
    fence: Option<Fence>,
    item: Option<(usize, usize)>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BlockLine {
    /// The code fence this line is inside. A closing fence line is inside its fence.
    pub fence: Option<Fence>,
    /// The state before and after this line.
    pub before: Context,
    pub after: Context,
    pub heading: Option<(u8, String)>,
    prefix: String,
}
/// A chunk of `Headings` splits in two when it has more than twice this many headings.
const CHUNK: usize = 64;
/// One heading in a chunk: its line as an offset from the chunk base, its level and its name.
type Entry = (usize, (u8, String));

/// The headings of a document, by line and in line order.
///
/// The headings are kept in chunks. A chunk keeps its lines as offsets from a base line, so
/// when lines are added or removed, a chunk after the change only moves its base. An edit
/// then costs one step for each chunk, not one step for each heading.
#[derive(Clone, Default)]
pub struct Headings {
    chunks: Vec<Chunk>,
    len: usize,
    /// The line of each heading, for `iter`. It is made on the first `iter` after a change.
    lines: OnceLock<Vec<usize>>,
}
#[derive(Clone)]
struct Chunk {
    /// The line of the first heading. Its offset is 0.
    base: usize,
    /// The smallest level number in the chunk. A search for a level can skip the chunk.
    top: u8,
    /// In line order, and not empty after each change. A clone of the index shares the
    /// entries until one of the two changes.
    entries: Arc<Vec<Entry>>,
}
impl Chunk {
    fn new(entries: Vec<Entry>) -> Self {
        let mut chunk = Chunk { base: 0, top: 0, entries: Arc::new(entries) };
        chunk.rebase();
        chunk
    }
    fn last(&self) -> usize {
        self.base + self.entries.last().map_or(0, |(offset, _)| *offset)
    }
    /// The position of the first entry at or after `line`.
    fn find(&self, line: usize) -> usize {
        self.entries.partition_point(|(offset, _)| self.base + offset < line)
    }
    /// Makes the first offset 0 again and finds the top level. The offsets must be in order.
    fn rebase(&mut self) {
        let first = self.entries.first().map_or(0, |(offset, _)| *offset);
        if first != 0 {
            self.base += first;
            for (offset, _) in Arc::make_mut(&mut self.entries) {
                *offset -= first;
            }
        }
        self.top = self.entries.iter().map(|(_, (level, _))| *level).min().unwrap_or(u8::MAX);
    }
    /// Moves or drops headings. `map` gives the new line of a heading line, or None to drop
    /// the heading. It must keep the order of the lines.
    fn rewrite(&mut self, map: impl Fn(usize) -> Option<usize>) {
        let base = self.base;
        Arc::make_mut(&mut self.entries).retain_mut(|(offset, _)| match map(base + *offset) {
            // The offset holds the line until `rebase` below.
            Some(line) => {
                *offset = line;
                true
            }
            None => false,
        });
        self.base = 0;
        self.rebase();
    }
}
impl Headings {
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// The level and name of the heading on `line`.
    pub fn get(&self, line: usize) -> Option<(u8, &str)> {
        self.first_from(line).filter(|(at, ..)| *at == line).map(|(_, level, name)| (level, name))
    }
    pub fn contains(&self, line: usize) -> bool {
        self.get(line).is_some()
    }
    /// The line of the last heading.
    pub fn last(&self) -> Option<usize> {
        self.chunks.last().map(Chunk::last)
    }
    /// The first heading on or after `line`, as (line, level, name).
    pub fn first_from(&self, line: usize) -> Option<(usize, u8, &str)> {
        let chunk = self.chunks.get(self.chunks.partition_point(|c| c.last() < line))?;
        // The chunk has a heading on or after `line`, so `find` gives an entry.
        let (offset, (level, name)) = &chunk.entries[chunk.find(line)];
        Some((chunk.base + offset, *level, name))
    }
    /// The last heading before `line`, as (line, level, name).
    pub fn last_before(&self, line: usize) -> Option<(usize, u8, &str)> {
        let index = self.chunks.partition_point(|c| c.base < line).checked_sub(1)?;
        let chunk = &self.chunks[index];
        // The first heading of the chunk is before `line`, so `find` is 1 or more.
        let (offset, (level, name)) = &chunk.entries[chunk.find(line) - 1];
        Some((chunk.base + offset, *level, name))
    }
    /// The line of the first heading after `line` with a level number of `level` or less.
    /// A folded heading of that level hides the lines up to this heading.
    pub fn next_up_to(&self, line: usize, level: u8) -> Option<usize> {
        let after = line.saturating_add(1);
        let index = self.chunks.partition_point(|c| c.last() < after);
        self.chunks[index..].iter().filter(|c| c.top <= level).find_map(|chunk| {
            chunk.entries[chunk.find(after)..]
                .iter()
                .find(|(_, (l, _))| *l <= level)
                .map(|(offset, _)| chunk.base + offset)
        })
    }
    /// All headings in line order, as in a map from line to (level, name).
    pub fn iter(&self) -> impl Iterator<Item = (&usize, &(u8, String))> {
        let lines = self.lines.get_or_init(|| self.entries().map(|(line, _)| line).collect());
        lines.iter().zip(self.entries().map(|(_, heading)| heading))
    }
    fn entries(&self) -> impl Iterator<Item = (usize, &(u8, String))> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.entries.iter().map(|(offset, heading)| (chunk.base + offset, heading)))
    }
    /// Sets or removes the heading on `line`.
    fn set(&mut self, line: usize, heading: Option<(u8, String)>) {
        self.lines.take();
        // The first chunk with a heading on or after `line`.
        let index = self.chunks.partition_point(|c| c.last() < line);
        let Some(heading) = heading else {
            let Some(chunk) = self.chunks.get_mut(index) else {
                return;
            };
            let at = chunk.find(line);
            if chunk.base + chunk.entries[at].0 != line {
                return;
            }
            self.len -= 1;
            Arc::make_mut(&mut chunk.entries).remove(at);
            chunk.rebase();
            self.tidy(index);
            return;
        };
        if self.chunks.is_empty() {
            self.chunks.push(Chunk::new(vec![(line, heading)]));
            self.len = 1;
            return;
        }
        // A heading between two chunks goes at the end of the first one.
        let index = if index == self.chunks.len() || (index > 0 && line < self.chunks[index].base) {
            index - 1
        } else {
            index
        };
        let chunk = &mut self.chunks[index];
        if line < chunk.base {
            let shift = chunk.base - line;
            let entries = Arc::make_mut(&mut chunk.entries);
            for (offset, _) in entries.iter_mut() {
                *offset += shift;
            }
            entries.insert(0, (0, heading));
            chunk.base = line;
            self.len += 1;
        } else {
            let at = chunk.find(line);
            let offset = line - chunk.base;
            let entries = Arc::make_mut(&mut chunk.entries);
            if entries.get(at).is_some_and(|(o, _)| *o == offset) {
                entries[at].1 = heading;
            } else {
                entries.insert(at, (offset, heading));
                self.len += 1;
            }
        }
        chunk.rebase();
        self.tidy(index);
    }
    /// Moves the headings on `at` and after down by `count` lines, for `count` new lines at `at`.
    fn insert_lines(&mut self, at: usize, count: usize) {
        self.lines.take();
        let index = self.chunks.partition_point(|c| c.last() < at);
        for chunk in &mut self.chunks[index..] {
            if chunk.base >= at {
                chunk.base += count;
            } else {
                chunk.rewrite(|line| Some(if line >= at { line + count } else { line }));
            }
        }
    }
    /// Removes the headings on the `count` lines from `at`, and moves the later ones up.
    fn remove_lines(&mut self, at: usize, count: usize) {
        self.lines.take();
        let end = at + count;
        let first = self.chunks.partition_point(|c| c.last() < at);
        // The last chunk that lost some of its headings and still has others.
        let mut last = first;
        let mut index = first;
        while let Some(chunk) = self.chunks.get_mut(index) {
            if chunk.base >= end {
                chunk.base -= count;
            } else {
                let before = chunk.entries.len();
                chunk.rewrite(|line| match line {
                    line if line < at => Some(line),
                    line if line < end => None,
                    line => Some(line - count),
                });
                self.len -= before - chunk.entries.len();
                if chunk.entries.is_empty() {
                    self.chunks.remove(index);
                    continue;
                }
                last = index;
            }
            index += 1;
        }
        // Only the first and the last changed chunk can be small now. The later one goes
        // first, so the index of the other one stays correct.
        self.tidy(last);
        if last != first {
            self.tidy(first);
        }
    }
    /// Keeps chunk `index` in a good size: it splits a large chunk, joins a small chunk to the
    /// chunk before it, and removes an empty chunk.
    fn tidy(&mut self, index: usize) {
        let Some(chunk) = self.chunks.get_mut(index) else {
            return;
        };
        let len = chunk.entries.len();
        if len == 0 {
            self.chunks.remove(index);
        } else if len > 2 * CHUNK {
            let base = chunk.base;
            let tail: Vec<Entry> = Arc::make_mut(&mut chunk.entries)
                .split_off(len / 2)
                .into_iter()
                .map(|(offset, heading)| (base + offset, heading))
                .collect();
            chunk.rebase();
            self.chunks.insert(index + 1, Chunk::new(tail));
        } else if index > 0 && len < CHUNK / 4 && self.chunks[index - 1].entries.len() + len <= 2 * CHUNK {
            let chunk = self.chunks.remove(index);
            let previous = &mut self.chunks[index - 1];
            let shift = chunk.base - previous.base;
            Arc::make_mut(&mut previous.entries)
                .extend(chunk.entries.iter().map(|(offset, heading)| (offset + shift, heading.clone())));
            previous.top = previous.top.min(chunk.top);
        }
    }
}
impl PartialEq for Headings {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.entries().eq(other.entries())
    }
}
impl fmt::Debug for Headings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_map().entries(self.entries()).finish()
    }
}

/// Gives each change of a BlockIndex a number that no other index state has.
static GENERATION: AtomicU64 = AtomicU64::new(1);
#[derive(Clone, Default)]
pub struct BlockIndex {
    pub lines: im::Vector<BlockLine>,
    /// Always the same as the `heading` of each line in `lines`.
    pub headings: Headings,
    /// Changes with every update, so a cache can see an index that arrives for a text
    /// revision that the cache already saw.
    generation: u64,
}
impl BlockIndex {
    /// Only prefixes affect fence state. A 10 MiB physical line is never flattened.
    pub fn update(&mut self, rope: &Rope, from_line: usize) {
        self.update_range(rope, from_line..from_line + 1);
    }
    pub fn update_range(&mut self, rope: &Rope, dirty: Range<usize>) {
        self.generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let count = rope.len_lines();
        let initial = self.lines.is_empty();
        let from = dirty.start.min(count.saturating_sub(1));
        let structural = count != self.lines.len();
        if initial {
            self.lines = std::iter::repeat_n(BlockLine::default(), count).collect();
            self.headings = Headings::default();
        } else if structural {
            // The new lines go after the first changed line, and the removed lines are the
            // ones after it. The headings move with the lines, so they stay the same as the
            // `heading` of each line. The scan below then fills in the changed lines.
            let position = (from + 1).min(self.lines.len());
            if count > self.lines.len() {
                let added = count - self.lines.len();
                let tail = self.lines.split_off(position);
                self.lines.extend(std::iter::repeat_n(BlockLine::default(), added));
                self.lines.append(tail);
                self.headings.insert_lines(position, added);
            } else {
                let removed = self.lines.len() - count;
                let start = position.min(self.lines.len() - removed);
                let mut tail = self.lines.split_off(start);
                self.lines.append(tail.split_off(removed));
                self.headings.remove_lines(start, removed);
            }
        }
        let mut state = if from == 0 {
            Context::default()
        } else {
            self.lines.get(from - 1).map_or_else(Context::default, |l| l.after)
        };
        for line in from..count {
            let prefix: String = rope.line(line).chars().take(512).collect();
            // A byte order mark is not indentation.
            let body = prefix.strip_prefix('\u{FEFF}').unwrap_or(&prefix);
            let trimmed = body.trim_start_matches(' ');
            let indentation = body.len() - trimmed.len();
            let before = state;
            let fence;
            (fence, state) = scan_line(state, body);
            let level = trimmed.chars().take_while(|c| *c == '#').count();
            // With 4 or more spaces of indentation, a "#" line is indented code.
            let heading = if fence.is_none()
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
                fence,
                before,
                after: state,
                heading,
                prefix,
            };
            if !initial && line >= dirty.end && self.lines.get(line) == Some(&entry) {
                break;
            }
            if self.lines[line].heading != entry.heading {
                self.headings.set(line, entry.heading.clone());
            }
            self.lines.set(line, entry);
        }
    }
    pub fn in_code(&self, line: usize) -> bool {
        self.lines.get(line).is_some_and(|l| l.fence.is_some())
    }
    /// True when `line` is code or opens a code fence, so all of its text is drawn as code.
    pub fn code_style(&self, line: usize) -> bool {
        self.lines.get(line).is_some_and(|l| l.fence.is_some() || l.after.fence.is_some())
    }
    /// A number that changes whenever the index changes.
    pub fn generation(&self) -> u64 {
        self.generation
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
/// The marker and length of a fence that `line` opens.
fn fence_open(line: &str) -> Option<(char, usize)> {
    match fence_marker(line) {
        // The info string of a backtick fence can't hold a backtick: "```x```" is inline code.
        Some((marker, length, info)) if marker == '~' || !info.contains('`') => Some((marker, length)),
        _ => None,
    }
}
/// The text after `count` quote markers (`>`, each with up to 3 spaces before it and an
/// optional space after it), or None when the line has fewer markers.
fn strip_quotes(line: &str, count: usize) -> Option<&str> {
    let mut rest = line;
    for _ in 0..count {
        let trimmed = rest.trim_start_matches(' ');
        if rest.len() - trimmed.len() > 3 {
            return None;
        }
        let after = trimmed.strip_prefix('>')?;
        rest = after.strip_prefix(' ').unwrap_or(after);
    }
    Some(rest)
}
/// The quote depth of a line and the text after its quote markers.
fn quote_depth(line: &str) -> (usize, &str) {
    let mut depth = 0;
    let mut rest = line;
    while let Some(next) = strip_quotes(rest, 1) {
        depth += 1;
        rest = next;
    }
    (depth, rest)
}
/// Leading spaces of `text`.
fn spaces(text: &str) -> usize {
    text.len() - text.trim_start_matches(' ').len()
}
/// The list item that the line after `rest` can belong to. `rest` is a line without its
/// `depth` quote markers. A line that is not blank, not a list item and not indented to the
/// content of the item ends the item. A lazy continuation line ends it too. This keeps the
/// rule simple: an indented fence after such a line stays indented code.
fn next_item(item: Option<(usize, usize)>, depth: usize, rest: &str) -> Option<(usize, usize)> {
    if rest.trim().is_empty() {
        return item;
    }
    let indent = spaces(rest);
    let body = &rest[indent..];
    if let Some(length) = list_marker(body) {
        let gap = body[length..].bytes().take_while(|b| *b == b' ').count();
        // CommonMark: 5 or more spaces after the marker start indented code, at one space.
        let gap = if (1..=4).contains(&gap) { gap } else { 1 };
        return Some((depth, indent + length + gap));
    }
    item.filter(|&(quotes, column)| quotes == depth && indent >= column)
}
/// Scans one line (with its line break, without a byte order mark) after the state `context`.
/// Returns the fence that the line is inside, and the state after the line.
///
/// A fence can be in a quote ("> ```") or in a list item, indented to the item content
/// ("- step" then "    ```"). Its content ends at its closing fence or at the end of its
/// container: a line with fewer quote markers, or a line indented less than the item content.
fn scan_line(context: Context, line: &str) -> (Option<Fence>, Context) {
    if let Some(fence) = context.fence {
        let rest = strip_quotes(line, fence.quotes)
            .filter(|rest| rest.trim().is_empty() || spaces(rest) >= fence.indent);
        if let Some(rest) = rest {
            let rest = if rest.trim().is_empty() { rest } else { &rest[fence.indent..] };
            // A closing fence uses the same marker, is at least as long, and has no info string.
            let closed = fence_marker(rest).is_some_and(|(marker, length, after)| {
                marker == fence.marker && length >= fence.length && after.trim().is_empty()
            });
            let open = (!closed).then_some(fence);
            return (Some(fence), Context { fence: open, ..context });
        }
        // The container ended, and the code block with it. The line is scanned as new.
    }
    let (depth, rest) = quote_depth(line);
    let indent = spaces(rest);
    let opened = match fence_open(rest) {
        Some((marker, length)) => Some(Fence { marker, length, indent: 0, quotes: depth }),
        // An indented fence counts only in a list item, indented to the item content.
        None => context
            .item
            .filter(|&(quotes, column)| quotes == depth && (column..=column + 3).contains(&indent))
            .and_then(|(_, column)| {
                let (marker, length) = fence_open(&rest[column..])?;
                Some(Fence { marker, length, indent: column, quotes: depth })
            }),
    };
    let item = if opened.is_some() { context.item } else { next_item(context.item, depth, rest) };
    (None, Context { fence: opened, item })
}
/// A fence that no line can close, used when the open fence is not known.
const UNKNOWN_FENCE: Fence = Fence { marker: '`', length: usize::MAX, indent: 0, quotes: 0 };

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

/// Where a chunk of source starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Start {
    /// At the start of a line, with the state before it (`BlockLine::before`).
    Line(Context),
    /// In the middle of a line: a later chunk of a long line. The first line of such a chunk
    /// is inline text, so a "#", "- " or "> " at its start is not a block marker.
    /// `code` is true when the line is code; then the whole chunk is code.
    Inside { code: bool },
}

/// Parse a bounded viewport chunk. Raw source remains on the cursor's physical line.
///
/// `initial_code` tells that a code fence is open before the chunk, but not which one. The
/// first line then closes the block if it is a bare fence line. Use `present_in` when the
/// state before the chunk is known.
pub fn present(
    source: &str,
    start: usize,
    cursor_line: Option<usize>,
    show_markers: bool,
    initial_code: bool,
) -> Presentation {
    let fence = initial_code.then(|| {
        let first = source.split_inclusive('\n').next().unwrap_or("");
        let first = first.strip_prefix('\u{FEFF}').unwrap_or(first);
        match fence_marker(first) {
            Some((marker, length, rest)) if rest.trim().is_empty() => {
                Fence { marker, length, indent: 0, quotes: 0 }
            }
            _ => UNKNOWN_FENCE,
        }
    });
    let context = Context { fence, item: None };
    present_with(source, start, cursor_line, show_markers, context, false, false)
}
/// Like `present`, but the chunk starts as `from` tells.
pub fn present_in(
    source: &str,
    start: usize,
    cursor_line: Option<usize>,
    show_markers: bool,
    from: Start,
) -> Presentation {
    let (context, inside) = match from {
        Start::Line(context) => (context, false),
        Start::Inside { code } => {
            let fence = code.then_some(UNKNOWN_FENCE);
            (Context { fence, item: None }, true)
        }
    };
    present_with(source, start, cursor_line, show_markers, context, inside, false)
}
/// Text put before a chunk that starts inside a line, so the parser sees inline text only.
/// The space lets emphasis open at the first character of the chunk.
const INLINE_PREFIX: &str = "a ";
/// `context` is the state before the chunk, and `inside` tells that the first line of the chunk
/// starts in the middle of a source line. A `table_cell` has no code fences, and its `|`
/// characters are text; other lines that contain `|` stay monospace source.
fn present_with(
    source: &str,
    start: usize,
    cursor_line: Option<usize>,
    show_markers: bool,
    context: Context,
    inside: bool,
    table_cell: bool,
) -> Presentation {
    let mut output = Presentation {
        start,
        end: start + source.chars().count(),
        ..Default::default()
    };
    let mut char_offset = start;
    let mut context = context;
    for (line_i, line) in source.split_inclusive('\n').enumerate() {
        // The first line of a chunk inside a line has no line start, so no block markers.
        let inline = inside && line_i == 0;
        // A byte order mark stays in the file but is parsed and drawn as absent.
        let bom = if !inline && line.starts_with('\u{FEFF}') { 3 } else { 0 };
        let trimmed = line[bom..].trim_start();
        let (fence, after) = if table_cell || inline {
            (context.fence, context)
        } else {
            scan_line(context, &line[bom..])
        };
        context = after;
        // Only an opening or closing fence line changes the fence.
        let fence_line = fence != after.fence;
        let is_code = fence.is_some() || after.fence.is_some();
        let raw = show_markers || cursor_line == Some(line_i);
        let mut styles = vec![
            Style {
                code: is_code,
                ..Default::default()
            };
            line.len()
        ];
        let mut keep = vec![is_code && !fence_line; line.len()];
        // Code in a quote: the quote markers are drawn as the quote bar, not as text.
        if let Some(fence) = fence.or(after.fence).filter(|f| f.quotes > 0 && !inline) {
            output.quote = true;
            let rest = strip_quotes(&line[bom..], fence.quotes).unwrap_or(&line[bom..]);
            keep[..line.len() - rest.len()].fill(false);
        }
        let mut task_ranges = Vec::new();
        if !is_code {
            // Lists keep their bullets, numbering and indentation as layout cues.
            let leading = line.len() - trimmed.len();
            // Each line is parsed alone, so a nested list item or quote indented by 4 or more
            // columns would be indented code. Such lines are parsed without their indentation.
            let nested = list_marker(trimmed).is_some() || trimmed.starts_with('>');
            let parse_from = if nested && !inline { leading } else { bom };
            let prefix = if inline { INLINE_PREFIX } else { "" };
            let parsed: Cow<str> = if inline {
                format!("{prefix}{}", &line[parse_from..]).into()
            } else {
                line[parse_from..].into()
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
                &parsed,
                Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
            )
            .into_offset_iter()
            {
                // Text of the inline prefix is not in the line.
                if range.end <= prefix.len() && !range.is_empty() {
                    continue;
                }
                let range = range.start.max(prefix.len()) - prefix.len() + parse_from
                    ..range.end.max(prefix.len()) - prefix.len() + parse_from;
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
            if table_cell && fence_open(&line[bom..]).is_some() {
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
            if k == widths.len() {
                widths.push(0);
            }
            // The shown text is never longer than the source, so a cell that is not longer
            // than the column (in bytes, which is at least the char count) is not parsed.
            let text = &line[cell.clone()];
            if text.len() > widths[k] {
                let shown = present_with(text, 0, None, false, Context::default(), false, true);
                widths[k] = widths[k].max(shown.text.chars().count());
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
            let shown = present_with(&line[cell.clone()], at(cell.start), None, false, Context::default(), false, true);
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
        let names: Vec<_> = index.headings.iter().map(|(_, h)| h.1.as_str()).collect();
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
        assert_eq!(blocks.lines[0].after.fence, None);
        assert!(blocks.lines[1].heading.is_some());
        // A tilde fence may have a backtick in its info string.
        assert_eq!(blocks.lines[2].after.fence.map(|f| (f.marker, f.length)), Some(('~', 3)));
        assert!(blocks.lines[3].heading.is_none());
        assert_eq!(shown("```x``` more\n"), "x more\n");
    }
    #[test]
    fn indented_hash_lines_are_not_headings_and_a_byte_order_mark_is_not_indentation() {
        let blocks = index("    # comment\n   # three\n\t# tab\n");
        let names: Vec<_> = blocks.headings.iter().map(|(_, h)| h.1.as_str()).collect();
        assert_eq!(names, ["three"]);
        assert_eq!(blocks.headings.get(1), Some((1, "three")));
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
                joined += &present_in(line, 0, None, false, Start::Line(before)).text;
            }
            let inner = text.split_inclusive('\n').skip(1).collect::<Vec<_>>();
            let inner: String = inner[..inner.len() - 1].concat();
            assert_eq!(joined, format!("\n{inner}\n"), "{text:?}");
            assert_eq!(present(text, 0, None, false, false).text, joined, "{text:?}");
        }
        // Without the open marker, a bare fence line still closes the block.
        assert_eq!(present("~~~\n", 0, None, false, true).text, "\n");
        assert_eq!(present("```js\n", 0, None, false, true).text, "```js\n");
        assert_eq!(present_in("x```\n", 0, None, false, Start::Line(Context { fence: Some(UNKNOWN_FENCE), item: None })).text, "x```\n");
        // A tab makes the indentation 4 columns: not a fence.
        assert_eq!(shown("\t```js\n"), "\t```js\n");
        // A table cell is never a fence.
        assert_eq!(column_widths(["| ```js | b |"].into_iter()), [5, 3]);
        let row = present_table_row("| ```js | b |", 0, RowKind::Body, &[5, 3]);
        assert!(row.text.contains("```js"));
    }
    #[test]
    fn preview_and_block_index_agree_on_code_lines() {
        let alphabet = ["```", "~~~", "````", "`", "~", " ", "    ", "\t", "x", "# h", "- ", "> ", "1. ", "\n", "\n", "\u{FEFF}"];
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
                joined += &present_in(line, 0, None, false, Start::Line(before)).text;
            }
            assert_eq!(present(&text, 0, None, false, false).text, joined, "{text:?}");
            // An index updated after an edit is the same as a new one.
            let mut rope = Rope::from_str(&text);
            let mut updated = blocks.clone();
            let start = (seed >> 40) as usize % (rope.len_chars() + 1);
            let end = (start + (seed >> 20) as usize % 6).min(rope.len_chars());
            let inserted = alphabet[(seed >> 50) as usize % alphabet.len()];
            rope.remove(start..end);
            rope.insert(start, inserted);
            let lines = rope.char_to_line(start)..rope.char_to_line(start + inserted.chars().count()) + 1;
            updated.update_range(&rope, lines);
            let fresh = index(&rope.to_string());
            assert_eq!(updated.lines, fresh.lines, "{text:?} edited at {start}..{end} with {inserted:?}");
            assert_eq!(updated.headings, fresh.headings, "{text:?} edited at {start}..{end} with {inserted:?}");
            check_headings(&updated);
        }
    }
    /// Checks that the headings are the same as the `heading` of each line, that each query
    /// gives the same answer as a search of the lines, and that the chunks are well formed.
    fn check_headings(index: &BlockIndex) {
        let expected: Vec<(usize, u8, &str)> = (0..index.lines.len())
            .filter_map(|line| index.lines[line].heading.as_ref().map(|(level, name)| (line, *level, name.as_str())))
            .collect();
        let headings = &index.headings;
        let found: Vec<_> = headings.iter().map(|(&line, (level, name))| (line, *level, name.as_str())).collect();
        assert_eq!(found, expected);
        assert_eq!(headings.len(), expected.len());
        assert_eq!(headings.is_empty(), expected.is_empty());
        assert_eq!(headings.last(), expected.last().map(|h| h.0));
        for line in 0..=index.lines.len() {
            assert_eq!(headings.first_from(line), expected.iter().find(|h| h.0 >= line).copied(), "first from {line}");
            assert_eq!(headings.last_before(line), expected.iter().rev().find(|h| h.0 < line).copied(), "last before {line}");
            assert_eq!(headings.get(line), expected.iter().find(|h| h.0 == line).map(|h| (h.1, h.2)));
            for level in 1..=6 {
                let next = expected.iter().find(|h| h.0 > line && h.1 <= level).map(|h| h.0);
                assert_eq!(headings.next_up_to(line, level), next, "next up to H{level} after {line}");
            }
        }
        let mut previous: Option<usize> = None;
        for chunk in &headings.chunks {
            assert!(!chunk.entries.is_empty() && chunk.entries.len() <= 2 * CHUNK);
            assert_eq!(chunk.entries[0].0, 0);
            assert!(chunk.entries.windows(2).all(|pair| pair[0].0 < pair[1].0));
            assert!(previous.is_none_or(|last| last < chunk.base));
            assert_eq!(Some(chunk.top), chunk.entries.iter().map(|(_, (level, _))| *level).min());
            previous = Some(chunk.last());
        }
        assert_eq!(headings.chunks.iter().map(|c| c.entries.len()).sum::<usize>(), headings.len());
    }
    #[test]
    fn headings_stay_the_same_as_a_fresh_index_after_many_edits() {
        // Large edits add and remove many headings at once, so chunks split, join and move.
        let alphabet = ["# a\n", "## b\n", "### c\n", "###### f\n", "text\n", "\n", "```\n", "> ", "    ", "x"];
        let mut seed = 7u64;
        let mut next = |limit: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % limit.max(1)
        };
        let mut text = String::new();
        for _ in 0..600 {
            text.push_str(alphabet[next(alphabet.len())]);
        }
        let mut rope = Rope::from_str(&text);
        let mut updated = index(&text);
        let mut most_chunks = 0;
        for step in 0..400 {
            let start = next(rope.len_chars() + 1);
            let length = match next(16) {
                0 => next(rope.len_chars() + 1),
                1 => next(1200),
                _ => next(12),
            };
            let end = (start + length).min(rope.len_chars());
            let pieces = if next(8) == 0 { next(400) } else { next(4) };
            let inserted: String = (0..pieces).map(|_| alphabet[next(alphabet.len())]).collect();
            // A clone made before the edit keeps its own headings.
            let kept = updated.clone();
            let kept_text = rope.to_string();
            rope.remove(start..end);
            rope.insert(start, &inserted);
            let lines = rope.char_to_line(start)..rope.char_to_line(start + inserted.chars().count()) + 1;
            updated.update_range(&rope, lines);
            let fresh = index(&rope.to_string());
            assert_eq!(updated.lines, fresh.lines, "step {step}");
            assert_eq!(updated.headings, fresh.headings, "step {step}");
            assert_eq!(kept.headings, index(&kept_text).headings, "step {step}");
            if step % 20 == 0 {
                check_headings(&updated);
            }
            most_chunks = most_chunks.max(updated.headings.chunks.len());
        }
        check_headings(&updated);
        assert!(most_chunks > 2, "the test must cover more than two chunks");
        // Headings that stop being headings one at a time leave no chunks.
        let mut rope = Rope::from_str(&"# a\ntext\n".repeat(300));
        let mut updated = index(&rope.to_string());
        for line in (0..600).step_by(2) {
            let start = rope.line_to_char(line);
            rope.remove(start..start + 1);
            rope.insert(start, "x");
            updated.update_range(&rope, line..line + 1);
            if line % 100 == 0 {
                check_headings(&updated);
            }
        }
        assert!(updated.headings.is_empty() && updated.headings.chunks.is_empty());
        // Removing all lines at once leaves no chunks too.
        let mut rope = Rope::from_str(&"# a\ntext\n".repeat(300));
        let mut updated = index(&rope.to_string());
        rope.remove(..);
        updated.update_range(&rope, 0..1);
        assert!(updated.headings.is_empty() && updated.headings.chunks.is_empty());
    }
    #[test]
    fn later_chunks_of_a_line_are_inline_text() {
        let inside = |text: &str| present_in(text, 0, None, false, Start::Inside { code: false });
        // Block markers at the start of the chunk stay text.
        for text in ["# not a heading", "- not a list", "> not a quote", "1. not a list", "    not code", "[x]: http://y"] {
            let shown = inside(text);
            assert_eq!(shown.text, text);
            assert!(!shown.quote && shown.spans.iter().all(|s| s.style == Style::default()), "{text:?}");
        }
        // Emphasis at the start of the chunk still works, and hits map to the source.
        let shown = inside("**bold** and _it_ x\n");
        assert_eq!(shown.text, "bold and it x\n");
        assert!(shown.spans.iter().any(|s| s.style.bold && &shown.text[s.bytes.clone()] == "bold"));
        assert!(shown.spans.iter().any(|s| s.style.italic && &shown.text[s.bytes.clone()] == "it"));
        assert_eq!(shown.source_at(shown.text.find('x').unwrap()), "**bold** and _it_ ".len());
        // A chunk of a code line is code, and a fence marker in it closes nothing.
        let code = present_in("``` more", 0, None, false, Start::Inside { code: true });
        assert_eq!(code.text, "``` more");
        assert!(code.spans.iter().all(|s| s.style.code));
    }
    #[test]
    fn fences_in_list_items_and_quotes_are_code() {
        let names = |blocks: &BlockIndex| blocks.headings.iter().map(|(_, h)| h.1.clone()).collect::<Vec<_>>();
        // A fence indented to the content of a list item.
        let list = index("- step\n    ```sh\n    # install\n\n    ```\n# after\n");
        assert_eq!((1..6).map(|l| list.in_code(l)).collect::<Vec<_>>(), [false, true, true, true, false]);
        assert_eq!(names(&list), ["after"]);
        let nested = index("1. a\n   - b\n       ~~~\n       # x\n       ~~~\n");
        assert!(nested.in_code(3) && nested.in_code(4) && names(&nested).is_empty());
        // The fence ends with its list item.
        let ended = index("- a\n    ```\n    code\nb\n# h\n");
        assert!(ended.in_code(2) && !ended.in_code(3) && names(&ended) == ["h"]);
        // Without a list item, an indented fence is indented code.
        let plain = index("text\n    ```\n# h\n");
        assert!(!plain.in_code(2) && names(&plain) == ["h"]);
        let after_lazy = index("- a\nlazy\n    ```\n# h\n");
        assert!(!after_lazy.in_code(3) && names(&after_lazy) == ["h"]);
        // A fence in a quote ends at its closing fence or at the end of the quote.
        let quote = index("> ```\n> # x\n>\n> ```\n# h\n");
        assert!(quote.in_code(1) && quote.in_code(2) && quote.in_code(3) && !quote.in_code(4));
        assert_eq!(names(&quote), ["h"]);
        let short = index("> ```\n> code\nplain\n# h\n");
        assert!(short.in_code(1) && !short.in_code(2) && names(&short) == ["h"]);
        // Inside a fence, a quoted fence line is text, not the end of the fence.
        let literal = index("```\n> ```\n# x\n```\n");
        assert!(literal.in_code(2) && names(&literal).is_empty());
        // The preview draws quoted code without its quote markers, with the quote bar.
        let shown = present("> ```\n> let x;\n> ```\n", 0, None, false, false);
        assert_eq!(shown.text, "\nlet x;\n\n");
        assert!(shown.quote && shown.spans.iter().any(|s| s.style.code));
        let shown = present("- step\n    ```\n    # x\n    ```\n", 0, None, false, false);
        assert_eq!(shown.text, "- step\n\n    # x\n\n");
    }
}
