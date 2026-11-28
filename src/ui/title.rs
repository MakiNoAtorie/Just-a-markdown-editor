//! The note title above the text: it shows the file name without its extension, and editing
//! it renames the file. The title is drawn in `gui.rs`; this file holds its focus, keys and
//! the rename.
use super::*;

/// The title that has keyboard focus, with its draft text.
pub(super) struct TitleEdit {
    pub tab: u64,
    pub input: LineInput,
    /// The title when editing started. An unchanged draft renames nothing.
    pub original: String,
}

/// A title rename that waits until the running save of its tab is done.
pub(super) struct PendingRename {
    pub from: PathBuf,
    pub to: PathBuf,
    pub storage: Arc<LocalStorage>,
    /// The workspace generation when the rename was asked for.
    pub generation: u64,
}

/// Commands that change the text. While the title has focus they do nothing, because the
/// text below the title does not have focus.
fn edits_text(command: Command) -> bool {
    matches!(
        command,
        Command::Undo
            | Command::Redo
            | Command::Bold
            | Command::Italic
            | Command::Strike
            | Command::Heading(_)
            | Command::Bullet
            | Command::Numbered
            | Command::InlineCode
            | Command::CodeBlock
            | Command::Link
            | Command::Indent
            | Command::Outdent
    )
}

