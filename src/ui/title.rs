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
    /// The folder of the tab: the workspace, or the folder of a tab outside it.
    pub root: PathBuf,
    pub from: PathBuf,
    pub to: PathBuf,
    pub storage: Arc<LocalStorage>,
    /// The workspace generation when the rename was asked for.
    pub generation: u64,
}

/// What happens to a title rename that waited for a save, when the save is done.
#[derive(Debug, PartialEq)]
pub(super) enum WaitedRename {
    /// The file of the tab has another path now, for example after a rename from the tree.
    Drop,
    /// The save found that the file changed on disk, so the file is not renamed.
    Refuse,
    /// The rename starts. A closed tab is renamed too: the user asked for the rename.
    Start,
}

/// What happens to a title rename from `from` that waited for a save of `tab` (None when the
/// tab was closed). The `External` event of a save conflict comes before the `Saved` event,
/// so `tab.external` is set already.
pub(super) fn waited_rename(tab: Option<&Tab>, from: &Path) -> WaitedRename {
    match tab {
        Some(tab) if tab.path.as_deref() != Some(from) => WaitedRename::Drop,
        Some(tab) if tab.external.is_some() => WaitedRename::Refuse,
        _ => WaitedRename::Start,
    }
}

/// Gives the untitled `tab` the file `path` of folder `root`, which a title create made.
/// The text of the tab stays; the next save writes it to the file.
pub(super) fn attach_created(tab: &mut Tab, root: PathBuf, path: PathBuf, storage: Arc<LocalStorage>) {
    tab.path = Some(path);
    tab.root = Some(root);
    tab.storage = Some(storage);
    tab.suggested_name = None;
    // The new file is empty, like the saved text of an untitled tab. The save checks that
    // nothing else wrote to the file in the meantime.
    tab.guard_save = true;
    tab.disk_epoch += 1;
}

/// True when `title` gives no name: it is empty after the spaces and dots that a file name
/// cannot keep are removed.
fn empty_title(title: &str) -> bool {
    title.trim().trim_end_matches(['.', ' ']).is_empty()
}

/// The file name that the title `draft` gives an untitled note: None for an empty title,
/// or the reason why the title cannot be a file name.
fn untitled_name(draft: &str) -> Result<Option<String>, &'static str> {
    match empty_title(draft) {
        true => Ok(None),
        false => workspace::title_file_name(draft, None).map(Some),
    }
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

