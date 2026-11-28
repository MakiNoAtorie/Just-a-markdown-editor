use crate::{
    core::{
        buffer::Document,
        config::Settings,
        markdown::{self, BlockIndex, Presentation, RowKind, Start, Style},
    },
    render::{self, CpuRenderer, Rect},
};
use cosmic_text::{
    Attrs, BidiParagraphs, Buffer, Cursor, Family, FontSystem, LayoutRun, Metrics, Motion, Shaping,
    Weight, Wrap,
};
use ropey::Rope;
use std::{collections::VecDeque, ops::Range};
use unicode_segmentation::UnicodeSegmentation;

/// The most chars that one tile of a long line holds. A line this long or shorter is one tile.
const CHUNK: usize = 512;
/// Chars that end at a cut and decide where a long line is cut (see `chunk_end`).
const CUT_WINDOW: usize = 8;
/// Chars before the cut of the first tile, kept to find that cut again after an edit.
const CUT_TAIL: usize = 16;
pub struct Tile {
    pub start: usize,
    /// The char index just after the tile.
    end: usize,
    pub y: f32,
    pub height: f32,
    pub preview: Presentation,
    pub buffer: Buffer,
    source: String,
    raw: bool,
    code: bool,
    /// Where the tile starts: at a line start, with the block state before it, or inside a line.
    from: Start,
    /// Row kind and column widths this tile was asked to draw as a table.
    table: Option<(RowKind, Vec<usize>)>,
    width: f32,
    size: f32,
    line_bytes: Vec<usize>,
}
impl Tile {
    fn display_cursor(&self, source: usize) -> Cursor {
        let byte = self.preview.byte_at(source.saturating_sub(self.start));
        let line = self
            .line_bytes
            .partition_point(|b| *b <= byte)
            .saturating_sub(1);
        Cursor::new(line, byte - self.line_bytes[line])
    }
    fn source_cursor(&self, cursor: Cursor) -> usize {
        self.start
            + self
                .preview
                .source_at(self.line_bytes.get(cursor.line).copied().unwrap_or(0) + cursor.index)
    }
    /// Caret position relative to the tile top.
    ///
    /// At a soft wrap, one index is both the end of a row and the start of the next row.
    /// The caret goes on the next row, where typed text appears. `Buffer::cursor_position`
    /// gives the first row that matches, so it is used only for the end of the last row.
    fn caret_offset(&self, source: usize) -> Option<(f32, f32)> {
        let cursor = self.display_cursor(source);
        let on_row = |run: &LayoutRun| {
            run.line_i == cursor.line
                && (run.glyphs.is_empty()
                    || run.glyphs.iter().any(|g| g.start <= cursor.index && cursor.index < g.end))
        };
        self.buffer
            .layout_runs()
            .filter(on_row)
            .find_map(|run| run.cursor_position(&cursor).map(|x| (x, run.line_top)))
            .or_else(|| self.buffer.cursor_position(&cursor))
    }
    pub fn caret(&self, source: usize) -> Option<(f32, f32)> {
        self.caret_offset(source).map(|(x, y)| (x, self.y + y))
    }
    /// True when `source` is inside this tile or at its end.
    fn holds(&self, source: usize) -> bool {
        source >= self.start && source <= self.start + self.preview.end
    }
}
/// For each char index `0..=count` of `window`, true when a grapheme cluster (a character as
/// the user sees it, for example an emoji or a letter with combining marks) starts there.
/// The start of `window` counts as a cluster start. Text after the first `count` chars is
/// context, so the cluster that ends the counted chars is seen whole.
fn grapheme_starts(window: &str, count: usize) -> Vec<bool> {
    let mut starts = vec![false; count + 1];
    starts[0] = true;
    let mut at = 0;
    for grapheme in window.graphemes(true) {
        at += grapheme.chars().count();
        if at > count {
            break;
        }
        starts[at] = true;
    }
    starts
}
/// The cluster start at or before `at`, not below `floor` and at most 32 chars back.
fn grapheme_floor(text: &Rope, at: usize, floor: usize) -> usize {
    let at = at.min(text.len_chars());
    let from = at.saturating_sub(32).max(floor.min(at));
    let window = text.slice(from..(at + 16).min(text.len_chars())).to_string();
    let starts = grapheme_starts(&window, at - from);
    (0..=at - from).rev().find(|&k| starts[k]).map_or(at, |k| from + k)
}
/// The index just after the last space or tab in the 64 chars before `at`, not below `floor`.
/// Without one, the cluster start at or before `at`. Used to start a view or a chunk at a
/// word, not inside one, and never inside a cluster.
fn after_space(text: &Rope, at: usize, floor: usize) -> usize {
    let low = at.saturating_sub(64).max(floor);
    (low..at)
        .rev()
        .find(|&i| matches!(text.char(i), ' ' | '\t') && grapheme_floor(text, i + 1, i) == i + 1)
        .map_or_else(|| grapheme_floor(text, at, floor), |i| i + 1)
}
/// FNV-1a hash of a few chars.
fn window_hash(window: &[char]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &c in window {
        hash = (hash ^ u64::from(c)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
/// Where a tile that starts at `start` ends, in a line that ends at `line_end`.
///
/// A long line is cut after a space from CHUNK / 2 to CHUNK chars after `start`: the space
/// whose CUT_WINDOW chars (the space and the chars before it) have the highest hash. The
/// choice depends on the text near the cuts, not on the distance from the line start. After
/// an insert or delete, the next tiles are cut at the same text as before, so they come from
/// the cache and only the tiles near the edit are shaped again.
fn chunk_end(text: &Rope, start: usize, line_end: usize) -> usize {
    if line_end - start <= CHUNK {
        return line_end;
    }
    // The window of the first possible cut reaches back over `start`, which is not a problem.
    let from = start + CHUNK / 2 - CUT_WINDOW;
    // A cut never splits a cluster, such as an emoji or a letter with combining marks. The
    // clusters are found from `start`, which is a cluster start. A few chars after the last
    // possible cut show if a cluster continues there.
    let window = text.slice(start..(start + CHUNK + 16).min(line_end)).to_string();
    let clusters = grapheme_starts(&window, CHUNK);
    let chars: Vec<char> = window.chars().skip(from - start).take(start + CHUNK - from).collect();
    // Each cut is given as the count of `chars` before it.
    let cuts = (CUT_WINDOW..=chars.len()).filter(|&k| clusters[from - start + k]);
    let score = |&k: &usize| window_hash(&chars[k - CUT_WINDOW..k]);
    let cut = cuts
        .clone()
        .filter(|&k| matches!(chars[k - 1], ' ' | '\t'))
        .max_by_key(score)
        // No space, for example CJK text or a long URL: cut after any cluster.
        .or_else(|| cuts.max_by_key(score))
        // One cluster longer than the window: cut after any char.
        .unwrap_or(chars.len());
    from + cut
}
/// The chars just before `end`, but not before `start`.
fn cut_tail(text: &Rope, start: usize, end: usize) -> String {
    text.slice(end.saturating_sub(CUT_TAIL).max(start)..end).to_string()
}
/// The char index just after line `line` of `text`, including its line break.
fn end_of_line(text: &Rope, line: usize) -> usize {
    if line + 1 < text.len_lines() {
        text.line_to_char(line + 1)
    } else {
        text.len_chars()
    }
}
/// Where the view top goes after a change from `before` to `after` that changed the lines
/// `changed` (counted in `after`). A top above the change stays. A top after the change moves
/// with the text. A top in the changed lines keeps its line and column, clamped to the line.
fn top_after_edit(before: &Rope, after: &Rope, changed: Range<usize>, top: usize) -> usize {
    let top = top.min(before.len_chars());
    let line = before.char_to_line(top);
    let column = top - before.line_to_char(line);
    let delta = after.len_lines() as isize - before.len_lines() as isize;
    // The line where the change ends, counted in `before`. The text after the change is the
    // same in both, so the lines after this one only move by `delta`.
    let last = (changed.end as isize - 1 - delta).max(0) as usize;
    if line >= changed.start && line > last {
        let line = ((line as isize + delta).max(0) as usize).min(after.len_lines() - 1);
        return (after.line_to_char(line) + column).min(end_of_line(after, line));
    }
    if line >= changed.start && line == last {
        // In the line where the change ends, a top after the change keeps the text after it.
        let rest = end_of_line(before, line) - top;
        let new_line = ((line as isize + delta).max(0) as usize).min(after.len_lines() - 1);
        let new_end = end_of_line(after, new_line);
        let start = new_end.saturating_sub(rest).max(after.line_to_char(new_line));
        // The compare is bounded, so a long line does not make an undo slow.
        let same = rest <= 4096
            && new_end - start == rest
            && before.slice(top..top + rest) == after.slice(start..new_end);
        if same {
            return start;
        }
    }
    let line = line.min(after.len_lines() - 1);
    let start = after.line_to_char(line);
    grapheme_floor(after, (start + column).min(end_of_line(after, line)), start)
}
/// The end of the first tile when `top` is in a long line, with what is needed to find it again.
/// Scrolling and editing keep it, so the line is cut at the same places and the text below
/// `top` does not move.
#[derive(Clone, Default)]
struct Cut {
    top: usize,
    end: usize,
    /// Text length when the cut was made.
    len: usize,
    /// The chars before `end`.
    tail: String,
}
impl Cut {
    fn new(text: &Rope, top: usize, end: usize) -> Self {
        // The tiles can be from the frame before an edit that made the text shorter.
        let end = end.min(text.len_chars()).max(top);
        Self {
            top,
            end,
            len: text.len_chars(),
            tail: cut_tail(text, top, end),
        }
    }
    /// The end of the first tile for `top`, if this cut is for `top` and its text is still there.
    /// An edit before the cut moves it by the change in text length.
    fn find(&self, text: &Rope, top: usize, line_end: usize) -> Option<usize> {
        if self.top != top {
            return None;
        }
        let moved = self
            .end
            .checked_add_signed(text.len_chars() as isize - self.len as isize);
        // A CRLF can follow the longest cut. A tile that grew by typing gets cut again, and so
        // does a cut that a typed combining mark made part of a cluster.
        let limit = line_end.min(top + CHUNK + 2);
        [Some(self.end), moved].into_iter().flatten().find(|&end| {
            end > top
                && end <= limit
                && cut_tail(text, top, end) == self.tail
                && grapheme_floor(text, end, top) == end
        })
    }
}
/// Lines walked up from a table row to find the start of its table. In a longer table, the
/// rows further down are drawn as source.
const TABLE_WALK: usize = 20_000;
/// Body rows that set the column widths. Later rows use the same widths, so the columns do
/// not change while scrolling. A later cell that is wider makes its row longer.
const WIDTH_ROWS: usize = 1000;
/// The run of pipe lines (a table, or lines that are not one) around the lines asked about.
struct TableScan {
    /// Revision, text length and block index generation at scan time. A streamed chunk adds
    /// text without a new revision, and a block index can arrive for a revision already seen.
    key: (u64, usize, u64),
    /// Lines known to be in the run: from its first line to the last line asked about.
    rows: Range<usize>,
    /// The next line to look at for the delimiter; `usize::MAX` when the run start is unknown.
    searched: usize,
    /// Header line, delimiter line and column widths.
    found: Option<(usize, usize, Vec<usize>)>,
}
/// True when `line` can be a table row: a short line with a `|` that is not code.
fn pipe_line(doc: &Document, blocks: &BlockIndex, line: usize) -> bool {
    if line >= doc.text.len_lines() {
        return false;
    }
    let text = doc.text.line(line);
    text.len_chars() <= CHUNK && !blocks.code_style(line) && text.chars().any(|c| c == '|')
}
/// Column widths from the header and the first WIDTH_ROWS body rows of a table.
fn table_widths(doc: &Document, blocks: &BlockIndex, delimiter: usize) -> Vec<usize> {
    let body = (delimiter + 1..).take(WIDTH_ROWS).take_while(|&l| pipe_line(doc, blocks, l));
    let rows: Vec<String> = std::iter::once(delimiter - 1)
        .chain(body)
        .map(|l| doc.text.line(l).to_string())
        .collect();
    markdown::column_widths(rows.iter().map(String::as_str))
}
/// What fill depends on for row starts. When it changes, rows start at other places.
#[derive(Clone, PartialEq)]
struct LayoutKey {
    width: u32,
    size: f32,
    fonts: (String, String),
    markers: bool,
}
#[derive(Default)]
pub struct EditorView {
    pub top: usize,
    pub tiles: Vec<Tile>,
    pub rect: Option<Rect>,
    cache: VecDeque<Tile>,
    table: Option<TableScan>,
    desired_x: Option<i32>,
    /// Cursor and revision after the last Up/Down.
    vertical: Option<(usize, u64)>,
    palette: render::theme::Palette,
    /// Earlier values of `top`, each with the cut of its first tile.
    history: Vec<Cut>,
    /// Top, revision and text length after the last scroll; `history` is valid only while all match.
    scrolled: (usize, u64, usize),
    /// The cut of the first tile for `top`.
    cut: Cut,
    /// Sorted char ranges to tint, e.g. every match of the find bar.
    pub highlights: Vec<(usize, usize)>,
    /// Scroll the caret into view on the next layout, when the tiles match the text.
    reveal: bool,
    /// The layout settings of the last fill.
    layout_key: Option<LayoutKey>,
    /// How far typewriter mode moved the tiles down from where `fill` put them. `fill` resets it.
    shift: f32,
    /// Height of the note title band above the first line, 0 for no title. The band shows
    /// only while the view starts at the top of the text, so it scrolls away with line 0.
    pub band: f32,
    /// The band height that the last `fill` put above the tiles: `band` at the top, else 0.
    shown_band: f32,
    /// Do not paint the caret, because the title has the keyboard focus.
    pub caret_hidden: bool,
}
fn attrs<'a>(style: Style, size: f32, settings: &'a Settings) -> Attrs<'a> {
    let palette = render::theme::Palette::new(settings.light(), settings.accent_color());
    let color = render::theme::color(if style.dim {
        palette.muted
    } else if style.link {
        palette.accent
    } else {
        palette.text
    });
    Attrs::new()
        .family(Family::Name(if style.code || style.mono {
            &settings.code_font
        } else {
            &settings.editor_font
        }))
        .weight(if style.bold {
            Weight::BOLD
        } else {
            Weight::NORMAL
        })
        .style(if style.italic {
            cosmic_text::Style::Italic
        } else {
            cosmic_text::Style::Normal
        })
        .color(color)
        .metadata(
            usize::from(style.code)
                | usize::from(style.strike) << 1
                | usize::from(style.link) << 2
                | usize::from(style.border) << 3,
        )
        .metrics(Metrics::new(
            if style.heading > 0 {
                size * (1.5 - style.heading as f32 * 0.06)
            } else {
                size
            },
            size * 1.65,
        ))
}
fn shape(preview: &Presentation, wrap: Wrap, width: f32, settings: &Settings, fonts: &mut FontSystem) -> Buffer {
    let mut buffer = Buffer::new_empty(Metrics::new(settings.font_size, settings.font_size * 1.65));
    buffer.set_size(Some(width), None);
    buffer.set_wrap(wrap);
    buffer.set_rich_text(
        preview.spans.iter().map(|span| {
            (
                &preview.text[span.bytes.clone()],
                attrs(span.style, settings.font_size, settings),
            )
        }),
        &attrs(Style::default(), settings.font_size, settings),
        Shaping::Advanced,
        None,
    );
    buffer.shape_until_scroll(fonts, false);
    buffer
}
/// Line start bytes split like `set_rich_text` (also at U+001C etc.); a trailing separator adds an end entry.
fn line_starts(text: &str) -> Vec<usize> {
    let base = text.as_ptr() as usize;
    let mut starts = vec![0];
    let mut end = 0;
    for (i, line) in BidiParagraphs::new(text).enumerate() {
        let start = line.as_ptr() as usize - base;
        if i > 0 {
            starts.push(start);
        }
        end = start + line.len();
    }
    if end < text.len() {
        starts.push(text.len());
    }
    starts
}
impl EditorView {
    /// How `line` should be drawn if it belongs to a pipe table: its role and the column widths.
    ///
    /// The run of pipe lines is found once, by walking up from the first line asked about, and
    /// is then extended down as later lines are asked about. So the header, the widths and the
    /// last row of a long table stay the same while the view scrolls through it.
    fn table_row(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        line: usize,
    ) -> Option<(RowKind, Vec<usize>)> {
        let pipes = |l: usize| pipe_line(doc, blocks, l);
        if !pipes(line) {
            return None;
        }
        let key = (doc.revision, doc.text.len_chars(), blocks.generation());
        let known = self.table.as_ref().is_some_and(|t| {
            t.key == key
                && t.rows.start <= line
                && (line < t.rows.end
                    || (line - t.rows.end < TABLE_WALK && (t.rows.end..line).all(pipes)))
        });
        if !known {
            let mut first = line;
            while first > 0 && line - first < TABLE_WALK && pipes(first - 1) {
                first -= 1;
            }
            // When the walk stops before the run start, the header is not known.
            let complete = first == 0 || !pipes(first - 1);
            self.table = Some(TableScan {
                key,
                rows: first..line + 1,
                searched: if complete { first + 1 } else { usize::MAX },
                found: None,
            });
        }
        let scan = self.table.as_mut()?;
        scan.rows.end = scan.rows.end.max(line + 1);
        // The first delimiter line of the run (not its first line) makes the line above it the
        // header. It is looked for down to the line after `line`, which can be the delimiter.
        while scan.found.is_none() && scan.searched <= line + 1 && pipes(scan.searched) {
            let delimiter = scan.searched;
            if markdown::is_delimiter(&doc.text.line(delimiter).to_string()) {
                let widths = table_widths(doc, blocks, delimiter);
                scan.found = Some((delimiter - 1, delimiter, widths));
            }
            scan.searched += 1;
        }
        let (header, delimiter, widths) = scan.found.as_ref()?;
        let kind = match line {
            l if l < *header => return None,
            l if l == *header => RowKind::Header,
            l if l == *delimiter => RowKind::Delimiter,
            l if !pipes(l + 1) => RowKind::Last,
            _ => RowKind::Body,
        };
        Some((kind, widths.clone()))
    }
    /// Drops the cached layout, for example after a settings change. The scroll state stays,
    /// so the view does not move; `fill` drops it when the width or the fonts changed.
    pub fn clear_cache(&mut self) {
        self.tiles.clear();
        self.cache.clear();
        self.table = None;
    }
    /// Drops the cached layout and every state that belongs to the old text. Called when the
    /// Document is replaced, for example by a reload. A new Document starts again at
    /// revision 0, so revision keys alone cannot see the change.
    pub fn reset(&mut self) {
        self.clear_cache();
        self.forget_rows();
    }
    /// Called when the font database changed. The font names stay the same, but the rows can
    /// start at other places, so the next fill drops the row starts like after a font change.
    pub fn fonts_changed(&mut self) {
        self.layout_key = None;
    }
    /// Drops the state that depends on where rows start.
    fn forget_rows(&mut self) {
        self.history.clear();
        self.cut = Cut::default();
        self.vertical = None;
        self.desired_x = None;
    }
    /// Keeps `top` on the same text after an undo, a redo or a reload. `before` is the text
    /// before the change, and `changed` the changed lines in the new text (`Document::changed`).
    pub fn follow_edit(&mut self, before: &Rope, after: &Rope, changed: Range<usize>) {
        self.top = top_after_edit(before, after, changed, self.top);
    }
    /// The tile that draws the caret for `cursor`.
    /// A caret at a tile boundary is also at the end of the previous tile. The later tile wins:
    /// at a line start the previous tile has no row for it, and in a long line split into chunks
    /// the caret goes to the start of the next chunk, like at a soft wrap.
    fn caret_tile(&self, cursor: usize) -> Option<usize> {
        self.tiles
            .iter()
            .rposition(|t| t.holds(cursor) && t.caret_offset(cursor).is_some())
    }
    pub(crate) fn caret(&self, cursor: usize) -> Option<(f32, f32)> {
        self.tiles[self.caret_tile(cursor)?].caret(cursor)
    }
    pub fn layout(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        rect: Rect,
    ) {
        self.fill(doc, blocks, settings, fonts, rect);
        if std::mem::take(&mut self.reveal) {
            // Typewriter mode also needs this: it can only center a caret that is in the tiles.
            self.reveal_caret(doc, blocks, settings, fonts, rect);
        }
        if !settings.typewriter {
            return;
        }
        let middle = rect.height as f32 * 0.5;
        let row = settings.font_size * 1.65;
        // Move `top` so the caret sits near the middle and the pane stays full; passes are bounded.
        for _ in 0..3 {
            let Some((_, y)) = self.caret(doc.cursor) else {
                break;
            };
            // At the top of the text, the first scroll also takes away the title band. A
            // caret that the band alone holds below the middle stays at the top of the text,
            // so no text above the view is hidden by a blank strip.
            let rows = ((y - self.shown_band - middle) / row) as i32;
            let top = self.top;
            if rows != 0 {
                self.scroll(doc, rows);
            }
            if self.top == top {
                break;
            }
            self.fill(doc, blocks, settings, fonts, rect);
        }
        if let Some((_, y)) = self.caret(doc.cursor) {
            let shift = middle - y;
            for tile in &mut self.tiles {
                tile.y += shift;
            }
            self.shift = shift;
        }
    }
    /// Lays out tiles from `top` until the pane is full.
    fn fill(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        rect: Rect,
    ) {
        self.fill_to(doc, blocks, settings, fonts, rect, None);
    }
    /// Lays out tiles from `top`: until the pane is full, or with `stop`, until the tiles reach
    /// that char index. Returns the height of the tiles.
    fn fill_to(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        rect: Rect,
        stop: Option<usize>,
    ) -> f32 {
        self.palette =
            render::theme::Palette::new(settings.light(), settings.accent_color());
        self.rect = Some(rect);
        let key = LayoutKey {
            width: rect.width,
            size: settings.font_size,
            fonts: (settings.editor_font.clone(), settings.code_font.clone()),
            markers: settings.show_markers,
        };
        if self.layout_key.as_ref() != Some(&key) {
            // Rows now start at other places, so the earlier row starts are of no use. The
            // long-line cut depends only on the text, so it stays.
            self.history.clear();
            self.vertical = None;
            self.desired_x = None;
            self.layout_key = Some(key);
        }
        self.cache.extend(self.tiles.drain(..));
        self.shift = 0.;
        let cursor_line = doc.text.char_to_line(doc.cursor);
        let top = self.top.min(doc.text.len_chars());
        self.shown_band = if top == 0 { self.band } else { 0. };
        // In a pane lower than the title band, the rows below the band are still laid out,
        // so Down can move the caret there.
        let bottom = match stop {
            Some(_) => f32::INFINITY,
            None => (rect.height as f32).max(self.shown_band) + settings.font_size * 2.0,
        };
        let stop = stop.unwrap_or(usize::MAX);
        let mut start = top;
        let mut y = self.shown_band;
        while y < bottom && start < stop {
            let line = doc.text.char_to_line(start);
            let line_start = doc.text.line_to_char(line);
            let line_end = if line + 1 < doc.text.len_lines() {
                doc.text.line_to_char(line + 1)
            } else {
                doc.text.len_chars()
            };
            // In the middle of a long line, the first tile ends where it ended before. A cut
            // made from `top` would move the cuts below it, and the text there would jump.
            let kept = (start == top && start > line_start)
                .then(|| self.cut.find(&doc.text, top, line_end))
                .flatten();
            let mut end = kept.unwrap_or_else(|| chunk_end(&doc.text, start, line_end));
            // Keep the line break with the text: a tile of only "\n" or "\r\n" draws an empty row.
            if doc.text.slice(end..line_end).chars().all(|c| matches!(c, '\r' | '\n')) {
                end = line_end;
            }
            let source = doc.text.slice(start..end).to_string();
            let raw = settings.show_markers || line == cursor_line;
            // A later chunk of a fence line is code too.
            let code = blocks.in_code(line) || (start > line_start && blocks.code_style(line));
            // Only a tile that starts a line has block markers, and the state before it.
            let from = if start == line_start {
                Start::Line(blocks.lines.get(line).map(|block| block.before).unwrap_or_default())
            } else {
                Start::Inside { code }
            };
            let width = rect.width as f32;
            let row = if !raw && !code && start == line_start && end == line_end {
                self.table_row(doc, blocks, line)
            } else {
                None
            };
            let cached = self.cache.iter().position(|tile| {
                tile.source == source
                    && tile.raw == raw
                    && tile.code == code
                    && tile.from == from
                    && tile.table == row
                    && tile.width == width
                    && tile.size == settings.font_size
            });
            let mut tile = if let Some(index) = cached {
                self.cache.remove(index).unwrap()
            } else {
                let flowing = |fonts: &mut FontSystem| {
                    let cursor = if raw { Some(0) } else { None };
                    let preview = markdown::present_in(&source, 0, cursor, settings.show_markers, from);
                    let buffer = shape(&preview, Wrap::WordOrGlyph, width, settings, fonts);
                    (preview, buffer)
                };
                // A table wider than the pane would wrap into a mess, so it stays plain source.
                let (preview, buffer) = match &row {
                    Some((kind, widths)) => {
                        let grid = markdown::present_table_row(&source, 0, *kind, widths);
                        let buffer = shape(&grid, Wrap::None, width, settings, fonts);
                        let widest = buffer.layout_runs().map(|run| run.line_w).fold(0., f32::max);
                        if widest <= width { (grid, buffer) } else { flowing(fonts) }
                    }
                    None => flowing(fonts),
                };
                let mut height = buffer
                    .layout_runs()
                    .map(|run| run.line_top + run.line_height)
                    .last()
                    .unwrap_or(settings.font_size * 1.65);
                // Non-ASCII CRLF text gets an extra empty row; that newline belongs to the next tile.
                if source.ends_with('\n')
                    && buffer.lines.len() > 1
                    && buffer.lines.last().is_some_and(|line| line.text().is_empty())
                {
                    height -= settings.font_size * 1.65;
                }
                let line_bytes = line_starts(&preview.text);
                Tile {
                    start,
                    end,
                    y,
                    height,
                    preview,
                    buffer,
                    source,
                    raw,
                    code,
                    from,
                    table: row,
                    width,
                    size: settings.font_size,
                    line_bytes,
                }
            };
            tile.start = start;
            tile.end = end;
            tile.y = y;
            if tile.preview.row == Some(RowKind::Delimiter) {
                // The header rule takes a sliver, not a blank line.
                tile.height = 3.;
                y += 3.;
            } else {
                y += tile.height.max(settings.font_size * 1.65);
            }
            // A final newline opens an empty last line; it needs its own tile to hold the caret.
            let last_line_open = start < end && doc.text.char(end - 1) == '\n';
            self.tiles.push(tile);
            if end == doc.text.len_chars() && !last_line_open {
                break;
            }
            start = end;
        }
        if let Some(first) = self.tiles.first() {
            self.cut = Cut::new(&doc.text, top, first.end);
        }
        while self.cache.len() > 128 {
            self.cache.pop_front();
        }
        y - self.shown_band
    }
    /// The top of the title band relative to the view rect, or None when the band is not
    /// shown. Typewriter mode moves the band with the text.
    pub fn title_top(&self) -> Option<f32> {
        (self.shown_band > 0.).then(|| self.tiles.first().map_or(self.shown_band, |t| t.y) - self.shown_band)
    }
    /// The band height above the first tile in the last layout, 0 when it is not shown.
    pub fn shown_band(&self) -> f32 {
        self.shown_band
    }
    /// True when the title band is shown and the caret is on the first row of the text, so
    /// Up goes to the title.
    pub fn caret_below_title(&self, cursor: usize) -> bool {
        self.shown_band > 0.
            && self.caret_tile(cursor) == Some(0)
            && self.tiles[0].caret_offset(cursor).is_some_and(|(_, y)| y < 1.)
    }
    pub fn paint(&mut self, doc: &Document, fonts: &mut FontSystem, renderer: &mut CpuRenderer) {
        let Some(rect) = self.rect else {
            return;
        };
        renderer.fill(
            Rect {
                x: rect.x - 8,
                width: rect.width + 8,
                ..rect
            },
            self.palette.background,
        );
        let selection = doc.selection();
        let caret_tile = self.caret_tile(doc.cursor);
        for (index, tile) in self.tiles.iter_mut().enumerate() {
            if tile.code {
                renderer.fill(
                    Rect {
                        x: rect.x,
                        y: rect.y + tile.y as i32,
                        width: rect.width,
                        height: tile.height.ceil() as u32,
                    }
                    .intersect(rect),
                    self.palette.code,
                );
            }
            if tile.preview.quote {
                renderer.fill(
                    Rect {
                        x: rect.x - 8,
                        y: rect.y + tile.y as i32,
                        width: 3,
                        height: tile.height.ceil() as u32,
                    }
                    .intersect(Rect {
                        x: rect.x - 8,
                        width: rect.width + 8,
                        ..rect
                    }),
                    self.palette.accent,
                );
            }
            if !tile.preview.rules.is_empty() && !tile.raw {
                renderer.fill(
                    Rect {
                        x: rect.x,
                        y: rect.y + tile.y as i32 + (tile.size * 0.75) as i32,
                        width: rect.width,
                        height: 1,
                    }
                    .intersect(rect),
                    self.palette.muted,
                );
            }
            let delimiter = tile.preview.row == Some(RowKind::Delimiter);
            let mut edges: Option<(f32, f32)> = None;
            for run in tile.buffer.layout_runs() {
                let y = rect.y + (tile.y + run.line_top) as i32;
                if y >= rect.y + rect.height as i32 {
                    break;
                }
                for glyph in run.glyphs {
                    if glyph.metadata & 8 != 0 {
                        let x = glyph.x + glyph.w / 2.;
                        edges = Some(edges.map_or((x, x), |(a, b)| (a.min(x), b.max(x))));
                        renderer.fill(
                            Rect {
                                x: rect.x + x as i32,
                                y: rect.y + tile.y as i32,
                                width: 1,
                                height: tile.height.ceil() as u32,
                            }
                            .intersect(rect),
                            self.palette.muted,
                        );
                        continue;
                    }
                    if delimiter {
                        continue;
                    }
                    let byte = tile.line_bytes[run.line_i] + glyph.start;
                    let source = tile.start + tile.preview.source_at(byte);
                    let color = if selection.contains(&source) {
                        Some(self.palette.selection)
                    } else if {
                        let at = self.highlights.partition_point(|(start, _)| *start <= source);
                        at > 0 && source < self.highlights[at - 1].1
                    } {
                        Some(render::theme::mix(self.palette.background, self.palette.accent, 0.38))
                    } else if glyph.metadata & 1 != 0 {
                        Some(self.palette.code)
                    } else {
                        None
                    };
                    if let Some(color) = color {
                        renderer.fill(
                            Rect {
                                x: rect.x + glyph.x as i32,
                                y,
                                width: glyph.w.ceil() as u32 + 1,
                                height: run.line_height.ceil() as u32,
                            }
                            .intersect(rect),
                            color,
                        );
                    }
                    if glyph.metadata & 2 != 0 {
                        renderer.fill(
                            Rect {
                                x: rect.x + glyph.x as i32,
                                y: y + (run.line_height * 0.5) as i32,
                                width: glyph.w.ceil() as u32,
                                height: 1,
                            }
                            .intersect(rect),
                            self.palette.muted,
                        );
                    }
                    if glyph.metadata & 4 != 0 {
                        renderer.fill(
                            Rect {
                                x: rect.x + glyph.x as i32,
                                y: y + (run.line_height * 0.85) as i32,
                                width: glyph.w.ceil() as u32,
                                height: 1,
                            }
                            .intersect(rect),
                            self.palette.accent,
                        );
                    }
                }
            }
            if let (Some(kind), Some((left, right))) = (tile.preview.row, edges) {
                let bottom = tile.y + tile.height.ceil() - 1.;
                let lines = match kind {
                    RowKind::Header => [tile.y, tile.y],
                    RowKind::Delimiter => [tile.y, bottom],
                    _ => [bottom, bottom],
                };
                for y in lines {
                    renderer.fill(
                        Rect {
                            x: rect.x + left as i32,
                            y: rect.y + y as i32,
                            width: (right - left) as u32 + 1,
                            height: 1,
                        }
                        .intersect(rect),
                        self.palette.muted,
                    );
                }
            }
            renderer.text(
                fonts,
                &mut tile.buffer,
                rect.x,
                rect.y + tile.y as i32,
                rect,
            );
            if caret_tile == Some(index) && !self.caret_hidden {
                if let Some((x, y)) = tile.caret_offset(doc.cursor) {
                    let y = rect.y + tile.y as i32 + y as i32;
                    if y < rect.y + rect.height as i32 {
                        renderer.fill(
                            Rect {
                                x: rect.x + x as i32,
                                y,
                                width: 2,
                                height: tile.size.ceil() as u32 + 5,
                            }
                            .intersect(rect),
                            self.palette.accent,
                        );
                    }
                }
            }
        }
    }
    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        let rect = self.rect?;
        let local_y = y - rect.y as f32;
        let tile = self
            .tiles
            .iter()
            .find(|tile| local_y < tile.y + tile.height)
            .or_else(|| self.tiles.last())?;
        tile.buffer
            .hit(x - rect.x as f32, local_y - tile.y)
            .map(|cursor| tile.source_cursor(cursor))
    }
    pub fn checkbox_at(&self, x: f32, y: f32) -> Option<(usize, bool)> {
        let source = self.hit(x, y)?;
        for tile in &self.tiles {
            for (_, index, checked) in &tile.preview.tasks {
                if (tile.start + index.saturating_sub(1)..=tile.start + index + 1).contains(&source)
                {
                    return Some((tile.start + index, *checked));
                }
            }
        }
        None
    }
    pub fn motion(
        &mut self,
        doc: &mut Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        motion: Motion,
        extend: bool,
    ) {
        let Some(rect) = self.rect else {
            return;
        };
        let down = matches!(motion, Motion::Down | Motion::PageDown);
        // The column sticks only across consecutive vertical moves.
        if self.vertical != Some((doc.cursor, doc.revision)) {
            self.desired_x = None;
        }
        // The first scroll is one row, so the text does not jump. A later one is larger, because
        // a row can be shorter than a line (a table rule) or the scroll up can be short.
        let mut step = 1;
        for attempt in 0..3 {
            let position = self.caret(doc.cursor);
            if let Some((x, y)) = position {
                // Aim 1 px past the caret row so short rows like a table rule (3 px) are not skipped.
                let row_end = self
                    .tiles
                    .iter()
                    .find(|t| t.y <= y && y < t.y + t.height)
                    .map_or(f32::INFINITY, |t| t.y + t.height);
                let target_y = if down { (y + settings.font_size * 1.65).min(row_end) + 1. } else { y - 1. };
                let desired_x = *self.desired_x.get_or_insert(x as i32);
                let shown = target_y < rect.height as f32;
                // When a scroll did not bring the target row into the pane, a target in the
                // laid-out rows below it is used. This happens in a pane lower than two rows,
                // or than the title band and one row. The next layout scrolls to the caret.
                let laid_out = attempt > 0 && self.tiles.last().is_some_and(|t| target_y < t.y + t.height);
                if target_y >= 0. && (shown || laid_out) {
                    if let Some(source) =
                        self.hit(rect.x as f32 + desired_x as f32, rect.y as f32 + target_y)
                    {
                        doc.select(source, extend);
                    }
                    if !shown {
                        self.ensure_cursor();
                    }
                    self.vertical = Some((doc.cursor, doc.revision));
                    return;
                }
            }
            if attempt < 2 {
                if position.is_none() {
                    // The caret is off screen: show it first, then move from it.
                    self.ensure_cursor();
                } else {
                    self.scroll(doc, if down { step } else { -step });
                    step = 4;
                }
                self.layout(doc, blocks, settings, fonts, rect);
            }
        }
        doc.select(if down { doc.text.len_chars() } else { 0 }, extend);
        self.vertical = Some((doc.cursor, doc.revision));
    }
    /// PageDown and PageUp: scrolls by the pane height less one row, and keeps the caret on the
    /// same row of the pane, in the same column. When the view cannot move, the caret goes to
    /// the start or the end of the text.
    pub fn page(
        &mut self,
        doc: &mut Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        down: bool,
        extend: bool,
    ) {
        let Some(rect) = self.rect else {
            return;
        };
        // The column sticks across consecutive vertical moves.
        if self.vertical != Some((doc.cursor, doc.revision)) {
            self.desired_x = None;
        }
        self.layout(doc, blocks, settings, fonts, rect);
        // Typewriter mode moves the tiles. Paging works on the rows as `fill` lays them out, so
        // the caret y is taken in that space, and the next layout centers the caret again.
        let shown = |(_, y): (f32, f32)| (0. ..rect.height as f32).contains(&(y - self.shift));
        if !self.caret(doc.cursor).is_some_and(shown) {
            // The caret is off screen: show it first, then page from it.
            self.ensure_cursor();
            self.layout(doc, blocks, settings, fonts, rect);
        }
        let Some((x, y)) = self.caret(doc.cursor) else {
            return;
        };
        let y = y - self.shift;
        let x = *self.desired_x.get_or_insert(x as i32);
        let row = settings.font_size * 1.65;
        let page = (rect.height as f32 - row).max(row);
        let top = self.top;
        if down {
            // The last row that starts within a page below the top becomes the top row. The
            // title band above the text goes away with the first row, so it counts too.
            let rows = self.rows();
            let room = page - self.shown_band;
            let within = rows.iter().skip(1).take_while(|&&(.., row_y)| row_y <= room + 0.5);
            self.scroll(doc, within.count().max(1) as i32);
        } else {
            self.page_up(doc, blocks, settings, fonts, rect, page);
        }
        if self.top == top {
            doc.select(if down { doc.text.len_chars() } else { 0 }, extend);
        } else {
            // No typewriter centering here: the caret row must stay where it is.
            self.fill(doc, blocks, settings, fonts, rect);
            if let Some(source) = self.hit(rect.x as f32 + x as f32, rect.y as f32 + y + 1.) {
                doc.select(source, extend);
            }
        }
        self.vertical = Some((doc.cursor, doc.revision));
    }
    /// Moves `top` up by the rows that fit in `page` pixels. The text above the view is laid
    /// out from a line start, so the new top is a real row start, like the scroll history has.
    fn page_up(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        rect: Rect,
        page: f32,
    ) {
        let top = self.top.min(doc.text.len_chars());
        if top == 0 {
            return;
        }
        // Each line is at least one row, so this many lines hold a page of rows.
        let lines = (page / (settings.font_size * 1.65)).ceil() as usize + 1;
        let line = doc.text.char_to_line(top);
        let mut from = doc.text.line_to_char(line.saturating_sub(lines));
        // In a long line, start at a word in it, so only about a page of text is laid out.
        let budget = lines * CHUNK;
        if top - from > budget {
            from = after_space(&doc.text, top - budget, from);
        }
        let (old_top, old_cut) = (self.top, self.cut.clone());
        self.top = from;
        let height = self.fill_to(doc, blocks, settings, fonts, rect, Some(top));
        let rows = self.rows();
        let top_y = rows.iter().find(|r| r.0 >= top).map_or(height, |r| r.2);
        let above = rows.iter().filter(|r| r.0 < top);
        // The highest row that is at most a page above the old top, or else the row just above.
        // At the start of the text the title band comes back and takes room too.
        let band = |r: &(usize, usize, f32)| if r.0 == 0 { self.band } else { 0. };
        let target = above.clone().find(|r| top_y - r.2 + band(r) <= page + 0.5).or_else(|| above.last());
        match target.copied() {
            Some((start, end, _)) => {
                self.top = start;
                self.cut = Cut::new(&doc.text, start, end);
                self.history.clear();
                self.scrolled = (start, doc.revision, doc.text.len_chars());
            }
            None => {
                self.top = old_top;
                self.cut = old_cut;
            }
        }
    }
    /// The rows of the tiles in order: the char index where each starts, the end of its tile,
    /// and its top relative to the first tile.
    fn rows(&self) -> Vec<(usize, usize, f32)> {
        let first_y = self.tiles.first().map_or(0., |t| t.y);
        let mut rows = Vec::new();
        for tile in &self.tiles {
            for run in tile.buffer.layout_runs() {
                let byte = tile.line_bytes[run.line_i] + run.glyphs.first().map_or(0, |g| g.start);
                let start = if run.line_top == 0. {
                    tile.start
                } else {
                    tile.start + tile.preview.source_at(byte)
                };
                rows.push((start, tile.end, tile.y + run.line_top - first_y));
            }
        }
        // An empty last row of a tile starts where the next tile starts; keep the next tile.
        rows.sort_unstable_by_key(|&(start, end, _)| (start, std::cmp::Reverse(end)));
        rows.dedup_by_key(|&mut (start, ..)| start);
        rows
    }
    /// The count of rows in the tiles that are above the row at `y` (in view coordinates).
    fn rows_above(&self, y: f32) -> usize {
        let first_y = self.tiles.first().map_or(0., |t| t.y);
        self.rows().iter().filter(|&&(.., row_y)| first_y + row_y < y - 0.5).count()
    }
    pub fn scroll(&mut self, doc: &Document, rows: i32) {
        let len = doc.text.len_chars();
        // `top` can be past the end: the text got shorter, or a restored file is still loading.
        self.top = self.top.min(len);
        if self.scrolled != (self.top, doc.revision, len) {
            self.history.clear();
        }
        if rows > 0 {
            // Row starts, each with the end of its tile. The next fill ends the first tile
            // there, so a long line keeps its cuts and the rows below the new top stay.
            // The tiles can be from the frame before an edit that made the text shorter.
            let starts = self.rows().into_iter().skip(1).take(rows as usize);
            for (start, end, _) in starts.filter(|&(start, ..)| start <= len) {
                let cut = std::mem::replace(&mut self.cut, Cut::new(&doc.text, start, end));
                // A cut for another top (the app moved `top`) is not kept.
                let top = self.top;
                self.history.push(if cut.top == top { cut } else { Cut { top, ..Cut::default() } });
                self.top = start;
            }
            if self.history.len() > 4096 {
                self.history.drain(..2048);
            }
        } else if !self.history.is_empty() {
            for _ in 0..-rows {
                if let Some(cut) = self.history.pop() {
                    self.top = cut.top.min(len);
                    self.cut = cut;
                }
            }
        } else if rows < 0 {
            let line = doc.text.char_to_line(self.top);
            let start = doc.text.line_to_char(line);
            if self.top > start + CHUNK {
                // Deep in a long line the row starts above `top` are not known. Step back about
                // 70 chars per row and start at a word, so the first row does not start mid-word.
                let back = self.top.saturating_sub(rows.unsigned_abs() as usize * 70).max(start);
                self.top = after_space(&doc.text, back, start);
            } else if self.top > start {
                // The line start is the only known row start above `top`. Starting there
                // keeps the wrap of the paragraph as it is.
                self.top = start;
            } else {
                self.top = doc.text.line_to_char(line.saturating_sub(rows.unsigned_abs() as usize));
            }
        }
        self.scrolled = (self.top, doc.revision, len);
    }
    /// Asks the next layout to scroll the caret into view; the current tiles may predate the edit.
    pub fn ensure_cursor(&mut self) {
        self.reveal = true;
    }
    /// Scrolls as little as possible to show the caret row, so the text does not jump.
    fn reveal_caret(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        rect: Rect,
    ) {
        let row = settings.font_size * 1.65;
        let height = rect.height as f32;
        let screen = (height / row).max(1.) as usize;
        // `top` can be past the end after an edit that made the text shorter.
        self.top = self.top.min(doc.text.len_chars());
        let line = doc.text.char_to_line(doc.cursor);
        let last_line = |view: &Self| view.tiles.last().map_or(line, |t| doc.text.char_to_line(t.start));
        let above = doc.cursor < self.top;
        let far_below = self.caret(doc.cursor).is_none() && line > last_line(self) + screen;
        if above || far_below {
            let top_line = doc.text.char_to_line(self.top);
            // A move of one screen or less keeps the caret row at the top edge; a longer jump
            // leaves a third of the screen above the caret for context.
            let context = if above && top_line - line <= screen { 0 } else { screen / 3 };
            let line_start = doc.text.line_to_char(line);
            self.top = if doc.cursor - line_start > CHUNK {
                after_space(&doc.text, doc.cursor.saturating_sub(160), line_start)
            } else {
                doc.text.line_to_char(line.saturating_sub(context))
            };
            self.fill(doc, blocks, settings, fonts, rect);
        }
        // The caret is below the view: scroll down only by the rows it is hidden.
        for _ in 0..8 {
            // The rows above the caret row, which a scroll can take away. A caret below the
            // tiles has no limit.
            let (bottom, above) = match self.caret(doc.cursor) {
                Some((_, y)) => (y + row, self.rows_above(y)),
                None => match self.tiles.last() {
                    Some(last) => {
                        let gap = line.saturating_sub(last_line(self)) as f32;
                        (last.y + last.height.max(row) + gap * row, usize::MAX)
                    }
                    None => return,
                },
            };
            // A pane lower than the title band and one row cuts the caret row. Scrolling
            // past the caret row would hide the caret, so the cut row stays.
            if bottom <= height || above == 0 {
                return;
            }
            let before = self.top;
            // The title band goes away with the first row, so fewer rows are needed.
            let hidden = bottom - height - self.shown_band;
            let rows = ((hidden / row).ceil().max(1.) as usize).min(above);
            self.scroll(doc, rows as i32);
            if self.top == before {
                return;
            }
            self.fill(doc, blocks, settings, fonts, rect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ropey::Rope;
    thread_local! {
        static FONTS: std::cell::RefCell<FontSystem> = std::cell::RefCell::new(FontSystem::new());
    }
    fn kinds(text: &str, cursor: usize, width: u32, markers: bool) -> Vec<Option<RowKind>> {
        let mut doc = Document::new(Rope::from_str(text));
        doc.select(cursor.min(doc.text.len_chars()), false);
        let mut blocks = BlockIndex::default();
        blocks.update(&doc.text, 0);
        let mut settings = Settings::default();
        settings.show_markers = markers;
        let mut view = EditorView::default();
        let rect = Rect { x: 0, y: 0, width, height: 4000 };
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        // Painting and hit-testing every tile must not panic either.
        view.hit(10., 10.);
        view.tiles.iter().map(|t| t.preview.row).collect()
    }
    #[test]
    fn tables_get_header_rule_body_and_last_rows() {
        use RowKind::*;
        let table = "intro\n\n| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\nafter\n";
        let cursor = table.len() - 2;
        let expect = vec![None, None, Some(Header), Some(Delimiter), Some(Body), Some(Last), None, None];
        assert_eq!(&kinds(table, cursor, 800, false)[..8], &expect[..]);
        // The same table in a CRLF file, and with no newline at the very end.
        let crlf = table.replace('\n', "\r\n");
        assert_eq!(&kinds(&crlf, crlf.len() - 2, 800, false)[..8], &expect[..]);
        let bare = "| a | b |\n|---|---|\n| 1 | 2 |";
        assert_eq!(kinds(bare, bare.len(), 800, false), [Some(Header), Some(Delimiter), None]);
        assert_eq!(kinds(bare, 0, 800, false), [None, Some(Delimiter), Some(Last)]);
    }
    #[test]
    fn tables_fall_back_to_source_when_they_cannot_be_drawn() {
        let table = "| a | b |\n|---|---|\n| 1 | 2 |\n\nx";
        let source = table.len() - 1;
        // Too narrow, markers shown, or inside a code fence: plain source, never a grid.
        assert!(kinds(table, source, 40, false).iter().all(Option::is_none));
        assert!(kinds(table, source, 800, true).iter().all(Option::is_none));
        let fenced = "```\n| a | b |\n|---|---|\n| 1 | 2 |\n```\nx";
        assert!(kinds(fenced, fenced.len(), 800, false).iter().all(Option::is_none));
        // A header with no delimiter row, or a delimiter with no header, is not a table.
        assert!(kinds("a | b\nc | d\nx", 12, 800, false).iter().all(Option::is_none));
        assert!(kinds("|---|---|\n| 1 | 2 |\nx", 19, 800, false).iter().all(Option::is_none));
    }
    #[test]
    fn long_tables_and_every_cursor_position_lay_out() {
        let mut big = String::from("| name | n |\n|---|---|\n");
        for i in 0..700 {
            big.push_str(&format!("| row {i} | {i} |\n"));
        }
        for cursor in [0, 30, big.len() / 2, big.len() - 1] {
            let k = kinds(&big, cursor, 800, false);
            assert!(k.len() > 10);
        }
        let small = "| é | 漢 |\r\n|:-:|--:|\r\n| `x` | **y** |\r\n\r\n|\r\n||\r\n|||\r\n";
        for cursor in 0..=small.chars().count() {
            kinds(small, cursor, 300, false);
        }
    }
    #[test]
    fn enter_scrolls_only_when_the_caret_leaves_the_view() {
        let settings = Settings::default();
        let row = settings.font_size * 1.65;
        let rect = Rect { x: 0, y: 0, width: 800, height: (row * 10.) as u32 };
        let mut blocks = BlockIndex::default();
        let mut view = EditorView::default();
        let mut enter = |doc: &mut Document, view: &mut EditorView, fonts: &mut FontSystem| {
            view.layout(doc, &blocks, &settings, fonts, rect);
            doc.enter();
            blocks.update(&doc.text, 0);
            view.ensure_cursor();
            view.layout(doc, &blocks, &settings, fonts, rect);
        };
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            // Enter in an empty file keeps the first line in view.
            let mut doc = Document::default();
            enter(&mut doc, &mut view, fonts);
            assert_eq!(view.top, 0);
            // Enter on the last visible line scrolls by about one row, not a screen.
            let text: String = (0..9).map(|i| format!("line {i}\n")).collect::<String>() + "last";
            let mut doc = Document::new(Rope::from_str(&text));
            doc.select(doc.text.len_chars(), false);
            for _ in 0..3 {
                enter(&mut doc, &mut view, fonts);
            }
            let first = doc.text.char_to_line(view.top);
            assert!((2..=4).contains(&first), "first visible line is {first}");
            let (_, y) = view.caret(doc.cursor).unwrap();
            assert!(y + row <= rect.height as f32);
        });
    }
    #[test]
    fn up_and_down_visit_the_table_rule_line() {
        let text = "| a | b |\n|---|---|\n| 1 | 2 |\nx";
        let mut doc = Document::new(Rope::from_str(text));
        let mut blocks = BlockIndex::default();
        blocks.update(&doc.text, 0);
        let settings = Settings::default();
        let mut view = EditorView::default();
        let rect = Rect { x: 0, y: 0, width: 800, height: 600 };
        let mut lines = Vec::new();
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            for motion in [Motion::Down, Motion::Down, Motion::Up, Motion::Up] {
                view.layout(&doc, &blocks, &settings, fonts, rect);
                view.motion(&mut doc, &blocks, &settings, fonts, motion, false);
                lines.push(doc.text.char_to_line(doc.cursor));
            }
        });
        assert_eq!(lines, [1, 2, 1, 0]);
    }
    #[test]
    fn separators_and_crlf_lay_out_one_row_per_line() {
        // cosmic-text breaks at U+001C and U+2029 too, and adds an empty row after a non-ASCII CRLF line.
        let text = "é\r\na\u{1c}b\u{2029}c\r\nend";
        let mut doc = Document::new(Rope::from_str(text));
        doc.select(doc.text.len_chars(), false);
        let mut blocks = BlockIndex::default();
        blocks.update(&doc.text, 0);
        let settings = Settings::default();
        let mut view = EditorView::default();
        let rect = Rect { x: 0, y: 0, width: 800, height: 600 };
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        let row = settings.font_size * 1.65;
        assert!(view.tiles[0].height <= row + 0.5, "{}", view.tiles[0].height);
        assert_eq!(view.hit(1., view.tiles[0].height - 1.), Some(0));
        view.scroll(&doc, 1);
        view.scroll(&doc, -1);
        assert_eq!(view.top, 0);
    }
    /// A view of `text` for an 800 x 600 pane, with the cursor at `cursor`.
    fn view_of(text: &str, cursor: usize) -> (Document, BlockIndex, Settings, EditorView, Rect) {
        let mut doc = Document::new(Rope::from_str(text));
        doc.select(cursor, false);
        let mut blocks = BlockIndex::default();
        blocks.update_range(&doc.text, 0..doc.text.len_lines());
        let rect = Rect { x: 0, y: 0, width: 800, height: 600 };
        (doc, blocks, Settings::default(), EditorView::default(), rect)
    }
    fn numbered_lines(count: usize) -> String {
        (0..count).map(|i| format!("line {i} some text here\n")).collect()
    }
    #[test]
    fn select_all_and_delete_after_scrolling_does_not_panic() {
        let (mut doc, blocks, settings, mut view, rect) = view_of(&numbered_lines(2000), 30010);
        view.top = 30000;
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            doc.anchor = 0;
            doc.cursor = doc.text.len_chars();
            doc.insert("");
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
        });
        assert_eq!(view.top, 0);
    }
    #[test]
    fn replace_all_that_shortens_the_text_does_not_panic() {
        let text = numbered_lines(2000);
        let (mut doc, blocks, settings, mut view, rect) = view_of(&text, text.len() - 10);
        view.top = text.len() - 300;
        let shorter = text.replace(" some text here", "");
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            // Replace All replaces the whole text and puts the cursor at the new end.
            doc.replace_rope(0..doc.text.len_chars(), Rope::from_str(&shorter));
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
        });
        assert!(view.top <= doc.text.len_chars());
        assert!(view.caret(doc.cursor).is_some());
    }
    #[test]
    fn a_restored_top_waits_for_the_text_and_scrolling_while_loading_does_not_panic() {
        let text = numbered_lines(2000);
        let saved_top = text.len() / 2;
        let (mut doc, blocks, settings, mut view, rect) = view_of("", 0);
        view.top = saved_top;
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            // Frames drawn before the text arrives must keep the restored position.
            view.layout(&doc, &blocks, &settings, fonts, rect);
            doc.append_loaded(Rope::from_str(&text[..1000]));
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.top, saved_top);
            doc.append_loaded(Rope::from_str(&text[1000..]));
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.tiles[0].start, saved_top);
            // Wheel, PageUp and Up/Down while the text is shorter than `top`.
            let (mut doc, blocks, settings, mut view, rect) = view_of(&text[..1000], 0);
            view.top = saved_top;
            view.scroll(&doc, -3);
            assert!(view.top <= doc.text.len_chars());
            view.top = saved_top;
            view.scroll(&doc, -18);
            view.top = saved_top;
            view.layout(&doc, &blocks, &settings, fonts, rect);
            view.motion(&mut doc, &blocks, &settings, fonts, Motion::Down, false);
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
        });
    }
    #[test]
    fn scroll_down_with_tiles_from_a_longer_text_keeps_top_in_the_text() {
        let text = numbered_lines(200);
        let (mut doc, blocks, settings, mut view, rect) = view_of(&text, 0);
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        doc.anchor = 0;
        doc.cursor = doc.text.len_chars();
        doc.insert("x");
        // PageDown before the next frame uses the tiles of the old text.
        view.scroll(&doc, 18);
        assert!(view.top <= doc.text.len_chars());
    }
    #[test]
    fn a_new_document_or_a_streamed_chunk_gets_a_new_table_scan() {
        use RowKind::*;
        let first = "| a | b |\n|---|---|\n| 1 | 2 |\n\nx";
        let (doc, blocks, settings, mut view, rect) = view_of(first, first.len());
        let kinds = |view: &EditorView| view.tiles.iter().map(|t| t.preview.row).collect::<Vec<_>>();
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(kinds(&view)[..3], [Some(Header), Some(Delimiter), Some(Last)]);
            // A reload makes a new Document with the same length and revision 0.
            let second = "| a | b |\n| 1 | 2 |\n|---|---|\n\nx";
            let (doc, blocks, ..) = view_of(second, second.len());
            view.clear_cache();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(kinds(&view)[..3], [None, Some(Header), Some(Delimiter)]);
            // A file that streams in: the delimiter arrives in a later chunk.
            let (mut doc, mut blocks, settings, mut view, rect) = view_of("x\n| a | b |\n", 0);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            doc.append_loaded(Rope::from_str("|---|---|\n| 1 | 2 |\n"));
            blocks.update_range(&doc.text, 0..doc.text.len_lines());
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(kinds(&view)[..4], [None, Some(Header), Some(Delimiter), Some(Last)]);
        });
    }
    #[test]
    fn typewriter_mode_scrolls_to_a_caret_that_jumps_off_screen() {
        let (mut doc, blocks, mut settings, mut view, rect) = view_of(&numbered_lines(2000), 0);
        settings.typewriter = true;
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            // Ctrl+End
            doc.select(doc.text.len_chars() - 5, false);
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
        });
        let (_, y) = view.caret(doc.cursor).expect("the caret is in view");
        assert!((0. ..rect.height as f32).contains(&y), "caret y is {y}");
    }
    #[test]
    fn typewriter_up_in_a_long_paragraph_keeps_the_caret_centered() {
        let paragraph = "word ".repeat(100) + "\n";
        let text = numbered_lines(30) + &paragraph + &numbered_lines(30);
        let para = numbered_lines(30).len();
        for width in [200, 300, 800] {
            let (mut doc, blocks, mut settings, mut view, mut rect) = view_of(&text, para + 480);
            settings.typewriter = true;
            rect.width = width;
            FONTS.with(|fonts| {
                let fonts = &mut fonts.borrow_mut();
                view.ensure_cursor();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                doc.insert("x");
                view.layout(&doc, &blocks, &settings, fonts, rect);
                for step in 0..25 {
                    view.motion(&mut doc, &blocks, &settings, fonts, Motion::Up, false);
                    view.ensure_cursor();
                    view.layout(&doc, &blocks, &settings, fonts, rect);
                    let y = view.caret(doc.cursor).map(|(_, y)| y);
                    let centered = y.is_some_and(|y| (y - 300.).abs() < 40.);
                    assert!(centered, "width {width} step {step} y {y:?}");
                }
            });
        }
    }
    #[test]
    fn down_on_the_last_visible_row_scrolls_one_row() {
        let (mut doc, blocks, settings, mut view, mut rect) = view_of(&numbered_lines(100), 0);
        let row = settings.font_size * 1.65;
        rect.height = (row * 10.) as u32;
        let line_9 = doc.text.line_to_char(9);
        doc.select(line_9, false);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            view.motion(&mut doc, &blocks, &settings, fonts, Motion::Down, false);
        });
        assert_eq!(doc.text.char_to_line(doc.cursor), 10);
        assert_eq!(doc.text.char_to_line(view.top), 1);
    }
    #[test]
    fn the_caret_at_a_soft_wrap_is_drawn_at_the_start_of_the_next_row() {
        // cosmic-text drops the space at a wrap between words, so the problem shows only when a
        // row breaks inside a word: a long word or URL, or CJK text.
        let text = "abcdefghij".repeat(10) + "\nend";
        let (doc, blocks, settings, mut view, mut rect) = view_of(&text, text.len());
        rect.width = 300;
        let row = settings.font_size * 1.65;
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        assert!(view.tiles[0].height > row * 2., "the word wraps");
        // A click at the left edge of the second row gives the index that ends the first row.
        let start = view.hit(1., row * 1.5).unwrap();
        assert!(start > 0 && start < 100);
        let (x, y) = view.caret(start).unwrap();
        assert!((y - row).abs() < 0.5 && x < 2., "caret at ({x}, {y})");
    }
    #[test]
    fn long_lines_are_cut_after_a_space_and_show_one_caret() {
        let text = "abcdefghi ".repeat(120);
        let (doc, blocks, settings, mut view, mut rect) = view_of(&text, 0);
        rect.width = 20000;
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        assert!(view.tiles.len() >= 3);
        let first = &view.tiles[0];
        assert!(first.source.len() <= CHUNK && first.source.ends_with(' '), "{:?}", first.source);
        // The boundary index is the end of tile 0 and the start of tile 1: only tile 1 shows it.
        let boundary = view.tiles[1].start;
        assert_eq!(boundary, first.source.chars().count());
        assert_eq!(view.caret_tile(boundary), Some(1));
        assert_eq!(view.caret(boundary).map(|(_, y)| y), Some(view.tiles[1].y));
    }
    #[test]
    fn scroll_up_without_history_starts_at_a_row_start() {
        let paragraph = "word ".repeat(80) + "\n";
        let text = numbered_lines(3) + &paragraph + &numbered_lines(40);
        let (mut doc, blocks, settings, mut view, mut rect) = view_of(&text, 0);
        rect.width = 300;
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            // Scroll into the paragraph, then edit, which drops the scroll history.
            view.scroll(&doc, 6);
            let paragraph_start = doc.text.line_to_char(3);
            assert!(view.top > paragraph_start);
            doc.select(doc.text.len_chars(), false);
            doc.insert("x");
            view.scroll(&doc, -1);
            assert_eq!(view.top, paragraph_start);
            // Deep in a line longer than one chunk, the new top is a word start.
            let long = "word ".repeat(400);
            let (doc, ..) = view_of(&long, 0);
            view.top = 1502;
            view.scroll(&doc, -1);
            assert!(view.top < 1502 && long[..view.top].ends_with(' '), "top is {}", view.top);
        });
    }
    /// One long line of words that does not repeat, so equal tiles cannot match by chance.
    fn long_line(words: usize) -> String {
        let mut state = 7_u64;
        let mut text = String::new();
        for i in 0..words {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let word = ["a", "word", "longer", "**bold**", "`code`", "é漢字"][(state >> 61) as usize % 6];
            text.push_str(&format!("{word}{i} "));
        }
        text
    }
    /// The tiles cover the text from `top` without gaps, and no tile is too long.
    fn assert_tiles_cover(view: &EditorView, doc: &Document) {
        let mut at = view.top;
        for tile in &view.tiles {
            assert_eq!(tile.start, at);
            assert_eq!(tile.end - tile.start, tile.source.chars().count());
            assert_eq!(doc.text.slice(tile.start..tile.end), tile.source.as_str());
            assert!(tile.end - tile.start <= CHUNK + 2, "{} chars", tile.end - tile.start);
            // A CRLF stays in one tile, and a line break never gets a tile of its own.
            let split = tile.end < doc.text.len_chars()
                && doc.text.char(tile.end - 1) == '\r'
                && doc.text.char(tile.end) == '\n';
            assert!(!split);
            let line_start = doc.text.line_to_char(doc.text.char_to_line(tile.start));
            assert!(tile.start == line_start || !matches!(tile.source.as_str(), "\n" | "\r\n"));
            at = tile.end;
        }
    }
    fn sources(view: &EditorView) -> Vec<(usize, String)> {
        view.tiles.iter().map(|t| (t.start, t.source.clone())).collect()
    }
    #[test]
    fn an_edit_in_a_long_line_shapes_only_the_tiles_near_it() {
        let text = long_line(4000);
        for (width, edit) in [(800, 10), (800, 1), (800, 2), (2400, 1), (2400, 2)] {
            let (mut doc, blocks, settings, mut view, mut rect) = view_of(&text, 10);
            rect.width = width;
            FONTS.with(|fonts| {
                let fonts = &mut fonts.borrow_mut();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert!(view.tiles.len() >= 6);
                // Type in the first tile, type at the first cut, delete across the second cut.
                let boundary = view.tiles[edit % 10].start;
                match edit {
                    10 => doc.insert("x"),
                    1 => {
                        doc.select(boundary, false);
                        doc.insert("y");
                    }
                    _ => {
                        doc.select(boundary - 3, false);
                        doc.select(boundary + 3, true);
                        doc.insert("");
                    }
                }
                let before: Vec<String> = view.tiles.iter().map(|t| t.source.clone()).collect();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert_tiles_cover(&view, &doc);
                // The last tile is new when the view now shows more or less text.
                let shown = &view.tiles[..view.tiles.len() - 1];
                let changed = shown.iter().filter(|t| !before.contains(&t.source)).count();
                assert!(changed <= 2, "width {width}, edit {edit}: {changed} of {} tiles changed", shown.len());
            });
        }
    }
    #[test]
    fn scrolling_a_long_line_keeps_its_cuts() {
        let text = long_line(4000) + "\r\nend\r\n";
        let (doc, blocks, settings, mut view, rect) = view_of(&text, 0);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            let mut frames = vec![sources(&view)];
            for _ in 0..40 {
                view.scroll(&doc, 3);
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert_tiles_cover(&view, &doc);
                // Every tile after the new first one starts where a tile started before.
                let old: Vec<usize> = frames.last().unwrap().iter().map(|(start, _)| *start).collect();
                for (start, _) in &sources(&view)[1..] {
                    assert!(old.contains(start) || *start > *old.last().unwrap());
                }
                frames.push(sources(&view));
            }
            // Scrolling back up shows the same tiles as on the way down.
            frames.pop();
            while let Some(frame) = frames.pop() {
                view.scroll(&doc, -3);
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert_eq!(sources(&view), frame);
            }
            assert_eq!(view.top, 0);
        });
    }
    #[test]
    fn typing_after_scrolling_into_a_long_line_keeps_the_text_below() {
        let text = long_line(4000);
        let (mut doc, blocks, settings, mut view, rect) = view_of(&text, 0);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            view.scroll(&doc, 5);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert!(view.top > 0 && view.tiles.len() >= 3);
            let below: Vec<usize> = view.tiles[1..].iter().map(|t| t.start).collect();
            doc.select(view.top + 5, false);
            for typed in ["a", "b", " ", "c"] {
                doc.insert(typed);
                view.ensure_cursor();
                view.layout(&doc, &blocks, &settings, fonts, rect);
            }
            assert_tiles_cover(&view, &doc);
            let moved: Vec<usize> = view.tiles[1..].iter().map(|t| t.start - 4).collect();
            // The last tile can change when the view shows more or less text.
            assert!(moved.len() + 1 >= below.len());
            assert_eq!(moved[..below.len() - 1], below[..below.len() - 1]);
        });
    }
    #[test]
    fn a_crlf_after_a_long_line_stays_with_it() {
        for length in 500..530 {
            for word in ["a ", "é "] {
                let text = word.repeat(length / 2) + "\r\nnext\r\n";
                let (doc, blocks, settings, mut view, mut rect) = view_of(&text, 0);
                rect.width = 20000;
                FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
                assert_tiles_cover(&view, &doc);
                assert!(view.tiles.len() <= 4, "{length}: {} tiles", view.tiles.len());
            }
        }
    }
    #[test]
    fn a_long_line_with_no_spaces_is_cut_by_its_text() {
        let text: String = (0..3000).map(|i| char::from_u32(0x4e00 + (i * 7919) % 20000).unwrap()).collect();
        let (mut doc, blocks, settings, mut view, rect) = view_of(&text, 3);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            let before: Vec<String> = view.tiles.iter().map(|t| t.source.clone()).collect();
            doc.insert("字");
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_tiles_cover(&view, &doc);
            let shown = &view.tiles[..view.tiles.len() - 1];
            assert!(shown.iter().filter(|t| !before.contains(&t.source)).count() <= 2);
            // The caret at the end of the text is drawn.
            doc.select(doc.text.len_chars(), false);
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert!(view.caret(doc.cursor).is_some());
        });
    }
    #[test]
    fn later_chunks_of_a_long_line_are_inline_text() {
        // Every cut is after a space, and each space is followed by a block marker.
        let tokens = ["#", "-", ">", "1.", "+"];
        let long: String = (0..700).map(|i| format!("{} ", tokens[i % tokens.len()])).collect();
        let text = format!("x {long}\nend");
        let (doc, blocks, settings, mut view, mut rect) = view_of(&text, text.chars().count());
        rect.width = 20000;
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        assert!(view.tiles.len() >= 4);
        for tile in view.tiles.iter().filter(|t| t.from != Start::Line(Default::default())) {
            // The markers stay as text: no heading, list layout or quote bar.
            // The parser drops the spaces at the end of a line.
            assert_eq!(tile.preview.text.trim_end(), tile.source.trim_end(), "{:?}", tile.source);
            assert!(!tile.preview.quote);
            assert!(tile.preview.spans.iter().all(|s| s.style.heading == 0 && !s.style.dim));
        }
    }
    /// The char indexes where grapheme clusters start in `text`.
    fn cluster_starts(text: &str) -> Vec<usize> {
        let mut at = 0;
        let mut starts = vec![0];
        for grapheme in text.graphemes(true) {
            at += grapheme.chars().count();
            starts.push(at);
        }
        starts
    }
    #[test]
    fn long_lines_are_never_cut_inside_a_cluster() {
        let lines = [
            "e\u{301}".repeat(700),
            "👨‍👩‍👧‍👦".repeat(200),
            // A combining mark after a space joins the space.
            "a \u{301}".repeat(500),
            format!("x{}", "🇩🇪".repeat(500)),
            "한국어 텍스트 ".repeat(150),
        ];
        for line in lines {
            let text = format!("{line}\r\nend");
            let (mut doc, blocks, settings, mut view, rect) = view_of(&text, 0);
            FONTS.with(|fonts| {
                let fonts = &mut fonts.borrow_mut();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert!(view.tiles.len() >= 3, "{line:.20}");
                let starts = cluster_starts(&text);
                for tile in &view.tiles {
                    assert!(starts.contains(&tile.start), "{line:.20}: cut at {}", tile.start);
                }
                // A combining mark typed just after a cut makes the cut part of a cluster.
                let cut = view.tiles[1].start;
                doc.select(cut, false);
                doc.insert("\u{301}");
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert_tiles_cover(&view, &doc);
                let starts = cluster_starts(&doc.text.to_string());
                for tile in &view.tiles {
                    assert!(starts.contains(&tile.start), "{line:.20}: cut at {} after typing", tile.start);
                }
            });
        }
    }
    /// The row kind and widths of each tile of `text` with the view top at `top_line`.
    fn table_rows(text: &str, top_line: usize, blocks: &BlockIndex) -> Vec<Option<(RowKind, Vec<usize>)>> {
        let (doc, _, settings, mut view, rect) = view_of(text, text.len());
        view.top = doc.text.line_to_char(top_line);
        FONTS.with(|fonts| view.layout(&doc, blocks, &settings, &mut fonts.borrow_mut(), rect));
        view.tiles.iter().map(|t| t.table.clone()).collect()
    }
    #[test]
    fn a_long_table_keeps_its_rows_and_widths_while_scrolling() {
        use RowKind::*;
        let mut text = String::from("intro\n\n| name | n |\n|---|---|\n");
        for i in 0..1500 {
            text.push_str(&format!("| row {i} | {i} |\n"));
        }
        text.push_str("\nend");
        let (doc, blocks, ..) = view_of(&text, 0);
        let widths = table_rows(&text, 2, &blocks)[0].clone().unwrap().1;
        assert_eq!(table_rows(&text, 2, &blocks)[..2], [Some((Header, widths.clone())), Some((Delimiter, widths.clone()))]);
        // Rows far from the header are still body rows, with the same widths.
        for top in [400, 900, 1300] {
            let rows = table_rows(&text, top, &blocks);
            assert!(rows.iter().all(|r| r == &Some((Body, widths.clone()))), "top line {top}");
        }
        // Only the real last row gets the bottom rule.
        let last = doc.text.len_lines() - 3;
        let rows = table_rows(&text, last - 5, &blocks);
        assert_eq!(rows[3..6], [Some((Body, widths.clone())), Some((Body, widths.clone())), Some((Last, widths))]);
        assert_eq!(rows[6], None);
    }
    #[test]
    fn a_block_index_for_the_same_revision_gets_a_new_table_scan() {
        // Before the index arrives, the fence line looks like a body row and widens column 1.
        let text = "| a | b |\n|---|---|\n```|x\n| 1234567 | 2 |\n```\nend";
        let (doc, blocks, settings, mut view, rect) = view_of(text, text.len());
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &BlockIndex::default(), &settings, fonts, rect);
            assert_eq!(view.tiles[0].table, Some((RowKind::Header, vec![7, 3])));
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.tiles[0].table, Some((RowKind::Header, vec![3, 3])));
        });
    }
    #[test]
    fn a_settings_change_keeps_the_scroll_history() {
        let paragraph = "word ".repeat(80) + "\n";
        let text = paragraph.repeat(40);
        let (doc, blocks, settings, mut view, mut rect) = view_of(&text, 0);
        rect.width = 300;
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            view.scroll(&doc, 3);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            let middle = view.top;
            view.scroll(&doc, 3);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            // A theme change, for example: the cached layout goes, the scroll position stays.
            view.clear_cache();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            view.scroll(&doc, -3);
            assert_eq!(view.top, middle);
            // A new width makes other rows, so the history of row starts goes.
            view.scroll(&doc, 3);
            rect.width = 500;
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert!(view.history.is_empty());
            // New fonts with the same names make other rows too.
            view.layout(&doc, &blocks, &settings, fonts, rect);
            view.scroll(&doc, 3);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert!(!view.history.is_empty());
            view.fonts_changed();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert!(view.history.is_empty());
            // A reload resets everything.
            view.scroll(&doc, 3);
            view.reset();
            assert!(view.history.is_empty() && view.tiles.is_empty());
        });
    }
    /// The line and column of the caret.
    fn line_column(doc: &Document) -> (usize, usize) {
        let line = doc.text.char_to_line(doc.cursor);
        (line, doc.cursor - doc.text.line_to_char(line))
    }
    #[test]
    fn page_down_and_up_move_by_the_pane_height_and_keep_the_caret_row_and_column() {
        // Line 12 is short, so the column is clamped there and comes back on line 21.
        let text: String = (0..100)
            .map(|i| if i == 12 { "x\n".to_string() } else { format!("line {i:03} some text\n") })
            .collect();
        let (mut doc, blocks, settings, mut view, mut rect) = view_of(&text, 0);
        let row = settings.font_size * 1.65;
        rect.height = (row * 10.) as u32;
        doc.select(doc.text.line_to_char(3) + 10, false);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            let mut page = |doc: &mut Document, view: &mut EditorView, down: bool| {
                view.page(doc, &blocks, &settings, fonts, down, false);
                view.layout(doc, &blocks, &settings, fonts, rect);
                (doc.text.char_to_line(view.top), line_column(doc))
            };
            // 10 rows in the pane: a page is 9 rows.
            assert_eq!(page(&mut doc, &mut view, true), (9, (12, 1)));
            assert_eq!(page(&mut doc, &mut view, true), (18, (21, 10)));
            assert_eq!(page(&mut doc, &mut view, false), (9, (12, 1)));
            assert_eq!(page(&mut doc, &mut view, false), (0, (3, 10)));
            // At the start, PageUp moves the caret to the start of the text.
            assert_eq!(page(&mut doc, &mut view, false), (0, (0, 0)));
        });
    }
    #[test]
    fn page_up_after_page_down_shows_the_same_rows_in_wrapped_text() {
        let text: String = (0..60).map(|i| format!("{i} {}\n", "word ".repeat(10 + i % 7 * 9))).collect();
        let (mut doc, blocks, settings, mut view, mut rect) = view_of(&text, 0);
        rect.width = 300;
        rect.height = 400;
        doc.select(30, false);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            let mut tops = vec![(view.top, doc.cursor)];
            for _ in 0..4 {
                view.page(&mut doc, &blocks, &settings, fonts, true, false);
                view.layout(&doc, &blocks, &settings, fonts, rect);
                tops.push((view.top, doc.cursor));
            }
            for expected in tops.iter().rev().skip(1) {
                view.page(&mut doc, &blocks, &settings, fonts, false, false);
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert_eq!((view.top, doc.cursor), *expected);
            }
            // At the end, PageDown moves the caret to the end of the text.
            for _ in 0..200 {
                view.page(&mut doc, &blocks, &settings, fonts, true, false);
                view.layout(&doc, &blocks, &settings, fonts, rect);
            }
            assert_eq!(doc.cursor, doc.text.len_chars());
        });
    }
    #[test]
    fn typewriter_page_keeps_the_caret_row_of_the_unshifted_layout() {
        let wrapped: String =
            (0..80).map(|i| format!("{i} {}\n", "word ".repeat(10 + i % 7 * 9))).collect();
        let cases = [
            ("plain", numbered_lines(200), 800, 10.4),
            ("plain tall", numbered_lines(200), 800, 11.7),
            ("plain short", numbered_lines(200), 800, 9.6),
            ("wrapped", wrapped.clone(), 300, 10.4),
            ("wrapped tall", wrapped, 300, 13.6),
        ];
        for (name, text, width, rows) in cases {
            let (mut doc, blocks, mut settings, mut view, mut rect) = view_of(&text, 0);
            settings.typewriter = true;
            let row = settings.font_size * 1.65;
            // A height that is not a whole number of rows, so the middle is inside a row.
            rect.width = width;
            rect.height = (row * rows) as u32;
            doc.select(doc.text.line_to_char(30) + 3, false);
            FONTS.with(|fonts| {
                let fonts = &mut fonts.borrow_mut();
                view.ensure_cursor();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                let middle = rect.height as f32 / 2.;
                for step in 0..12 {
                    let down = step < 6;
                    let (_, before) = view.caret(doc.cursor).expect("the caret is in view");
                    let (shift, top, cursor) = (view.shift, view.top, doc.cursor);
                    view.page(&mut doc, &blocks, &settings, fonts, down, false);
                    assert_ne!(view.top, top, "{name} step {step}: the view did not move");
                    // Before the next layout, the caret is on the row it had in the fill.
                    let (_, after) = view.caret(doc.cursor).expect("the caret is in the tiles");
                    assert!(
                        (after - (before - shift)).abs() < 0.5,
                        "{name} step {step}: caret y {after}, expected {}",
                        before - shift
                    );
                    assert_ne!(doc.cursor, cursor);
                    view.layout(&doc, &blocks, &settings, fonts, rect);
                    let (_, y) = view.caret(doc.cursor).expect("the caret is in view");
                    assert!((y - middle).abs() < 0.5, "{name} step {step}: caret y {y}");
                }
            });
        }
    }
    #[test]
    fn typewriter_page_moves_the_caret_by_the_rows_the_view_moved() {
        // The pane heights put the middle at other places inside a row.
        for rows in [8.5, 9.6, 10.4, 11.7, 12.3, 13.1, 14.9] {
            let (mut doc, blocks, mut settings, mut view, mut rect) =
                view_of(&numbered_lines(200), 0);
            settings.typewriter = true;
            rect.height = (settings.font_size * 1.65 * rows) as u32;
            doc.select(doc.text.line_to_char(30), false);
            FONTS.with(|fonts| {
                let fonts = &mut fonts.borrow_mut();
                view.ensure_cursor();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                for down in [true, true, true, false, false, false] {
                    let line = |view: &EditorView, doc: &Document| {
                        (doc.text.char_to_line(view.top), doc.text.char_to_line(doc.cursor))
                    };
                    let (top, caret) = line(&view, &doc);
                    view.page(&mut doc, &blocks, &settings, fonts, down, false);
                    let (new_top, new_caret) = line(&view, &doc);
                    assert_eq!(
                        new_caret as i64 - caret as i64,
                        new_top as i64 - top as i64,
                        "{rows} rows, down {down}"
                    );
                    view.layout(&doc, &blocks, &settings, fonts, rect);
                }
            });
        }
    }
    #[test]
    fn the_view_top_follows_the_text_after_an_undo() {
        let base: String = (0..20).map(|i| format!("line {i} foo\n")).collect();
        let at = |text: &Rope, top: usize| text.slice(top..(top + 6).min(text.len_chars())).to_string();
        let top_line = 10;
        // Each edit is made, then undone; the view top was set while the edit was in place.
        let edits: [(&str, fn(&mut Document)); 6] = [
            ("lines inserted above", |d| d.replace(5..5, "x\ny\nz\n")),
            ("lines deleted above", |d| {
                let (a, b) = (d.text.line_to_char(2), d.text.line_to_char(5));
                d.replace(a..b, "");
            }),
            ("text after the top", |d| {
                let end = d.text.len_chars() - 3;
                d.replace(end..end, "tail\n");
            }),
            ("replace all", |d| {
                let text = d.text.to_string().replace("foo", "barbaz");
                d.replace(0..d.text.len_chars(), &text);
            }),
            ("start of the top line", |d| {
                let start = d.text.line_to_char(10);
                d.replace(start..start + 4, "LINE IS LONGER");
            }),
            ("joined with the top line", |d| {
                let end = d.text.line_to_char(10) - 1;
                d.replace(end..end + 1, " ");
            }),
        ];
        for (name, edit) in edits {
            let mut doc = Document::new(Rope::from_str(&base));
            edit(&mut doc);
            let mut view = EditorView::default();
            // The top at a line start, as after scrolling, and in a line, as in a wrapped one.
            for column in [0, 5] {
                let line = top_line.min(doc.text.len_lines() - 1);
                view.top = doc.text.line_to_char(line) + column;
                let (edited, shown) = (doc.text.clone(), at(&doc.text, view.top));
                doc.undo();
                view.follow_edit(&edited, &doc.text, doc.changed.clone());
                let new = at(&doc.text, view.top);
                // A top in a changed line keeps its line and column.
                let line_column = doc.text.line_to_char(line) + column == view.top;
                assert!(new == shown || line_column, "{name}, column {column}: {shown:?} became {new:?}");
                doc.redo();
                view.top = doc.text.line_to_char(line) + column;
            }
        }
        // A reload keeps the line and column, and never stops inside a cluster.
        let before = Rope::from_str("a\nbcde\nf");
        let after = Rope::from_str("a\nbe\u{301}\nf");
        assert_eq!(top_after_edit(&before, &after, 0..3, 4), 3);
        assert_eq!(top_after_edit(&before, &after, 0..3, 6), 6);
        assert_eq!(top_after_edit(&before, &after, 0..3, 7), 6);
        assert_eq!(top_after_edit(&before, &Rope::new(), 0..1, 6), 0);
    }
    #[test]
    fn the_title_band_moves_the_first_lines_down_and_scrolls_away_with_them() {
        let (mut doc, blocks, settings, mut view, mut rect) = view_of(&numbered_lines(100), 0);
        let row = settings.font_size * 1.65;
        rect.height = (row * 10.) as u32;
        let band = row * 2.;
        view.band = band;
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.tiles[0].y, band);
            assert_eq!(view.title_top(), Some(0.));
            // A click just below the band is on line 0, one row lower is on line 1.
            assert_eq!(view.hit(5., band + 1.).map(|c| doc.text.char_to_line(c)), Some(0));
            assert_eq!(view.hit(5., band + row + 1.).map(|c| doc.text.char_to_line(c)), Some(1));
            // Up from the first row goes to the title; from the second row it does not.
            assert!(view.caret_below_title(doc.cursor));
            doc.select(doc.text.line_to_char(1), false);
            assert!(!view.caret_below_title(doc.cursor));
            // The caret on the last line that fits below the band is shown without a scroll.
            let last = ((rect.height as f32 - band) / row) as usize - 1;
            doc.select(doc.text.line_to_char(last), false);
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.top, 0);
            // One line further scrolls the band away; the caret row ends inside the pane.
            doc.select(doc.text.line_to_char(last + 1), false);
            view.ensure_cursor();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert!(view.top > 0);
            assert_eq!((view.title_top(), view.tiles[0].y), (None, 0.));
            let (_, y) = view.caret(doc.cursor).expect("the caret is in view");
            assert!(y + row <= rect.height as f32, "{y}");
            assert!(!view.caret_below_title(doc.cursor));
            // Back at the top, the band shows again.
            view.top = 0;
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.title_top(), Some(0.));
        });
    }
    #[test]
    fn without_a_band_the_layout_does_not_change() {
        let (doc, blocks, settings, mut view, rect) = view_of(&numbered_lines(10), 0);
        FONTS.with(|fonts| view.layout(&doc, &blocks, &settings, &mut fonts.borrow_mut(), rect));
        assert_eq!(view.tiles[0].y, 0.);
        assert_eq!(view.title_top(), None);
        assert!(!view.caret_below_title(doc.cursor));
    }
    /// The title band height that `gui.rs` gives for the default font size.
    fn default_band(settings: &Settings) -> f32 {
        (settings.font_size * 2. * 1.3).ceil() + 16.
    }
    #[test]
    fn a_pane_lower_than_the_band_and_one_row_keeps_the_caret() {
        let settings = Settings::default();
        let band = default_band(&settings);
        for height in [20, 60, 80, 92] {
            let (mut doc, blocks, settings, mut view, mut rect) = view_of(&numbered_lines(100), 0);
            rect.height = height;
            view.band = band;
            FONTS.with(|fonts| {
                let fonts = &mut fonts.borrow_mut();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                // Typing on line 0 keeps the view at the top, also when the row is cut.
                for _ in 0..3 {
                    doc.insert("x");
                    view.ensure_cursor();
                    view.layout(&doc, &blocks, &settings, fonts, rect);
                    assert_eq!(view.top, 0, "height {height}");
                    assert!(view.caret(doc.cursor).is_some(), "height {height}");
                }
                // Down goes to the next line, not to the end of the text.
                for line in 1..4 {
                    view.motion(&mut doc, &blocks, &settings, fonts, Motion::Down, false);
                    view.layout(&doc, &blocks, &settings, fonts, rect);
                    assert_eq!(doc.text.char_to_line(doc.cursor), line, "height {height}");
                    let (_, y) = view.caret(doc.cursor).expect("the caret is in the tiles");
                    assert!(y < height as f32, "height {height}, line {line}: caret y {y}");
                }
                // Shift+Down selects one line more, not all the text.
                let anchor = doc.cursor;
                view.motion(&mut doc, &blocks, &settings, fonts, Motion::Down, true);
                assert_eq!((doc.anchor, doc.text.char_to_line(doc.cursor)), (anchor, 4), "height {height}");
                // Up goes back line by line, to the top of the text with the band.
                for line in (0..4).rev() {
                    view.layout(&doc, &blocks, &settings, fonts, rect);
                    view.motion(&mut doc, &blocks, &settings, fonts, Motion::Up, false);
                    assert_eq!(doc.text.char_to_line(doc.cursor), line, "height {height}");
                }
                view.layout(&doc, &blocks, &settings, fonts, rect);
                assert_eq!(view.top, 0, "height {height}");
            });
        }
    }
    #[test]
    fn typewriter_mode_does_not_hide_the_first_lines_behind_the_band() {
        let (mut doc, blocks, mut settings, mut view, rect) = view_of(&numbered_lines(100), 0);
        settings.typewriter = true;
        let row = settings.font_size * 1.65;
        view.band = default_band(&settings);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            for line in 0..20 {
                doc.select(doc.text.line_to_char(line), false);
                view.ensure_cursor();
                view.layout(&doc, &blocks, &settings, fonts, rect);
                // Lines 9 and 10 are near the middle with the band shown at the top.
                if (9..=10).contains(&line) {
                    assert_eq!(view.top, 0, "line {line}");
                }
                // When the view does not start at the top, no blank strip of a band or more
                // hides the text above it.
                if view.top > 0 {
                    assert!(view.tiles[0].y < row, "line {line}: first tile at {}", view.tiles[0].y);
                }
                let (_, y) = view.caret(doc.cursor).expect("the caret is in the tiles");
                assert!((0. ..rect.height as f32).contains(&y), "line {line}: caret y {y}");
            }
        });
    }
    #[test]
    fn page_down_from_the_top_counts_the_title_band() {
        let (mut doc, blocks, settings, mut view, mut rect) = view_of(&numbered_lines(100), 0);
        let row = settings.font_size * 1.65;
        rect.height = (row * 10.) as u32;
        view.band = row * 2.;
        doc.select(doc.text.line_to_char(3), false);
        FONTS.with(|fonts| {
            let fonts = &mut fonts.borrow_mut();
            view.layout(&doc, &blocks, &settings, fonts, rect);
            let (_, before) = view.caret(doc.cursor).unwrap();
            view.page(&mut doc, &blocks, &settings, fonts, true, false);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            // The band and 7 rows fill a page of 9 rows, so line 7 is the new top row.
            assert_eq!(doc.text.char_to_line(view.top), 7);
            // The caret keeps its row in the pane.
            let (_, after) = view.caret(doc.cursor).unwrap();
            assert!((after - before).abs() <= 1., "{before} {after}");
            // Page up shows the band again with the caret row where it was.
            view.page(&mut doc, &blocks, &settings, fonts, false, false);
            view.layout(&doc, &blocks, &settings, fonts, rect);
            assert_eq!(view.top, 0);
            assert_eq!(doc.text.char_to_line(doc.cursor), 3);
        });
    }
}
