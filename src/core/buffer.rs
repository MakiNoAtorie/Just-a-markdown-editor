use ropey::Rope;
use unicode_segmentation::UnicodeSegmentation;
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

/// Bytes of text the undo log may hold before the oldest steps are dropped.
/// Global because every open document shares the `undo_limit_mb` setting.
pub static UNDO_LIMIT: AtomicUsize = AtomicUsize::new(50 * 1024 * 1024);

/// Revisions that `mark_saved` can still look up. A save is done within a few edits,
/// so older entries are dropped to keep the map small.
const STATE_HISTORY: usize = 4096;

/// The `id` of the next new document.
static NEXT_DOCUMENT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct Edit {
    pub start: usize,
    pub removed: Rope,
    pub inserted: Rope,
    pub before: (usize, usize),
    pub after: (usize, usize),
    before_state: u64,
    after_state: u64,
    typed: bool,
    /// The edit changed text inside lines and kept every line break (Replace all), so no
    /// line moves when it is applied, undone or redone.
    keeps_lines: bool,
}

impl Edit {
    fn bytes(&self) -> usize {
        self.removed.len_bytes() + self.inserted.len_bytes()
    }
}

/// How one edit moved the lines of a text, so that marks on lines (outline folds) can follow
/// their lines.
///
/// A line keeps its identity while its first character is kept and still starts a line.
/// Lines before `start` keep their number. The lines from `start` to `end` lose their
/// identity: their first character was removed, or it is now in the middle of a line. Line
/// `end` and the lines after it move by `delta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineEdit {
    pub start: usize,
    pub end: usize,
    pub delta: isize,
}

impl LineEdit {
    /// An edit that keeps every line at its number.
    pub fn keep(line: usize) -> Self {
        Self { start: line, end: line, delta: 0 }
    }
    /// The edit that replaced the characters `range` of `before` with `inserted` characters,
    /// which gave `after`.
    pub fn replace(before: &Rope, range: Range<usize>, inserted: usize, after: &Rope) -> Self {
        let first = before.char_to_line(range.start);
        let last = before.char_to_line(range.end);
        // The first line keeps its first character unless the edit starts on it.
        let start = if before.line_to_char(first) == range.start { first } else { first + 1 };
        // The line that holds the end of the edit is kept when the edit ends exactly at its
        // start, and that character still starts a line after the edit.
        let next = range.start + inserted;
        let kept = before.line_to_char(last) == range.end
            && after.line_to_char(after.char_to_line(next)) == next;
        let end = if kept { last } else { last + 1 };
        Self {
            start,
            end: end.max(start),
            delta: after.len_lines() as isize - before.len_lines() as isize,
        }
    }
    /// The edit that changes `before` into `after`, from the lines that are the same at the
    /// start and at the end of both texts. Used when a text is replaced as a whole.
    ///
    /// It runs on the UI thread when a file is loaded again, so it compares bytes chunk by
    /// chunk instead of line by line, which is many times faster on a large file.
    pub fn between(before: &Rope, after: &Rope) -> Self {
        let (old, new) = (before.len_lines(), after.len_lines());
        let delta = new as isize - old as isize;
        let prefix = same_bytes(before.chunks(), after.chunks(), false, usize::MAX);
        if prefix == before.len_bytes() && prefix == after.len_bytes() {
            return Self { start: old, end: old, delta };
        }
        // The bytes before `prefix` are the same, so it is in the same char in both texts.
        // A line is the same when it ends before that char in both texts: "a\r" and
        // "a\r\n" are different lines.
        let first_change = before.byte_to_char(prefix);
        let same_start = before.char_to_line(first_change).min(after.char_to_line(first_change));
        // The same lines at the end must not use the lines that are the same at the start.
        let room = before.len_bytes().min(after.len_bytes()) - before.line_to_byte(same_start);
        let suffix = same_bytes(end_chunks(before), end_chunks(after), true, room);
        // The lines that start in the same end. Lines that start after its first char start
        // there in both texts, but a line start at that char depends on the char before it.
        let lines_in_suffix = |text: &Rope| {
            let at = text.len_bytes() - suffix;
            let mut first = text.byte_to_char(at);
            if text.char_to_byte(first) < at {
                first += 1;
            }
            let line = text.char_to_line(first);
            let whole = if text.line_to_char(line) == first { line } else { line + 1 };
            text.len_lines() - whole
        };
        let same_end = lines_in_suffix(before)
            .min(lines_in_suffix(after))
            .min(old.min(new) - same_start);
        Self {
            start: same_start,
            end: old - same_end,
            delta,
        }
    }
    /// The new number of `line`, or None when the line lost its identity.
    pub fn map(&self, line: usize) -> Option<usize> {
        if line < self.start {
            Some(line)
        } else if line < self.end {
            None
        } else {
            line.checked_add_signed(self.delta)
        }
    }
}

/// The chunks of `text` from the last one to the first one.
fn end_chunks(text: &Rope) -> ropey::iter::Chunks<'_> {
    text.chunks_at_byte(text.len_bytes()).0.reversed()
}
/// The number of bytes, at most `limit`, that two texts given as chunks have in common at
/// their start, or at their end when the chunks come in `reversed` order.
fn same_bytes<'a>(
    mut a: impl Iterator<Item = &'a str>,
    mut b: impl Iterator<Item = &'a str>,
    reversed: bool,
    limit: usize,
) -> usize {
    let (mut x, mut y): (&[u8], &[u8]) = (&[], &[]);
    let mut same = 0;
    while same < limit {
        if x.is_empty() {
            match a.next() {
                Some(chunk) => x = chunk.as_bytes(),
                None => break,
            }
            continue;
        }
        if y.is_empty() {
            match b.next() {
                Some(chunk) => y = chunk.as_bytes(),
                None => break,
            }
            continue;
        }
        let n = x.len().min(y.len()).min(limit - same);
        let (p, q) = if reversed {
            (&x[x.len() - n..], &y[y.len() - n..])
        } else {
            (&x[..n], &y[..n])
        };
        if p != q {
            let equal = if reversed {
                p.iter().rev().zip(q.iter().rev()).take_while(|(a, b)| a == b).count()
            } else {
                p.iter().zip(q).take_while(|(a, b)| a == b).count()
            };
            return same + equal;
        }
        same += n;
        if reversed {
            (x, y) = (&x[..x.len() - n], &y[..y.len() - n]);
        } else {
            (x, y) = (&x[n..], &y[n..]);
        }
    }
    same
}

pub struct Document {
    /// Unique for each document. A text that is loaded from disk again gets a new document,
    /// so work that started on the old text can tell that its text is gone.
    pub id: u64,
    pub text: Rope,
    pub cursor: usize,
    pub anchor: usize,
    pub revision: u64,
    pub line_ending: &'static str,
    pub changed: Range<usize>,
    /// The line moves of the edits since the last `take_line_edits`, oldest first.
    line_edits: Vec<LineEdit>,
    undo: VecDeque<Edit>,
    undo_bytes: usize,
    redo: Vec<Edit>,
    saved: Rope,
    state: u64,
    saved_state: u64,
    states: BTreeMap<u64, u64>,
}

