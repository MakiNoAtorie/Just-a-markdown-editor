use crate::core::{commands::Command, workspace::Match};
use crate::ui::input::LineInput;
use std::path::PathBuf;

#[derive(Clone, PartialEq)]
pub enum Kind {
    Palette,
    QuickOpen,
    Headings,
    GotoLine,
    Find,
    Replace,
    FolderSearch,
    Recent,
    Settings,
    Keymap,
    Setting(String),
    Shortcut(String),
    Create,
    CreateFolder,
    Rename(PathBuf),
    Delete(PathBuf),
    Close(u64),
    Quit,
    ChangeWorkspace(PathBuf),
}
#[derive(Clone)]
pub enum Action {
    Command(Command),
    File(PathBuf),
    Heading(usize),
    Match(Match),
    Folder(PathBuf),
    Setting(String),
    Shortcut(String),
}
#[derive(Clone)]
pub struct Row {
    pub label: String,
    pub hint: String,
    pub action: Action,
}
pub struct Overlay {
    pub kind: Kind,
    pub query: String,
    pub replacement: String,
    pub secondary: bool,
    pub selected: usize,
    pub rows: Vec<Row>,
    pub version: u64,
    pub pending: bool,
    pub select_all: bool,
    /// Caret position in the active field, in chars; `None` means the end.
    pub caret: Option<usize>,
    pub case: bool,
    /// Validation message shown inside the dialog.
    pub note: String,
    pub scroll: usize,
    pub visible: usize,
    /// Whether keystrokes go to this overlay; a docked find bar loses focus when you click the text.
    pub focused: bool,
}
impl Overlay {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            query: String::new(),
            replacement: String::new(),
            secondary: false,
            selected: 0,
            rows: Vec::new(),
            version: 0,
            pending: false,
            select_all: false,
            caret: None,
            case: false,
            note: String::new(),
            scroll: 0,
            visible: 10,
            focused: true,
        }
    }
    /// Find and replace live in a bar above the text instead of a centred box.
    pub fn docked(&self) -> bool {
        matches!(self.kind, Kind::Find | Kind::Replace)
    }
    pub fn title(&self) -> &str {
        match &self.kind {
            Kind::Palette => "Command palette",
            Kind::QuickOpen => "Go to file",
            Kind::Headings => "Jump to heading",
            Kind::Find => "Find in this file",
            Kind::Replace => "Find and replace",
            Kind::FolderSearch => "Search the workspace",
            Kind::Recent => "Open recent folder",
            Kind::Settings => "Settings",
            Kind::Keymap => "Keyboard shortcuts",
            Kind::Setting(_) => "Choose a font",
            Kind::Shortcut(_) => "Change shortcut",
            Kind::GotoLine => "Go to line",
            Kind::Create => "New Markdown file",
            Kind::Rename(_) => "Rename",
            Kind::CreateFolder => "New folder",
            Kind::Delete(_) => "Move to Recycle Bin",
            Kind::Close(_) | Kind::Quit | Kind::ChangeWorkspace(_) => "Unsaved changes",
        }
    }
    pub fn placeholder(&self) -> &str {
        match &self.kind {
            Kind::Palette => "Type a command…",
            Kind::QuickOpen => "Type a file name…",
            Kind::Headings => "Type a heading…",
            Kind::Find | Kind::Replace => "Find…",
            Kind::FolderSearch => "Search all notes…",
            Kind::Setting(_) => "Type to filter fonts…",
            Kind::Keymap => "Filter commands…",
            Kind::Recent => "Type a folder name…",
            Kind::GotoLine => "Line number",
            Kind::Create | Kind::Rename(_) | Kind::CreateFolder => "folder/name.md",
            _ => "",
        }
    }
    /// Small centred boxes with buttons, as opposed to searchable lists.
    pub fn is_dialog(&self) -> bool {
        matches!(
            self.kind,
            Kind::Settings
                | Kind::Shortcut(_)
                | Kind::GotoLine
                | Kind::Create
                | Kind::CreateFolder
                | Kind::Rename(_)
                | Kind::Delete(_)
                | Kind::Close(_)
                | Kind::Quit
                | Kind::ChangeWorkspace(_)
        )
    }
    pub fn has_input(&self) -> bool {
        !matches!(
            self.kind,
            Kind::Settings
                | Kind::Shortcut(_)
                | Kind::Delete(_)
                | Kind::Close(_)
                | Kind::Quit
                | Kind::ChangeWorkspace(_)
        )
    }
    pub fn input(&mut self) -> &mut String {
        if self.secondary {
            &mut self.replacement
        } else {
            &mut self.query
        }
    }
    /// Runs `edit` on the active field as a `LineInput`, then keeps its text, caret and selection.
    fn with_input<R>(&mut self, edit: impl FnOnce(&mut LineInput) -> R) -> R {
        let mut line = LineInput {
            text: std::mem::take(self.input()),
            caret: self.caret,
            select_all: self.select_all,
        };
        let result = edit(&mut line);
        *self.input() = line.text;
        self.caret = line.caret;
        self.select_all = line.select_all;
        result
    }
    pub fn type_text(&mut self, text: &str) {
        if self.with_input(|line| line.type_text(text)) {
            self.note.clear();
        }
    }
    /// Scrolls the result list so the selected row is on screen.
    pub fn reveal(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + self.visible {
            self.scroll = self.selected + 1 - self.visible;
        }
    }
    pub fn caret(&mut self) -> usize {
        self.with_input(|line| line.caret())
    }
    /// Moves the caret one char, or with `delete` removes the char before (`back`) or after it.
    pub fn edit(&mut self, back: bool, delete: bool) {
        self.note.clear();
        self.with_input(|line| line.edit(back, delete));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_go_to_the_active_field() {
        let mut overlay = Overlay::new(Kind::Replace);
        overlay.query = "find".into();
        overlay.secondary = true;
        overlay.type_text("new");
        overlay.edit(true, true);
        assert_eq!((overlay.query.as_str(), overlay.replacement.as_str()), ("find", "ne"));
        overlay.note = "old note".into();
        overlay.type_text("\t");
        assert_eq!(overlay.note, "old note");
        overlay.type_text("w");
        assert!(overlay.note.is_empty());
    }
}
