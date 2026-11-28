use crate::{
    core::{
        buffer::Document,
        config::Settings,
        markdown::{self, BlockIndex, Presentation, RowKind, Style},
    },
    render::{self, CpuRenderer, Rect},
};
use cosmic_text::{
    Attrs, BidiParagraphs, Buffer, Cursor, Family, FontSystem, LayoutRun, Metrics, Motion, Shaping,
    Weight, Wrap,
};
use ropey::Rope;
use std::collections::VecDeque;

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
    /// The code fence open before this tile, if it starts a line.
    fence: Option<(char, usize)>,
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
/// The index just after the last space or tab in the 64 chars before `at`, not below `floor`.
/// Returns `at` when there is none. Used to start or end a chunk at a word, not inside one.
fn after_space(text: &Rope, at: usize, floor: usize) -> usize {
    let low = at.saturating_sub(64).max(floor);
    (low..at)
        .rev()
        .find(|&i| matches!(text.char(i), ' ' | '\t'))
        .map_or(at, |i| i + 1)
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
    let chars: Vec<char> = text.slice(from..start + CHUNK).chars().collect();
    // Each cut is given as the count of `chars` before it.
    let cuts = CUT_WINDOW..=chars.len();
    let score = |&k: &usize| window_hash(&chars[k - CUT_WINDOW..k]);
    let cut = cuts
        .clone()
        .filter(|&k| matches!(chars[k - 1], ' ' | '\t'))
        .max_by_key(score)
        // No space, for example CJK text or a long URL: cut after any char.
        .or_else(|| cuts.max_by_key(score))
        .unwrap_or(chars.len());
    from + cut
}
/// The chars just before `end`, but not before `start`.
fn cut_tail(text: &Rope, start: usize, end: usize) -> String {
    text.slice(end.saturating_sub(CUT_TAIL).max(start)..end).to_string()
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
        // A CRLF can follow the longest cut. A tile that grew by typing gets cut again.
        let limit = line_end.min(top + CHUNK + 2);
        [Some(self.end), moved]
            .into_iter()
            .flatten()
            .find(|&end| end > top && end <= limit && cut_tail(text, top, end) == self.tail)
    }
}
/// The table (or run of pipe lines that is not one) around the last line asked about.
struct TableScan {
    revision: u64,
    /// Text length at scan time; a streamed chunk adds text without a new revision.
    len: usize,
    rows: std::ops::Range<usize>,
    /// Header line, delimiter line and column widths.
    found: Option<(usize, usize, Vec<usize>)>,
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
    fn table_row(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        line: usize,
    ) -> Option<(RowKind, Vec<usize>)> {
        let fresh = self
            .table
            .as_ref()
            .is_some_and(|t| {
                t.revision == doc.revision && t.len == doc.text.len_chars() && t.rows.contains(&line)
            });
        if !fresh {
            let pipes = |l: usize| {
                let text = doc.text.line(l);
                (text.len_chars() <= CHUNK && !blocks.in_code(l))
                    .then(|| text.to_string())
                    .filter(|s| s.contains('|'))
            };
            pipes(line)?;
            // ponytail: tables longer than 300 rows either side of the line get widths from a window.
            let mut first = line;
            while first > 0 && line - first < 300 && pipes(first - 1).is_some() {
                first -= 1;
            }
            let mut last = line;
            while last + 1 < doc.text.len_lines() && last - line < 300 && pipes(last + 1).is_some() {
                last += 1;
            }
            let lines: Vec<String> = (first..=last).map(|l| pipes(l).unwrap_or_default()).collect();
            let found = lines
                .iter()
                .position(|l| markdown::is_delimiter(l))
                .filter(|&d| d > 0)
                .map(|d| {
                    let rows = lines.iter().enumerate();
                    let rows = rows.filter(|&(i, _)| i + 1 >= d && i != d).map(|(_, l)| l.as_str());
                    (first + d - 1, first + d, markdown::column_widths(rows))
                });
            self.table = Some(TableScan {
                revision: doc.revision,
                len: doc.text.len_chars(),
                rows: first..last + 1,
                found,
            });
        }
        let scan = self.table.as_ref()?;
        let (header, delimiter, widths) = scan.found.as_ref()?;
        let kind = match line {
            l if l < *header => return None,
            l if l == *header => RowKind::Header,
            l if l == *delimiter => RowKind::Delimiter,
            l if l + 1 == scan.rows.end => RowKind::Last,
            _ => RowKind::Body,
        };
        Some((kind, widths.clone()))
    }
    /// Drops the cached layout and every state that belongs to the old text.
    /// Called after a settings change and when the Document is replaced, for example by a reload.
    /// A new Document starts again at revision 0, so revision keys alone cannot see the change.
    pub fn clear_cache(&mut self) {
        self.tiles.clear();
        self.cache.clear();
        self.table = None;
        self.history.clear();
        self.cut = Cut::default();
        self.vertical = None;
        self.desired_x = None;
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
            let rows = ((y - middle) / row) as i32;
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
        }
    }
    fn fill(
        &mut self,
        doc: &Document,
        blocks: &BlockIndex,
        settings: &Settings,
        fonts: &mut FontSystem,
        rect: Rect,
    ) {
        self.palette =
            render::theme::Palette::new(settings.light(), settings.accent_color());
        self.rect = Some(rect);
        self.cache.extend(self.tiles.drain(..));
        let cursor_line = doc.text.char_to_line(doc.cursor);
        let top = self.top.min(doc.text.len_chars());
        let mut start = top;
        let mut y = 0.0;
        while y < rect.height as f32 + settings.font_size * 2.0 {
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
            let code = blocks.in_code(line)
                || (start > line_start
                    && doc
                        .text
                        .slice(line_start..(line_start + 3).min(line_end))
                        .to_string()
                        .starts_with("```"));
            // Only a tile that starts a line knows which fence is open before it.
            let fence = if start == line_start {
                blocks.lines.get(line).and_then(|block| block.before)
            } else {
                None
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
                    && tile.fence == fence
                    && tile.table == row
                    && tile.width == width
                    && tile.size == settings.font_size
            });
            let mut tile = if let Some(index) = cached {
                self.cache.remove(index).unwrap()
            } else {
                let flowing = |fonts: &mut FontSystem| {
                    let preview = markdown::present_in(
                        &source,
                        0,
                        if raw { Some(0) } else { None },
                        settings.show_markers,
                        code,
                        fence,
                    );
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
                    fence,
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
            if caret_tile == Some(index) {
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
                if target_y >= 0. && target_y < rect.height as f32 {
                    if let Some(source) =
                        self.hit(rect.x as f32 + desired_x as f32, rect.y as f32 + target_y)
                    {
                        doc.select(source, extend);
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
            let mut starts = Vec::new();
            for tile in &self.tiles {
                for run in tile.buffer.layout_runs() {
                    let byte =
                        tile.line_bytes[run.line_i] + run.glyphs.first().map_or(0, |g| g.start);
                    let start = if run.line_top == 0. {
                        tile.start
                    } else {
                        tile.start + tile.preview.source_at(byte)
                    };
                    starts.push((start, tile.end));
                }
            }
            // An empty last row of a tile starts where the next tile starts; keep the next tile.
            starts.sort_unstable_by_key(|&(start, end)| (start, std::cmp::Reverse(end)));
            starts.dedup_by_key(|&mut (start, _)| start);
            // The tiles can be from the frame before an edit that made the text shorter.
            let starts = starts.into_iter().skip(1).take(rows as usize);
            for (start, end) in starts.filter(|&(start, _)| start <= len) {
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
            let bottom = match self.caret(doc.cursor) {
                Some((_, y)) => y + row,
                None => match self.tiles.last() {
                    Some(last) => {
                        let gap = line.saturating_sub(last_line(self)) as f32;
                        last.y + last.height.max(row) + gap * row
                    }
                    None => return,
                },
            };
            if bottom <= height {
                return;
            }
            let before = self.top;
            self.scroll(doc, ((bottom - height) / row).ceil().max(1.) as i32);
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
}