impl Default for Document {
    fn default() -> Self {
        Self::new(Rope::new())
    }
}

impl Document {
    pub fn new(text: Rope) -> Self {
        let line_ending = if text.chars().take(8192).any(|c| c == '\r') {
            "\r\n"
        } else {
            "\n"
        };
        Self {
            id: NEXT_DOCUMENT.fetch_add(1, Ordering::Relaxed),
            saved: text.clone(),
            text,
            cursor: 0,
            anchor: 0,
            revision: 0,
            line_ending,
            changed: 0..1,
            line_edits: Vec::new(),
            undo: VecDeque::new(),
            undo_bytes: 0,
            redo: Vec::new(),
            state: 0,
            saved_state: 0,
            states: [(0u64, 0u64)].into_iter().collect(),
        }
    }
    pub fn selection(&self) -> Range<usize> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }
    pub fn dirty(&self) -> bool {
        self.state != self.saved_state
    }
    pub fn mark_saved(&mut self, revision: u64, snapshot: Rope) {
        // A revision that left the history cannot be matched. An unreachable state keeps the
        // document dirty, so it is saved again, and it is never shown as clean by mistake.
        self.saved_state = self.states.get(&revision).copied().unwrap_or(u64::MAX);
        self.saved = snapshot;
    }
    pub fn saved_snapshot(&self) -> Rope {
        self.saved.clone()
    }
    pub fn append_loaded(&mut self, chunk: Rope) {
        self.saved.append(chunk.clone());
        self.text.append(chunk);
    }
    /// The line moves of the edits since the last `take_line_edits`, oldest first.
    pub fn line_edits(&self) -> &[LineEdit] {
        &self.line_edits
    }
    /// The line moves of all edits since the last call, oldest first.
    pub fn take_line_edits(&mut self) -> Vec<LineEdit> {
        std::mem::take(&mut self.line_edits)
    }
    /// Adds line moves that happened before the edits of this document; for a document that
    /// replaces another one with a new version of its text.
    pub fn continue_line_edits(&mut self, mut earlier: Vec<LineEdit>) {
        earlier.append(&mut self.line_edits);
        self.line_edits = earlier;
    }
    pub fn select(&mut self, cursor: usize, extend: bool) {
        self.cursor = cursor.min(self.text.len_chars());
        if !extend {
            self.anchor = self.cursor;
        }
    }
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        self.replace_rope(range, Rope::from_str(text));
    }
    pub fn replace_rope(&mut self, range: Range<usize>, inserted: Rope) {
        // A stale or reversed range must not panic (the app aborts on panic and would lose
        // edits). It must not write text at a wrong place either, so the edit is skipped.
        if range.start > range.end || range.end > self.text.len_chars() {
            return;
        }
        let changed_line = self.text.char_to_line(range.start);
        let before = (self.cursor, self.anchor);
        let removed = self.text.slice(range.clone()).into();
        let old = self.text.clone();
        let tail = self.text.split_off(range.end);
        self.text.remove(range.start..);
        self.text.append(inserted.clone());
        self.text.append(tail);
        let inserted_chars = inserted.len_chars();
        self.line_edits.push(LineEdit::replace(&old, range.clone(), inserted_chars, &self.text));
        self.cursor = range.start + inserted_chars;
        self.anchor = self.cursor;
        self.changed = changed_line..self.text.char_to_line(self.cursor) + 1;
        self.push_undo(Edit {
            start: range.start,
            removed,
            inserted,
            before,
            after: (self.cursor, self.anchor),
            before_state: self.state,
            after_state: self.revision + 1,
            typed: false,
            keeps_lines: false,
        });
        self.redo.clear();
        // Keep the newest step even if it alone is over the limit, so a huge paste can be undone.
        let limit = UNDO_LIMIT.load(Ordering::Relaxed);
        while self.undo_bytes > limit && self.undo.len() > 1 {
            let oldest = self.undo.pop_front().unwrap();
            self.undo_bytes -= oldest.bytes();
        }
        self.revision += 1;
        self.state = self.revision;
        self.record_state();
    }
    /// Like `replace_rope`, but then puts the caret and the anchor where `carets` says for
    /// the new text. Redo puts them there again.
    pub fn replace_with_carets(
        &mut self,
        range: Range<usize>,
        inserted: Rope,
        carets: impl FnOnce(&Rope) -> (usize, usize),
    ) {
        let revision = self.revision;
        self.replace_rope(range, inserted);
        if self.revision == revision {
            return;
        }
        let (cursor, anchor) = carets(&self.text);
        let len = self.text.len_chars();
        (self.cursor, self.anchor) = (cursor.min(len), anchor.min(len));
        if let Some(edit) = self.undo.back_mut() {
            edit.after = (self.cursor, self.anchor);
        }
    }
    /// Like `replace_with_carets`, for an edit that only changes text inside lines, such as
    /// Replace all with a one-line search. Every line keeps its number, so outline folds on
    /// the lines between the first and the last match stay. If the line count changed after
    /// all, the edit is treated like any other.
    pub fn replace_within_lines(
        &mut self,
        range: Range<usize>,
        inserted: Rope,
        carets: impl FnOnce(&Rope) -> (usize, usize),
    ) {
        let (revision, lines) = (self.revision, self.text.len_lines());
        let first = self.text.char_to_line(range.start.min(self.text.len_chars()));
        self.replace_with_carets(range, inserted, carets);
        if self.revision == revision || self.text.len_lines() != lines {
            return;
        }
        if let Some(edit) = self.line_edits.last_mut() {
            *edit = LineEdit::keep(first);
        }
        if let Some(edit) = self.undo.back_mut() {
            edit.keeps_lines = true;
        }
    }
    /// Remembers which text state the current revision shows, and drops the oldest entries.
    fn record_state(&mut self) {
        self.states.insert(self.revision, self.state);
        while self.states.len() > STATE_HISTORY {
            self.states.pop_first();
        }
    }
    pub fn insert(&mut self, text: &str) {
        self.replace(self.selection(), text);
    }
    fn apply(&mut self, start: usize, count: usize, replacement: &Rope, caret: (usize, usize), keeps_lines: bool) {
        let changed_line = self.text.char_to_line(start);
        let old = self.text.clone();
        let tail = self.text.split_off(start + count);
        self.text.remove(start..);
        self.text.append(replacement.clone());
        self.text.append(tail);
        let edit = if keeps_lines {
            LineEdit::keep(changed_line)
        } else {
            LineEdit::replace(&old, start..start + count, replacement.len_chars(), &self.text)
        };
        self.line_edits.push(edit);
        (self.cursor, self.anchor) = caret;
        self.changed = changed_line..self.text.char_to_line(start + replacement.len_chars()) + 1;
        self.revision += 1;
    }
    fn push_undo(&mut self, edit: Edit) {
        self.undo_bytes += edit.bytes();
        self.undo.push_back(edit);
    }
    pub fn undo(&mut self) {
        if let Some(edit) = self.undo.pop_back() {
            self.undo_bytes -= edit.bytes();
            self.apply(
                edit.start,
                edit.inserted.len_chars(),
                &edit.removed,
                edit.before,
                edit.keeps_lines,
            );
            self.state = edit.before_state;
            self.record_state();
            self.redo.push(edit);
        }
    }
    pub fn redo(&mut self) {
        if let Some(edit) = self.redo.pop() {
            self.apply(
                edit.start,
                edit.removed.len_chars(),
                &edit.inserted,
                edit.after,
                edit.keeps_lines,
            );
            self.state = edit.after_state;
            self.record_state();
            self.push_undo(edit);
        }
    }
    /// Next user-visible character boundary, so emoji, combining marks and CRLF move as one.
    fn grapheme_step(&self, pos: usize, right: bool) -> usize {
        // ponytail: 32-char context window; longer clusters split, read more if that matters.
        let (start, end) = (pos.saturating_sub(32), (pos + 32).min(self.text.len_chars()));
        let window = self.text.slice(start..end).to_string();
        let offset = window.char_indices().nth(pos - start).map_or(window.len(), |(b, _)| b);
        let step = if right {
            window[offset..].graphemes(true).next()
        } else {
            window[..offset].graphemes(true).next_back()
        };
        let chars = step.map_or(0, |g| g.chars().count());
        if right { pos + chars } else { pos - chars }
    }
    pub fn delete(&mut self, backwards: bool, word: bool) {
        // A plain caret is restored as a caret by undo, not as a selection of the deleted text.
        let caret = self.selection().is_empty().then_some((self.cursor, self.anchor));
        if caret.is_some() {
            self.horizontal(!backwards, true, word);
        }
        let range = self.selection();
        if !range.is_empty() {
            self.replace(range, "");
            if let (Some(caret), Some(edit)) = (caret, self.undo.back_mut()) {
                edit.before = caret;
            }
        }
    }
    pub fn horizontal(&mut self, right: bool, extend: bool, word: bool) {
        let range = self.selection();
        let mut pos = if !extend && !range.is_empty() {
            if right { range.end } else { range.start }
        } else {
            self.cursor
        };
        if range.is_empty() || extend {
            let from = pos;
            pos = self.grapheme_step(pos, right);
            // The first char of the step decides: a line break stops a word move at the break.
            let first = (pos != from).then(|| self.text.char(pos.min(from)));
            if word && first.is_some_and(|c| !is_line_break(c)) {
                let blank = |at: usize| {
                    let c = self.text.char(at);
                    c.is_whitespace() && !is_line_break(c)
                };
                let len = self.text.len_chars();
                if right {
                    while pos < len && blank(pos) {
                        pos += 1;
                    }
                    while pos < len && !self.text.char(pos).is_whitespace() {
                        pos += 1;
                    }
                } else {
                    while pos > 0 && blank(pos - 1) {
                        pos -= 1;
                    }
                    while pos > 0 && !self.text.char(pos - 1).is_whitespace() {
                        pos -= 1;
                    }
                }
            }
        }
        self.select(pos, extend);
    }
    pub fn enter(&mut self) {
        // List context reads the caret only, so a selection is replaced by a plain line break.
        if !self.selection().is_empty() {
            self.insert(self.line_ending);
            return;
        }
        let start = self.text.line_to_char(self.text.char_to_line(self.cursor));
        let prefix: String = self
            .text
            .slice(start..self.cursor.min(start + 512))
            .chars()
            .collect();
        let indent: String = prefix
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let trimmed = prefix.trim_start();
        // Only an item with no text at all ends the list.
        let after_blank = self
            .text
            .chars_at(self.cursor)
            .take_while(|c| *c != '\n' && *c != '\r')
            .take(512)
            .all(char::is_whitespace);
        let mut continuation = String::new();
        for bullet in ["- ", "* ", "+ "] {
            if let Some(mut rest) = trimmed.strip_prefix(bullet) {
                continuation = bullet.to_owned();
                for task in ["[ ] ", "[x] ", "[X] "] {
                    if let Some(after) = rest.strip_prefix(task) {
                        continuation.push_str("[ ] ");
                        rest = after;
                    }
                }
                if rest.is_empty() && after_blank {
                    self.replace(start..self.cursor, "");
                    return;
                }
                break;
            }
        }
        if continuation.is_empty() {
            let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
            let after = trimmed.strip_prefix(&digits).unwrap_or_default();
            let delimiter = after.chars().next().filter(|c| matches!(c, '.' | ')'));
            if let (false, Some(delimiter), Some(rest)) =
                (digits.is_empty(), delimiter, after.get(1..).and_then(|s| s.strip_prefix(' ')))
            {
                if rest.is_empty() && after_blank {
                    self.replace(start..self.cursor, "");
                    return;
                }
                let next = digits.parse::<u64>().unwrap_or(0).saturating_add(1);
                continuation = format!("{next}{delimiter} ");
            }
        }
        self.insert(&format!("{}{indent}{continuation}", self.line_ending));
    }
    pub fn type_text(&mut self, text: &str) {
        let close = match text {
            "(" => Some(")"),
            "[" => Some("]"),
            "{" => Some("}"),
            "\"" => Some("\""),
            "'" => Some("'"),
            "`" => Some("`"),
            _ => None,
        };
        if text.chars().count() == 1
            && matches!(text, ")" | "]" | "}" | "\"" | "'" | "`")
            && self.selection().is_empty()
            && self.cursor < self.text.len_chars()
            && self.text.char(self.cursor).to_string() == text
        {
            self.select(self.cursor + 1, false);
            return;
        }
        if let Some(close) = close {
            // Apostrophes within words are literal, and a backtick after one builds a fence.
            // A selection is always wrapped, whatever char is next to the caret.
            let selection = self.selection();
            let before = (self.cursor > 0).then(|| self.text.char(self.cursor - 1));
            if selection.is_empty()
                && ((text == "'" && before.is_some_and(char::is_alphanumeric))
                    || (text == "`" && before == Some('`')))
            {
                self.insert(text);
                self.merge_typing();
                return;
            }
            if !selection.is_empty() {
                self.surround(text, close);
            } else {
                self.insert(&format!("{text}{close}"));
                self.cursor -= 1;
                self.anchor = self.cursor;
            }
        } else {
            self.insert(text);
            self.merge_typing();
        }
        if let Some(edit) = self.undo.back_mut() {
            edit.after = (self.cursor, self.anchor);
        }
    }
    /// Joins a typed insert to the typed step before it, so undo removes a word, not a letter.
    fn merge_typing(&mut self) {
        let Some(mut last) = self.undo.pop_back() else {
            return;
        };
        last.typed = true;
        let saved = self.saved_state;
        let joins = |prev: &Edit| {
            let word_start = prev.inserted.chars().last().is_some_and(char::is_whitespace)
                && last.inserted.chars().next().is_some_and(|c| !c.is_whitespace());
            prev.typed
                && prev.removed.len_chars() == 0
                && last.removed.len_chars() == 0
                && prev.start + prev.inserted.len_chars() == last.start
                && prev.after_state != saved
                && !word_start
        };
        match self.undo.back_mut() {
            Some(prev) if joins(prev) => {
                prev.inserted.append(last.inserted);
                prev.after = last.after;
                prev.after_state = last.after_state;
            }
            _ => self.undo.push_back(last),
        }
    }
    /// The selection without a trailing line break (for example of a triple-click selection).
    /// Inline marks must close before that break, or the closing mark lands on the next line
    /// and the mark is void. A selection that is only a line break is kept as it is.
    fn inline_selection(&self) -> Range<usize> {
        let range = self.selection();
        let mut trail = 0;
        if range.end > range.start && self.text.char(range.end - 1) == '\n' {
            trail = if range.len() > 1 && self.text.char(range.end - 2) == '\r' { 2 } else { 1 };
            if trail == range.len() {
                trail = 0;
            }
        }
        range.start..range.end - trail
    }
    pub fn surround(&mut self, opening: &str, closing: &str) {
        let range = self.selection();
        // A block opening (with a line break) wraps the whole selection.
        let body = if opening.contains('\n') { range.clone() } else { self.inline_selection() };
        let trail = range.end - body.end;
        let length = body.len();
        let mut inserted = Rope::from_str(opening);
        inserted.append(self.text.slice(body).into());
        inserted.append(Rope::from_str(closing));
        inserted.append(self.text.slice(range.end - trail..range.end).into());
        self.replace_rope(range.clone(), inserted);
        self.anchor = range.start + opening.chars().count();
        self.cursor = self.anchor + length;
        if let Some(edit) = self.undo.back_mut() {
            edit.after = (self.cursor, self.anchor);
        }
    }
    /// Removes the inline `mark` (`**`, `*`, `~~` or a backtick) when the selection, or the
    /// word at the caret, is wrapped by exactly this mark. Otherwise wraps the selection
    /// (or puts an empty pair at the caret).
    pub fn toggle_mark(&mut self, mark: &str) {
        let Some((outer, inner)) = self.wrapped_by(mark) else {
            self.surround(mark, mark);
            return;
        };
        let caret = self.cursor;
        let had_selection = !self.selection().is_empty();
        let body: Rope = self.text.slice(inner.clone()).into();
        self.replace_rope(outer.clone(), body);
        let new_end = outer.start + inner.len();
        if had_selection {
            // Keep the text selected, so the same command wraps it again.
            (self.anchor, self.cursor) = (outer.start, new_end);
        } else {
            // Keep the caret at the same place in the text of the word.
            let caret = caret.clamp(inner.start, inner.end) - inner.start;
            self.select(outer.start + caret, false);
        }
        if let Some(edit) = self.undo.back_mut() {
            edit.after = (self.cursor, self.anchor);
        }
    }
    /// For `toggle_mark`: the range of the text with its marks, and the range without them,
    /// when the selection or the word at the caret is wrapped by exactly `mark`.
    fn wrapped_by(&self, mark: &str) -> Option<(Range<usize>, Range<usize>)> {
        let c = mark.chars().next()?;
        let n = mark.chars().count();
        if mark.chars().any(|other| other != c) {
            return None;
        }
        let len = self.text.len_chars();
        let char_at = |at: usize| (at < len).then(|| self.text.char(at));
        let is_mark = |at: usize| char_at(at) == Some(c);
        // Mark chars right before `at` (going left) and from `at` on (going right).
        let run_left = |at: usize, limit: usize| (0..at.min(limit)).take_while(|i| is_mark(at - 1 - i)).count();
        let run_right = |at: usize, end: usize| (at..end).take_while(|i| is_mark(*i)).count();
        // `***a***` is bold and italic, so it holds both `**` and `*`.
        let exact = |left: usize, right: usize| left == right && (left == n || (c == '*' && left == 3));
        // A run as long as the outer marks inside the text means that the outer marks pair
        // with it, as in `**a** and **b**`, and are no mark around the whole text.
        let has_run = |range: Range<usize>, size: usize| {
            let mut run = 0;
            for ch in self.text.slice(range).chars().chain(['\n']) {
                if ch == c {
                    run += 1;
                } else if std::mem::take(&mut run) == size {
                    return true;
                }
            }
            false
        };
        let body = self.inline_selection();
        if !body.is_empty() {
            // The marks are outside the selection: **[bold]**
            let left = run_left(body.start, 8);
            let right = run_right(body.end, (body.end + 8).min(len));
            let alone = |left| !has_run(body.clone(), left);
            if !is_mark(body.start) && !is_mark(body.end - 1) && exact(left, right) && alone(left) {
                return Some((body.start - n..body.end + n, body.clone()));
            }
            // The marks are inside the selection: [**bold**]
            let left = run_right(body.start, body.end);
            let right = run_left(body.end, body.len());
            let whole_runs = (body.start == 0 || !is_mark(body.start - 1)) && !is_mark(body.end);
            let fits = whole_runs && left + right <= body.len() && exact(left, right);
            if fits && !has_run(body.start + left..body.end - right, left) {
                return Some((body.clone(), body.start + n..body.end - n));
            }
            return None;
        }
        // The word at the caret: stop at white space and at the mark char.
        let word = |at: usize| !is_mark(at) && char_at(at).is_some_and(|ch| !ch.is_whitespace());
        let mut start = self.cursor;
        while start > 0 && self.cursor - start < 256 && word(start - 1) {
            start -= 1;
        }
        let mut end = self.cursor;
        while end < len && end - self.cursor < 256 && word(end) {
            end += 1;
        }
        let (left, right) = (run_left(start, 8), run_right(end, (end + 8).min(len)));
        if !exact(left, right) {
            return None;
        }
        // An empty pair (`**|**`) is removed only when it stands alone. In `*|*bold**` the
        // two stars belong to the bold mark.
        let outside = |at: Option<char>| at.is_none_or(|ch| !ch.is_alphanumeric());
        let before = (start > left).then(|| self.text.char(start - left - 1));
        if start == end && !(outside(before) && outside(char_at(end + right))) {
            return None;
        }
        Some((start - n..end + n, start..end))
    }
    pub fn prefix(&mut self, marker: &str, heading: bool) {
        if self.selection().is_empty() {
            let start = self.text.line_to_char(self.text.char_to_line(self.cursor));
            let sample = self
                .text
                .slice(start..(start + 8).min(self.text.len_chars()))
                .to_string();
            let remove = if heading {
                sample.chars().take_while(|c| *c == '#').count()
            } else {
                0
            };
            let remove = if heading && sample.as_bytes().get(remove) == Some(&b' ') {
                remove + 1
            } else {
                remove
            };
            // The removed text of a heading is ASCII, so chars and bytes are equal.
            let (remove, text) = if !heading && sample.starts_with(marker) {
                (marker.chars().count(), "")
            } else if heading && sample.get(..remove) == Some(marker) {
                return; // The line has this heading already.
            } else {
                (remove, marker)
            };
            let caret = self.cursor;
            self.replace(start..start + remove, text);
            // Keep the caret in the same place in the text of the line.
            let added = text.chars().count();
            let caret = if caret >= start + remove { caret - remove + added } else { start + added };
            self.select(caret, false);
            if let Some(edit) = self.undo.back_mut() {
                edit.after = (self.cursor, self.anchor);
            }
            return;
        }
        let (start, end) = self.selected_lines();
        let source = self.text.slice(start..end).to_string();
        let mut output = String::new();
        for line in source.split_inclusive('\n') {
            if line.trim().is_empty() {
                output.push_str(line);
                continue;
            }
            let line = if heading {
                line.trim_start_matches('#').trim_start_matches(' ')
            } else {
                line
            };
            if let Some(rest) = line.strip_prefix(marker).filter(|_| !heading) {
                output.push_str(rest);
            } else {
                output.push_str(marker);
                output.push_str(line);
            }
        }
        if output == source {
            return;
        }
        // Keep the lines selected, so the same command can be used again to undo the prefix.
        self.replace(start..end, &output);
        self.anchor = start;
        if let Some(edit) = self.undo.back_mut() {
            edit.after = (self.cursor, self.anchor);
        }
    }
    /// Char range of the whole lines the selection touches. A selection that ends at
    /// the start of a line does not include that line.
    fn selected_lines(&self) -> (usize, usize) {
        let range = self.selection();
        let first = self.text.char_to_line(range.start);
        let mut last = self.text.char_to_line(range.end);
        if last > first && self.text.line_to_char(last) == range.end {
            last -= 1;
        }
        let end = if last + 1 < self.text.len_lines() {
            self.text.line_to_char(last + 1)
        } else {
            self.text.len_chars()
        };
        (self.text.line_to_char(first), end)
    }
    pub fn indent(&mut self, outdent: bool) {
        let range = self.selection();
        if range.is_empty() {
            let start = self.text.line_to_char(self.text.char_to_line(self.cursor));
            let spaces = self
                .text
                .slice(start..(start + 4).min(self.text.len_chars()))
                .chars()
                .take_while(|c| *c == ' ')
                .count();
            if outdent {
                let remove = if start < self.text.len_chars() && self.text.char(start) == '\t' {
                    1
                } else {
                    spaces
                };
                if remove == 0 {
                    return;
                }
                self.replace(start..start + remove, "");
                self.select(range.start.saturating_sub(remove).max(start), false);
            } else {
                self.replace(start..start, "    ");
                self.select(range.start + 4, false);
            }
            if let Some(edit) = self.undo.back_mut() {
                edit.after = (self.cursor, self.anchor);
            }
            return;
        }
        let (start, end) = self.selected_lines();
        let source = self.text.slice(start..end).to_string();
        let output: String = source
            .split_inclusive('\n')
            .map(|line| {
                if !outdent && line.trim().is_empty() {
                    line.to_owned()
                } else if outdent {
                    if let Some(rest) = line.strip_prefix('\t') {
                        rest.to_owned()
                    } else {
                        let n = line.bytes().take(4).take_while(|c| *c == b' ').count();
                        line[n..].to_owned()
                    }
                } else {
                    format!("    {line}")
                }
            })
            .collect();
        if output == source {
            return;
        }
        let backwards = self.cursor < self.anchor;
        self.replace(start..end, &output);
        // Select the changed lines again and keep the direction of the selection.
        if backwards {
            (self.cursor, self.anchor) = (start, self.cursor);
        } else {
            self.anchor = start;
        }
        if let Some(edit) = self.undo.back_mut() {
            edit.after = (self.cursor, self.anchor);
        }
    }
}