/// What a title commit does with the file of a tab.
#[derive(Debug, PartialEq)]
enum TitleRename {
    /// The file is not renamed, for the given reason.
    Refuse(&'static str),
    /// The name did not change. A rename that waits for a save is dropped.
    Keep,
    /// The rename starts when the running save is done.
    AfterSave,
    /// The rename starts now.
    Now,
}

/// What a title commit does when it renames the file of `tab` to `name`. `in_operation` is
/// true while a rename or delete of the file runs: then every name is refused, also the old
/// one, because the running rename still changes the name.
fn title_rename(tab: &Tab, name: &str, in_operation: bool) -> TitleRename {
    if in_operation {
        TitleRename::Refuse("a rename or delete of this file is still running.")
    } else if name == tab.name() {
        TitleRename::Keep
    } else if tab.external.is_some() {
        TitleRename::Refuse("the file changed on disk. Keep your edits or load the disk version first.")
    } else if tab.loading {
        TitleRename::Refuse("the file is still loading.")
    } else if tab.failed {
        TitleRename::Refuse("the file did not load completely.")
    } else if tab.saving {
        TitleRename::AfterSave
    } else {
        TitleRename::Now
    }
}

impl App {
    /// True when the title of tab `id` can be edited: to rename its file, also outside the
    /// workspace, or to name an untitled tab.
    pub(super) fn title_editable(&self, id: u64) -> bool {
        self.settings.show_title
            && self.tabs.get(&id).is_some_and(|tab| tab.path.is_none() || tab.root.is_some())
    }
    /// The file name that the tab strip and the window title show for `tab`: the draft
    /// while its title is edited, the new name while its rename or create waits or runs,
    /// else its name.
    pub(super) fn shown_name(&self, tab: &Tab) -> String {
        if let Some(edit) = self.title_edit.as_ref().filter(|edit| edit.tab == tab.id) {
            let old = tab.path.as_ref().map(|_| tab.name());
            return match workspace::title_file_name(&edit.input.text, old.as_deref()) {
                Ok(name) => name,
                Err(_) if empty_title(&edit.input.text) => tab.name(),
                Err(_) => edit.input.text.clone(),
            };
        }
        let file_name = |path: &Path| path.file_name().map(|name| name.to_string_lossy().into_owned());
        let pending = self
            .pending_renames
            .get(&tab.id)
            .filter(|rename| tab.path.as_ref() == Some(&rename.from))
            .map(|rename| rename.to.as_path());
        let running = || self.running.iter().find_map(|work| work.new_path(tab));
        pending.or_else(running).and_then(file_name).unwrap_or_else(|| tab.name())
    }
    /// The title text of tab `id` when it is not edited: the shown file name without its
    /// Markdown extension. Empty for an untitled tab without a name, which shows a
    /// placeholder.
    pub(super) fn shown_title(&self, id: u64) -> String {
        let Some(tab) = self.tabs.get(&id) else {
            return String::new();
        };
        let named = tab.path.is_some() || tab.suggested_name.is_some() || self.in_operation(id);
        match named {
            true => workspace::title_of(&self.shown_name(tab)).to_owned(),
            false => String::new(),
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
    /// Ends the title edit and renames the file to the draft, or names an untitled tab (see
    /// `name_untitled`). With `explicit` (Enter, Down, Tab), a name that cannot be used
    /// keeps the focus in the title and returns false. When the title only lost the focus,
    /// such a name is dropped. The status bar says why.
    pub(super) fn commit_title(&mut self, explicit: bool) -> bool {
        let Some(edit) = self.title_edit.take() else {
            return true;
        };
        self.title();
        self.redraw();
        let Some(tab) = self.tabs.get(&edit.tab) else {
            return true;
        };
        let Some(path) = tab.path.clone() else {
            return self.name_untitled(edit, explicit);
        };
        if edit.input.text == edit.original {
            return true;
        }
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
        let plan = title_rename(tab, &name, self.in_operation(edit.tab));
        // A tab outside the workspace renames its file through its own folder.
        let (Some(storage), Some(root)) = (tab.storage.clone(), tab.root.clone()) else {
            return true;
        };
        let rename = PendingRename {
            root,
            to: path.with_file_name(&name),
            from: path,
            storage,
            generation: self.generation,
        };
        match plan {
            TitleRename::Refuse(refusal) => self.status = format!("Not renamed: {refusal}"),
            TitleRename::Keep => {
                // The old name typed back cancels a rename that waits for the save.
                if self.pending_renames.remove(&edit.tab).is_some() {
                    self.status = format!("The file keeps the name {old_name}.");
                }
            }
            TitleRename::AfterSave => {
                // A rename now would move the file while the save writes it.
                self.pending_renames.insert(edit.tab, rename);
                self.status = "The file is renamed when the save is done.".into();
            }
            TitleRename::Now => self.start_rename(edit.tab, rename),
        }
        // The tab strip and the window title show the new name, or the old name again.
        self.title();
        true
    }
    /// Ends the title edit of the untitled tab of `edit`: the title names the note. With a
    /// workspace, this creates the file in the folder selected in the tree, and the tab
    /// gets the file. Without a workspace, the name waits for the next save, which opens
    /// Save as with that name. An empty title removes
    /// the name. Returns false like `commit_title`.
    fn name_untitled(&mut self, edit: TitleEdit, explicit: bool) -> bool {
        let id = edit.tab;
        // Enter on the same name tries again, for example after the create failed, but not
        // while the file is still being created.
        if edit.input.text == edit.original && (!explicit || self.in_operation(id)) {
            return true;
        }
        // While the file is created, the name stays. Without a name, the tab could be used
        // for another file before the create is done.
        if self.in_operation(id) {
            self.status = "Not named: the file of this note is still being created.".into();
            return true;
        }
        let name = match untitled_name(&edit.input.text) {
            Ok(Some(name)) => name,
            Ok(None) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    tab.suggested_name = None;
                }
                self.title();
                return true;
            }
            Err(problem) if explicit => {
                self.status = problem.into();
                self.title_edit = Some(edit);
                self.title();
                return false;
            }
            Err(problem) => {
                self.status = format!("Not named: {problem}");
                return true;
            }
        };
        if self.save_dialog == Some(id) {
            self.status = "Not named: finish the open Save as dialog first.".into();
            return true;
        }
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.suggested_name = Some(name.clone());
        }
        match (self.root.clone(), self.storage.clone()) {
            (Some(root), Some(storage)) => {
                let path = PathBuf::from(self.selected_folder()).join(&name);
                if self.files.binary_search(&path).is_ok() {
                    self.status = format!("Cannot create {name}: a file with that name already exists.");
                    if explicit {
                        self.title_edit = Some(edit);
                        self.title();
                        return false;
                    }
                    return true;
                }
                // `create` never replaces a file. The `Operation` event gives the file to
                // the tab, or shows why it was not created.
                let work = Work { root, operation: FileOp::Create(path), title: Some(id) };
                self.spawn_operation(storage, self.generation, work);
            }
            // Without a workspace there is no folder for the file. A Save as dialog here
            // would interrupt the writing, so the name waits for the first save.
            _ => self.status = format!("Ctrl+S saves the note as {name}."),
        }
        self.title();
        true
    }
    /// The file that a title create made for the untitled tab `id` in folder `root`. The tab
    /// gets the file and its text is saved to it.
    pub(super) fn title_created(&mut self, id: u64, root: PathBuf, path: PathBuf) {
        let storage = match (&self.root, &self.storage) {
            (Some(current), Some(storage)) if *current == root => storage.clone(),
            _ => Arc::new(LocalStorage::new(root.clone())),
        };
        let Some(tab) = self.tabs.get_mut(&id) else {
            // The tab was closed while the file was created: Reopen closed tab opens it.
            self.closed.push(SessionTab { root: Some(root), path, cursor: 0, top: 0 });
            return;
        };
        if tab.path.is_some() {
            // The tab got another file while the create ran, so the new file belongs to no
            // tab. It is still empty, so it is removed again; a tab that opened it keeps it.
            let open = self
                .tabs
                .values()
                .any(|tab| tab.root.as_ref() == Some(&root) && tab.path.as_ref() == Some(&path));
            if !open {
                // At worst, for example when the app quits first, the empty file stays.
                std::thread::spawn(move || {
                    let _ = storage.remove_empty(&path);
                });
            }
            return;
        }
        attach_created(tab, root, path, storage);
        // While a quit waits, the edits that it saw were saved or discarded already.
        if tab.document.dirty() && !seen_at_quit(self.quit_waiting.as_ref(), id, text_version(tab)) {
            self.save(id, false);
        }
        self.watch_tab(id);
    }
    /// True when the focused title belongs to an untitled tab.
    fn untitled_title(&self) -> bool {
        let edit = self.title_edit.as_ref();
        edit.is_some_and(|edit| self.tabs.get(&edit.tab).is_some_and(|tab| tab.path.is_none()))
    }
    /// Ends the title edit of an untitled note for Save as. A changed title names the note,
    /// so the Save as dialog suggests that name, but no file is made. While the file of the
    /// note is created, the name stays as it is.
    fn title_to_save_as(&mut self) {
        let Some(edit) = self.title_edit.take() else {
            return;
        };
        if edit.input.text != edit.original && !self.in_operation(edit.tab) {
            match untitled_name(&edit.input.text) {
                Ok(name) => {
                    if let Some(tab) = self.tabs.get_mut(&edit.tab) {
                        tab.suggested_name = name;
                    }
                }
                Err(problem) => self.status = format!("Not named: {problem}"),
            }
        }
        self.title();
        self.redraw();
    }
    /// Starts the title rename of tab `id`. Saves of the tab wait for it and then write to
    /// the new path.
    pub(super) fn start_rename(&mut self, id: u64, rename: PendingRename) {
        let work = Work { root: rename.root, operation: FileOp::Rename(rename.from, rename.to), title: Some(id) };
        // When the workspace changed while a save ran, the file is still renamed. The tree
        // of the new workspace does not change (see `operation_done`).
        self.spawn_operation(rename.storage, rename.generation, work);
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
            // Save as of an untitled note opens its dialog with the name from the title. It
            // does not make the file in the workspace first, as Enter does.
            Command::SaveAs if self.untitled_title() => {
                self.title_to_save_as();
                false
            }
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
    /// dialog or the find bar takes the keys, the title was turned off, or the text
    /// scrolled so that the title is out of view.
    pub(super) fn title_follow_focus(&mut self) {
        let Some(edit) = &self.title_edit else {
            return;
        };
        let lost = self.active_id() != Some(edit.tab)
            || self.overlay.as_ref().is_some_and(|overlay| overlay.focused)
            || !self.settings.show_title
            || self.tabs.get(&edit.tab).is_none_or(|tab| tab.view.top != 0);
        if lost {
            self.commit_title(false);
        }
    }
    /// A click at (`x`, `y`) on the title band of tab `id`. `text_x` is where the shown
    /// title text starts and `first` its first shown char. A click puts the caret there; a
    /// double click selects the whole title.
    pub(super) fn title_click(&mut self, id: u64, text_x: i32, first: usize, x: f64, y: f64) {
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
        let count = self.click_count(x, y);
        let text = self.title_edit.as_ref().map(|edit| edit.input.text.clone()).unwrap_or_default();
        let at = self.title_caret_at(&text, text_x, first, x);
        if let Some(edit) = &mut self.title_edit {
            edit.input.select_all = count > 1;
            edit.input.caret = (count == 1 && at < text.chars().count()).then_some(at);
        }
        self.redraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_title_create_gives_its_file_to_the_untitled_tab() {
        let create = Work { root: "/w".into(), operation: FileOp::Create("notes/Plan.md".into()), title: Some(7) };
        let mut tab = Tab::new(7);
        tab.suggested_name = Some("Plan.md".into());
        tab.document.insert("my text");
        // While the create runs, saves of its tab wait, and the tab shows the new name.
        assert!(create.holds(&tab));
        assert!(!create.holds(&Tab::new(8)));
        assert_eq!(create.new_path(&tab), Some(Path::new("notes/Plan.md")));
        // A create from the New file dialog belongs to no tab.
        let dialog = Work { title: None, ..create.clone() };
        assert!(!dialog.holds(&tab));
        assert_eq!(dialog.new_path(&tab), None);
        let epoch = tab.disk_epoch;
        let storage = Arc::new(LocalStorage::new("/w".into()));
        attach_created(&mut tab, "/w".into(), "notes/Plan.md".into(), storage.clone());
        assert_eq!(tab.path.as_deref(), Some(Path::new("notes/Plan.md")));
        assert_eq!(tab.root.as_deref(), Some(Path::new("/w")));
        assert!(tab.storage.as_ref().is_some_and(|s| Arc::ptr_eq(s, &storage)));
        assert_eq!(tab.suggested_name, None);
        assert_eq!(tab.name(), "Plan.md");
        // The text stays unsaved; the next save checks that the new file is still empty.
        assert_eq!(tab.document.text.to_string(), "my text");
        assert!(tab.document.dirty());
        assert!(tab.guard_save);
        assert_eq!(tab.disk_epoch, epoch + 1);
        // The create touches no file, so it does not hold the attached tab.
        assert!(!create.holds(&tab));
    }
    #[test]
    fn a_failed_title_create_leaves_the_tab_untitled_with_its_name() {
        let create = Work { root: "/w".into(), operation: FileOp::Create("Plan.md".into()), title: Some(7) };
        let mut tab = Tab::new(7);
        tab.suggested_name = Some("Plan.md".into());
        let mut running = vec![create.clone()];
        assert!(running.iter().any(|work| work.holds(&tab)));
        // `operation_done` takes the work out of `running` and does not attach the tab.
        running.retain(|work| *work != create);
        assert!(!running.iter().any(|work| work.holds(&tab)));
        assert_eq!(tab.path, None);
        assert!(tab.storage.is_none());
        // The tab keeps the name, so the title shows it and Save as suggests it.
        assert_eq!(tab.name(), "Plan.md");
        tab.suggested_name = None;
        assert_eq!(tab.name(), "Untitled.md");
    }
    #[test]
    fn title_commits_refuse_or_wait_in_the_right_order() {
        let mut tab = Tab::new(1);
        tab.path = Some("a.md".into());
        assert_eq!(title_rename(&tab, "b.md", false), TitleRename::Now);
        assert_eq!(title_rename(&tab, "a.md", false), TitleRename::Keep);
        // During a save the rename waits; the old name typed back drops the waiting rename.
        tab.saving = true;
        assert_eq!(title_rename(&tab, "b.md", false), TitleRename::AfterSave);
        assert_eq!(title_rename(&tab, "a.md", false), TitleRename::Keep);
        // While a rename or delete runs, every name is refused, also the old one.
        assert!(matches!(title_rename(&tab, "a.md", true), TitleRename::Refuse(_)));
        assert!(matches!(title_rename(&tab, "b.md", true), TitleRename::Refuse(_)));
        tab.saving = false;
        tab.external = Some(Rope::from_str("disk"));
        assert!(matches!(title_rename(&tab, "b.md", false), TitleRename::Refuse(_)));
        assert_eq!(title_rename(&tab, "a.md", false), TitleRename::Keep);
        tab.external = None;
        tab.loading = true;
        assert!(matches!(title_rename(&tab, "b.md", false), TitleRename::Refuse(_)));
    }
    #[test]
    fn a_waiting_rename_starts_only_without_a_conflict() {
        let mut tab = Tab::new(1);
        tab.path = Some("a.md".into());
        let from = Path::new("a.md");
        assert_eq!(waited_rename(Some(&tab), from), WaitedRename::Start);
        assert_eq!(waited_rename(None, from), WaitedRename::Start);
        tab.external = Some(Rope::from_str("disk"));
        assert_eq!(waited_rename(Some(&tab), from), WaitedRename::Refuse);
        tab.path = Some("moved.md".into());
        assert_eq!(waited_rename(Some(&tab), from), WaitedRename::Drop);
    }
    #[test]
    fn untitled_titles_give_a_name_none_or_a_reason() {
        assert_eq!(untitled_name("Plan"), Ok(Some("Plan.md".into())));
        assert_eq!(untitled_name(" . "), Ok(None));
        assert!(untitled_name("con").is_err());
    }
    #[test]
    fn empty_titles_give_no_name() {
        for title in ["", "   ", "...", " . . "] {
            assert!(empty_title(title), "{title:?}");
        }
        for title in ["a", " a. ", ".a"] {
            assert!(!empty_title(title), "{title:?}");
        }
    }
}
