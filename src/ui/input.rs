//! A one-line text input with a caret. The overlay fields and the note title use it.

#[derive(Clone, Default, Debug, PartialEq)]
pub struct LineInput {
    pub text: String,
    /// Caret position in chars; `None` means the end.
    pub caret: Option<usize>,
    /// The whole text is selected: typing replaces it and Backspace removes it.
    pub select_all: bool,
}
impl LineInput {
    pub fn new(text: &str) -> Self {
        Self { text: text.to_owned(), ..Self::default() }
    }
    /// The caret position in chars, at most the text length.
    pub fn caret(&self) -> usize {
        let len = self.text.chars().count();
        self.caret.unwrap_or(len).min(len)
    }
    /// Inserts `text` at the caret without its control characters. Returns false when
    /// nothing was left to insert; then the field stays as it was, also when all is selected.
    pub fn type_text(&mut self, text: &str) -> bool {
        let text: String = text.chars().filter(|c| !c.is_control()).collect();
        if text.is_empty() {
            return false;
        }
        if self.select_all {
            self.text.clear();
            self.select_all = false;
            self.caret = None;
        }
        let at = self.caret();
        let byte = self.text.char_indices().nth(at).map_or(self.text.len(), |(i, _)| i);
        self.text.insert_str(byte, &text);
        let end = self.text.chars().count();
        let moved = at + text.chars().count();
        self.caret = (moved < end).then_some(moved);
        true
    }
    /// Moves the caret one char, or with `delete` removes the char before (`back`) or after it.
    pub fn edit(&mut self, back: bool, delete: bool) {
        if self.select_all {
            self.select_all = false;
            if delete {
                self.text.clear();
                self.caret = None;
                return;
            }
            // Left goes to the start and Right to the end of the text.
            let has_text = !self.text.is_empty();
            self.caret = if back && has_text { Some(0) } else { None };
            return;
        }
        let at = self.caret();
        let len = self.text.chars().count();
        let target = if back { at.saturating_sub(1) } else { (at + 1).min(len) };
        if delete {
            let (from, to) = (at.min(target), at.max(target));
            let bytes: Vec<_> = self.text.char_indices().map(|(i, _)| i).chain([self.text.len()]).collect();
            self.text.replace_range(bytes[from]..bytes[to], "");
            self.caret = (from < len - (to - from)).then_some(from);
        } else {
            self.caret = (target < len).then_some(target);
        }
    }
    /// Home (`start`) or End: moves the caret and ends a select-all.
    pub fn jump(&mut self, start: bool) {
        self.select_all = false;
        self.caret = start.then_some(0);
    }
    /// Removes all text, for example after Cut.
    pub fn clear(&mut self) {
        self.text.clear();
        self.select_all = false;
        self.caret = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(text: &str) -> LineInput {
        LineInput { select_all: true, ..LineInput::new(text) }
    }

    #[test]
    fn left_with_all_selected_goes_to_the_start() {
        let mut input = selected("hello");
        input.edit(true, false);
        assert!(!input.select_all);
        assert_eq!(input.caret(), 0);
        assert_eq!(input.text, "hello");
    }

    #[test]
    fn right_with_all_selected_goes_to_the_end() {
        let mut input = selected("hello");
        input.caret = Some(1);
        input.edit(false, false);
        assert!(!input.select_all);
        assert_eq!(input.caret(), 5);
    }

    #[test]
    fn empty_paste_keeps_the_selected_text() {
        let mut input = selected("hello");
        assert!(!input.type_text("\r\n\t"));
        assert_eq!(input.text, "hello");
        assert!(input.select_all);
        assert!(input.type_text("x"));
        assert_eq!(input.text, "x");
    }

    #[test]
    fn typing_and_deleting_follow_the_caret_in_chars() {
        let mut input = LineInput::new("aé");
        input.jump(true);
        input.type_text("日");
        assert_eq!((input.text.as_str(), input.caret()), ("日aé", 1));
        input.edit(false, true);
        assert_eq!((input.text.as_str(), input.caret()), ("日é", 1));
        input.edit(true, true);
        assert_eq!((input.text.as_str(), input.caret()), ("é", 0));
        input.jump(false);
        input.edit(true, true);
        assert_eq!((input.text.as_str(), input.caret), ("", None));
        // Backspace at the start and Delete at the end do nothing.
        input.edit(true, true);
        input.edit(false, true);
        assert_eq!(input.text, "");
    }

    #[test]
    fn delete_with_all_selected_clears_the_text() {
        let mut input = selected("hello");
        input.edit(false, true);
        assert_eq!((input.text.as_str(), input.select_all), ("", false));
    }
}