fn is_line_break(c: char) -> bool {
    c == '\n' || c == '\r'
}

/// Whitespace-separated words that hold a letter or digit, so Markdown marks such as `#` and `|` do not count.
pub fn word_count(text: ropey::RopeSlice) -> usize {
    let (mut count, mut counted) = (0, false);
    for c in text.chars() {
        if c.is_whitespace() {
            counted = false;
        } else if c.is_alphanumeric() && !counted {
            count += 1;
            counted = true;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The new line of each old line after one replace of `range` with `text` in `before`.
    fn moved_lines(before: &str, range: Range<usize>, text: &str) -> Vec<Option<usize>> {
        let mut doc = Document::new(Rope::from_str(before));
        let lines = doc.text.len_lines();
        doc.replace(range, text);
        let edits = doc.take_line_edits();
        assert_eq!(edits.len(), 1);
        assert!(doc.take_line_edits().is_empty());
        (0..lines).map(|line| edits[0].map(line)).collect()
    }
    #[test]
    fn line_edits_follow_the_first_character_of_each_line() {
        // Enter at the end of the line above a heading moves the heading down.
        assert_eq!(moved_lines("a\n# H\nb", 1..1, "\n"), [Some(0), Some(2), Some(3)]);
        // Enter at the start of the heading line moves it down too.
        assert_eq!(moved_lines("a\n# H\nb", 2..2, "\n"), [Some(0), Some(2), Some(3)]);
        // Enter in the middle of a line keeps that line.
        assert_eq!(moved_lines("# H\nb", 1..1, "\n"), [Some(0), Some(2)]);
        // Backspace at the start of a heading after an empty line: the empty line goes.
        assert_eq!(moved_lines("a\n\n# H", 2..3, ""), [Some(0), None, Some(1)]);
        // Backspace at the start of a heading after text joins the heading to that text.
        assert_eq!(moved_lines("a\n# H\nb", 1..2, ""), [Some(0), None, Some(1)]);
        // Removed whole lines.
        assert_eq!(moved_lines("a\nb\nc\n# H", 2..6, ""), [Some(0), None, None, Some(1)]);
        // Text typed before the first character: the line start is now in the middle.
        assert_eq!(moved_lines("# H\nb", 0..0, "x"), [None, Some(1)]);
        // Inserted lines that end with a line break keep the line after them.
        assert_eq!(moved_lines("# H\nb", 0..0, "x\ny\n"), [Some(2), Some(3)]);
        // A selection over two lines replaced with one line of text.
        assert_eq!(moved_lines("a\nb\nc\nd", 1..5, "x"), [Some(0), None, None, Some(1)]);
        // CRLF: a new line break, and a "\r" that joins an "\n" into one line break.
        assert_eq!(moved_lines("a\r\n# H", 1..1, "\r\n"), [Some(0), Some(2)]);
        assert_eq!(moved_lines("a\n# H", 1..1, "\r"), [Some(0), Some(1)]);
        // An edit at the end of the text.
        assert_eq!(moved_lines("a\nb", 3..3, "\nc"), [Some(0), Some(1)]);
    }
    #[test]
    fn undo_and_redo_report_their_line_edits() {
        let mut doc = Document::new(Rope::from_str("a\n# H"));
        doc.select(1, false);
        doc.enter();
        doc.undo();
        doc.redo();
        let edits = doc.take_line_edits();
        assert_eq!(edits.len(), 3);
        let line = edits.iter().try_fold(1, |line, edit| edit.map(line));
        assert_eq!(line, Some(2));
        assert_eq!(edits[1].map(2), Some(1));
    }
    #[test]
    fn a_replaced_text_keeps_the_lines_that_are_the_same() {
        let edit = |a: &str, b: &str| LineEdit::between(&Rope::from_str(a), &Rope::from_str(b));
        let added = edit("a\n# H\nb\n", "z\na\n# H\nb\n");
        assert_eq!((added.map(0), added.map(1), added.map(3)), (Some(1), Some(2), Some(4)));
        let changed = edit("a\nb\nc", "a\nX\nc");
        assert_eq!((changed.map(0), changed.map(1), changed.map(2)), (Some(0), None, Some(2)));
        let removed = edit("a\nb\nc\nd", "a\nd");
        assert_eq!((removed.map(1), removed.map(2), removed.map(3)), (None, None, Some(1)));
        let same = edit("a\nb", "a\nb");
        assert_eq!((same.map(0), same.map(1)), (Some(0), Some(1)));
        // Repeated lines are not counted twice by the start and the end.
        let repeated = edit("x\nx\n", "x\nx\nx\n");
        assert_eq!((repeated.map(0), repeated.map(1), repeated.map(2)), (Some(0), Some(1), Some(3)));
        let mut doc = Document::new(Rope::from_str("b"));
        doc.continue_line_edits(vec![added]);
        doc.replace(0..0, "\n");
        let edits = doc.take_line_edits();
        assert_eq!(edits[0], added);
        assert_eq!(edits.len(), 2);
    }
    #[test]
    fn a_replaced_text_compares_bytes_like_lines() {
        // The line by line version that `LineEdit::between` must give the same result as.
        fn by_lines(before: &Rope, after: &Rope) -> LineEdit {
            let (old, new) = (before.len_lines(), after.len_lines());
            let same_start = before.lines().zip(after.lines()).take_while(|(a, b)| a == b).count();
            let same_end = before
                .lines_at(old)
                .reversed()
                .zip(after.lines_at(new).reversed())
                .take(old.min(new) - same_start)
                .take_while(|(a, b)| a == b)
                .count();
            LineEdit { start: same_start, end: old - same_end, delta: new as isize - old as isize }
        }
        // Line breaks of one and more chars, and chars of 1 to 3 bytes that end with the
        // same byte (0xA9), so that a byte compare can stop in the middle of a char.
        let parts = ["a", "b", "\n", "\r", "\r\n", "é", "©", "\u{2028}", "\u{2029}", "\u{85}"];
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..20_000 {
            let text = |next: &mut dyn FnMut(usize) -> usize| {
                (0..next(9)).map(|_| parts[next(parts.len())]).collect::<String>()
            };
            let base = text(&mut next);
            let before = format!("{}{base}{}", text(&mut next), text(&mut next));
            let after = format!("{}{base}{}", text(&mut next), text(&mut next));
            let (before, after) = (Rope::from_str(&before), Rope::from_str(&after));
            // The line iterator of ropey gives no reversed lines for an empty text.
            if before.len_chars() == 0 || after.len_chars() == 0 {
                continue;
            }
            assert_eq!(LineEdit::between(&before, &after), by_lines(&before, &after), "{before:?} {after:?}");
        }
        // Texts of many chunks.
        let long = "# Heading\nSome text of a usual line.\r\n".repeat(20_000);
        let before = Rope::from_str(&long);
        for at in [0, 1, 10, long.len() / 2, long.len() - 1, long.len()] {
            let mut after = before.clone();
            after.insert(at, "x\n");
            assert_eq!(LineEdit::between(&before, &after), by_lines(&before, &after));
            assert_eq!(LineEdit::between(&after, &before), by_lines(&after, &before));
        }
        assert_eq!(LineEdit::between(&before, &before.clone()), by_lines(&before, &before));
        // An empty text has one empty line, which is the same as an empty last line.
        let empty = LineEdit::between(&Rope::new(), &Rope::from_str("a\n"));
        assert_eq!(empty, LineEdit { start: 0, end: 0, delta: 1 });
    }
    #[test]
    fn edits_keep_unicode_and_original_endings() {
        let mut doc = Document::new(Rope::from_str("- café\r\n日本語"));
        doc.select(6, false);
        doc.enter();
        doc.type_text("한글");
        assert_eq!(doc.text.to_string(), "- café\r\n- 한글\r\n日本語");
        doc.undo();
        doc.undo();
        assert_eq!(doc.text.to_string(), "- café\r\n日本語");
        doc.redo();
        doc.redo();
        assert!(doc.text.to_string().contains("한글"));
        doc.select(doc.text.len_chars(), false);
        doc.type_text("(");
        doc.type_text(")");
        assert!(doc.text.to_string().ends_with("日本語()"));
    }
    #[test]
    fn lists_continue_and_selections_stop_at_line_starts() {
        let enter = |text: &str, cursor: usize| {
            let mut doc = Document::new(Rope::from_str(text));
            doc.select(cursor, false);
            doc.enter();
            doc.text.to_string()
        };
        assert_eq!(enter("- item", 2), "- \n- item");
        assert_eq!(enter("- ", 2), "");
        assert_eq!(enter("+ [X] a", 7), "+ [X] a\n+ [ ] ");
        assert_eq!(enter("9) a", 4), "9) a\n10) ");
        let mut doc = Document::new(Rope::from_str("a\nb\nc"));
        doc.anchor = 0;
        doc.cursor = 4;
        doc.indent(false);
        assert_eq!(doc.text.to_string(), "    a\n    b\nc");
        let mut doc = Document::new(Rope::new());
        for _ in 0..3 {
            doc.type_text("`");
        }
        assert_eq!(doc.text.to_string(), "```");
    }
    #[test]
    fn deleted_selection_is_logged_without_flattening_the_file() {
        let mut doc = Document::new(Rope::from_str("αβγ\r\nδ"));
        doc.anchor = 1;
        doc.cursor = 5;
        doc.insert("é");
        assert_eq!(doc.text.to_string(), "αéδ");
        doc.undo();
        assert_eq!(doc.text.to_string(), "αβγ\r\nδ");
        assert_eq!(doc.selection(), 1..5);
    }
    #[test]
    fn saved_state_survives_undo_redo_branching_and_delayed_saves() {
        let mut doc = Document::new(Rope::from_str("hello"));
        doc.select(5, false);
        doc.insert("!");
        let revision = doc.revision;
        let saved = doc.text.clone();
        doc.insert("?");
        doc.mark_saved(revision, saved);
        assert!(doc.dirty());
        doc.undo();
        assert!(!doc.dirty());
        doc.redo();
        assert!(doc.dirty());
        doc.undo();
        doc.insert(".");
        assert!(doc.dirty());
        doc.anchor = 0;
        doc.cursor = 5;
        doc.surround("**", "**");
        let selected = doc.selection();
        doc.undo();
        doc.redo();
        assert_eq!(doc.selection(), selected);
    }
    #[test]
    fn undo_log_drops_oldest_steps_over_limit() {
        let limit = UNDO_LIMIT.load(Ordering::Relaxed);
        let chunk = "x".repeat(limit / 10);
        let mut doc = Document::default();
        for _ in 0..15 {
            doc.insert(&chunk);
        }
        assert!(doc.undo_bytes <= limit);
        assert_eq!(doc.undo.len(), 10);
        while !doc.undo.is_empty() {
            doc.undo();
        }
        assert_eq!(doc.undo_bytes, 0);
        assert_eq!(doc.text.len_bytes(), chunk.len() * 5);
        assert!(doc.dirty());
        // One step larger than the limit is still kept.
        doc.insert(&"y".repeat(limit + 1));
        assert_eq!(doc.undo.len(), 1);
    }
    #[test]
    fn counts_words_across_whitespace_and_chunks() {
        assert_eq!(word_count(Rope::from_str("").slice(..)), 0);
        assert_eq!(word_count(Rope::from_str(" a  b\r\nc\t").slice(..)), 3);
        let long = "word ".repeat(5000);
        assert_eq!(word_count(Rope::from_str(&long).slice(..)), 5000);
        assert_eq!(word_count(Rope::from_str("# Title\n| a | b |").slice(..)), 3);
    }
    #[test]
    fn typing_undoes_by_word_and_keys_move_by_grapheme() {
        let mut doc = Document::default();
        for c in "hello world".chars() {
            doc.type_text(&c.to_string());
        }
        doc.undo();
        assert_eq!(doc.text.to_string(), "hello ");
        doc.undo();
        assert_eq!(doc.text.to_string(), "");
        doc.type_text("👍🏽");
        doc.type_text("a\u{301}");
        doc.delete(true, false);
        assert_eq!(doc.text.to_string(), "👍🏽");
        doc.horizontal(false, false, false);
        assert_eq!(doc.cursor, 0);
        doc.delete(false, false);
        assert_eq!(doc.text.to_string(), "");
        let mut doc = Document::new(Rope::from_str("one two\r\n"));
        doc.select(7, false);
        doc.delete(true, true);
        assert_eq!(doc.text.to_string(), "one \r\n");
        doc.delete(false, false);
        assert_eq!(doc.text.to_string(), "one ");
    }
    #[test]
    fn line_prefix_skips_blank_lines() {
        let mut doc = Document::new(Rope::from_str("a\n\nb"));
        doc.anchor = 0;
        doc.select(4, true);
        doc.prefix("## ", true);
        assert_eq!(doc.text.to_string(), "## a\n\n## b");
    }

    fn doc_at(text: &str, anchor: usize, cursor: usize) -> Document {
        let mut doc = Document::new(Rope::from_str(text));
        doc.anchor = anchor;
        doc.cursor = cursor;
        doc
    }
    #[test]
    fn replace_clamps_a_stale_range() {
        let mut doc = Document::new(Rope::from_str("abc"));
        doc.replace(2..99, "X");
        doc.replace(50..60, "!");
        doc.replace(3..1, "?");
        assert_eq!(doc.text.to_string(), "abc");
        assert_eq!(doc.revision, 0);
        assert!(!doc.dirty());
        doc.replace(1..3, "X");
        assert_eq!(doc.text.to_string(), "aX");
    }
    #[test]
    fn undo_of_backspace_and_delete_restores_a_caret() {
        let mut doc = Document::new(Rope::from_str("abc"));
        doc.select(3, false);
        doc.delete(true, false);
        doc.undo();
        assert_eq!(doc.text.to_string(), "abc");
        assert!(doc.selection().is_empty());
        assert_eq!(doc.cursor, 3);
        doc.select(1, false);
        doc.delete(false, false);
        doc.undo();
        assert!(doc.selection().is_empty());
        assert_eq!(doc.cursor, 1);
        doc.redo();
        assert_eq!(doc.text.to_string(), "ac");
        assert_eq!(doc.cursor, 1);
    }
    #[test]
    fn quotes_and_backticks_wrap_a_selection_of_any_direction() {
        for (anchor, cursor) in [(0, 3), (3, 0)] {
            let mut doc = doc_at("foo", anchor, cursor);
            doc.type_text("'");
            assert_eq!(doc.text.to_string(), "'foo'");
        }
        let mut doc = doc_at("a``", 1, 3);
        doc.type_text("`");
        assert_eq!(doc.text.to_string(), "a````");
        // Without a selection the apostrophe stays literal inside a word.
        let mut doc = Document::default();
        doc.type_text("don");
        doc.type_text("'");
        assert_eq!(doc.text.to_string(), "don'");
    }
    #[test]
    fn apostrophe_in_a_word_stays_in_one_undo_step() {
        let mut doc = Document::default();
        for c in "don't stop".chars() {
            doc.type_text(&c.to_string());
        }
        doc.undo();
        assert_eq!(doc.text.to_string(), "don't ");
        doc.undo();
        assert_eq!(doc.text.to_string(), "");
    }
    #[test]
    fn inline_marks_close_before_the_trailing_line_break() {
        let mut doc = doc_at("one\ntwo", 0, 4);
        doc.surround("**", "**");
        assert_eq!(doc.text.to_string(), "**one**\ntwo");
        assert_eq!(doc.selection(), 2..5);
        doc.undo();
        assert_eq!(doc.text.to_string(), "one\ntwo");
        let mut doc = doc_at("one\r\ntwo", 0, 5);
        doc.surround("[", "](https://)");
        assert_eq!(doc.text.to_string(), "[one](https://)\r\ntwo");
        // A code block keeps wrapping whole lines.
        let mut doc = doc_at("one\ntwo", 0, 4);
        doc.surround("```\n", "\n```");
        assert_eq!(doc.text.to_string(), "```\none\n\n```two");
        // A selection of a line break only is wrapped as it is.
        let mut doc = doc_at("a\nb", 1, 2);
        doc.surround("*", "*");
        assert_eq!(doc.text.to_string(), "a*\n*b");
        let mut doc = doc_at("a\r\nb", 1, 3);
        doc.surround("*", "*");
        assert_eq!(doc.text.to_string(), "a*\r\n*b");
    }
    #[test]
    fn marks_toggle_on_a_selection_and_at_the_caret() {
        let toggle = |text: &str, anchor: usize, cursor: usize, mark: &str| {
            let mut doc = doc_at(text, anchor, cursor);
            doc.toggle_mark(mark);
            (doc.text.to_string(), doc.selection())
        };
        // A selection inside the marks, or with the marks, loses them and stays selected.
        assert_eq!(toggle("a **bold** b", 4, 8, "**"), ("a bold b".into(), 2..6));
        assert_eq!(toggle("a **bold** b", 2, 10, "**"), ("a bold b".into(), 2..6));
        assert_eq!(toggle("~~x~~\n", 0, 6, "~~"), ("x\n".into(), 0..1));
        // Marks that pair with marks inside the selection stay.
        assert_eq!(toggle("**a** and **b**", 0, 15, "**"), ("****a** and **b****".into(), 2..17));
        assert_eq!(toggle("**a** and **b**", 2, 13, "**"), ("****a** and **b****".into(), 4..15));
        // Other marks inside are kept.
        assert_eq!(toggle("*a **b** c*", 0, 11, "*"), ("a **b** c".into(), 0..9));
        // Otherwise the selection is wrapped, so the command toggles.
        assert_eq!(toggle("a bold b", 2, 6, "**"), ("a **bold** b".into(), 4..8));
        // Italic is not bold: `**` around the selection is no `*` mark.
        assert_eq!(toggle("**bold**", 2, 6, "*"), ("***bold***".into(), 3..7));
        // Bold and italic together hold both marks.
        assert_eq!(toggle("***x***", 3, 4, "*"), ("**x**".into(), 2..3));
        assert_eq!(toggle("***x***", 3, 4, "**"), ("*x*".into(), 1..2));
        // The word at the caret.
        assert_eq!(toggle("say `code`.", 7, 7, "`"), ("say code.".into(), 6..6));
        assert_eq!(toggle("say *it* now", 6, 6, "**"), ("say *i****t* now".into(), 8..8));
        // An empty pair goes away, but stars of a bold mark do not.
        assert_eq!(toggle("a **** b", 4, 4, "**"), ("a  b".into(), 2..2));
        assert_eq!(toggle("*", 1, 1, "*"), ("***".into(), 2..2));
        let mut doc = doc_at("*a*", 1, 1);
        doc.select(1, false);
        doc.toggle_mark("*");
        assert_eq!(doc.text.to_string(), "a");
        doc.undo();
        assert_eq!((doc.text.to_string(), doc.cursor), ("*a*".into(), 1));
        doc.redo();
        assert_eq!((doc.text.to_string(), doc.cursor), ("a".into(), 0));
    }
    #[test]
    fn redo_of_a_replace_puts_the_carets_back() {
        let mut doc = doc_at("foo bar foo", 4, 7);
        doc.replace_with_carets(0..11, Rope::from_str("x bar x"), |text| {
            assert_eq!(text.to_string(), "x bar x");
            (5, 2)
        });
        assert_eq!((doc.cursor, doc.anchor), (5, 2));
        doc.undo();
        assert_eq!((doc.cursor, doc.anchor), (7, 4));
        doc.redo();
        assert_eq!((doc.text.to_string(), doc.cursor, doc.anchor), ("x bar x".into(), 5, 2));
        // A stale range changes nothing and keeps the carets.
        doc.replace_with_carets(5..99, Rope::new(), |_| (0, 0));
        assert_eq!((doc.cursor, doc.anchor), (5, 2));
        assert_ne!(Document::default().id, Document::default().id);
    }
    #[test]
    fn replace_within_lines_keeps_every_line_number() {
        let text = "# foo\n## bar foo\r\ntext foo\n# end";
        let mut doc = Document::new(Rope::from_str(text));
        doc.take_line_edits();
        // Replace all of "foo" covers the first to the last match: lines 0 to 2.
        doc.replace_within_lines(2..26, Rope::from_str("x\n## bar x\r\ntext x"), |_| (0, 0));
        assert_eq!(doc.text.to_string(), "# x\n## bar x\r\ntext x\n# end");
        assert_eq!(doc.take_line_edits(), vec![LineEdit::keep(0)]);
        doc.undo();
        assert_eq!(doc.text.to_string(), text);
        assert_eq!(doc.take_line_edits(), vec![LineEdit::keep(0)]);
        doc.redo();
        assert_eq!(doc.take_line_edits(), vec![LineEdit::keep(0)]);
        // A change of the line count is reported like any other edit.
        doc.replace_within_lines(0..3, Rope::from_str("a\nb"), |_| (0, 0));
        assert_eq!(doc.take_line_edits()[0].delta, 1);
        doc.undo();
        assert_eq!(doc.take_line_edits()[0].delta, -1);
    }
    #[test]
    fn line_prefix_keeps_caret_and_selection() {
        let mut doc = Document::new(Rope::from_str("hello world"));
        doc.select(5, false);
        doc.prefix("## ", true);
        assert_eq!(doc.text.to_string(), "## hello world");
        assert_eq!(doc.cursor, 8);
        doc.undo();
        assert_eq!(doc.cursor, 5);
        doc.redo();
        assert_eq!((doc.cursor, doc.anchor), (8, 8));
        // A caret inside the removed marker moves to the end of the new marker.
        let mut doc = doc_at("# a", 1, 1);
        doc.prefix("## ", true);
        assert_eq!(doc.text.to_string(), "## a");
        assert_eq!(doc.cursor, 3);
        // A selection stays on its lines, so the command toggles them again.
        let mut doc = doc_at("a\nb\nc\nd", 0, 4);
        doc.prefix("- ", false);
        assert_eq!(doc.text.to_string(), "- a\n- b\nc\nd");
        assert_eq!(doc.selection(), 0..8);
        doc.prefix("- ", false);
        assert_eq!(doc.text.to_string(), "a\nb\nc\nd");
        doc.undo();
        doc.undo();
        assert_eq!(doc.text.to_string(), "a\nb\nc\nd");
    }
    #[test]
    fn same_heading_is_not_an_edit() {
        let mut doc = Document::new(Rope::from_str("# Title"));
        doc.select(3, false);
        doc.prefix("# ", true);
        assert!(!doc.dirty());
        assert_eq!(doc.revision, 0);
        assert_eq!(doc.cursor, 3);
        let mut doc = doc_at("# a\n## b", 0, 8);
        doc.prefix("# ", true);
        assert_eq!(doc.text.to_string(), "# a\n# b");
        doc.prefix("# ", true);
        assert_eq!(doc.revision, 1);
    }
    #[test]
    fn word_moves_stop_at_line_breaks_and_skip_space_runs() {
        let mut doc = Document::new(Rope::from_str("foo bar\nbaz"));
        doc.select(8, false);
        doc.delete(true, true);
        assert_eq!(doc.text.to_string(), "foo barbaz");
        let mut doc = Document::new(Rope::from_str("foo\r\nbar"));
        doc.select(5, false);
        doc.delete(true, true);
        assert_eq!(doc.text.to_string(), "foobar");
        let mut doc = Document::new(Rope::from_str("foo\nbar"));
        doc.select(3, false);
        doc.delete(false, true);
        assert_eq!(doc.text.to_string(), "foobar");
        let mut doc = Document::new(Rope::from_str("foo    bar"));
        doc.select(7, false);
        doc.delete(true, true);
        assert_eq!(doc.text.to_string(), "bar");
        doc.select(0, false);
        doc.horizontal(true, false, true);
        assert_eq!(doc.cursor, 3);
        let mut doc = Document::new(Rope::from_str("a   b"));
        doc.horizontal(true, false, true);
        doc.horizontal(true, false, true);
        assert_eq!(doc.cursor, 5);
    }
    #[test]
    fn indent_skips_blank_lines_and_keeps_direction() {
        let mut doc = doc_at("a\n\r\nb\n", 6, 0);
        doc.indent(false);
        assert_eq!(doc.text.to_string(), "    a\n\r\n    b\n");
        assert!(doc.cursor < doc.anchor);
        doc.undo();
        assert_eq!(doc.text.to_string(), "a\n\r\nb\n");
        let mut doc = doc_at("    a\n    b", 0, 11);
        doc.indent(true);
        assert_eq!(doc.text.to_string(), "a\nb");
        assert!(doc.cursor > doc.anchor);
    }
    #[test]
    fn enter_over_a_selection_inserts_one_line_break() {
        let mut doc = doc_at("- one\n- two", 4, 9);
        doc.enter();
        assert_eq!(doc.text.to_string(), "- on\nwo");
        doc.undo();
        assert_eq!(doc.text.to_string(), "- one\n- two");
    }
    #[test]
    fn state_history_stays_small_and_saves_still_match() {
        let mut doc = Document::default();
        for _ in 0..STATE_HISTORY + 100 {
            doc.insert("x");
        }
        assert!(doc.states.len() <= STATE_HISTORY);
        let revision = doc.revision;
        doc.mark_saved(revision, doc.text.clone());
        assert!(!doc.dirty());
        // A save that reports a revision from long ago keeps the document dirty.
        doc.mark_saved(1, doc.text.clone());
        assert!(doc.dirty());
    }
}