impl App {
    /// True when the title of tab `id` can be edited to rename its file. In this version only
    /// saved files of the current workspace can be renamed this way.
    pub(super) fn title_editable(&self, id: u64) -> bool {
        self.settings.show_title
            && self
                .tabs
                .get(&id)
                .is_some_and(|tab| tab.path.is_some() && tab.root.is_some() && tab.root == self.root)
    }
    /// The file name that the tab strip and the window title show for `tab`: the draft
    /// while its title is edited, the new name while its rename waits or runs, else its name.
    pub(super) fn shown_name(&self, tab: &Tab) -> String {
        if let Some(edit) = self.title_edit.as_ref().filter(|edit| edit.tab == tab.id) {
            let old = tab.path.as_ref().map(|_| tab.name());
            return workspace::title_file_name(&edit.input.text, old.as_deref())
                .unwrap_or_else(|_| edit.input.text.clone());
        }
        let file_name = |path: &Path| path.file_name().map(|name| name.to_string_lossy().into_owned());
        let pending = self
            .pending_renames
            .get(&tab.id)
            .filter(|rename| tab.path.as_ref() == Some(&rename.from))
            .map(|rename| &rename.to);
        let running = || {
            self.running.iter().find_map(|operation| match operation {
                FileOp::Rename(from, to) if tab.root == self.root && tab.path.as_ref() == Some(from) => Some(to),
                _ => None,
            })
        };
        pending.or_else(running).and_then(|to| file_name(to)).unwrap_or_else(|| tab.name())
    }
    /// The title text of tab `id` when it is not edited: the shown file name without its
    /// Markdown extension. Empty for an untitled tab, which shows a placeholder.
    pub(super) fn shown_title(&self, id: u64) -> String {
        match self.tabs.get(&id) {
            Some(tab) if tab.path.is_some() => workspace::title_of(&self.shown_name(tab)).to_owned(),
            _ => String::new(),
        }
    }
    /// Gives the title of tab `id` the keyboard focus, with the caret at the end.
    pub(super) fn begin_title(&mut self, id: u64) {
        let text = self.shown_title(id);
        self.title_edit = Some(TitleEdit { tab: id, input: LineInput::new(&text), original: text });
        self.title();
        self.redraw();
    }
    /// Esc: drops the draft. The title shows the file name again.
    pub(super) fn cancel_title(&mut self) {
        if self.title_edit.take().is_some() {
            self.title();
            self.redraw();
        }
    }
    /// Ends the title edit and renames the file to the draft. With `explicit` (Enter, Down,
    /// Tab), a name that cannot be used keeps the focus in the title and returns false.
    /// When the title only lost the focus, such a name is dropped. The status bar says why.
    pub(super) fn commit_title(&mut self, explicit: bool) -> bool {
        let Some(edit) = self.title_edit.take() else {
            return true;
        };
        self.title();
        self.redraw();
        if edit.input.text == edit.original {
            return true;
        }
        let Some(tab) = self.tabs.get(&edit.tab) else {
            return true;
        };
        // An untitled tab has no file to rename yet.
        let Some(path) = tab.path.clone() else {
            return true;
        };
        let old_name = tab.name();
        let name = match workspace::title_file_name(&edit.input.text, Some(&old_name)) {
            Ok(name) => name,
            Err(problem) if explicit => {
                self.status = problem.into();
                self.title_edit = Some(edit);
                self.title();
                return false;
            }
            Err(problem) => {
                self.status = format!("Not renamed: {problem}");
                return true;
            }
        };
        if name == old_name {
            return true;
        }
        let refusal = if tab.root.is_none() || tab.root != self.root {
            Some("the file is outside the workspace.")
        } else if tab.external.is_some() {
            Some("the file changed on disk. Keep your edits or load the disk version first.")
        } else if tab.loading {
            Some("the file is still loading.")
        } else if tab.failed {
            Some("the file did not load completely.")
        } else if self.in_operation(edit.tab) {
            Some("a rename or delete of this file is still running.")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.status = format!("Not renamed: {refusal}");
            return true;
        }
        let Some(storage) = tab.storage.clone() else {
            return true;
        };
        let rename = PendingRename {
            to: path.with_file_name(&name),
            from: path,
            storage,
            generation: self.generation,
        };
        if tab.saving {
            // A rename now would move the file while the save writes it.
            self.pending_renames.insert(edit.tab, rename);
            self.status = "The file is renamed when the save is done.".into();
        } else {
            self.start_rename(rename);
        }
        self.title();
        true
    }
    /// Starts a title rename. Saves of the tab wait for it and then write to the new path.
    pub(super) fn start_rename(&mut self, rename: PendingRename) {
        let operation = FileOp::Rename(rename.from, rename.to);
        if rename.generation == self.generation {
            self.operation(operation);
        } else {
            // The workspace changed while the save ran. The file is still renamed; the
            // result belongs to the old workspace and is ignored.
            self.spawn_operation(rename.storage, rename.generation, operation);
        }
    }
    /// Enter, Down or Tab in the title: renames the file, then the caret goes to the start
    /// of the text.
    fn title_to_text(&mut self) {
        let Some(id) = self.title_edit.as_ref().map(|edit| edit.tab) else {
            return;
        };
        if self.commit_title(true) {
            if let Some(tab) = self.tabs.get_mut(&id) {
                tab.document.select(0, false);
                tab.view.ensure_cursor();
            }
        }
    }
    /// Inserts typed, pasted or composed text in the title. Only the first line is used, and
    /// characters that a file name cannot have are left out.
    pub(super) fn title_type(&mut self, text: &str) {
        let line = text.split(['\r', '\n']).next().unwrap_or_default();
        let allowed: String = line.chars().filter(|&c| workspace::title_char_allowed(c)).collect();
        let Some(edit) = &mut self.title_edit else {
            return;
        };
        edit.input.type_text(&allowed);
        if allowed.len() < line.len() {
            self.status = workspace::REFUSED_CHARACTERS.into();
        } else {
            self.status.clear();
        }
        self.title();
        self.redraw();
    }
    /// Copy, Cut, Paste and Select all while the title has focus. They work on the whole
    /// title, like in the dialog fields.
    fn title_command(&mut self, command: Command) {
        let Some(edit) = &mut self.title_edit else {
            return;
        };
        match command {
            Command::SelectAll => edit.input.select_all = true,
            Command::Copy | Command::Cut => {
                let text = edit.input.text.clone();
                if let Err(error) = self.clipboard.write(text) {
                    self.status = error;
                } else if command == Command::Cut {
                    edit.input.clear();
                }
            }
            Command::Paste => match self.clipboard.read() {
                Ok(text) => self.title_type(&text),
                Err(error) => self.status = error,
            },
            _ => {}
        }
        self.title();
        self.redraw();
    }
    /// Runs before `command` while the title has focus. Returns true when the command was
    /// handled here. Commands that leave the title rename the file first.
    pub(super) fn title_before_command(&mut self, command: Command) -> bool {
        if self.title_edit.is_none() {
            return false;
        }
        match command {
            Command::Copy | Command::Cut | Command::Paste | Command::SelectAll => {
                self.title_command(command);
                true
            }
            command if edits_text(command) => true,
            // These change the view only; the title keeps the focus.
            Command::ToggleTree | Command::ToggleOutline | Command::ToggleMarkers | Command::Focus | Command::WordCount => false,
            _ => {
                self.commit_title(false);
                false
            }
        }
    }
    /// A key while the title has focus, without Ctrl or Alt. Returns false for keys that the
    /// title does not use; then app shortcuts such as F11 still work.
    pub(super) fn title_key(&mut self, key: &Key, text: Option<&str>) -> bool {
        let composing = !self.preedit.is_empty();
        let Some(edit) = &mut self.title_edit else {
            return false;
        };
        match key {
            Key::Named(NamedKey::Enter | NamedKey::ArrowDown | NamedKey::Tab) => self.title_to_text(),
            Key::Named(NamedKey::Escape) => {
                self.cancel_title();
                self.status.clear();
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight) => {
                edit.input.edit(matches!(key, Key::Named(NamedKey::ArrowLeft)), false);
            }
            Key::Named(NamedKey::Backspace | NamedKey::Delete) => {
                edit.input.edit(matches!(key, Key::Named(NamedKey::Backspace)), true);
                self.title();
            }
            Key::Named(NamedKey::Home | NamedKey::ArrowUp) => edit.input.jump(true),
            Key::Named(NamedKey::End) => edit.input.jump(false),
            // winit reports space as a named key and a repeated dead key as Dead, both with text.
            Key::Character(_) | Key::Named(NamedKey::Space) | Key::Dead(_) => {
                if let Some(text) = text.filter(|_| !composing) {
                    self.title_type(text);
                }
            }
            _ => return false,
        }
        self.redraw();
        true
    }
    /// Renames from the title when it lost the focus: another tab or pane is active, a
    /// dialog or the find bar takes the keys, or the title was turned off.
    pub(super) fn title_follow_focus(&mut self) {
        let Some(edit) = &self.title_edit else {
            return;
        };
        let lost = self.active_id() != Some(edit.tab)
            || self.overlay.as_ref().is_some_and(|overlay| overlay.focused)
            || !self.settings.show_title;
        if lost {
            self.commit_title(false);
        }
    }
    /// A click on the title band of tab `id`. `text_x` is where the shown title text starts
    /// and `first` its first shown char.
    pub(super) fn title_click(&mut self, id: u64, text_x: i32, first: usize, x: f64) {
        // Like a click in the text, the click takes the keys from the docked find bar.
        if let Some(overlay) = self.overlay.as_mut().filter(|overlay| overlay.docked()) {
            overlay.focused = false;
        }
        if !self.title_editable(id) {
            return;
        }
        if self.title_edit.as_ref().is_none_or(|edit| edit.tab != id) {
            self.commit_title(false);
            self.begin_title(id);
        }
        let text = self.title_edit.as_ref().map(|edit| edit.input.text.clone()).unwrap_or_default();
        let at = self.title_caret_at(&text, text_x, first, x);
        if let Some(edit) = &mut self.title_edit {
            edit.input.select_all = false;
            edit.input.caret = (at < text.chars().count()).then_some(at);
        }
        self.redraw();
    }
}
