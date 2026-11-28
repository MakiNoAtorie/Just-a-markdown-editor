use crate::{
    APP_NAME,
    core::{
        buffer::{Document, LineEdit},
        commands::{self, COMMANDS, Command},
        config::{Session, SessionSplit, SessionTab, Settings, WindowState},
        markdown::{self, BlockIndex},
        storage::{Entry, LocalStorage, ReadEvent},
        workspace,
    },
    platform::{self, Clipboard},
    render::{
        CpuRenderer, Rect,
        theme::{Palette, color},
    },
    ui::{
        input::LineInput,
        layout::{Divider, Pane, Split},
        menu::{HEADING_MENU, Popup},
        overlay::{Action, Kind, Overlay, Row},
        tab::Tab,
    },
};
#[path = "gui.rs"]
mod gui;
#[path = "title.rs"]
mod title;
use title::{waited_rename, PendingRename, TitleEdit, WaitedRename};
use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Motion, Shaping, fontdb};
use ropey::Rope;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition},
    event::{ElementState, Ime, MouseButton, MouseScrollDelta, StartCause, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy},
    keyboard::{Key, ModifiersState, NamedKey},
    window::{CursorIcon, Fullscreen, Theme, Window, WindowId},
};

pub enum UserEvent {
    TabWatched(u64, notify::RecommendedWatcher),
    TabChanged(u64),
    Chosen(Option<PathBuf>, Choose),
    Read(u64, ReadEvent),
    /// Tab id, disk epoch and revision of the saved snapshot, the snapshot, and the result.
    Saved(u64, u64, u64, Rope, Result<(), String>),
    Indexed(u64, u64, u64, BlockIndex),
    Fonts(fontdb::Database),
    /// The workspace watcher and its `watch_version`.
    /// A failed start carries its error, so a superseded start shows nothing.
    Watched(u64, Result<notify::RecommendedWatcher, String>),
    Changed(u64, PathBuf),
    External(u64, u64, u64, Rope),
    Listed(u64, PathBuf, Vec<Entry>),
    /// Workspace generation, the indexed files, and a status note when the walk stopped early.
    Files(u64, Arc<Vec<PathBuf>>, Option<String>),
    Rows(u64, Vec<Row>),
    /// Settings, session, and the settings.toml error if the file was rejected.
    Config(Settings, Option<Session>, Option<String>),
    /// Workspace generation, the operation, and its result.
    Operation(u64, Work, Result<(), String>),
    Error(String),
    /// True for the final write before quit.
    SessionSaved(bool, Result<(), String>),
    /// The status note of a finished HTML export.
    Exported(String),
    /// Tab id, document id and revision of the searched text, the cursor and anchor at the
    /// start, and what changed (`None`: no matches).
    Replaced(u64, u64, u64, [usize; 2], Option<workspace::Replacement>),
    ConfigWatch(notify::RecommendedWatcher),
    ConfigChanged,
    SettingsUpdated(Result<Settings, String>),
    OpenResolved(Resolved),
}
/// Files and folders from Open file, drag and drop or the command line, after the worker of
/// `open_paths` read the disk.
pub struct Resolved {
    /// Files to open as (folder, file name), `None` for a file that cannot be opened.
    files: Vec<Option<(PathBuf, PathBuf)>>,
    /// A folder to open as the workspace. Then `files` is empty.
    folder: Option<PathBuf>,
    /// Notes for the status bar about the paths that are not opened.
    notes: Vec<String>,
}
/// Sorts out the paths of `open_paths`: `markdown` have a Markdown extension, `other` are
/// the rest. The first folder is opened as the workspace, and then nothing else is opened.
/// This reads the disk.
fn resolve_paths(markdown: &[PathBuf], other: &[PathBuf], current: Option<&Path>) -> Resolved {
    let name = |path: &Path| path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned();
    // A folder can also have a Markdown extension in its name.
    let (mut folders, markdown): (Vec<&PathBuf>, Vec<&PathBuf>) = markdown.iter().partition(|path| path.is_dir());
    let (other_folders, others): (Vec<&PathBuf>, Vec<&PathBuf>) = other.iter().partition(|path| path.is_dir());
    folders.extend(other_folders);
    let mut notes = Vec::new();
    if let Some(&first) = folders.first() {
        let skipped = markdown.len() + others.len() + folders.len() - 1;
        if skipped > 0 {
            notes.push(format!("Only the folder {} is opened, not the {skipped} other items", name(first)));
        }
        // The canonical form also makes a relative command-line argument absolute.
        let folder = first.canonicalize().ok().map(|folder| platform::plain_path(&folder));
        if folder.is_none() {
            notes.push(format!("Cannot open the folder {}", name(first)));
        }
        return Resolved { files: Vec::new(), folder, notes };
    }
    if let Some(&path) = others.first() {
        notes.push(match others.len() {
            1 => format!("Only Markdown files can be opened: {}", name(path)),
            n => format!("Only Markdown files can be opened: {} and {} more", name(path), n - 1),
        });
    }
    let files = markdown.into_iter().map(|path| platform::workspace_file(path, current)).collect();
    Resolved { files, folder: None, notes }
}
#[derive(Clone, Copy)]
pub enum Choose {
    Folder,
    File,
    Save(u64),
}
#[derive(Clone, PartialEq, Eq)]
pub enum FileOp {
    Create(PathBuf),
    CreateFolder(PathBuf),
    Rename(PathBuf, PathBuf),
    Delete(PathBuf),
}
impl FileOp {
    /// True when `path` is a file or folder that this running operation touches.
    fn touches(&self, path: &Path) -> bool {
        match self {
            FileOp::Rename(old, new) => path.starts_with(old) || path.starts_with(new),
            FileOp::Delete(target) => path.starts_with(target),
            FileOp::Create(_) | FileOp::CreateFolder(_) => false,
        }
    }
    /// The path of the open tabs to check against the disk after the operation: the new path
    /// of a renamed file, and the old path when the rename or delete failed. After a delete
    /// the files are gone, so there is nothing to check.
    fn tabs_path(&self, succeeded: bool) -> Option<&Path> {
        match self {
            FileOp::Rename(old, new) => Some(if succeeded { new } else { old }),
            FileOp::Delete(target) => (!succeeded).then_some(target.as_path()),
            FileOp::Create(_) | FileOp::CreateFolder(_) => None,
        }
    }
}
/// A file operation that runs on a thread, with the folder that it works in.
#[derive(Clone, PartialEq, Eq)]
pub struct Work {
    /// The workspace, or the folder of a tab outside the workspace.
    root: PathBuf,
    operation: FileOp,
    /// The tab whose note title started the operation. A title rename does not select the
    /// file in the tree, and a title create puts its file in this tab.
    title: Option<u64>,
}
impl Work {
    /// True when this running operation holds the file of `tab`: a rename or delete of it,
    /// in the same folder, or the create of the file for the title of the untitled `tab`.
    /// Saves of the tab wait, because they would write the old file or no file.
    fn holds(&self, tab: &Tab) -> bool {
        match &tab.path {
            Some(path) => tab.root.as_ref() == Some(&self.root) && self.operation.touches(path),
            None => self.title == Some(tab.id) && matches!(self.operation, FileOp::Create(_)),
        }
    }
    /// The path that `tab` gets when this title operation is done: the new path of a file
    /// that its title renames, or the file that a title create makes for the untitled `tab`.
    /// The tab strip shows it while the operation runs, because the title already shows
    /// the new name. A rename from the tree shows the new name only when it is done.
    fn new_path(&self, tab: &Tab) -> Option<&Path> {
        match (&self.operation, &tab.path) {
            (FileOp::Rename(from, to), Some(path))
                if self.title.is_some() && tab.root.as_ref() == Some(&self.root) && path == from =>
            {
                Some(to)
            }
            (FileOp::Create(path), None) if self.title == Some(tab.id) => Some(path),
            _ => None,
        }
    }
}
/// The path of `path` after `from` was renamed to `to`, or None when the rename does not
/// move it. `from` can be the file itself or a folder above it.
fn moved_path(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    Some(if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) })
}
/// Moves the Reopen closed tab entries of folder `root` with a rename that worked, so that
/// a tab closed while its file was renamed opens the file under the new name.
fn move_closed(closed: &mut [SessionTab], root: &Path, from: &Path, to: &Path) {
    for entry in closed.iter_mut().filter(|entry| entry.root.as_deref() == Some(root)) {
        if let Some(path) = moved_path(&entry.path, from, to) {
            entry.path = path;
        }
    }
}
struct Scan {
    tab: u64,
    epoch: u64,
    revision: u64,
    rope: Option<Rope>,
    dirty: std::ops::Range<usize>,
}
#[derive(Clone)]
enum Hit {
    Command(Command),
    Tab(u64, usize),
    Close(u64),
    Tree(PathBuf, bool),
    Heading(usize, bool),
    Row(usize),
    TreeResize,
    OutlineResize,
    Scrollbar(u64),
    Divider(usize),
    /// The title band of a tab: the tab, the x where the shown title starts, and its first
    /// shown char.
    Title(u64, i32, usize),
    Do(Act),
}
/// Clicks on custom-drawn controls; handled in `App::act`.
#[derive(Clone)]
enum Act {
    Menu(usize),
    Heading,
    Run(Command),
    Dismiss,
    Block,
    Press(&'static str),
    Field(bool),
    Case,
    Replace(bool),
    Theme(&'static str),
    Toggle(&'static str),
    Accent(u32),
    Step(&'static str, i32),
    Font(&'static str),
    ClearShortcut,
    ResetShortcut,
    MatchStep(i32),
    ToggleReplace,
}
#[derive(Clone)]
enum Drag {
    Selection(u64),
    Tab(u64, u64, PhysicalPosition<f64>),
    TreeResize,
    OutlineResize,
    Scrollbar(u64),
    Divider(usize),
}
fn contains(rect: Rect, x: f64, y: f64) -> bool {
    x >= rect.x as f64
        && y >= rect.y as f64
        && x < rect.x as f64 + rect.width as f64
        && y < rect.y as f64 + rect.height as f64
}

pub struct App {
    proxy: EventLoopProxy<UserEvent>,
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    renderer: CpuRenderer,
    fonts: FontSystem,
    labels: HashMap<String, Buffer>,
    font_names: Vec<String>,
    settings: Settings,
    tabs: BTreeMap<u64, Tab>,
    split: Split,
    active_pane: u64,
    next_id: u64,
    scanner: mpsc::Sender<Scan>,
    root: Option<PathBuf>,
    storage: Option<Arc<LocalStorage>>,
    watcher: Option<notify::RecommendedWatcher>,
    /// Counts the workspace watchers that were started, so that only the newest one is kept.
    watch_version: u64,
    /// The folders that the workspace watcher watches without their subfolders, or None for a
    /// recursive watch of the whole tree (see `update_watch`).
    watch_scope: Option<BTreeSet<PathBuf>>,
    /// Workspace watcher events waiting for one batched refresh in `autosave`.
    changes: Option<workspace::ChangeBatch>,
    generation: u64,
    tree: BTreeMap<PathBuf, Vec<Entry>>,
    expanded: BTreeSet<PathBuf>,
    tree_selected: Option<PathBuf>,
    tree_top: usize,
    outline_top: usize,
    /// Folded outline headings as (tab id, heading line).
    folded: BTreeSet<(u64, usize)>,
    /// The tab that `outline_top` belongs to.
    outline_tab: Option<u64>,
    files: Arc<Vec<PathBuf>>,
    /// The last index walk stopped at a limit, so it holds only part of the workspace.
    index_partial: bool,
    show_tree: bool,
    show_outline: bool,
    tree_width: f32,
    outline_width: f32,
    closed: Vec<SessionTab>,
    overlay: Option<Overlay>,
    /// The text that the find bar results come from: (tab id, disk epoch, revision, loading).
    find_source: Option<(u64, u64, u64, bool)>,
    /// Select the current result when find results arrive. False when the search runs again
    /// only because the text changed, so the caret stays where the user put it.
    find_preview: bool,
    hits: Vec<(Rect, Hit)>,
    pane_rects: Vec<(u64, Rect)>,
    /// First visible tab of each pane's tab strip, so the strip moves only when needed.
    tab_strips: HashMap<u64, usize>,
    drag: Option<Drag>,
    mouse: PhysicalPosition<f64>,
    modifiers: ModifiersState,
    clipboard: Clipboard,
    preedit: String,
    /// Caret area of the input field that gets IME text, set while that field is painted.
    ime_field: Option<Rect>,
    status: String,
    search_version: Arc<AtomicU64>,
    config_storage: Arc<LocalStorage>,
    config_watcher: Option<notify::RecommendedWatcher>,
    session_closing: bool,
    after_save: Option<Kind>,
    scale: f32,
    started: Instant,
    first_frame: bool,
    measuring: bool,
    popup: Option<Popup>,
    hover: Option<usize>,
    cursor_icon: CursorIcon,
    /// settings.toml did not parse; do not overwrite it with defaults.
    settings_error: bool,
    dividers: Vec<Divider>,
    widths: HashMap<String, f32>,
    in_modal: bool,
    preview_font: Option<String>,
    shortcut_key: String,
    tree_rect: Option<Rect>,
    outline_rect: Option<Rect>,
    clicks: (Instant, PhysicalPosition<f64>, u8),
    wheel: f32,
    session_due: Option<Instant>,
    /// The first `Config` event was applied. Before it, a write would replace the files on disk
    /// with defaults.
    config_loaded: bool,
    /// A session save at quit failed and was reported, so the next Quit closes the app anyway.
    quit_anyway: bool,
    /// Writes settings.toml and session.toml in order; it starts on the first write.
    config_writer: Option<ConfigWriter>,
    system_light: bool,
    hover_since: Option<Instant>,
    recent: Vec<PathBuf>,
    /// The last known size and position of the normal window (not maximized, minimized or
    /// fullscreen), and if the window was maximized.
    saved_window: Option<WindowState>,
    /// Files dropped on the window since the last `about_to_wait`. Windows sends one event
    /// per file, so the files of one drop are opened together.
    dropped: Vec<PathBuf>,
    /// The tab whose Save as dialog is open. Only one dialog opens at a time.
    save_dialog: Option<u64>,
    /// The open Save as dialog belongs to a waiting Close, Quit or Change workspace, so its
    /// Cancel stops that action. A Save as that the user opened does not.
    flow_dialog: bool,
    /// Outside-workspace tabs whose file changed, checked once the events stop.
    tab_changes: Option<TabChanges>,
    /// File operations that still run, also those of an older workspace. Saves of the tabs
    /// that they hold wait (see `Work::holds`), and the watcher checks skip these files.
    running: Vec<Work>,
    /// Tabs whose save waits for a running file operation.
    waiting_saves: BTreeSet<u64>,
    /// File operation, save and export threads that did not send their result yet, also
    /// the saves of closed tabs. Quit waits for them.
    write_threads: usize,
    /// Quit waits for running file operations, exports and saves. Holds the text version of
    /// each tab when Quit was chosen, so that edits made while it waits are not lost (see
    /// `continue_quit`), and so that autosave does not write the edits that it saw.
    quit_waiting: Option<BTreeMap<u64, TextVersion>>,
    /// The note title that has keyboard focus (see `title.rs`).
    title_edit: Option<TitleEdit>,
    /// Title renames that wait for a running save of their tab, by tab id.
    pending_renames: BTreeMap<u64, PendingRename>,
}
/// Word around `pos` for double-click selection; scans at most 256 chars each way.
fn word_bounds(text: &Rope, pos: usize) -> (usize, usize) {
    let len = text.len_chars();
    let pos = pos.min(len);
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let probe = if pos < len && !matches!(text.char(pos), '\n' | '\r') {
        text.char(pos)
    } else if pos > 0 {
        text.char(pos - 1)
    } else {
        return (0, 0);
    };
    let class = word(probe);
    let same = |c: char| word(c) == class && !matches!(c, '\n' | '\r');
    let (mut start, mut end) = (pos, pos);
    while start > 0 && pos - start < 256 && same(text.char(start - 1)) {
        start -= 1;
    }
    while end < len && end - pos < 256 && same(text.char(end)) {
        end += 1;
    }
    (start, end)
}
/// Whether the char at `index` is the mark of a task box (`[ ]`, `[x]` or `[X]`), and if the
/// box is checked. Click targets come from the last frame, so the text can have changed since.
fn task_mark(text: &Rope, index: usize) -> Option<bool> {
    if index == 0 || index + 1 >= text.len_chars() {
        return None;
    }
    let mark = text.char(index);
    let boxed = text.char(index - 1) == '[' && text.char(index + 1) == ']';
    (boxed && matches!(mark, ' ' | 'x' | 'X')).then_some(mark != ' ')
}
/// The char range of a find result row.
fn match_range(row: &Row) -> Option<(usize, usize)> {
    match &row.action {
        Action::Match(found) => Some((found.start, found.end)),
        _ => None,
    }
}
/// Index of the match to go to from char `from`: the first match that starts at or after it,
/// or, going back, the last match that ends at or before it. Wraps around at both ends.
/// `ranges` must be sorted and must not be empty.
fn next_match(ranges: &[(usize, usize)], from: usize, forward: bool) -> usize {
    if forward {
        let index = ranges.partition_point(|&(start, _)| start < from);
        if index == ranges.len() { 0 } else { index }
    } else {
        let index = ranges.partition_point(|&(_, end)| end <= from);
        if index == 0 { ranges.len() - 1 } else { index - 1 }
    }
}
/// The position in `after` at the same line and column as `position` in `before`.
/// Replace All keeps the line breaks (find bar fields have none), so this keeps the view
/// top on its line when the text before it gets longer or shorter.
fn same_line_column(before: &Rope, after: &Rope, position: usize) -> usize {
    let position = position.min(before.len_chars());
    let line = before.char_to_line(position);
    let column = position - before.line_to_char(line);
    let line = line.min(after.len_lines() - 1);
    let end = if line + 1 < after.len_lines() {
        after.line_to_char(line + 1)
    } else {
        after.len_chars()
    };
    (after.line_to_char(line) + column).min(end)
}
/// Where a caret at `position` in `before` goes after Replace All changed `range` of it.
/// Used when the caret moved while Replace All ran, so the result has no place for it.
/// Outside `range` the text is the same, and inside it the caret keeps its line and column,
/// because Replace All keeps the line breaks.
fn caret_after_replace(before: &Rope, after: &Rope, range: &std::ops::Range<usize>, position: usize) -> usize {
    let position = position.min(before.len_chars());
    if position <= range.start {
        return position;
    }
    if position >= range.end {
        return (position + after.len_chars()).saturating_sub(before.len_chars());
    }
    let line = before.char_to_line(position);
    let column = position - before.line_to_char(line);
    let line = line.min(after.len_lines() - 1);
    let text = after.line(line);
    let mut end = text.len_chars();
    while end > 0 && matches!(text.char(end - 1), '\n' | '\r') {
        end -= 1;
    }
    after.line_to_char(line) + column.min(end)
}
/// The workspace for files that open together, given as (folder, file name) pairs: the open
/// workspace when one of the files is in it, otherwise the folder that holds the most of
/// the files, also in its subfolders. On a tie the folder of the earlier file wins.
fn files_workspace(files: &[(PathBuf, PathBuf)], current: Option<&Path>) -> Option<PathBuf> {
    if let Some(current) = current.filter(|c| files.iter().any(|(root, _)| root == c)) {
        return Some(current.to_path_buf());
    }
    let mut best: Option<(&PathBuf, usize)> = None;
    for (root, _) in files {
        let count = files.iter().filter(|(other, _)| other.starts_with(root)).count();
        if best.is_none_or(|(_, most)| count > most) {
            best = Some((root, count));
        }
    }
    best.map(|(root, _)| root.clone())
}
/// The recent folders to list: without the open workspace and without repeats. Older
/// sessions can hold a folder also with a \\?\ prefix, so the plain forms are compared.
fn recent_folders<'a>(recent: &'a [PathBuf], root: Option<&Path>) -> Vec<&'a PathBuf> {
    let mut seen: Vec<PathBuf> = root.map(platform::plain_path).into_iter().collect();
    recent
        .iter()
        .filter(|path| {
            let plain = platform::plain_path(path);
            let new = !seen.contains(&plain);
            seen.push(plain);
            new
        })
        .collect()
}
/// The first line of `text` that is not empty, at most 200 characters, among the first 50 lines.
fn first_line(text: &Rope) -> String {
    text.lines()
        .take(50)
        .map(|line| line.chars().take(200).collect::<String>().trim().to_string())
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}
/// The title and the first file name of the Save as dialog for the tab called `name`.
/// For an untitled tab, `untitled_line` is the first line of its text: all untitled tabs
/// have the same name, so the title quotes the line to show which tab the dialog saves.
fn save_dialog_text(name: &str, untitled_line: Option<&str>) -> platform::SaveDialog {
    match untitled_line.map(str::trim).filter(|line| !line.is_empty()) {
        Some(line) => {
            let mut excerpt: String = line.chars().take(40).collect();
            if line.chars().count() > 40 {
                excerpt.push('…');
            }
            platform::SaveDialog {
                title: format!("Save the untitled note \"{excerpt}\" as"),
                name: workspace::suggested_name(line).unwrap_or_else(|| name.into()),
            }
        }
        None => platform::SaveDialog {
            title: format!("Save {name} as"),
            name: name.into(),
        },
    }
}
/// The document id and the revision of a tab text. A text loaded from disk again starts at
/// revision 0 with a new document id, so a revision alone can come back with other edits.
type TextVersion = (u64, u64);
fn text_version(tab: &Tab) -> TextVersion {
    (tab.document.id, tab.document.revision)
}
/// True when one of `tabs`, given as (id, version, dirty), has unsaved edits that are not
/// in `versions`: a tab that is new or whose text changed since then.
fn edited_since(
    versions: &BTreeMap<u64, TextVersion>,
    mut tabs: impl Iterator<Item = (u64, TextVersion, bool)>,
) -> bool {
    tabs.any(|(id, version, dirty)| dirty && versions.get(&id) != Some(&version))
}
/// Writes `text` as HTML next to the Markdown file `path` and returns a status note.
fn export_html(storage: &LocalStorage, path: &Path, text: &Rope) -> String {
    let path = path.with_extension("html");
    let title = path.file_stem().unwrap_or_default().to_string_lossy();
    let title = title.replace('&', "&amp;").replace('<', "&lt;");
    let mut html = format!(
        "<!doctype html>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\n<title>{title}</title>\n<style>body{{max-width:44rem;margin:2rem auto;padding:0 1rem;font:16px/1.6 system-ui,sans-serif}}pre,code{{background:#8881}}pre{{padding:.75rem;overflow:auto}}table{{border-collapse:collapse}}td,th{{border:1px solid #8886;padding:.25rem .5rem}}</style>\n"
    );
    let options = pulldown_cmark::Options::ENABLE_TABLES
        | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
        | pulldown_cmark::Options::ENABLE_TASKLISTS;
    let source = text.to_string();
    pulldown_cmark::html::push_html(&mut html, pulldown_cmark::Parser::new_ext(&source, options));
    // An earlier export is never overwritten. The write is atomic, so a failed
    // export leaves no empty or partial file that would block the next one.
    let result = if storage.is_file(&path) {
        Err(std::io::ErrorKind::AlreadyExists.into())
    } else {
        storage.write(&path, &Rope::from_str(&html))
    };
    match result {
        Ok(()) => format!("Exported {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            format!("{} exists. Delete or rename it, then export again.", path.display())
        }
        Err(error) => format!("Cannot export: {error}"),
    }
}
/// Moves the outline folds of tab `id` with their heading lines through `edits`. A fold whose
/// line was removed or joined to another line is dropped.
fn shift_folds(folded: &mut BTreeSet<(u64, usize)>, id: u64, edits: &[LineEdit]) {
    if edits.is_empty() {
        return;
    }
    let lines: Vec<usize> = folded.range((id, 0)..=(id, usize::MAX)).map(|(_, line)| *line).collect();
    for line in lines {
        folded.remove(&(id, line));
        if let Some(line) = edits.iter().try_fold(line, |line, edit| edit.map(line)) {
            folded.insert((id, line));
        }
    }
}
/// Moves a line through `edits`. A line that was removed or joined to another line goes to
/// the first changed line of that edit.
fn shift_line(line: usize, edits: &[LineEdit]) -> usize {
    edits.iter().fold(line, |line, edit| edit.map(line).unwrap_or(edit.start))
}
/// True when a waiting quit saw tab `id` at `version` (see `App::quit_waiting`). The user
/// saved or discarded these edits when choosing Quit, so autosave must not write them.
fn seen_at_quit(quit_waiting: Option<&BTreeMap<u64, TextVersion>>, id: u64, version: TextVersion) -> bool {
    quit_waiting.is_some_and(|versions| versions.get(&id) == Some(&version))
}
/// File events of tabs outside the workspace. A save or a copy gives many events, so the
/// file is read once, when the events stop (like `workspace::ChangeBatch`).
struct TabChanges {
    tabs: BTreeSet<u64>,
    first: Instant,
    last: Instant,
}
impl TabChanges {
    /// Time without events before the files are read.
    const QUIET: Duration = Duration::from_millis(250);
    /// Longest wait while events keep arriving.
    const MAX_WAIT: Duration = Duration::from_secs(2);
    fn new(now: Instant) -> Self {
        Self { tabs: BTreeSet::new(), first: now, last: now }
    }
    fn add(&mut self, tab: u64, now: Instant) {
        self.tabs.insert(tab);
        self.last = now;
    }
    fn due(&self) -> Instant {
        (self.last + Self::QUIET).min(self.first + Self::MAX_WAIT)
    }
}
#[cfg(test)]
mod helper_tests {
    use super::*;
    #[test]
    fn outline_folds_move_with_their_headings() {
        let mut doc = Document::new(Rope::from_str("a\n# One\n## Two\n# Three"));
        let mut index = BlockIndex::default();
        index.update_range(&doc.text, 0..doc.text.len_lines());
        doc.take_line_edits();
        let mut folded: BTreeSet<(u64, usize)> = [(1, 1), (1, 3), (2, 1)].into();
        // Enter above the folded headings, then Enter at the start of "# Three", in two
        // edits that the index sees at once (the result of the first edit came too late).
        doc.select(1, false);
        doc.enter();
        doc.select(doc.text.line_to_char(4), false);
        doc.enter();
        index.update_range(&doc.text, 1..doc.text.len_lines());
        let edits = doc.take_line_edits();
        shift_folds(&mut folded, 1, &edits);
        // The folds of the other tab stay.
        assert_eq!(folded, [(1, 2), (1, 5), (2, 1)].into());
        assert!(index.headings.contains(2) && index.headings.contains(5));
        assert_eq!(shift_line(4, &edits), 6);
        // A removed heading line takes its fold with it; the outline top goes to the edit.
        doc.replace(doc.text.line_to_char(2)..doc.text.line_to_char(3), "");
        let edits = doc.take_line_edits();
        shift_folds(&mut folded, 1, &edits);
        assert_eq!(folded, [(1, 4), (2, 1)].into());
        assert_eq!(shift_line(2, &edits), 2);
        assert_eq!(shift_line(5, &edits), 4);
        assert_eq!(shift_line(0, &[]), 0);
    }
    #[test]
    fn save_as_dialogs_say_which_tab_they_save() {
        let named = save_dialog_text("notes.md", None);
        assert_eq!((named.title.as_str(), named.name.as_str()), ("Save notes.md as", "notes.md"));
        let empty = save_dialog_text("Untitled.md", Some("  "));
        assert_eq!((empty.title.as_str(), empty.name.as_str()), ("Save Untitled.md as", "Untitled.md"));
        let draft = save_dialog_text("Untitled.md", Some("# Shopping list"));
        assert_eq!(draft.title, "Save the untitled note \"# Shopping list\" as");
        assert_eq!(draft.name, "Shopping list.md");
        let long = save_dialog_text("Untitled.md", Some(&"a".repeat(50)));
        assert!(long.title.contains(&format!("{}…", "a".repeat(40))));
        // A line that gives no usable file name keeps the tab name.
        assert_eq!(save_dialog_text("Untitled.md", Some("nul")).name, "Untitled.md");
        let text = Rope::from_str("\n  \n  First words  \nsecond\n");
        assert_eq!(first_line(&text), "First words");
        assert_eq!(first_line(&Rope::new()), "");
    }
    #[test]
    fn a_waiting_quit_asks_again_only_for_newer_edits() {
        let versions = BTreeMap::from([(1, (10, 5)), (2, (20, 7))]);
        // The same versions, dirty or not, were seen at Quit.
        assert!(!edited_since(&versions, [(1, (10, 5), true), (2, (20, 7), false)].into_iter()));
        // A clean tab can change (a reload from disk) without unsaved edits.
        assert!(!edited_since(&versions, [(1, (10, 6), false), (3, (30, 0), false)].into_iter()));
        assert!(edited_since(&versions, [(1, (10, 6), true)].into_iter()));
        assert!(edited_since(&versions, [(3, (30, 1), true)].into_iter()));
        // A text loaded from disk again counts its revisions from 0, so new edits can have
        // the revision that the quit saw. They are new edits all the same.
        assert!(edited_since(&versions, [(1, (11, 5), true)].into_iter()));
        // Autosave does not write the edits that the quit saw (they can be discarded edits).
        assert!(seen_at_quit(Some(&versions), 1, (10, 5)));
        assert!(!seen_at_quit(Some(&versions), 1, (10, 6)));
        assert!(!seen_at_quit(Some(&versions), 1, (11, 5)));
        assert!(!seen_at_quit(Some(&versions), 3, (30, 0)));
        assert!(!seen_at_quit(None, 1, (10, 5)));
    }
    #[test]
    fn html_export_writes_once_and_reports() {
        let dir = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(dir.path().to_path_buf());
        let text = Rope::from_str("# A & B\n\ntext");
        let note = export_html(&storage, Path::new("notes.md"), &text);
        assert_eq!(note, format!("Exported {}", Path::new("notes.html").display()));
        let html = std::fs::read_to_string(dir.path().join("notes.html")).unwrap();
        assert!(html.contains("<title>notes</title>") && html.contains("<h1>A &amp; B</h1>"), "{html}");
        // An earlier export is never overwritten.
        let again = export_html(&storage, Path::new("notes.md"), &Rope::from_str("other"));
        assert!(again.ends_with("exists. Delete or rename it, then export again."), "{again}");
        assert_eq!(std::fs::read_to_string(dir.path().join("notes.html")).unwrap(), html);
    }
    #[test]
    fn a_dropped_folder_opens_alone_as_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let (folder, file, image) = (dir.path().join("notes"), dir.path().join("a.md"), dir.path().join("x.png"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, "a").unwrap();
        std::fs::write(&image, "x").unwrap();
        let canonical = platform::plain_path(&folder.canonicalize().unwrap());
        let alone = resolve_paths(&[], std::slice::from_ref(&folder), None);
        assert_eq!(alone.folder.as_ref(), Some(&canonical));
        assert!(alone.files.is_empty() && alone.notes.is_empty());
        let mixed = resolve_paths(std::slice::from_ref(&file), &[image.clone(), folder.clone()], None);
        assert_eq!(mixed.folder, Some(canonical));
        assert!(mixed.files.is_empty());
        assert_eq!(mixed.notes, ["Only the folder notes is opened, not the 2 other items"]);
        // Without a folder, files open and other files are reported.
        let files = resolve_paths(std::slice::from_ref(&file), std::slice::from_ref(&image), None);
        assert!(files.folder.is_none());
        assert_eq!(files.files.len(), 1);
        assert!(files.files[0].is_some());
        assert_eq!(files.notes, ["Only Markdown files can be opened: x.png"]);
        // A folder with a Markdown name is a folder too.
        let named = dir.path().join("book.md");
        std::fs::create_dir(&named).unwrap();
        let book = resolve_paths(std::slice::from_ref(&named), &[], None);
        assert_eq!(book.folder, Some(platform::plain_path(&named.canonicalize().unwrap())));
        assert!(book.files.is_empty() && book.notes.is_empty());
        let gone = resolve_paths(&[], &[dir.path().join("missing")], None);
        assert!(gone.folder.is_none() && gone.files.is_empty());
        assert_eq!(gone.notes, ["Only Markdown files can be opened: missing"]);
    }
    #[test]
    fn same_line_column_keeps_the_line_after_replace_all() {
        let before = Rope::from_str("a foo\nb foo\nc\n");
        let longer = Rope::from_str("a barbaz\nb barbaz\nc\n");
        let shorter = Rope::from_str("a \nb \nc\n");
        // A top at the start of line 2 stays at the start of line 2.
        assert_eq!(same_line_column(&before, &longer, 12), 18);
        assert_eq!(same_line_column(&before, &shorter, 12), 6);
        assert_eq!(same_line_column(&before, &longer, 0), 0);
        // A column past the end of the new line stops at the start of the next line.
        assert_eq!(same_line_column(&before, &shorter, 10), 6);
        // A top past the end of the text stays inside the new text.
        assert_eq!(same_line_column(&before, &shorter, 999), shorter.len_chars());
    }
    #[test]
    fn a_moved_caret_keeps_its_place_after_replace_all() {
        let before = Rope::from_str("x foo\nfoo foo y\nz foo\nend");
        let after = Rope::from_str("x a\na a y\nz a\nend");
        let range = 2..21;
        // Before and after the changed range, the text is the same.
        assert_eq!(caret_after_replace(&before, &after, &range, 1), 1);
        assert_eq!(caret_after_replace(&before, &after, &range, 23), 15);
        assert_eq!(caret_after_replace(&before, &after, &range, 99), after.len_chars());
        // Inside it, the caret keeps its line and column, but stays before the line break.
        assert_eq!(caret_after_replace(&before, &after, &range, 6), 4);
        assert_eq!(caret_after_replace(&before, &after, &range, 13), 9);
        assert_eq!(caret_after_replace(&before, &after, &range, 15), 9);
    }
    #[test]
    fn files_opened_together_share_one_workspace() {
        let file = |root: &str, name: &str| (PathBuf::from(root), PathBuf::from(name));
        let files = [file("/b", "1.md"), file("/a", "2.md"), file("/a", "3.md")];
        assert_eq!(files_workspace(&files, None), Some("/a".into()));
        // The open workspace stays when one of the files is in it.
        assert_eq!(files_workspace(&files, Some(Path::new("/b"))), Some("/b".into()));
        assert_eq!(files_workspace(&files, Some(Path::new("/c"))), Some("/a".into()));
        // A folder that holds the other folders takes all files.
        let nested = [file("/a/b", "1.md"), file("/a/c", "2.md"), file("/a", "3.md")];
        assert_eq!(files_workspace(&nested, None), Some("/a".into()));
        // On a tie the first file wins.
        let tie = [file("/b", "1.md"), file("/a", "2.md")];
        assert_eq!(files_workspace(&tie, None), Some("/b".into()));
        assert_eq!(files_workspace(&[], None), None);
    }
    #[test]
    fn recent_folders_hide_the_workspace_and_repeats() {
        let recent: Vec<PathBuf> = ["/a", "/b", "/a", "/c"].iter().map(PathBuf::from).collect();
        let shown = recent_folders(&recent, Some(Path::new("/b")));
        assert_eq!(shown, [&recent[0], &recent[3]]);
        #[cfg(windows)]
        {
            let recent = vec![PathBuf::from(r"\\?\C:\notes"), PathBuf::from(r"C:\other")];
            assert_eq!(recent_folders(&recent, Some(Path::new(r"C:\notes"))), [&recent[1]]);
        }
    }
    #[test]
    fn running_operations_touch_the_old_and_the_new_path() {
        let rename = FileOp::Rename("a".into(), "b/c.md".into());
        assert!(rename.touches(Path::new("a/note.md")));
        assert!(rename.touches(Path::new("b/c.md")));
        assert!(!rename.touches(Path::new("b/other.md")));
        assert!(!rename.touches(Path::new("ab")));
        let delete = FileOp::Delete("a".into());
        assert!(delete.touches(Path::new("a")));
        assert!(delete.touches(Path::new("a/b/c.md")));
        assert!(!delete.touches(Path::new("b/a")));
        assert!(!FileOp::Create("a".into()).touches(Path::new("a")));
        assert!(!FileOp::CreateFolder("a".into()).touches(Path::new("a")));
    }
    #[test]
    fn running_work_holds_only_the_tabs_of_its_folder() {
        let tab = |id, root: &str, path: &str| {
            let mut tab = Tab::new(id);
            tab.root = Some(root.into());
            tab.path = Some(path.into());
            tab
        };
        // A tab outside the workspace and a workspace tab with the same relative path.
        let outside = tab(1, "/outside", "a.md");
        let inside = tab(2, "/workspace", "a.md");
        let rename = |root: &str, title| Work {
            root: root.into(),
            operation: FileOp::Rename("a.md".into(), "b.md".into()),
            title,
        };
        let outside_rename = rename("/outside", Some(1));
        assert!(outside_rename.holds(&outside));
        assert!(!outside_rename.holds(&inside));
        assert_eq!(outside_rename.new_path(&outside), Some(Path::new("b.md")));
        assert_eq!(outside_rename.new_path(&inside), None);
        let workspace_rename = rename("/workspace", None);
        assert!(workspace_rename.holds(&inside));
        assert!(!workspace_rename.holds(&outside));
        assert_eq!(workspace_rename.new_path(&outside), None);
        // A rename from the tree shows the new name only when it is done.
        assert_eq!(workspace_rename.new_path(&inside), None);
        assert_eq!(rename("/workspace", Some(2)).new_path(&inside), Some(Path::new("b.md")));
        // A tab without a root is never held by a rename.
        let mut loose = tab(3, "/workspace", "a.md");
        loose.root = None;
        assert!(!workspace_rename.holds(&loose));
    }
    #[test]
    fn reopen_closed_tab_follows_a_rename_that_worked() {
        let entry = |root: &str, path: &str| SessionTab { root: Some(root.into()), path: path.into(), cursor: 3, top: 0 };
        let mut closed = vec![
            entry("/w", "old.md"),
            entry("/w", "folder/a.md"),
            entry("/other", "old.md"),
            entry("/w", "older.md"),
        ];
        move_closed(&mut closed, Path::new("/w"), Path::new("old.md"), Path::new("new.md"));
        move_closed(&mut closed, Path::new("/w"), Path::new("folder"), Path::new("renamed"));
        let paths: Vec<_> = closed.iter().map(|entry| entry.path.to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(paths, ["new.md", "renamed/a.md", "old.md", "older.md"]);
        assert!(closed.iter().all(|entry| entry.cursor == 3));
        // The file itself moves without a separator at the end.
        let moved = moved_path(Path::new("a.md"), Path::new("a.md"), Path::new("b.md")).unwrap();
        assert_eq!(moved.as_os_str(), "b.md");
        assert_eq!(moved_path(Path::new("ab.md"), Path::new("a"), Path::new("b")), None);
    }
    #[test]
    fn tabs_move_to_the_new_path_only_after_a_rename_that_worked() {
        let rename = FileOp::Rename("a".into(), "b".into());
        assert_eq!(rename.tabs_path(true), Some(Path::new("b")));
        assert_eq!(rename.tabs_path(false), Some(Path::new("a")));
        let delete = FileOp::Delete("a".into());
        assert_eq!(delete.tabs_path(true), None);
        assert_eq!(delete.tabs_path(false), Some(Path::new("a")));
        assert_eq!(FileOp::Create("a".into()).tabs_path(true), None);
    }
    #[test]
    fn tab_changes_wait_for_quiet_but_not_forever() {
        let start = Instant::now();
        let mut changes = TabChanges::new(start);
        changes.add(3, start);
        assert_eq!(changes.due(), start + TabChanges::QUIET);
        changes.add(3, start + Duration::from_millis(1900));
        assert_eq!(changes.due(), start + TabChanges::MAX_WAIT);
        assert_eq!(changes.tabs.len(), 1);
    }
    #[test]
    fn task_mark_needs_a_box_around_the_mark() {
        let text = Rope::from_str("- [ ] a\n- [x] b\n- [X]\n[y] x");
        assert_eq!(task_mark(&text, 3), Some(false));
        assert_eq!(task_mark(&text, 11), Some(true));
        assert_eq!(task_mark(&text, 19), Some(true));
        assert_eq!(task_mark(&text, 23), None);
        assert_eq!(task_mark(&text, 0), None);
        assert_eq!(task_mark(&text, 6), None);
        assert_eq!(task_mark(&text, text.len_chars()), None);
        assert_eq!(task_mark(&text, 10_000), None);
    }
    #[test]
    fn next_match_goes_from_the_caret_and_wraps() {
        let ranges = [(2, 5), (10, 13), (20, 23)];
        assert_eq!(next_match(&ranges, 0, true), 0);
        assert_eq!(next_match(&ranges, 10, true), 1);
        assert_eq!(next_match(&ranges, 11, true), 2);
        assert_eq!(next_match(&ranges, 21, true), 0);
        assert_eq!(next_match(&ranges, 13, false), 1);
        assert_eq!(next_match(&ranges, 12, false), 0);
        assert_eq!(next_match(&ranges, 4, false), 2);
        assert_eq!(next_match(&ranges, 99, false), 2);
    }
}
impl App {
    pub fn new(proxy: EventLoopProxy<UserEvent>, started: Instant) -> Self {
        let (scanner, receiver) = mpsc::channel::<Scan>();
        let scan_proxy = proxy.clone();
        std::thread::spawn(move || {
            let mut indexes: HashMap<u64, BlockIndex> = HashMap::new();
            while let Ok(mut request) = receiver.recv() {
                let Some(rope) = request.rope else {
                    indexes.remove(&request.tab);
                    continue;
                };
                // Multiple documents share this worker, preserving each request's order.
                let blocks = indexes.entry(request.tab).or_default();
                if blocks.lines.is_empty() {
                    request.dirty = 0..rope.len_lines();
                }
                blocks.update_range(&rope, request.dirty);
                let _ = scan_proxy.send_event(UserEvent::Indexed(
                    request.tab,
                    request.epoch,
                    request.revision,
                    blocks.clone(),
                ));
            }
        });
        let config_storage =
            Arc::new(LocalStorage::new(platform::data_directory()));
        let mut tabs = BTreeMap::new();
        tabs.insert(1, Tab::new(1));
        Self {
            proxy,
            window: None,
            surface: None,
            renderer: CpuRenderer::default(),
            fonts: platform::font_system(),
            labels: HashMap::new(),
            font_names: Vec::new(),
            settings: Settings::default(),
            tabs,
            split: Split::Pane(Pane {
                id: 2,
                tabs: vec![1],
                active: 0,
            }),
            active_pane: 2,
            next_id: 3,
            scanner,
            root: None,
            storage: None,
            watcher: None,
            watch_version: 0,
            watch_scope: None,
            changes: None,
            generation: 0,
            tree: BTreeMap::new(),
            expanded: BTreeSet::from([PathBuf::from(".")]),
            tree_selected: None,
            tree_top: 0,
            outline_top: 0,
            folded: BTreeSet::new(),
            outline_tab: None,
            files: Arc::new(Vec::new()),
            index_partial: false,
            show_tree: true,
            show_outline: true,
            tree_width: 218.,
            outline_width: 200.,
            closed: Vec::new(),
            overlay: None,
            find_source: None,
            find_preview: true,
            hits: Vec::new(),
            pane_rects: Vec::new(),
            tab_strips: HashMap::new(),
            drag: None,
            mouse: PhysicalPosition::new(0., 0.),
            modifiers: ModifiersState::empty(),
            clipboard: Clipboard::default(),
            preedit: String::new(),
            ime_field: None,
            status: String::new(),
            search_version: Arc::new(AtomicU64::new(0)),
            config_storage,
            config_watcher: None,
            session_closing: false,
            after_save: None,
            scale: 1.,
            started,
            first_frame: false,
            measuring: std::env::args().any(|a| a == "--measure-startup"),
            popup: None,
            hover: None,
            cursor_icon: CursorIcon::Default,
            settings_error: false,
            dividers: Vec::new(),
            widths: HashMap::new(),
            in_modal: false,
            preview_font: None,
            shortcut_key: String::new(),
            tree_rect: None,
            outline_rect: None,
            clicks: (Instant::now(), PhysicalPosition::new(0., 0.), 0),
            wheel: 0.,
            session_due: None,
            config_loaded: false,
            quit_anyway: false,
            config_writer: None,
            system_light: false,
            hover_since: None,
            recent: Vec::new(),
            saved_window: None,
            dropped: Vec::new(),
            save_dialog: None,
            flow_dialog: false,
            tab_changes: None,
            running: Vec::new(),
            waiting_saves: BTreeSet::new(),
            write_threads: 0,
            quit_waiting: None,
            title_edit: None,
            pending_renames: BTreeMap::new(),
        }
    }
    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
    fn active_id(&self) -> Option<u64> {
        self.split.pane(self.active_pane).and_then(Pane::tab)
    }
    fn redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }
    /// Schedules a session save a few seconds from now, so a crash loses at most that much.
    fn dirty_session(&mut self) {
        if self.session_due.is_none() {
            self.session_due = Some(Instant::now() + Duration::from_secs(3));
        }
    }
    fn apply_window_theme(&self) {
        if let Some(window) = &self.window {
            window.set_theme(match self.settings.theme.as_str() {
                "light" => Some(Theme::Light),
                "dark" => Some(Theme::Dark),
                _ => None,
            });
        }
    }
    /// Takes settings loaded from disk, keeping the live Windows light/dark state.
    fn adopt(&mut self, mut settings: Settings) {
        settings.system_light = self.system_light;
        crate::core::buffer::UNDO_LIMIT.store(
            settings.undo_limit_mb * 1024 * 1024,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.settings = settings;
    }
    fn title(&self) {
        if let Some(window) = &self.window {
            let title = self
                .active_id()
                .and_then(|id| self.tabs.get(&id))
                .map(|t| {
                    format!(
                        "{}{} — {APP_NAME}",
                        if t.document.dirty() { "● " } else { "" },
                        self.shown_name(t)
                    )
                })
                .unwrap_or_else(|| APP_NAME.into());
            window.set_title(&title);
        }
    }
    fn scan(&self, id: u64, all: bool) {
        if let Some(tab) = self.tabs.get(&id) {
            let dirty = if all {
                0..tab.document.text.len_lines()
            } else {
                tab.document.changed.clone()
            };
            let _ = self.scanner.send(Scan {
                tab: id,
                epoch: tab.disk_epoch,
                revision: tab.document.revision,
                rope: Some(tab.document.text.clone()),
                dirty,
            });
        }
    }
    /// The active tab if it accepts edits; chunks of a loading file would land after the edits.
    fn editable_id(&self) -> Option<u64> {
        self.active_id().filter(|id| self.tabs.get(id).is_some_and(|t| !t.loading))
    }
    fn edited(&mut self, id: u64) {
        self.dirty_session();
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.edited = Some(Instant::now());
            tab.view.ensure_cursor();
        }
        self.scan(id, false);
        self.status.clear();
        self.title();
        self.redraw();
    }
    fn new_tab(&mut self, pane: u64) -> u64 {
        let id = self.id();
        self.tabs.insert(id, Tab::new(id));
        if let Some(pane) = self.split.pane_mut(pane) {
            pane.tabs.push(id);
            pane.active = pane.tabs.len() - 1;
        }
        self.title();
        self.redraw();
        id
    }
    fn choose(&self, choice: Choose) {
        let proxy = self.proxy.clone();
        let owner = self
            .window
            .as_ref()
            .map_or(0, |window| platform::window_owner(window));
        let save = match choice {
            Choose::Save(id) => {
                let tab = self.tabs.get(&id);
                let name = tab.map_or_else(|| "Untitled.md".into(), Tab::name);
                // A name from the note title wins over the first line of the text.
                let line = tab
                    .filter(|t| t.path.is_none() && t.suggested_name.is_none())
                    .map(|t| first_line(&t.document.text));
                Some(save_dialog_text(&name, line.as_deref()))
            }
            _ => None,
        };
        std::thread::spawn(move || {
            let path = match choice {
                Choose::Folder => platform::choose_folder(owner),
                Choose::File => platform::choose_file(None, owner),
                Choose::Save(_) => platform::choose_file(save.as_ref(), owner),
            };
            let path = path.and_then(|path| {
                if matches!(choice, Choose::Save(_)) {
                    platform::save_destination(&path)
                } else {
                    Some(path)
                }
            });
            let _ = proxy.send_event(UserEvent::Chosen(path, choice));
        });
    }
    /// Opens `root` as the workspace, asking first when there are unsaved edits.
    fn switch_workspace(&mut self, root: PathBuf) {
        self.commit_title(false);
        if self.tabs.values().any(|t| t.document.dirty()) {
            self.show(Kind::ChangeWorkspace(root));
        } else {
            self.clear_tabs();
            self.set_workspace(root);
        }
    }
    fn set_workspace(&mut self, root: PathBuf) {
        // A running rename or delete of the old workspace stays in `running` until its result
        // comes: it holds the files of that folder only (see `Work::holds`).
        self.run_waiting_saves();
        // Older sessions can hold the same folder with a \\?\ prefix.
        let plain = platform::plain_path(&root);
        self.recent.retain(|r| platform::plain_path(r) != plain);
        self.recent.insert(0, root.clone());
        self.recent.truncate(10);
        self.dirty_session();
        self.generation += 1;
        self.root = Some(root.clone());
        self.storage = Some(Arc::new(LocalStorage::new(root)));
        // Stopping a watcher can wait for its thread. Events of the old one are ignored by
        // their generation.
        if let Some(old) = self.watcher.take() {
            std::thread::spawn(move || drop(old));
        }
        self.tree.clear();
        self.files = Arc::new(Vec::new());
        // Until the index arrives, the size of the folder is not known.
        self.index_partial = false;
        self.tree_top = 0;
        self.tree_selected = None;
        self.expanded = BTreeSet::from([PathBuf::from(".")]);
        self.list(PathBuf::from("."));
        self.index_files();
        self.watch_scope = None;
        self.watch_workspace();
        self.redraw();
    }
    /// Starts the workspace watcher off the UI thread: recursive, or for the folders of
    /// `watch_scope`. The old watcher stays until the new one is ready.
    fn watch_workspace(&mut self) {
        let Some(storage) = self.storage.clone() else {
            return;
        };
        self.watch_version += 1;
        let (generation, version) = (self.generation, self.watch_version);
        let folders: Option<Vec<PathBuf>> = self.watch_scope.as_ref().map(|scope| scope.iter().cloned().collect());
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let change_proxy = proxy.clone();
            let changed: Arc<dyn Fn(PathBuf) + Send + Sync> = Arc::new(move |path| {
                let _ = change_proxy.send_event(UserEvent::Changed(generation, path));
            });
            let watcher = match &folders {
                None => storage.watch(true, changed),
                Some(folders) => storage.watch_folders(folders, changed),
            };
            let watcher = watcher.map_err(|error| format!("File watching unavailable: {error}"));
            let _ = proxy.send_event(UserEvent::Watched(version, watcher));
        });
    }
    /// A recursive watch of a very large folder (a partial index) gets the events of the whole
    /// tree. Then only the root, the folders that the tree lists and the folders of open tabs
    /// are watched, and the watch follows them. Call it after events; it does nothing when
    /// the folders stay the same.
    fn update_watch(&mut self) {
        if !self.index_partial && self.watch_scope.is_none() {
            return;
        }
        let scope = self.index_partial.then(|| {
            let folders = self.tree.keys().chain(&self.expanded).map(PathBuf::as_path);
            let files = self
                .tabs
                .values()
                .filter(|tab| tab.root == self.root)
                .filter_map(|tab| tab.path.as_deref());
            workspace::partial_watch(folders, files)
        });
        if scope != self.watch_scope {
            self.watch_scope = scope;
            self.watch_workspace();
        }
    }
    /// Watches the storage root folder off the UI thread, and the folders below it if
    /// `recursive` is set. `changed` maps each changed path to an optional event.
    fn spawn_watch_folder(
        &self,
        storage: Arc<LocalStorage>,
        recursive: bool,
        changed: impl Fn(PathBuf) -> Option<UserEvent> + Send + Sync + 'static,
        watched: impl FnOnce(notify::RecommendedWatcher) -> UserEvent + Send + 'static,
    ) {
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let change_proxy = proxy.clone();
            match storage.watch(recursive, Arc::new(move |path| {
                if let Some(event) = changed(path) {
                    let _ = change_proxy.send_event(event);
                }
            })) {
                Ok(watcher) => {
                    let _ = proxy.send_event(watched(watcher));
                }
                Err(error) => {
                    let _ = proxy.send_event(UserEvent::Error(format!(
                        "File watching unavailable: {error}"
                    )));
                }
            }
        });
    }
    fn list(&self, folder: PathBuf) {
        if let Some(storage) = &self.storage {
            let storage = storage.clone();
            let proxy = self.proxy.clone();
            let generation = self.generation;
            std::thread::spawn(move || match storage.list(&folder) {
                Ok(mut entries) => {
                    entries.retain(workspace::shown_in_tree);
                    entries.sort_by_key(|e| (!e.directory, e.path.clone()));
                    let _ = proxy.send_event(UserEvent::Listed(generation, folder, entries));
                }
                Err(error) => {
                    let _ = proxy.send_event(UserEvent::Error(error.to_string()));
                }
            });
        }
    }
    fn index_files(&self) {
        if let Some(storage) = &self.storage {
            let storage = storage.clone();
            let proxy = self.proxy.clone();
            let generation = self.generation;
            std::thread::spawn(move || {
                // A file opened from a drive root or a user folder makes that folder the
                // workspace, so the walk is bounded and the status bar says when it stopped early.
                // The note goes with the files, so a walk of an earlier workspace shows no note.
                let index = workspace::index_within(&storage, &workspace::IndexLimits::default());
                let note = index.note();
                let _ = proxy.send_event(UserEvent::Files(generation, Arc::new(index.files), note));
            });
        }
    }
    fn watch_tab(&self, id: u64) {
        let Some(tab) = self.tabs.get(&id).filter(|t| t.root != self.root) else {
            return;
        };
        let (Some(storage), Some(path)) = (tab.storage.clone(), tab.path.clone()) else {
            return;
        };
        // A file outside the workspace usually sits directly in its root folder, so the
        // folders below it need no watching. An empty path means that events were lost.
        let recursive = path.components().count() > 1;
        self.spawn_watch_folder(
            storage,
            recursive,
            move |changed| {
                (changed == path || changed.as_os_str().is_empty()).then_some(UserEvent::TabChanged(id))
            },
            move |watcher| UserEvent::TabWatched(id, watcher),
        );
    }
    /// Refreshes the tree, the file index and the open files after a batch of watcher events.
    fn refresh_changes(&mut self) {
        let Some(changes) = self.changes.take() else {
            return;
        };
        if changes.generation != self.generation {
            return;
        }
        let rescan = changes.rescan();
        // List again only the folders that the tree already shows or keeps.
        let folders: BTreeSet<PathBuf> = if rescan {
            self.tree.keys().cloned().collect()
        } else {
            changes
                .paths
                .iter()
                .map(|path| match path.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                    _ => PathBuf::from("."),
                })
                .filter(|folder| self.tree.contains_key(folder))
                .collect()
        };
        for folder in folders {
            self.list(folder);
        }
        let ids: Vec<_> = self
            .tabs
            .iter()
            .filter(|(_, t)| {
                t.path.as_ref().is_some_and(|path| rescan || changes.paths.contains(path))
                    && t.root == self.root
                    && !t.loading
                    && !t.saving
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.check_external(id);
        }
        // A changed file that is already in the index and still exists does not change the
        // index, for example after a save. Only other changes walk the whole workspace again.
        let paths: Vec<PathBuf> = changes
            .paths
            .into_iter()
            .filter(|path| workspace::may_change_index(path))
            .collect();
        // A partial index belongs to a very large folder, where a walk takes seconds. Walking
        // again on every change would only find the same limit, so it waits for a reopen.
        if self.index_partial {
            return;
        }
        if let (false, Some(storage)) = (paths.is_empty(), self.storage.clone()) {
            let files = self.files.clone();
            let proxy = self.proxy.clone();
            let generation = self.generation;
            std::thread::spawn(move || {
                let known = |path: &PathBuf| files.binary_search(path).is_ok() && storage.is_file(path);
                if !paths.iter().all(known) {
                    let index = workspace::index_within(&*storage, &workspace::IndexLimits::default());
                    let note = index.note();
                    let _ = proxy.send_event(UserEvent::Files(generation, Arc::new(index.files), note));
                }
            });
        }
    }
    fn check_external(&self, id: u64) {
        // The old path does not exist while a rename runs. The end of the operation checks again.
        if self.in_operation(id) {
            return;
        }
        let Some(tab) = self.tabs.get(&id).filter(|t| !t.loading && !t.saving) else {
            return;
        };
        let (Some(storage), Some(path)) = (tab.storage.clone(), tab.path.clone()) else {
            return;
        };
        let saved = tab.document.saved_snapshot();
        let revision = tab.document.revision;
        let epoch = tab.disk_epoch;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || match storage.read_complete(&path) {
            Ok(text) if text != saved => {
                let _ = proxy.send_event(UserEvent::External(id, epoch, revision, text));
            }
            Ok(_) => {}
            Err(error) => {
                let _ =
                    proxy.send_event(UserEvent::Error(format!("External file change: {error}")));
            }
        });
    }
    /// Replaces the text of tab `id` with the disk version and keeps the cursor.
    fn load_disk(&mut self, id: u64, text: Rope) {
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        tab.disk_epoch += 1;
        // The text comes from a complete read, so an earlier failed load no longer blocks saves.
        tab.failed = false;
        let cursor = tab.document.cursor;
        let mut old = std::mem::replace(&mut tab.document, Document::new(text));
        // Outline folds move with the index, which still shows the old text and its edits.
        let mut edits = old.take_line_edits();
        edits.push(LineEdit::between(&old.text, &tab.document.text));
        tab.document.continue_line_edits(edits);
        // `top` is a char index: keep the view on the same line and column of the new text.
        let lines = 0..tab.document.text.len_lines();
        tab.view.follow_edit(&old.text, &tab.document.text, lines);
        std::thread::spawn(move || drop(old));
        tab.document.select(cursor, false);
        tab.view.reset();
        self.scan(id, true);
    }
    /// Opens a workspace file in a tab, or shows its tab when it is already open.
    /// `position` moves the cursor; with None an open tab keeps its cursor and scroll.
    fn open_relative(&mut self, path: PathBuf, position: Option<usize>) -> Option<u64> {
        if !workspace::valid_relative(&path) {
            self.status = "Invalid workspace-relative path".into();
            return None;
        }
        let path: PathBuf = path
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        if let Some((&id, _)) = self.tabs.iter().find(|(_, tab)| {
            tab.path.as_ref() == Some(&path)
                && tab
                    .storage
                    .as_ref()
                    .zip(self.storage.as_ref())
                    .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        }) {
            self.activate_tab(id);
            if let (Some(tab), Some(position)) = (self.tabs.get_mut(&id), position) {
                tab.document.select(position, false);
                tab.view.ensure_cursor();
            }
            self.title();
            self.redraw();
            return Some(id);
        }
        let storage = self.storage.clone()?;
        let reuse = self.active_id().filter(|id| {
            self.tabs
                .get(id)
                // A tab with a name from its title can be creating its file.
                .is_some_and(|t| t.path.is_none() && t.suggested_name.is_none() && t.document.text.len_chars() == 0)
                && !self.in_operation(*id)
        });
        let id = reuse.unwrap_or_else(|| self.new_tab(self.active_pane));
        let mut tab = Tab::new(id);
        tab.path = Some(path.clone());
        tab.root = self.root.clone();
        tab.storage = Some(storage.clone());
        tab.loading = true;
        tab.restore_cursor = position;
        tab.guard_save = true;
        self.tabs.insert(id, tab);
        let proxy = self.proxy.clone();
        storage.read(
            &path,
            Arc::new(move |event| {
                let _ = proxy.send_event(UserEvent::Read(id, event));
            }),
        );
        self.title();
        self.redraw();
        Some(id)
    }
    /// Shows tab `id` in its pane and makes that pane active.
    fn activate_tab(&mut self, id: u64) {
        for pane in self.split.pane_ids() {
            if let Some(p) = self.split.pane_mut(pane) {
                if let Some(index) = p.tabs.iter().position(|t| *t == id) {
                    p.active = index;
                    self.active_pane = pane;
                }
            }
        }
    }
    /// Opens files from Open file, drag and drop or the command line. Files outside the
    /// workspace can make their folder the new workspace (see `open_resolved`).
    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        let (markdown, other): (Vec<_>, Vec<_>) =
            paths.into_iter().partition(|path| workspace::markdown_file(path));
        // Only indexed files are known to be files without reading the disk.
        let inside: Option<Vec<PathBuf>> = markdown
            .iter()
            .map(|path| self.root.as_deref().and_then(|root| platform::relative_to(root, path)))
            .map(|relative| relative.filter(|relative| self.files.binary_search(relative).is_ok()))
            .collect();
        // All files of the batch go to the worker when one is outside the workspace, so that
        // `open_resolved` picks the workspace for all of them. The other paths can be folders
        // (also with a Markdown name), which only the worker can find out, because that reads
        // the disk.
        if let (true, Some(inside)) = (other.is_empty(), inside) {
            for relative in inside {
                self.open_relative(relative, None);
            }
            self.redraw();
            return;
        }
        // The worker also finds files inside the workspace that are written differently.
        let current = self.root.clone();
        let proxy = self.proxy.clone();
        std::thread::spawn(move || {
            let resolved = resolve_paths(&markdown, &other, current.as_deref());
            let _ = proxy.send_event(UserEvent::OpenResolved(resolved));
        });
    }
    /// Opens what `open_paths` resolved. A folder becomes the workspace, like with Open folder.
    /// Files from different folders share one workspace (see `files_workspace`); the others
    /// open in tabs outside the workspace.
    fn open_resolved(&mut self, resolved: Resolved) {
        let Resolved { files: resolved, folder, mut notes } = resolved;
        if let Some(folder) = folder {
            self.status = notes.join(" · ");
            // This asks first when there are unsaved edits.
            self.switch_workspace(folder);
            self.redraw();
            return;
        }
        match resolved.iter().filter(|file| file.is_none()).count() {
            0 => {}
            1 if resolved.len() == 1 => notes.push("Cannot open this file".into()),
            n => notes.push(format!("Cannot open {n} of the files")),
        }
        let files: Vec<_> = resolved.into_iter().flatten().collect();
        let root = files_workspace(&files, self.root.as_deref());
        let change = root.is_some() && root != self.root;
        if change && self.tabs.values().any(|t| t.document.dirty()) {
            notes.push("Save your edits before changing workspace.".into());
        } else if let Some(root) = root {
            if change {
                self.clear_tabs();
                self.set_workspace(root.clone());
            }
            let mut others = 0;
            for (folder, name) in files {
                match folder.strip_prefix(&root) {
                    Ok(below) => {
                        self.open_relative(below.join(name), None);
                    }
                    Err(_) => {
                        self.open_outside(folder, name);
                        others += 1;
                    }
                }
            }
            match others {
                0 => {}
                1 => notes.push("1 file from another folder is open outside the workspace".into()),
                n => notes.push(format!("{n} files from other folders are open outside the workspace")),
            }
        }
        if !notes.is_empty() {
            self.status = notes.join(" · ");
        }
        self.redraw();
    }
    /// Opens file `path` of folder `root` in a tab outside the workspace, or shows its tab
    /// when it is already open.
    fn open_outside(&mut self, root: PathBuf, path: PathBuf) {
        // A tab from an older session can hold its root with a \\?\ prefix.
        let plain = platform::plain_path(&root);
        let open = self
            .tabs
            .iter()
            .find(|(_, tab)| {
                tab.path.as_ref() == Some(&path)
                    && tab.root.as_deref().is_some_and(|tab_root| platform::plain_path(tab_root) == plain)
            })
            .map(|(&id, _)| id);
        match open {
            Some(id) => self.activate_tab(id),
            None => self.open_saved_tab(SessionTab { root: Some(root), path, cursor: 0, top: 0 }),
        }
    }
    /// Opens a tab from session data (for example a closed tab) in the active pane.
    fn open_saved_tab(&mut self, saved: SessionTab) {
        let single = SessionSplit::Pane { tabs: vec![saved], active: 0 };
        if let Split::Pane(restored) = self.restore_split(single) {
            if let Some(pane) = self.split.pane_mut(self.active_pane) {
                pane.tabs.extend(restored.tabs);
                pane.active = pane.tabs.len() - 1;
            }
        }
    }
    /// Tells the scanner to drop its state for tab `id`.
    fn forget_scan(&self, id: u64) {
        let _ = self.scanner.send(Scan {
            tab: id,
            epoch: 0,
            revision: 0,
            rope: None,
            dirty: 0..0,
        });
    }
    fn clear_tabs(&mut self) {
        self.commit_title(false);
        for &id in self.tabs.keys() {
            self.forget_scan(id);
        }
        let old = std::mem::take(&mut self.tabs);
        std::thread::spawn(move || drop(old));
        self.folded.clear();
        let pane = self.id();
        self.split = Split::Pane(Pane {
            id: pane,
            tabs: Vec::new(),
            active: 0,
        });
        self.active_pane = pane;
        self.new_tab(pane);
    }
    /// True when a running file operation holds the file of tab `id` (see `Work::holds`).
    fn in_operation(&self, id: u64) -> bool {
        self.tabs.get(&id).is_some_and(|tab| self.running.iter().any(|work| work.holds(tab)))
    }
    /// True when a tab under `path` has unsaved edits or a running save.
    fn unsaved_under(&self, path: &Path) -> bool {
        self.tabs.values().any(|t| {
            t.root == self.root
                && t.path.as_ref().is_some_and(|p| p.starts_with(path))
                && (t.saving || t.document.dirty())
        })
    }
    /// Runs the saves that waited for a rename or delete. A save that still waits for another
    /// operation goes back to `waiting_saves`.
    fn run_waiting_saves(&mut self) {
        for id in std::mem::take(&mut self.waiting_saves) {
            self.save(id, false);
        }
    }
    fn save(&mut self, id: u64, save_as: bool) {
        // Save as writes to the chosen path, so its dialog can open while a rename or delete
        // runs. An untitled tab whose title creates its file saves to that file instead.
        let untitled = self.tabs.get(&id).is_some_and(|tab| tab.path.is_none());
        if (!save_as || untitled) && self.in_operation(id) {
            // A save now would write the old file again. The `Operation` event saves the tab.
            self.waiting_saves.insert(id);
            if let Some(tab) = self.tabs.get_mut(&id) {
                tab.edited = None;
            }
            self.status = "The file is saved when the file operation is done.".into();
            return;
        }
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        if tab.saving {
            return;
        }
        if tab.loading || tab.failed {
            self.status = "Saving is disabled until the complete UTF-8 file has loaded.".into();
            return;
        }
        if save_as || tab.path.is_none() {
            if self.save_dialog.is_some() {
                self.status = "Finish the open Save as dialog first.".into();
                return;
            }
            tab.edited = None;
            self.save_dialog = Some(id);
            // `save_next_untitled` sets it for the dialogs of a waiting Close, Quit or Change workspace.
            self.flow_dialog = false;
            self.choose(Choose::Save(id));
            return;
        }
        let (Some(storage), Some(path)) = (&tab.storage, &tab.path) else {
            return;
        };
        let storage = storage.clone();
        let path = path.clone();
        let snapshot = tab.document.text.clone();
        let revision = tab.document.revision;
        let epoch = tab.disk_epoch;
        let proxy = self.proxy.clone();
        let expected = if tab.guard_save && tab.external.is_none() {
            Some(tab.document.saved_snapshot())
        } else {
            None
        };
        tab.saving = true;
        tab.edited = None;
        // Quit waits for the write also when the tab is closed before it is done.
        self.write_threads += 1;
        std::thread::spawn(move || {
            // The event must come also after a panic: a quit waits for it.
            let write = || {
                if let Some(expected) = expected {
                    match storage.write_checked(&path, &snapshot, &expected) {
                        Ok(Some(disk)) => {
                            let _ = proxy.send_event(UserEvent::External(id, epoch, revision, disk));
                            Err("Changed on disk: Ctrl+S keeps edits · Ctrl+R loads the disk version"
                                .into())
                        }
                        Ok(None) => Ok(()),
                        Err(error) => Err(error.to_string()),
                    }
                } else {
                    storage.write(&path, &snapshot).map_err(|e| e.to_string())
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(write))
                .unwrap_or_else(|_| Err("The save stopped because of an error.".into()));
            let _ = proxy.send_event(UserEvent::Saved(id, epoch, revision, snapshot, result));
        });
    }
    fn close_tab(&mut self, id: u64, discard: bool) {
        if self.title_edit.as_ref().is_some_and(|edit| edit.tab == id) {
            self.commit_title(false);
        }
        if !discard && self.tabs.get(&id).is_some_and(|t| t.document.dirty()) {
            self.overlay = Some(Overlay::new(Kind::Close(id)));
            self.redraw();
            return;
        }
        if let Some(tab) = self.tabs.remove(&id) {
            self.forget_scan(id);
            self.folded.retain(|(tab, _)| *tab != id);
            if let Some(path) = &tab.path {
                // Keep the absolute root: the workspace can change before Reopen.
                self.closed.push(SessionTab {
                    root: tab.root.clone(),
                    path: path.clone(),
                    cursor: tab.restore_cursor.unwrap_or(tab.document.cursor),
                    top: tab.view.top,
                });
            }
            std::thread::spawn(move || drop(tab));
        }
        for pane in self.split.pane_ids() {
            if let Some(p) = self.split.pane_mut(pane) {
                p.remove(id);
            }
        }
        self.split.remove_empty();
        if self.split.pane(self.active_pane).is_none() {
            self.active_pane = self.split.first_pane();
        }
        if self.tabs.is_empty() {
            self.new_tab(self.active_pane);
        }
        self.title();
        self.redraw();
    }
    fn split_pane_at(&mut self, down: bool, before: bool, move_tab: Option<(u64, u64)>) {
        let new_pane = self.id();
        let tab = if let Some((tab, source)) = move_tab {
            if let Some(p) = self.split.pane_mut(source) {
                p.remove(tab);
            }
            tab
        } else {
            let tab = self.id();
            self.tabs.insert(tab, Tab::new(tab));
            tab
        };
        self.split.split_at(
            self.active_pane,
            Pane {
                id: new_pane,
                tabs: vec![tab],
                active: 0,
            },
            down,
            before,
        );
        self.active_pane = new_pane;
        self.split.remove_empty();
        self.title();
        self.redraw();
    }
    fn move_tab(&mut self, tab: u64, source: u64, target: u64, index: usize) {
        let index = if source == target
            && self
                .split
                .pane(source)
                .and_then(|p| p.tabs.iter().position(|id| *id == tab))
                .is_some_and(|old| old < index)
        {
            index.saturating_sub(1)
        } else {
            index
        };
        if let Some(p) = self.split.pane_mut(source) {
            p.remove(tab);
        }
        if let Some(p) = self.split.pane_mut(target) {
            let index = index.min(p.tabs.len());
            p.tabs.insert(index, tab);
            p.active = index;
        }
        self.active_pane = target;
        self.split.remove_empty();
        self.title();
        self.redraw();
    }
    /// A menu or dialog that blocks the rest of the window (the docked find bar does not).
    fn modal(&self) -> bool {
        self.popup.is_some() || self.overlay.as_ref().is_some_and(|o| !o.docked())
    }
    fn show(&mut self, kind: Kind) {
        let searching = matches!(kind, Kind::Find | Kind::Replace);
        let previous = self.overlay.take().filter(|o| o.docked() && searching);
        let mut overlay = Overlay::new(kind);
        if let Some(old) = previous {
            overlay.query = old.query;
            overlay.replacement = old.replacement;
            overlay.case = old.case;
        } else if searching {
            // Start from the selected text, like most editors.
            if let Some(tab) = self.active_id().and_then(|id| self.tabs.get(&id)) {
                let range = tab.document.selection();
                if !range.is_empty() && range.len() < 120 {
                    let text = tab.document.text.slice(range).to_string();
                    if !text.contains(['\n', '\r']) {
                        overlay.query = text;
                    }
                }
            }
        }
        overlay.select_all = !overlay.query.is_empty();
        self.overlay = Some(overlay);
        self.refresh_overlay();
        self.redraw();
    }
    fn refresh_overlay(&mut self) {
        let Some(overlay) = &mut self.overlay else {
            return;
        };
        let query = overlay.query.clone();
        let kind = overlay.kind.clone();
        let case = overlay.case;
        overlay.selected = 0;
        overlay.scroll = 0;
        overlay.rows.clear();
        match &kind {
            Kind::Palette | Kind::Keymap => {
                let mut rows: Vec<_> = COMMANDS
                    .iter()
                    .filter_map(|command| {
                        let score = workspace::fuzzy(&query, command.name)?;
                        let shortcut = self
                            .settings
                            .keymap
                            .get(command.key)
                            .map(String::as_str)
                            .unwrap_or(command.shortcut);
                        Some((
                            score,
                            Row {
                                label: command.name.into(),
                                hint: shortcut.into(),
                                action: if kind == Kind::Keymap {
                                    Action::Shortcut(command.key.into())
                                } else {
                                    Action::Command(command.id)
                                },
                            },
                        ))
                    })
                    .collect();
                if !query.is_empty() {
                    rows.sort_by_key(|(score, _)| -score);
                }
                overlay.rows = rows.into_iter().map(|(_, row)| row).collect();
            }
            Kind::Recent => {
                overlay.rows = recent_folders(&self.recent, self.root.as_deref())
                    .into_iter()
                    .filter(|path| path.is_dir())
                    .filter(|path| workspace::fuzzy(&query, &path.to_string_lossy()).is_some())
                    .map(|path| Row {
                        label: path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned()),
                        hint: path.to_string_lossy().into_owned(),
                        action: Action::Folder(path.clone()),
                    })
                    .collect();
            }
            Kind::Setting(key) if key.ends_with("font") => {
                overlay.rows = self
                    .font_names
                    .iter()
                    .filter(|name| workspace::fuzzy(&query, name).is_some())
                    .take(100)
                    .map(|name| Row {
                        label: name.clone(),
                        hint: String::new(),
                        action: Action::Setting(format!("font:{key}:{name}")),
                    })
                    .collect();
            }
            Kind::Headings => {
                if let Some(id) = self.active_id() {
                    let blocks = self.tabs[&id].blocks.clone();
                    let proxy = self.proxy.clone();
                    let version = self.search_version.fetch_add(1, Ordering::Relaxed) + 1;
                    let cancellation = self.search_version.clone();
                    if let Some(overlay) = &mut self.overlay {
                        overlay.version = version;
                        overlay.pending = true;
                    }
                    std::thread::spawn(move || {
                        let rows = blocks
                            .headings
                            .iter()
                            .filter_map(|(&line, (level, name))| {
                                if cancellation.load(Ordering::Relaxed) != version {
                                    return None;
                                }
                                workspace::fuzzy(&query, name).map(|score| {
                                    (
                                        score,
                                        Row {
                                            label: name.clone(),
                                            hint: format!("H{level} · line {}", line + 1),
                                            action: Action::Heading(line),
                                        },
                                    )
                                })
                            })
                            .collect::<Vec<_>>();
                        let mut rows = rows;
                        rows.sort_by_key(|(score, _)| -score);
                        let _ = proxy.send_event(UserEvent::Rows(
                            version,
                            rows.into_iter().take(200).map(|(_, row)| row).collect(),
                        ));
                    });
                }
            }
            Kind::QuickOpen | Kind::Find | Kind::Replace | Kind::FolderSearch => {
                let version = self.search_version.fetch_add(1, Ordering::Relaxed) + 1;
                let cancellation = self.search_version.clone();
                let proxy = self.proxy.clone();
                let files = self.files.clone();
                let storage = self.storage.clone();
                let snapshot = self
                    .active_id()
                    .and_then(|id| self.tabs.get(&id))
                    .map(|tab| {
                        (
                            tab.document.text.clone(),
                            tab.path.clone().unwrap_or_default(),
                        )
                    });
                if matches!(kind, Kind::Find | Kind::Replace) {
                    self.find_source = self.find_key();
                    self.find_preview = true;
                }
                if let Some(overlay) = &mut self.overlay {
                    overlay.version = version;
                    overlay.pending = true;
                }
                std::thread::spawn(move || {
                    let mut rows = Vec::new();
                    match kind {
                        Kind::QuickOpen => {
                            let mut scored = Vec::new();
                            for path in files.iter() {
                                if cancellation.load(Ordering::Relaxed) != version {
                                    return;
                                }
                                if let Some(score) =
                                    workspace::fuzzy(&query, &path.to_string_lossy())
                                {
                                    scored.push((score, path.clone()));
                                }
                            }
                            scored.sort_by_key(|(score, _)| -score);
                            rows = scored
                                .into_iter()
                                .take(200)
                                .map(|(_, path)| Row {
                                    label: path
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned(),
                                    hint: path.to_string_lossy().into_owned(),
                                    action: Action::File(path),
                                })
                                .collect();
                        }
                        Kind::Find | Kind::Replace => {
                            if let Some((text, path)) = snapshot {
                                // ponytail: rows double as highlights, capped to bound memory; store bare ranges if files need more matches.
                                rows = workspace::find(&text, &query, case, workspace::FIND_LIMIT)
                                    .into_iter()
                                    .map(|(start, end, line, preview)| Row {
                                        label: preview.clone(),
                                        hint: format!("Line {}", line + 1),
                                        action: Action::Match(workspace::Match {
                                            path: path.clone(),
                                            start,
                                            end,
                                            line,
                                            preview,
                                        }),
                                    })
                                    .collect();
                            }
                        }
                        Kind::FolderSearch => {
                            if let Some(storage) = storage {
                                if !query.is_empty() {
                                    for path in files.iter() {
                                        if cancellation.load(Ordering::Relaxed) != version {
                                            return;
                                        }
                                        if let Ok(text) = storage.read_complete(path) {
                                            for (start, end, line, preview) in
                                                workspace::find(&text, &query, case, 500 - rows.len())
                                            {
                                                rows.push(Row {
                                                    label: preview.clone(),
                                                    hint: format!(
                                                        "{}:{}",
                                                        path.display(),
                                                        line + 1
                                                    ),
                                                    action: Action::Match(workspace::Match {
                                                        path: path.clone(),
                                                        start,
                                                        end,
                                                        line,
                                                        preview,
                                                    }),
                                                });
                                            }
                                        }
                                        if rows.len() >= 500 {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    if cancellation.load(Ordering::Relaxed) == version {
                        let _ = proxy.send_event(UserEvent::Rows(version, rows));
                    }
                });
            }
            _ => {}
        }
    }
    fn save_settings(&mut self) {
        if !self.config_loaded {
            // The Config event replaces these settings with the ones from disk.
            self.status = "Settings are still loading, so this change is not saved".into();
        } else if self.settings_error {
            self.status = "settings.toml has an error, so this change is not saved".into();
        } else {
            let text = self.settings.serialize();
            if self.config_writer().settings(text).is_err() {
                self.config_writer = None;
                self.status = "Cannot save settings: the writer stopped. Please try again.".into();
            }
        }
        self.invalidate_text();
        self.apply_window_theme();
        self.redraw();
    }
    /// Drops cached text layout after a font, theme or settings change.
    fn invalidate_text(&mut self) {
        self.labels.clear();
        for tab in self.tabs.values_mut() {
            tab.view.clear_cache();
        }
    }
    /// Runs a file operation of the tree or a dialog in the workspace.
    fn operation(&mut self, operation: FileOp) {
        let (Some(storage), Some(root)) = (self.storage.clone(), self.root.clone()) else {
            self.status = "Open a workspace folder first.".into();
            return;
        };
        self.spawn_operation(storage, self.generation, Work { root, operation, title: None });
    }
    /// Runs a file operation on a thread. It stays in `running` until it sends `Operation`
    /// with `generation`. Edits made while it runs are saved when it is done.
    fn spawn_operation(&mut self, storage: Arc<LocalStorage>, generation: u64, work: Work) {
        self.running.push(work.clone());
        let proxy = self.proxy.clone();
        self.write_threads += 1;
        std::thread::spawn(move || {
            // The event must come also after a panic: saves and a quit wait for it.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                match &work.operation {
                    FileOp::Create(path) => storage.create(path, false),
                    FileOp::CreateFolder(path) => storage.create(path, true),
                    FileOp::Rename(from, to) => storage.rename(from, to),
                    FileOp::Delete(path) => storage.trash(path),
                }
                .map_err(|e| e.to_string())
            }))
            .unwrap_or_else(|_| Err("The file operation stopped because of an error.".into()));
            let _ = proxy.send_event(UserEvent::Operation(generation, work, result));
        });
    }
    /// The result of a file operation. Tabs of its folder move to the new path, also when
    /// the workspace changed while it ran. The tree and the index change only for an
    /// operation of the open workspace.
    fn operation_done(&mut self, generation: u64, work: Work, result: Result<(), String>) {
        if let Some(index) = self.running.iter().position(|running| *running == work) {
            self.running.remove(index);
        }
        let current = generation == self.generation && self.root.as_ref() == Some(&work.root);
        let succeeded = result.is_ok();
        match result {
            Ok(()) => match &work.operation {
                FileOp::Create(path) => match work.title {
                    Some(id) => self.title_created(id, work.root.clone(), path.clone()),
                    None if current => {
                        self.open_relative(path.clone(), None);
                    }
                    None => {}
                },
                FileOp::CreateFolder(path) => {
                    if current {
                        self.tree_selected = Some(path.clone());
                    }
                }
                FileOp::Rename(from, to) => {
                    let mut moved = Vec::new();
                    for tab in self.tabs.values_mut().filter(|tab| tab.root.as_ref() == Some(&work.root)) {
                        if let Some(path) = tab.path.as_deref().and_then(|path| moved_path(path, from, to)) {
                            tab.path = Some(path);
                            moved.push(tab.id);
                        }
                    }
                    move_closed(&mut self.closed, &work.root, from, to);
                    if current {
                        // A title rename keeps the tree selection on the same file.
                        self.tree_selected = match work.title {
                            None => Some(to.clone()),
                            Some(_) => self.tree_selected.take().map(|selected| {
                                moved_path(&selected, from, to).unwrap_or(selected)
                            }),
                        };
                    }
                    // A tab outside the workspace watches its own file, which has a new name.
                    for id in moved {
                        self.watch_tab(id);
                    }
                }
                FileOp::Delete(path) => {
                    if current {
                        // A tab with edits from while the delete ran stays open. Its waiting
                        // save writes the file again, like for a file that was deleted
                        // outside the app, so the edits are kept.
                        let ids: Vec<_> = self
                            .tabs
                            .iter()
                            .filter(|(_, t)| {
                                t.root == self.root
                                    && t.path.as_ref().is_some_and(|p| p.starts_with(path))
                                    && !t.document.dirty()
                            })
                            .map(|(id, _)| *id)
                            .collect();
                        for id in ids {
                            self.close_tab(id, true);
                        }
                        self.tree_selected = None;
                    }
                }
            },
            Err(error) => {
                // The result of an older workspace is not shown, but that of a title is: the
                // title shows the old name again.
                if let (Some(id), FileOp::Create(path)) = (work.title, &work.operation) {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    self.status = format!("Cannot create {name}: {error}");
                    // The tab stays untitled. A Close, Quit or Change workspace that waits
                    // for its save asks for a file name with Save as.
                    if self.after_save.is_some() && self.waiting_saves.remove(&id) {
                        self.save_next_untitled();
                    }
                } else if work.title.is_some() {
                    self.status = format!("Not renamed: {error}");
                } else if current {
                    self.status = error;
                }
            }
        }
        if succeeded && current {
            let folders: Vec<_> = self.expanded.iter().cloned().collect();
            for folder in folders {
                self.list(folder);
            }
            self.index_files();
        }
        // After the tab paths changed, or after a failed operation with the old paths.
        self.run_waiting_saves();
        // Watcher events were skipped while the operation ran: check once now.
        if let Some(path) = work.operation.tabs_path(succeeded) {
            let ids: Vec<_> = self
                .tabs
                .iter()
                .filter(|(_, t)| {
                    t.root.as_ref() == Some(&work.root) && t.path.as_ref().is_some_and(|p| p.starts_with(path))
                })
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                self.check_external(id);
            }
        }
        self.title();
        self.redraw();
    }
    fn activate_row(&mut self, row: Row) {
        match row.action {
            Action::Command(command) => {
                self.overlay = None;
                self.command(command);
            }
            Action::File(path) => {
                self.overlay = None;
                self.open_relative(path, None);
            }
            Action::Heading(line) => self.jump_to_heading(line),
            Action::Match(found) => {
                let kind = self.overlay.as_ref().map(|o| o.kind.clone());
                if kind == Some(Kind::FolderSearch) {
                    self.open_relative(found.path, Some(found.start));
                    self.overlay = None;
                } else if let Some(id) = self.active_id() {
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        tab.document.anchor = found.start.min(tab.document.text.len_chars());
                        tab.document.cursor = found.end.min(tab.document.text.len_chars());
                        tab.view.ensure_cursor();
                    }
                    if kind != Some(Kind::Replace) {
                        self.overlay = None;
                    }
                }
            }
            Action::Setting(key) => self.pick_font(&key),
            Action::Folder(path) => {
                self.overlay = None;
                self.switch_workspace(path);
            }
            Action::Shortcut(key) => {
                let query = self
                    .settings
                    .keymap
                    .get(&key)
                    .cloned()
                    .or_else(|| {
                        COMMANDS
                            .iter()
                            .find(|c| c.key == key)
                            .map(|c| c.shortcut.into())
                    })
                    .unwrap_or_default();
                let mut overlay = Overlay::new(Kind::Shortcut(key));
                overlay.query = query;
                self.overlay = Some(overlay);
            }
        }
        self.title();
        self.redraw();
    }
    fn note(&mut self, text: &str) {
        if let Some(overlay) = &mut self.overlay {
            overlay.note = text.into();
        } else {
            self.status = text.into();
        }
    }
    fn close_overlay(&mut self) {
        self.overlay = None;
        self.after_save = None;
        self.status.clear();
        self.redraw();
    }
    fn target_path(&self) -> Option<PathBuf> {
        self.tree_selected.clone().or_else(|| {
            self.active_id()
                .and_then(|id| self.tabs.get(&id))
                .filter(|t| t.root == self.root)
                .and_then(|t| t.path.clone())
        })
    }
    /// Folder (workspace-relative, with trailing slash) that new notes should start in.
    fn selected_folder(&self) -> String {
        let Some(path) = &self.tree_selected else {
            return String::new();
        };
        let directory = self
            .tree
            .values()
            .flatten()
            .find(|e| &e.path == path)
            .is_none_or(|e| e.directory);
        let folder = if directory {
            Some(path.as_path())
        } else {
            path.parent()
        };
        folder
            .filter(|f| !f.as_os_str().is_empty() && *f != Path::new("."))
            .map(|f| format!("{}/", f.to_string_lossy().replace('\\', "/")))
            .unwrap_or_default()
    }
    fn step_match(&mut self, delta: i32) {
        if !self.find_current() {
            self.refresh_stale_find();
            return;
        }
        let selection = self
            .active_id()
            .and_then(|id| self.tabs.get(&id))
            .map(|tab| tab.document.selection());
        let Some(overlay) = &mut self.overlay else {
            return;
        };
        let count = overlay.rows.len() as i32;
        if count > 0 {
            let shown = overlay.rows.get(overlay.selected).and_then(match_range);
            overlay.selected = match selection {
                // The caret moved away from the shown match: go on from the caret.
                Some(range) if shown != Some((range.start, range.end)) => {
                    let ranges: Vec<_> = overlay.rows.iter().filter_map(match_range).collect();
                    let from = if delta > 0 { range.end } else { range.start };
                    next_match(&ranges, from, delta > 0)
                }
                _ => (overlay.selected as i32 + delta).rem_euclid(count) as usize,
            };
            overlay.reveal();
        }
        self.preview_match();
    }
    /// Identifies the text of the active tab, to tell if find results still belong to it.
    /// While a file loads, chunks only add text at the end, so the results stay valid until
    /// the load is done.
    fn find_key(&self) -> Option<(u64, u64, u64, bool)> {
        let id = self.active_id()?;
        let tab = self.tabs.get(&id)?;
        Some((id, tab.disk_epoch, tab.document.revision, tab.loading))
    }
    /// False when the find bar results come from another tab or from older text.
    fn find_current(&self) -> bool {
        match &self.overlay {
            Some(overlay) if overlay.docked() && !overlay.query.is_empty() => {
                self.find_source == self.find_key()
            }
            _ => true,
        }
    }
    /// Searches again after the text or the active tab changed, and keeps the caret.
    /// A search that still runs is checked again when its results arrive.
    fn refresh_stale_find(&mut self) {
        if self.overlay.as_ref().is_some_and(|o| o.pending) {
            return;
        }
        self.refresh_overlay();
        self.find_preview = false;
    }
    /// Ranges to highlight in the active tab. Results for other text are not drawn; they
    /// start a new search instead.
    fn find_highlights(&mut self) -> Vec<(usize, usize)> {
        if !self.find_current() {
            self.refresh_stale_find();
            return Vec::new();
        }
        match &self.overlay {
            Some(overlay) if !overlay.query.is_empty() => {
                overlay.rows.iter().filter_map(match_range).collect()
            }
            _ => Vec::new(),
        }
    }
    fn preview_match(&mut self) {
        let Some(overlay) = &self.overlay else {
            return;
        };
        if !matches!(overlay.kind, Kind::Find | Kind::Replace) || !self.find_current() {
            return;
        }
        let Some(Action::Match(found)) = overlay.rows.get(overlay.selected).map(|r| r.action.clone())
        else {
            return;
        };
        if let Some(tab) = self.active_id().and_then(|id| self.tabs.get_mut(&id)) {
            let len = tab.document.text.len_chars();
            tab.document.anchor = found.start.min(len);
            tab.document.cursor = found.end.min(len);
            tab.view.ensure_cursor();
        }
    }
    fn change(&mut self, edit: impl FnOnce(&mut Settings)) {
        let mut settings = self.settings.clone();
        edit(&mut settings);
        match Settings::parse(&settings.serialize()) {
            Ok(settings) => {
                self.adopt(settings);
                self.save_settings();
            }
            Err(error) => self.note(&error),
        }
    }
    fn open_font(&mut self, key: &str) {
        self.overlay = Some(Overlay::new(Kind::Setting(key.into())));
        self.refresh_overlay();
        self.redraw();
    }
    fn pick_font(&mut self, key: &str) {
        let parts: Vec<_> = key.splitn(3, ':').collect();
        if let [_, field, name] = parts[..] {
            let (field, name) = (field.to_owned(), name.to_owned());
            self.change(|s| match field.as_str() {
                "editor_font" => s.editor_font = name,
                "interface_font" => s.interface_font = name,
                "code_font" => s.code_font = name,
                _ => {}
            });
        }
        self.show(Kind::Settings);
    }
    fn bind_shortcut(&mut self, command: &str, value: String) {
        let parsed = commands::parse_shortcut(&value).ok().flatten();
        let moved: Vec<_> = COMMANDS
            .iter()
            .filter(|c| c.key != command && parsed.is_some())
            .filter(|c| {
                let current = self.settings.keymap.get(c.key).map_or(c.shortcut, String::as_str);
                commands::parse_shortcut(current).ok().flatten() == parsed
            })
            .collect();
        for other in &moved {
            self.settings.keymap.insert(other.key.into(), String::new());
        }
        self.settings.keymap.insert(command.into(), value);
        self.save_settings();
        self.show(Kind::Keymap);
        if !moved.is_empty() {
            let names: Vec<_> = moved.iter().map(|c| c.name).collect();
            self.status = format!("Shortcut taken from: {}", names.join(", "));
        }
    }
    fn capture_shortcut(&mut self, command: String, key: &Key) -> bool {
        if matches!(key, Key::Named(NamedKey::Escape)) {
            self.show(Kind::Keymap);
            return true;
        }
        let modifier_only = matches!(
            key,
            Key::Named(
                NamedKey::Control
                    | NamedKey::Shift
                    | NamedKey::Alt
                    | NamedKey::AltGraph
                    | NamedKey::Super
                    | NamedKey::Meta
            )
        );
        let token = self.shortcut_key.trim_matches(' ').to_owned();
        if modifier_only || token.is_empty() {
            return true;
        }
        let (primary, shift, alt) = (
            platform::primary(self.modifiers),
            self.modifiers.shift_key(),
            self.modifiers.alt_key(),
        );
        let function_key = token.strip_prefix('f').is_some_and(|n| n.parse::<u8>().is_ok());
        if !(primary || alt || function_key) {
            self.note("Include Ctrl or Alt (or use a function key) so typing isn't affected.");
            self.redraw();
            return true;
        }
        self.bind_shortcut(&command, commands::format_shortcut(primary, shift, alt, &token));
        self.redraw();
        true
    }
    fn unsaved(&mut self, kind: Kind, discard: bool) {
        if discard {
            self.overlay = None;
            match kind {
                Kind::Close(id) => self.close_tab(id, true),
                Kind::Quit => {
                    // The edits are saved or discarded now. A save that still waits for a rename
                    // or delete would write discarded edits while the quit waits.
                    self.waiting_saves.clear();
                    self.quit();
                }
                Kind::ChangeWorkspace(root) => {
                    self.clear_tabs();
                    self.set_workspace(root);
                }
                _ => {}
            }
        } else {
            let ids: Vec<_> = match &kind {
                Kind::Close(id) => vec![*id],
                _ => self
                    .tabs
                    .iter()
                    .filter(|(_, t)| t.document.dirty())
                    .map(|(id, _)| *id)
                    .collect(),
            };
            // Autosave can save all edits while the question is open. Then no Saved event
            // comes to continue the action, so it continues now.
            if ids.is_empty() {
                self.unsaved(kind, true);
                return;
            }
            // save() sends no Saved event for these tabs, so the dialog would wait forever.
            if let Some(tab) = ids
                .iter()
                .filter_map(|id| self.tabs.get(id))
                .find(|t| t.loading || t.failed)
            {
                self.status = format!("Cannot save {}: the file did not load completely.", tab.name());
                self.redraw();
                return;
            }
            self.after_save = Some(kind);
            // Untitled tabs need a Save as dialog each. They open one after the other, in
            // `save_next_untitled`, when the save before is done.
            for id in ids {
                if self.tabs.get(&id).is_some_and(|t| t.path.is_some()) {
                    self.save(id, false);
                }
            }
            self.save_next_untitled();
        }
        self.redraw();
    }
    /// After a Save as dialog that did not save. A Cancel of the dialog of a waiting Close,
    /// Quit or Change workspace stops that action, and its question stays open. After a Save
    /// as that the user opened, the waiting action continues with its next dialog.
    fn dialog_not_saved(&mut self, flow: bool) {
        if flow {
            self.after_save = None;
        } else {
            self.save_next_untitled();
        }
    }
    /// True while a file operation or a save runs, or a save waits for one. Quit waits for
    /// them, because the process can end before the file operation is done.
    fn file_work_running(&self) -> bool {
        self.write_threads > 0
            || !self.running.is_empty()
            || !self.waiting_saves.is_empty()
            || self.tabs.values().any(|t| t.saving)
    }
    /// Closes the app after the unsaved edits were saved or discarded: writes the session and
    /// exits. While file operations run, it waits for them (see `continue_quit`).
    fn quit(&mut self) {
        if !self.file_work_running() {
            self.quit_waiting = None;
            self.persist_session(true);
            return;
        }
        let versions = self.tabs.iter().map(|(&id, tab)| (id, text_version(tab))).collect();
        self.quit_waiting = Some(versions);
        self.status = "Closing when the file operations and saves are done. Quit again to close now.".into();
        self.redraw();
    }
    /// Continues a quit that waits, once no file operation runs. Edits made while it waited
    /// were not saved or discarded, so then the app asks about them again.
    fn continue_quit(&mut self) {
        if self.quit_waiting.is_none() || self.file_work_running() {
            return;
        }
        let versions = self.quit_waiting.take().unwrap_or_default();
        if self.edited_since_quit(&versions) {
            self.status = "A document changed while closing waited.".into();
            self.show(Kind::Quit);
        } else {
            self.persist_session(true);
        }
    }
    /// True when a tab has unsaved edits that are newer than `versions` (see `quit_waiting`).
    fn edited_since_quit(&self, versions: &BTreeMap<u64, TextVersion>) -> bool {
        let tabs = self.tabs.iter().map(|(&id, tab)| (id, text_version(tab), tab.document.dirty()));
        edited_since(versions, tabs)
    }
    /// While Close, Quit or Change workspace waits for saves: opens the Save as dialog for the
    /// next untitled tab with edits, unless a Save as dialog is open already.
    fn save_next_untitled(&mut self) {
        let Some(after) = &self.after_save else {
            return;
        };
        if self.save_dialog.is_some() {
            return;
        }
        let next = self
            .tabs
            .iter()
            .filter(|(id, _)| !matches!(after, Kind::Close(close) if close != *id))
            .find(|(_, t)| t.path.is_none() && !t.saving && t.document.dirty())
            .map(|(&id, _)| id);
        if let Some(id) = next {
            // Show the tab, so that the user sees which text the dialog saves.
            self.activate_tab(id);
            self.save(id, false);
            // Only a Cancel of this dialog stops the waiting action.
            self.flow_dialog = self.save_dialog == Some(id);
        }
    }
    fn goto_line(&mut self, query: &str) {
        let Ok(line) = query.trim().parse::<usize>() else {
            self.note("Enter a line number.");
            return;
        };
        self.jump_to_line(line.saturating_sub(1));
    }
    /// Puts the cursor on 0-based `line`, scrolls it to the top, and closes the overlay.
    fn jump_to_line(&mut self, line: usize) {
        if let Some(tab) = self.active_id().and_then(|id| self.tabs.get_mut(&id)) {
            let text = &tab.document.text;
            let position = text.line_to_char(line.min(text.len_lines() - 1));
            tab.document.select(position, false);
            tab.view.top = position;
        }
        self.overlay = None;
    }
    /// Shows the heading on `line` of the block index. The index can be older than the text,
    /// so the line moves with the edits that the index does not show yet.
    fn jump_to_heading(&mut self, line: usize) {
        let line = self
            .active_id()
            .and_then(|id| self.tabs.get(&id))
            .map_or(line, |tab| shift_line(line, tab.document.line_edits()));
        self.jump_to_line(line);
    }
    fn submit_name(&mut self, kind: Kind, query: String) {
        let text = query.trim().replace('\\', "/");
        if text.is_empty() || text.ends_with('/') {
            self.note("Enter a name.");
            return;
        }
        let markdown = kind == Kind::Create
            || matches!(&kind, Kind::Rename(old) if workspace::markdown_file(old));
        let path = PathBuf::from(&text);
        let path = if markdown && !workspace::markdown_file(&path) {
            if kind == Kind::Create {
                PathBuf::from(format!("{text}.md"))
            } else {
                self.note("Markdown files must keep a .md extension.");
                return;
            }
        } else {
            path
        };
        if !workspace::valid_relative(&path) {
            self.note("Use a name inside the workspace: no drive letters or \"..\".");
            return;
        }
        if let Some(problem) = workspace::name_problem(&path) {
            self.note(problem);
            return;
        }
        if let Kind::Rename(old) = &kind {
            // A save that started while the dialog was open would still write to the old path.
            if self.unsaved_under(old) {
                self.note("Save or close your edits before renaming this file or folder.");
                return;
            }
        }
        self.overlay = None;
        self.operation(match kind {
            Kind::Rename(old) => FileOp::Rename(old, path),
            Kind::CreateFolder => FileOp::CreateFolder(path),
            _ => FileOp::Create(path),
        });
    }
    fn replace(&mut self, all: bool) {
        let Some(overlay) = &self.overlay else {
            return;
        };
        let (query, replacement, case, selected) = (
            overlay.query.clone(),
            overlay.replacement.clone(),
            overlay.case,
            overlay.selected,
        );
        let found = overlay.rows.get(selected).and_then(|r| match &r.action {
            Action::Match(m) => Some(m.clone()),
            _ => None,
        });
        if query.is_empty() {
            self.note("Enter text to find before replacing.");
            return;
        }
        let Some(id) = self.editable_id() else {
            return;
        };
        let current = self.find_current();
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        if all {
            let snapshot = tab.document.text.clone();
            // A save changes the disk epoch but not the text, so the document id and the
            // revision tell if the result still fits the text.
            let (document, revision) = (tab.document.id, tab.document.revision);
            let carets = [tab.document.cursor, tab.document.anchor];
            let proxy = self.proxy.clone();
            std::thread::spawn(move || {
                let text = snapshot.to_string();
                let result = workspace::replace_all(&text, &query, &replacement, case, carets);
                let _ = proxy.send_event(UserEvent::Replaced(id, document, revision, carets, result));
            });
            self.status = "Replacing all matches…".into();
            self.redraw();
            return;
        }
        let Some(found) = found else {
            self.note("Pick a match from the list first.");
            return;
        };
        let at_match = (current
            && found.end <= tab.document.text.len_chars()
            && found.start <= found.end)
            .then(|| tab.document.text.slice(found.start..found.end).to_string());
        let same = at_match.is_some_and(|text| {
            if case { text == query } else { text.eq_ignore_ascii_case(&query) }
        });
        if same {
            tab.document.replace(found.start..found.end, &replacement);
            self.edited(id);
            self.refresh_overlay();
            if let Some(overlay) = &mut self.overlay {
                overlay.selected = selected;
            }
        } else {
            self.note("The match changed. Search refreshed; try again.");
            self.refresh_overlay();
        }
    }
    fn press(&mut self, name: &str) {
        let kind = self.overlay.as_ref().map(|o| o.kind.clone());
        match (name, kind) {
            ("escape", _) => self.close_overlay(),
            ("enter", _) => {
                self.overlay_key(&Key::Named(NamedKey::Enter), None);
            }
            ("save" | "discard", Some(kind)) => self.unsaved(kind, name == "discard"),
            _ => {}
        }
    }
    fn act(&mut self, act: Act, rect: Rect) {
        match act {
            Act::Menu(index) => self.open_menu(index, rect),
            Act::Heading => self.open_popup(HEADING_MENU, rect.x, rect.y + rect.height as i32),
            Act::Run(command) => {
                self.popup = None;
                self.command(command);
            }
            Act::Dismiss => {
                if self.popup.take().is_none() {
                    self.close_overlay();
                }
            }
            Act::Block => {}
            Act::Press(name) => self.press(name),
            Act::Field(secondary) => {
                if let Some(o) = &mut self.overlay {
                    o.secondary = secondary;
                    o.caret = None;
                    o.focused = true;
                }
            }
            Act::MatchStep(delta) => self.step_match(delta),
            Act::ToggleReplace => {
                if let Some(o) = &mut self.overlay {
                    o.kind = if o.kind == Kind::Find { Kind::Replace } else { Kind::Find };
                    o.secondary = false;
                    o.focused = true;
                }
            }
            Act::Case => {
                if let Some(o) = &mut self.overlay {
                    o.case = !o.case;
                }
                self.refresh_overlay();
            }
            Act::Replace(all) => self.replace(all),
            Act::Theme(name) => self.change(|s| s.theme = name.into()),
            Act::Toggle(key) => self.change(|s| match key {
                "show_markers" => s.show_markers = !s.show_markers,
                "typewriter" => s.typewriter = !s.typewriter,
                "show_title" => s.show_title = !s.show_title,
                _ => s.autosave = !s.autosave,
            }),
            Act::Accent(colour) => self.change(|s| s.accent = format!("#{colour:06x}")),
            Act::Step(key, direction) => self.change(|s| {
                if key == "font_size" {
                    s.font_size = (s.font_size + direction as f32).clamp(10., 48.);
                } else {
                    // Above 3000 px the width limit turns off; stepping down from "unlimited" restarts at 3000.
                    s.max_width = match s.max_width {
                        None if direction < 0 => Some(3000.),
                        None => None,
                        Some(w) => {
                            let next = w + 40. * direction as f32;
                            (next <= 3000.).then_some(next.max(240.))
                        }
                    };
                }
            }),
            Act::Font(key) => self.open_font(key),
            Act::ClearShortcut | Act::ResetShortcut => {
                if let Some(Kind::Shortcut(key)) = self.overlay.as_ref().map(|o| o.kind.clone()) {
                    let value = if matches!(act, Act::ResetShortcut) {
                        COMMANDS.iter().find(|c| c.key == key).map_or("", |c| c.shortcut)
                    } else {
                        ""
                    };
                    self.bind_shortcut(&key, value.into());
                }
            }
        }
        self.redraw();
    }
    fn overlay_key(&mut self, key: &Key, text: Option<&str>) -> bool {
        let Some(overlay) = &self.overlay else {
            return false;
        };
        let kind = overlay.kind.clone();
        if overlay.docked() && !overlay.focused {
            // When the note title has the keys, Esc puts its old name back instead.
            if matches!(key, Key::Named(NamedKey::Escape)) && self.title_edit.is_none() {
                self.close_overlay();
                return true;
            }
            return false;
        }
        if let Kind::Shortcut(command) = &kind {
            return self.capture_shortcut(command.clone(), key);
        }
        let editable = overlay.has_input();
        let primary = platform::primary(self.modifiers);
        if primary && editable {
            if let Key::Character(character) = key {
                match character.to_lowercase().as_str() {
                    "a" => {
                        if let Some(overlay) = &mut self.overlay {
                            overlay.select_all = true;
                        }
                        self.redraw();
                        return true;
                    }
                    "v" => {
                        match self.clipboard.read() {
                            Ok(text) => {
                                if let Some(overlay) = &mut self.overlay {
                                    overlay.type_text(&text);
                                }
                                self.refresh_overlay();
                            }
                            Err(error) => self.status = error,
                        }
                        self.redraw();
                        return true;
                    }
                    "c" | "x" => {
                        let text = self
                            .overlay
                            .as_mut()
                            .map(|o| o.input().clone())
                            .unwrap_or_default();
                        if let Err(error) = self.clipboard.write(text) {
                            self.status = error;
                        } else if character.eq_ignore_ascii_case("x") {
                            if let Some(o) = &mut self.overlay {
                                o.input().clear();
                                o.select_all = false;
                            }
                            self.refresh_overlay();
                        }
                        self.redraw();
                        return true;
                    }
                    _ => {}
                }
            }
        }
        // The docked Find/Replace bar lets app shortcuts such as Ctrl+S through.
        if overlay.docked() && (primary || self.modifiers.alt_key()) {
            if let Some(command) = commands::resolve(
                &self.shortcut_key,
                primary,
                self.modifiers.shift_key(),
                self.modifiers.alt_key(),
                &self.settings.keymap,
            ) {
                self.command(command);
                self.redraw();
                return true;
            }
        }
        if matches!(key, Key::Named(NamedKey::Escape)) {
            self.close_overlay();
            return true;
        }
        if matches!(kind, Kind::Close(_) | Kind::Quit | Kind::ChangeWorkspace(_)) {
            match key {
                Key::Character(k) if k.eq_ignore_ascii_case("d") => self.unsaved(kind, true),
                Key::Character(k) if k.eq_ignore_ascii_case("s") => self.unsaved(kind, false),
                Key::Named(NamedKey::Enter) => self.unsaved(kind, false),
                _ => {}
            }
            self.redraw();
            return true;
        }
        if matches!(key, Key::Named(NamedKey::Enter)) {
            let query = overlay.query.clone();
            match kind {
                Kind::Delete(path) => {
                    // An edit or save that started while the dialog was open would write the
                    // file again.
                    if self.unsaved_under(&path) {
                        self.note("Save or close your edits before deleting this file or folder.");
                    } else {
                        self.overlay = None;
                        self.operation(FileOp::Delete(path));
                    }
                }
                Kind::GotoLine => self.goto_line(&query),
                Kind::Create | Kind::CreateFolder | Kind::Rename(_) => self.submit_name(kind, query),
                Kind::Replace if primary || overlay.secondary => self.replace(primary),
                Kind::Find | Kind::Replace => {
                    let backwards = self.modifiers.shift_key();
                    self.step_match(if backwards { -1 } else { 1 });
                }
                _ => {
                    if let Some(row) = overlay.rows.get(overlay.selected).cloned() {
                        self.activate_row(row);
                    }
                }
            }
            self.redraw();
            return true;
        }
        let mut refresh = false;
        match key {
            Key::Named(NamedKey::ArrowDown | NamedKey::ArrowUp) => {
                let down = matches!(key, Key::Named(NamedKey::ArrowDown));
                if let Some(o) = &mut self.overlay {
                    o.selected = if down {
                        (o.selected + 1).min(o.rows.len().saturating_sub(1))
                    } else {
                        o.selected.saturating_sub(1)
                    };
                    o.reveal();
                }
                self.preview_match();
            }
            Key::Named(NamedKey::Tab) if kind == Kind::Replace => {
                if let Some(o) = &mut self.overlay {
                    o.secondary = !o.secondary;
                    o.caret = None;
                }
            }
            Key::Named(NamedKey::Backspace | NamedKey::Delete) if editable => {
                let back = matches!(key, Key::Named(NamedKey::Backspace));
                if let Some(o) = &mut self.overlay {
                    o.edit(back, true);
                }
                refresh = true;
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight) if editable => {
                let back = matches!(key, Key::Named(NamedKey::ArrowLeft));
                if let Some(o) = &mut self.overlay {
                    o.edit(back, false);
                }
            }
            Key::Named(NamedKey::Home) if editable => {
                if let Some(o) = &mut self.overlay {
                    o.select_all = false;
                    o.caret = Some(0);
                }
            }
            Key::Named(NamedKey::End) if editable => {
                if let Some(o) = &mut self.overlay {
                    o.select_all = false;
                    o.caret = None;
                }
            }
            // winit reports space as a named key and a repeated dead key as Dead, both with text.
            Key::Character(_) | Key::Named(NamedKey::Space) | Key::Dead(_)
                if editable && !primary && !self.modifiers.alt_key() && self.preedit.is_empty() =>
            {
                if let Some(text) = text.filter(|s| !s.chars().any(char::is_control)) {
                    if let Some(o) = &mut self.overlay {
                        o.type_text(text);
                    }
                    refresh = true;
                }
            }
            _ => {}
        }
        if refresh {
            self.refresh_overlay();
        }
        self.redraw();
        true
    }
    fn command(&mut self, command: Command) {
        if self.title_before_command(command) {
            return;
        }
        self.dirty_session();
        let active = self.active_id();
        let editable = self.editable_id();
        match command {
            Command::Open => self.choose(Choose::Folder),
            Command::OpenFile => self.choose(Choose::File),
            Command::New => {
                self.new_tab(self.active_pane);
            }
            Command::Save | Command::SaveAs => {
                if let Some(id) = active {
                    self.save(id, command == Command::SaveAs);
                }
            }
            Command::Reload => {
                if let Some(id) = self.active_id() {
                    let tab = self.tabs.get_mut(&id).unwrap();
                    if tab.saving {
                        // The running save would be applied to the disk version.
                        self.status = "Wait until the save is done, then load the disk version.".into();
                    } else if let Some(text) = tab.external.take() {
                        tab.edited = None;
                        self.load_disk(id, text);
                    } else {
                        self.status = "The file has not changed on disk.".into();
                    }
                }
            }
            Command::CloseTab => {
                if let Some(id) = active {
                    self.close_tab(id, false);
                }
            }
            Command::Reopen => {
                if let Some(saved) = self.closed.pop() {
                    if saved.root.is_some() && saved.root == self.root {
                        self.open_relative(saved.path, Some(saved.cursor));
                    } else {
                        self.open_saved_tab(saved);
                    }
                }
            }
            Command::NextTab | Command::PreviousTab => {
                if let Some(pane) = self.split.pane_mut(self.active_pane) {
                    if !pane.tabs.is_empty() {
                        pane.active = if command == Command::NextTab {
                            (pane.active + 1) % pane.tabs.len()
                        } else {
                            (pane.active + pane.tabs.len() - 1) % pane.tabs.len()
                        };
                    }
                }
            }
            Command::Undo | Command::Redo => {
                if let Some(id) = editable {
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        let before = tab.document.text.clone();
                        let revision = tab.document.revision;
                        if command == Command::Undo {
                            tab.document.undo();
                        } else {
                            tab.document.redo();
                        }
                        // `top` is a char index, so a change above it (for example the undo
                        // of a Replace All) would start the view in the middle of a line.
                        if tab.document.revision != revision {
                            let changed = tab.document.changed.clone();
                            tab.view.follow_edit(&before, &tab.document.text, changed);
                        }
                    }
                    self.edited(id);
                }
            }
            Command::SelectAll => {
                if let Some(id) = active {
                    let tab = self.tabs.get_mut(&id).unwrap();
                    tab.document.anchor = 0;
                    tab.document.cursor = tab.document.text.len_chars();
                }
            }
            Command::Copy | Command::Cut => {
                if let Some(id) = active {
                    let tab = &self.tabs[&id];
                    let range = tab.document.selection();
                    if !range.is_empty() {
                        let text = tab.document.text.slice(range).to_string();
                        match self.clipboard.write(text) {
                            Ok(()) if command == Command::Cut && editable.is_some() => {
                                self.tabs.get_mut(&id).unwrap().document.insert("");
                                self.edited(id);
                            }
                            Ok(()) => {}
                            Err(error) => self.status = error,
                        }
                    }
                }
            }
            Command::Paste => {
                if let Some(id) = editable {
                    match self.clipboard.read() {
                        Ok(text) => {
                            let tab = self.tabs.get_mut(&id).unwrap();
                            let text = text
                                .replace("\r\n", "\n")
                                .replace('\r', "\n")
                                .replace('\n', tab.document.line_ending);
                            tab.document.insert(&text);
                            self.edited(id);
                        }
                        Err(error) => self.status = error,
                    }
                }
            }
            Command::Bold
            | Command::Italic
            | Command::Strike
            | Command::Heading(_)
            | Command::Bullet
            | Command::Numbered
            | Command::InlineCode
            | Command::CodeBlock
            | Command::Link
            | Command::Indent
            | Command::Outdent => {
                if let Some(id) = editable {
                    let doc = &mut self.tabs.get_mut(&id).unwrap().document;
                    match command {
                        Command::Bold => doc.toggle_mark("**"),
                        Command::Italic => doc.toggle_mark("*"),
                        Command::Strike => doc.toggle_mark("~~"),
                        Command::Heading(level) => {
                            doc.prefix(&format!("{} ", "#".repeat(level as usize)), true)
                        }
                        Command::Bullet => doc.prefix("- ", false),
                        Command::Numbered => doc.prefix("1. ", false),
                        Command::InlineCode => doc.toggle_mark("`"),
                        Command::CodeBlock => {
                            let eol = doc.line_ending;
                            doc.surround(&format!("```{eol}"), &format!("{eol}```"));
                        }
                        Command::Link => {
                            let had_text = !doc.selection().is_empty();
                            doc.surround("[", "](https://)");
                            if had_text {
                                // Select the placeholder address so it can be typed over.
                                doc.anchor = doc.cursor + 2;
                                doc.cursor = doc.anchor + "https://".len();
                            }
                        }
                        Command::Indent => doc.indent(false),
                        Command::Outdent => doc.indent(true),
                        _ => {}
                    }
                    self.edited(id);
                }
            }
            Command::Palette => self.show(Kind::Palette),
            Command::QuickOpen => self.show(Kind::QuickOpen),
            Command::JumpHeading => self.show(Kind::Headings),
            Command::GotoLine => self.show(Kind::GotoLine),
            Command::WordCount => {
                if let Some(tab) = active.and_then(|id| self.tabs.get(&id)) {
                    let doc = &tab.document;
                    let selection = doc.selection();
                    let (range, what) = if selection.is_empty() {
                        (0..doc.text.len_chars(), "")
                    } else {
                        (selection, " selected")
                    };
                    // Counting a big file takes a while, so it runs on a thread.
                    let big = range.len() > 1_000_000;
                    let text = doc.text.clone();
                    let count = move || {
                        let text = text.slice(range);
                        let words = crate::core::buffer::word_count(text);
                        format!("{words} words · {} characters{what}", text.len_chars())
                    };
                    if big {
                        self.status = "Counting words…".into();
                        let proxy = self.proxy.clone();
                        std::thread::spawn(move || {
                            let _ = proxy.send_event(UserEvent::Error(count()));
                        });
                    } else {
                        self.status = count();
                    }
                }
            }
            Command::ExportHtml => 'export: {
                if let Some(tab) = active.and_then(|id| self.tabs.get(&id)) {
                    if tab.loading || tab.failed {
                        self.status = "Wait for the whole file to load, then export it.".into();
                        break 'export;
                    }
                    // A running rename changes the path, and the HTML file goes beside it.
                    if self.in_operation(tab.id) {
                        self.status = "Wait until the file operation is done, then export it.".into();
                        break 'export;
                    }
                    let (Some(storage), Some(path)) = (&tab.storage, &tab.path) else {
                        self.status = "Save the file first, then export it.".into();
                        break 'export;
                    };
                    let (storage, text, proxy) =
                        (storage.clone(), tab.document.text.clone(), self.proxy.clone());
                    let path = path.clone();
                    // Quit waits for the export, like for a file operation.
                    self.write_threads += 1;
                    std::thread::spawn(move || {
                        // The event must come also after a panic: a quit waits for it.
                        let export = || export_html(&storage, &path, &text);
                        let message = std::panic::catch_unwind(std::panic::AssertUnwindSafe(export))
                            .unwrap_or_else(|_| "The export stopped because of an error.".into());
                        let _ = proxy.send_event(UserEvent::Exported(message));
                    });
                }
            }
            Command::Find => self.show(Kind::Find),
            Command::Replace => self.show(Kind::Replace),
            Command::FolderSearch => self.show(Kind::FolderSearch),
            Command::SplitRight | Command::SplitDown => {
                self.split_pane_at(command == Command::SplitDown, false, None)
            }
            Command::CloseSplit => {
                let from = self.active_pane;
                if let Some(target) = self.split.pane_ids().into_iter().find(|id| *id != from) {
                    let moved = self.split.pane(from).map(|p| p.tabs.clone()).unwrap_or_default();
                    if let Some(pane) = self.split.pane_mut(from) {
                        pane.tabs.clear();
                    }
                    if let Some(pane) = self.split.pane_mut(target) {
                        pane.tabs.extend(moved);
                    }
                    self.split.remove_empty();
                    self.active_pane = target;
                } else {
                    self.status = "There is only one pane.".into();
                }
            }
            Command::Recent => self.show(Kind::Recent),
            Command::ToggleTree => self.show_tree = !self.show_tree,
            Command::ToggleOutline => self.show_outline = !self.show_outline,
            Command::ToggleMarkers => {
                self.settings.show_markers = !self.settings.show_markers;
                self.save_settings();
            }
            Command::Settings => self.show(Kind::Settings),
            Command::Keymap => self.show(Kind::Keymap),
            Command::Focus => {
                if let Some(window) = &self.window {
                    let focus = window.fullscreen().is_none();
                    // macOS full screen hides the title bar itself, so keep the decorations.
                    // If the user leaves full screen with fn+F, a window without decorations
                    // stays borderless. Then winit's `is_maximized` changes the window style
                    // for a moment, which sends a move event, which calls `is_maximized`
                    // again: the app loops and stops answering.
                    #[cfg(not(target_os = "macos"))]
                    window.set_decorations(!focus);
                    window.set_fullscreen(if focus {
                        Some(Fullscreen::Borderless(None))
                    } else {
                        None
                    });
                }
            }
            Command::CreateFile | Command::CreateFolder => {
                if self.root.is_none() {
                    self.status = "Choose a folder to keep your notes in first.".into();
                    self.choose(Choose::Folder);
                } else {
                    let kind = if command == Command::CreateFile { Kind::Create } else { Kind::CreateFolder };
                    let mut overlay = Overlay::new(kind);
                    overlay.query = self.selected_folder();
                    self.overlay = Some(overlay);
                }
            }
            Command::RenameFile => {
                if let Some(path) = self.target_path() {
                    // A pending or running save would still write to the old path.
                    if self.tabs.values().any(|t| {
                        t.root == self.root
                            && t.path.as_ref().is_some_and(|p| p.starts_with(&path))
                            && (t.saving || t.document.dirty())
                    }) {
                        self.status =
                            "Save or close your edits before renaming this file or folder.".into();
                    } else {
                        let mut overlay = Overlay::new(Kind::Rename(path.clone()));
                        overlay.query = path.to_string_lossy().replace('\\', "/");
                        self.overlay = Some(overlay);
                    }
                } else {
                    self.status = "Click a file or folder in the tree first.".into();
                }
            }
            Command::DeleteFile => {
                if let Some(path) = self.target_path() {
                    if self.tabs.values().any(|t| {
                        t.root == self.root
                            && t.path.as_ref().is_some_and(|p| p.starts_with(&path))
                            && t.document.dirty()
                    }) {
                        self.status =
                            "Save or close your edits before deleting this file or folder.".into();
                    } else {
                        self.overlay = Some(Overlay::new(Kind::Delete(path)));
                    }
                } else {
                    self.status = "Click a file or folder in the tree first.".into();
                }
            }
            Command::Quit => {
                // Quit again while a quit waits: close now, so that an operation that hangs
                // cannot keep the app open. Newer edits are asked about first.
                let again = self.quit_waiting.take().is_some_and(|r| !self.edited_since_quit(&r));
                if again {
                    self.persist_session(true);
                } else if self.tabs.values().any(|t| t.document.dirty()) {
                    self.show(Kind::Quit);
                } else {
                    self.quit();
                }
            }
        }
        self.title();
        self.redraw();
    }
    /// Keyboard control of an open menu; returns false when the key should fall through.
    fn popup_key(&mut self, key: &Key) -> bool {
        let Some(popup) = &self.popup else {
            return false;
        };
        let (items, menu, selected) = (popup.items, popup.menu, popup.selected);
        let usable: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, item)| item.is_some_and(|c| self.enabled(c)))
            .map(|(i, _)| i)
            .collect();
        let step = |forward: bool| {
            let at = selected.and_then(|s| usable.iter().position(|u| *u == s));
            let next = match (at, forward) {
                (None, true) => 0,
                (None, false) => usable.len().saturating_sub(1),
                (Some(i), true) => (i + 1) % usable.len().max(1),
                (Some(i), false) => (i + usable.len().max(1) - 1) % usable.len().max(1),
            };
            usable.get(next).copied()
        };
        match key {
            Key::Named(NamedKey::Escape) => self.popup = None,
            Key::Named(NamedKey::ArrowDown | NamedKey::ArrowUp) => {
                let forward = matches!(key, Key::Named(NamedKey::ArrowDown));
                let next = step(forward);
                if let Some(popup) = &mut self.popup {
                    popup.selected = next;
                }
            }
            Key::Named(NamedKey::ArrowLeft | NamedKey::ArrowRight) if menu.is_some() => {
                let count = crate::ui::menu::MENUS.len();
                let forward = matches!(key, Key::Named(NamedKey::ArrowRight));
                let target = (menu.unwrap() + if forward { 1 } else { count - 1 }) % count;
                let anchor = self
                    .hits
                    .iter()
                    .find(|(_, hit)| matches!(hit, Hit::Do(Act::Menu(m)) if *m == target))
                    .map(|(rect, _)| *rect);
                if let Some(rect) = anchor {
                    self.open_menu(target, rect);
                    if let Some(first) = self.popup.as_ref().and_then(|_| {
                        crate::ui::menu::MENUS[target]
                            .2
                            .iter()
                            .position(|item| item.is_some_and(|c| self.enabled(c)))
                    }) {
                        if let Some(popup) = &mut self.popup {
                            popup.selected = Some(first);
                        }
                    }
                }
            }
            Key::Named(NamedKey::Enter) => {
                let command = selected.and_then(|s| items.get(s).copied().flatten());
                self.popup = None;
                if let Some(command) = command {
                    self.command(command);
                }
            }
            Key::Named(NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::Super) => {}
            _ => {
                self.popup = None;
                self.redraw();
                return false;
            }
        }
        self.redraw();
        true
    }
    fn key(&mut self, key: Key, shortcut_key: String, text: Option<&str>) {
        if self.popup.is_some() && self.popup_key(&key) {
            return;
        }
        self.shortcut_key = shortcut_key.clone();
        if self.overlay_key(&key, text) {
            return;
        }
        let primary = platform::primary(self.modifiers);
        let shift = self.modifiers.shift_key();
        self.title_follow_focus();
        if self.title_edit.is_some() && !primary && !self.modifiers.alt_key() && self.title_key(&key, text) {
            return;
        }
        if let Some(command) = commands::resolve(
            &shortcut_key,
            primary,
            shift,
            self.modifiers.alt_key(),
            &self.settings.keymap,
        ) {
            self.command(command);
            return;
        }
        if self.modifiers.alt_key() && !primary && !shift {
            let index = crate::ui::menu::MENUS
                .iter()
                .position(|(_, mnemonic, _)| shortcut_key == mnemonic.to_string());
            let anchor = index.and_then(|i| {
                self.hits
                    .iter()
                    .find(|(_, hit)| matches!(hit, Hit::Do(Act::Menu(m)) if *m == i))
                    .map(|(rect, _)| (i, *rect))
            });
            if let Some((i, rect)) = anchor {
                self.open_menu(i, rect);
                self.popup_key(&Key::Named(NamedKey::ArrowDown));
                self.redraw();
                return;
            }
        }
        if self.title_edit.is_some() {
            // Other keys do not reach the text below the title.
            self.redraw();
            return;
        }
        if matches!(key, Key::Named(NamedKey::Escape)) {
            self.preedit.clear();
            if self
                .window
                .as_ref()
                .is_some_and(|w| w.fullscreen().is_some())
            {
                self.command(Command::Focus);
            }
            return;
        }
        let Some(id) = self.active_id() else {
            return;
        };
        let title_editable = self.title_editable(id);
        let tab = self.tabs.get_mut(&id).unwrap();
        let mut edited = false;
        let mut to_title = false;
        match key {
            Key::Named(NamedKey::ArrowLeft) => {
                tab.document.horizontal(false, shift, primary);
                tab.view.ensure_cursor();
            }
            Key::Named(NamedKey::ArrowRight) => {
                tab.document.horizontal(true, shift, primary);
                tab.view.ensure_cursor();
            }
            Key::Named(NamedKey::ArrowUp | NamedKey::ArrowDown) => {
                let motion = if matches!(key, Key::Named(NamedKey::ArrowDown)) {
                    Motion::Down
                } else {
                    Motion::Up
                };
                let mut settings = self.settings.clone();
                settings.font_size *= self.scale;
                if matches!(motion, Motion::Up) && !shift && title_editable {
                    // Up on the first row of the text goes to the title. The layout must
                    // match the text, which can have changed since the last frame.
                    if let Some(rect) = tab.view.rect {
                        tab.view.layout(&tab.document, &tab.blocks, &settings, &mut self.fonts, rect);
                    }
                    to_title = tab.view.caret_below_title(tab.document.cursor);
                }
                if !to_title {
                    tab.view.motion(
                        &mut tab.document,
                        &tab.blocks,
                        &settings,
                        &mut self.fonts,
                        motion,
                        shift,
                    );
                    tab.view.ensure_cursor();
                }
            }
            Key::Named(NamedKey::Home) => {
                let start = if primary {
                    0
                } else {
                    tab.document
                        .text
                        .line_to_char(tab.document.text.char_to_line(tab.document.cursor))
                };
                tab.document.select(start, shift);
                tab.view.ensure_cursor();
            }
            Key::Named(NamedKey::End) => {
                let line = tab.document.text.char_to_line(tab.document.cursor);
                let line_start = tab.document.text.line_to_char(line);
                let mut end = if primary || line + 1 == tab.document.text.len_lines() {
                    tab.document.text.len_chars()
                } else {
                    tab.document.text.line_to_char(line + 1)
                };
                if !primary {
                    while end > line_start && matches!(tab.document.text.char(end - 1), '\n' | '\r') {
                        end -= 1;
                    }
                }
                tab.document.select(end, shift);
                tab.view.ensure_cursor();
            }
            Key::Named(NamedKey::PageUp | NamedKey::PageDown) => {
                let down = matches!(key, Key::Named(NamedKey::PageDown));
                let mut settings = self.settings.clone();
                settings.font_size *= self.scale;
                tab.view.page(
                    &mut tab.document,
                    &tab.blocks,
                    &settings,
                    &mut self.fonts,
                    down,
                    shift,
                );
                tab.view.ensure_cursor();
            }
            Key::Named(NamedKey::Backspace) if !tab.loading => {
                tab.document.delete(true, primary);
                edited = true;
            }
            Key::Named(NamedKey::Delete) if !tab.loading => {
                tab.document.delete(false, primary);
                edited = true;
            }
            Key::Named(NamedKey::Enter) if !tab.loading => {
                tab.document.enter();
                edited = true;
            }
            Key::Character(_) | Key::Named(NamedKey::Space) | Key::Dead(_)
                if !primary && !self.modifiers.alt_key() && self.preedit.is_empty() && !tab.loading =>
            {
                if let Some(text) = text.filter(|t| !t.chars().any(char::is_control)) {
                    tab.document.type_text(text);
                    edited = true;
                }
            }
            _ => {}
        }
        if edited {
            self.edited(id);
        }
        if to_title {
            self.begin_title(id);
        }
        self.redraw();
    }
    fn session_split(&self, split: &Split) -> SessionSplit {
        match split {
            Split::Pane(pane) => {
                // Untitled tabs are not saved, so the active index counts only saved tabs.
                let mut active = 0;
                let mut tabs = Vec::new();
                for (index, id) in pane.tabs.iter().enumerate() {
                    let Some(tab) = self.tabs.get(id) else { continue };
                    let Some(path) = tab.path.clone() else { continue };
                    if index <= pane.active {
                        active = tabs.len();
                    }
                    tabs.push(SessionTab {
                        root: tab.root.clone().filter(|root| Some(root) != self.root.as_ref()),
                        path,
                        // A tab that is still loading has its real cursor in `restore_cursor`.
                        cursor: tab.restore_cursor.unwrap_or(tab.document.cursor),
                        top: tab.view.top,
                    });
                }
                SessionSplit::Pane { active, tabs }
            }
            Split::Branch {
                down,
                ratio,
                first,
                second,
            } => SessionSplit::Split {
                down: *down,
                ratio: *ratio,
                first: Box::new(self.session_split(first)),
                second: Box::new(self.session_split(second)),
            },
        }
    }
    /// The window geometry to save. It also becomes the last known geometry.
    fn window_state(&mut self) -> Option<WindowState> {
        let window = self.window.as_ref()?;
        // A fullscreen or minimized window has no useful geometry: keep the last known one.
        if window.fullscreen().is_some() || window.is_minimized().unwrap_or(false) {
            return self.saved_window;
        }
        if window.is_maximized() {
            // Keep the normal size and position, so that a restored window can be un-maximized.
            if let Some(state) = &mut self.saved_window {
                state.maximized = true;
                return Some(*state);
            }
        }
        let (position, size) = (window.outer_position().ok()?, window.inner_size());
        let state = WindowState {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
            maximized: window.is_maximized(),
        };
        self.saved_window = Some(state);
        Some(state)
    }
    /// Keeps the geometry of a normal window at once, after a move or resize. A session
    /// save can come after the window is maximized or fullscreen, and then it has no normal
    /// geometry to read.
    fn remember_window(&mut self) {
        let normal = self.window.as_ref().is_some_and(|window| {
            window.fullscreen().is_none()
                && !window.is_minimized().unwrap_or(false)
                && !window.is_maximized()
        });
        if normal {
            self.window_state();
        }
    }
    /// Writes session.toml. With `close`, the app exits when the write is done.
    fn persist_session(&mut self, close: bool) {
        if self.session_closing {
            return;
        }
        if !self.config_loaded {
            // The saved session is not read yet, so a write would replace it with an empty one.
            if close {
                let _ = self.proxy.send_event(UserEvent::SessionSaved(true, Ok(())));
            }
            return;
        }
        let window = self.window_state();
        let session = Session {
            workspace: self.root.clone(),
            split: Some(self.session_split(&self.split)),
            tree_width: self.tree_width,
            outline_width: self.outline_width,
            show_tree: self.show_tree,
            show_outline: self.show_outline,
            recent: self.recent.clone(),
            window,
        };
        self.session_closing = close;
        if self.config_writer().session(session, close).is_err() {
            self.config_writer = None;
            // Report through the normal path, so that a quit can still close the app.
            let error = "Cannot save session: the writer stopped".to_string();
            let _ = self.proxy.send_event(UserEvent::SessionSaved(close, Err(error)));
        }
    }
    /// The thread that writes settings.toml and session.toml. It starts on first use, so that
    /// it uses the current `config_storage`.
    fn config_writer(&mut self) -> &mut ConfigWriter {
        let (storage, proxy) = (&self.config_storage, &self.proxy);
        self.config_writer.get_or_insert_with(|| {
            let proxy = proxy.clone();
            ConfigWriter::start(storage.clone(), move |event| {
                let _ = proxy.send_event(event);
            })
        })
    }
    fn restore_split(&mut self, split: SessionSplit) -> Split {
        match split {
            SessionSplit::Pane { tabs, active } => {
                let pane = self.id();
                let mut ids = Vec::new();
                for saved in tabs {
                    if !workspace::valid_relative(&saved.path) {
                        continue;
                    }
                    let id = self.id();
                    let mut tab = Tab::new(id);
                    tab.path = Some(saved.path.clone());
                    tab.root = saved.root.or_else(|| self.root.clone());
                    // Older sessions can hold the workspace root with a \\?\ prefix. The same
                    // folder must give the same root, so that the tab uses the workspace storage.
                    let plain = |root: &Option<PathBuf>| root.as_deref().map(platform::plain_path);
                    if tab.root != self.root && plain(&tab.root) == plain(&self.root) {
                        tab.root = self.root.clone();
                    }
                    tab.storage = if tab.root == self.root {
                        self.storage.clone()
                    } else {
                        tab.root
                            .clone()
                            .map(|root| Arc::new(LocalStorage::new(root)))
                    };
                    tab.loading = true;
                    tab.restore_cursor = Some(saved.cursor);
                    tab.view.top = saved.top;
                    tab.guard_save = true;
                    if let Some(storage) = &tab.storage {
                        let proxy = self.proxy.clone();
                        storage.read(
                            &saved.path,
                            Arc::new(move |event| {
                                let _ = proxy.send_event(UserEvent::Read(id, event));
                            }),
                        );
                    }
                    self.tabs.insert(id, tab);
                    self.watch_tab(id);
                    ids.push(id);
                }
                if ids.is_empty() {
                    let id = self.id();
                    self.tabs.insert(id, Tab::new(id));
                    ids.push(id);
                }
                Split::Pane(Pane {
                    id: pane,
                    active: active.min(ids.len() - 1),
                    tabs: ids,
                })
            }
            SessionSplit::Split {
                down,
                ratio,
                first,
                second,
            } => Split::Branch {
                down,
                ratio: if ratio.is_finite() {
                    ratio.clamp(0.15, 0.85)
                } else {
                    0.5
                },
                first: Box::new(self.restore_split(*first)),
                second: Box::new(self.restore_split(*second)),
            },
        }
    }
    fn autosave(&mut self, event_loop: &ActiveEventLoop) {
        self.title_follow_focus();
        self.update_watch();
        self.continue_quit();
        let now = Instant::now();
        let mut next = None;
        let mut save = Vec::new();
        if self.settings.autosave {
            for (&id, tab) in &self.tabs {
                if !seen_at_quit(self.quit_waiting.as_ref(), id, text_version(tab))
                    && !tab.loading
                    && !tab.failed
                    && !tab.saving
                    && tab.path.is_some()
                    && tab.external.is_none()
                    && tab.document.dirty()
                {
                    if let Some(edited) = tab.edited {
                        let deadline = edited + Duration::from_millis(700);
                        if deadline <= now {
                            save.push(id);
                        } else {
                            next =
                                Some(next.map_or(deadline, |other: Instant| other.min(deadline)));
                        }
                    }
                }
            }
        }
        if let Some(since) = self.hover_since {
            let due = since + Duration::from_millis(450);
            if due > now {
                next = Some(next.map_or(due, |other: Instant| other.min(due)));
            }
        }
        if let Some(due) = self.session_due {
            if due <= now {
                self.session_due = None;
                self.persist_session(false);
            } else {
                next = Some(next.map_or(due, |other: Instant| other.min(due)));
            }
        }
        if let Some(due) = self.changes.as_ref().map(|changes| changes.due()) {
            if due <= now {
                self.refresh_changes();
            } else {
                next = Some(next.map_or(due, |other: Instant| other.min(due)));
            }
        }
        if let Some(due) = self.tab_changes.as_ref().map(TabChanges::due) {
            if due <= now {
                for id in self.tab_changes.take().map(|c| c.tabs).unwrap_or_default() {
                    self.check_external(id);
                }
            } else {
                next = Some(next.map_or(due, |other: Instant| other.min(due)));
            }
        }
        for id in save {
            self.save(id, false);
        }
        event_loop.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
    fn tree_rows(
        &self,
        folder: &Path,
        depth: usize,
        seen: &mut usize,
        output: &mut Vec<(Entry, usize)>,
        limit: usize,
    ) {
        if output.len() >= limit {
            return;
        }
        if let Some(entries) = self.tree.get(folder) {
            for entry in entries {
                if *seen >= self.tree_top {
                    output.push((entry.clone(), depth));
                }
                *seen += 1;
                if output.len() >= limit {
                    return;
                }
                if entry.directory && self.expanded.contains(&entry.path) {
                    self.tree_rows(&entry.path, depth + 1, seen, output, limit);
                }
                if output.len() >= limit {
                    return;
                }
            }
        }
    }
    fn frame(&mut self, event_loop: &ActiveEventLoop) {
        let frame_started = Instant::now();
        let Some(window) = self.window.clone() else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        self.scale = window.scale_factor() as f32;
        self.renderer.resize(size.width, size.height);
        self.hits.clear();
        self.pane_rects.clear();
        let palette = Palette::new(self.settings.light(), self.settings.accent_color());
        let full = Rect {
            x: 0,
            y: 0,
            width: size.width,
            height: size.height,
        };
        self.renderer.fill(full, palette.background);
        let focus = window.fullscreen().is_some();
        let menubar = if focus { 0 } else { self.su(30.) };
        let footer = if focus { 0 } else { self.su(28.) };
        let body = size.height.saturating_sub(footer + menubar);
        let logical_width = size.width as f32 / self.scale;
        let tree = if !focus && self.show_tree && logical_width > 640. {
            (self.tree_width * self.scale) as u32
        } else {
            0
        };
        let outline = if !focus && self.show_outline && logical_width > 820. {
            (self.outline_width * self.scale) as u32
        } else {
            0
        };
        self.tree_rect = None;
        self.outline_rect = None;
        if !focus {
            self.paint_menubar(Rect { height: menubar, ..full }, palette);
        }
        if tree > 0 {
            let rect = Rect { x: 0, y: menubar as i32, width: tree, height: body };
            self.tree_rect = Some(rect);
            self.paint_tree(rect, palette);
        }
        if outline > 0 {
            let rect = Rect {
                x: size.width as i32 - outline as i32,
                y: menubar as i32,
                width: outline,
                height: body,
            };
            self.outline_rect = Some(rect);
            self.paint_outline(rect, palette);
        }
        let center = Rect {
            x: tree as i32,
            y: menubar as i32,
            width: size.width.saturating_sub(tree + outline).max(1),
            height: body,
        };
        if focus {
            self.pane_rects.push((self.active_pane, center));
            self.dividers.clear();
        } else {
            self.split.leaves(center, self.min_pane(), &mut self.pane_rects);
            self.dividers_for(center);
        }
        for (pane, rect) in self.pane_rects.clone() {
            self.paint_pane(pane, rect, focus, palette);
        }
        if focus {
            let hint = Rect {
                x: size.width as i32 - self.s(230.),
                y: size.height as i32 - self.s(26.),
                width: self.su(220.),
                height: self.su(22.),
            };
            self.put("Esc exits focus mode", hint, 11., palette.muted, gui::Face::Normal, gui::Align::Right);
        }
        if !focus {
            self.paint_dividers(palette);
            self.paint_footer(
                Rect { y: (size.height - footer) as i32, height: footer, ..full },
                palette,
            );
        }
        self.paint_preedit(full, palette);
        self.paint_overlay(full, menubar as i32, palette);
        self.paint_popup(full, palette);
        self.paint_tooltip(full, palette);
        if let Some(Drag::Tab(tab, _, origin)) = self.drag.clone() {
            if (self.mouse.x - origin.x).abs() + (self.mouse.y - origin.y).abs() > 8. {
                self.paint_tab_ghost(tab, palette);
                if let Some((pane, rect)) = self
                    .pane_rects
                    .iter()
                    .find(|(_, rect)| contains(*rect, self.mouse.x, self.mouse.y))
                    .copied()
                {
                    if let Some(zone) = self.drop_zone(pane, rect, self.mouse.x, self.mouse.y) {
                        let strip = self.drop_strip(pane, rect, zone);
                        self.renderer.fill(strip, palette.accent);
                    }
                }
            }
        }
        // ponytail: event-driven frames repaint the viewport; narrow invalidation if measured frame budgets require it.
        let damage: Vec<_> = self
            .renderer
            .damage()
            .into_iter()
            .filter_map(|rect| {
                Some(softbuffer::Rect {
                    x: rect.x as u32,
                    y: rect.y as u32,
                    width: NonZeroU32::new(rect.width)?,
                    height: NonZeroU32::new(rect.height)?,
                })
            })
            .collect();
        if let Some(surface) = &mut self.surface {
            let result = (|| {
                surface.resize(
                    NonZeroU32::new(size.width).unwrap(),
                    NonZeroU32::new(size.height).unwrap(),
                )?;
                let mut buffer = surface.buffer_mut()?;
                buffer.copy_from_slice(self.renderer.pixels());
                buffer.present_with_damage(&damage)
            })();
            if let Err(error) = result {
                self.status = format!("Render failed: {error}");
            }
        }
        if let Some(area) = self.ime_area() {
            window.set_ime_cursor_area(
                PhysicalPosition::new(area.x, area.y),
                winit::dpi::PhysicalSize::new(area.width, area.height),
            );
        }
        if self.labels.len() > 2048 {
            self.labels.clear();
        }
        if !self.first_frame {
            self.first_frame = true;
            if self.measuring {
                println!(
                    "first_frame_ms={:.3},processing_ms={:.3}",
                    self.started.elapsed().as_secs_f64() * 1000.,
                    frame_started.elapsed().as_secs_f64() * 1000.
                );
                event_loop.exit();
            } else {
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let _ = proxy.send_event(UserEvent::Fonts(platform::fallback_fonts()));
                });
                let storage = self.config_storage.clone();
                let proxy = self.proxy.clone();
                std::thread::spawn(move || {
                    let settings = match storage.read_complete(Path::new("settings.toml")) {
                        Ok(text) => Settings::parse(&text.to_string()),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            let mut settings = Settings::default();
                            settings.keymap = COMMANDS
                                .iter()
                                .map(|c| (c.key.into(), c.shortcut.into()))
                                .collect();
                            storage
                                .write(
                                    Path::new("settings.toml"),
                                    &Rope::from_str(&settings.serialize()),
                                )
                                .map(|_| settings)
                                .map_err(|error| error.to_string())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    let session = read_session(&storage).unwrap_or_else(|problem| {
                        let _ = proxy.send_event(UserEvent::Error(problem));
                        None
                    });
                    let (settings, error) = match settings {
                        Ok(settings) => (settings, None),
                        Err(error) => (Settings::default(), Some(error)),
                    };
                    let _ = proxy.send_event(UserEvent::Config(settings, session, error));
                    let watch_proxy = proxy.clone();
                    // Only settings.toml matters, so the folders below the executable are not
                    // watched. An empty path means that events were lost: read the file again.
                    if let Ok(watcher) = storage.watch(false, Arc::new(move |path| {
                        if path == Path::new("settings.toml") || path.as_os_str().is_empty() {
                            let _ = watch_proxy.send_event(UserEvent::ConfigChanged);
                        }
                    })) {
                        let _ = proxy.send_event(UserEvent::ConfigWatch(watcher));
                    }
                });
            }
        }
    }
    fn hit_at(&self, x: f64, y: f64) -> Option<(Rect, Hit)> {
        self.hits
            .iter()
            .rev()
            .find(|(rect, _)| contains(*rect, x, y))
            .map(|(rect, hit)| (*rect, hit.clone()))
    }
    fn over_editor(&self, x: f64, y: f64) -> bool {
        self.pane_rects.iter().any(|(pane, rect)| {
            contains(*rect, x, y)
                && self
                    .split
                    .pane(*pane)
                    .and_then(Pane::tab)
                    .and_then(|id| self.tabs.get(&id))
                    .and_then(|tab| tab.view.rect)
                    .is_some_and(|view| y >= view.y as f64 - self.s(27.) as f64)
        })
    }
    /// Text of the line holding char `pos` (clipped for huge lines) and the column within it.
    fn line_around(doc: &Rope, pos: usize) -> (String, usize) {
        let line = doc.char_to_line(pos.min(doc.len_chars()));
        let start = doc.line_to_char(line);
        let end = if line + 1 < doc.len_lines() { doc.line_to_char(line + 1) } else { doc.len_chars() };
        let from = start.max(pos.saturating_sub(1000));
        let to = end.min(pos + 1000);
        (doc.slice(from..to).to_string(), pos - from)
    }
    fn open_link(&mut self, id: u64, pos: usize) -> bool {
        let Some(tab) = self.tabs.get(&id) else {
            return false;
        };
        let (line, col) = Self::line_around(&tab.document.text, pos);
        let Some(url) = markdown::link_at(&line, col) else {
            return false;
        };
        if platform::open_url(&url) {
            self.status = format!("Opened {url}");
            return true;
        }
        // A relative link to another note opens in the editor.
        let folder = tab.path.as_ref().and_then(|p| p.parent()).map(Path::to_path_buf).unwrap_or_default();
        if let Some(target) = platform::note_link(&folder, &url) {
            if tab.root == self.root && self.open_relative(target, None).is_some() {
                return true;
            }
        }
        self.status = format!("Can't open this link: {url}");
        true
    }
    /// Counts quick clicks at about the same place: 1, 2 for a double click, 3 for a triple
    /// click, then 1 again.
    fn click_count(&mut self, x: f64, y: f64) -> u8 {
        let now = Instant::now();
        let (last, at, count) = self.clicks;
        let near = (at.x - x).abs() + (at.y - y).abs() < 8.;
        let count = if near && now.duration_since(last) < Duration::from_millis(450) {
            count % 3 + 1
        } else {
            1
        };
        self.clicks = (now, PhysicalPosition::new(x, y), count);
        count
    }
    fn editor_click(&mut self, x: f64, y: f64) {
        if !self.over_editor(x, y) {
            return;
        }
        if let Some(overlay) = self.overlay.as_mut().filter(|o| o.docked()) {
            overlay.focused = false;
        }
        let Some(id) = self.active_id() else {
            return;
        };
        let count = self.click_count(x, y);
        let shift = self.modifiers.shift_key();
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        if count == 1 && platform::primary(self.modifiers) {
            if let Some(cursor) = tab.view.hit(x as f32, y as f32) {
                if self.open_link(id, cursor) {
                    return;
                }
            }
        }
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        if count == 1 && !tab.loading {
            let index = tab.view.checkbox_at(x as f32, y as f32).map(|(index, _)| index);
            // The box positions come from the last frame: toggle only if the text still has a
            // task box there, and use the mark in the text, not the drawn one.
            if let Some((index, checked)) =
                index.and_then(|i| task_mark(&tab.document.text, i).map(|checked| (i, checked)))
            {
                tab.document
                    .replace(index..index + 1, if checked { " " } else { "x" });
                self.edited(id);
                return;
            }
        }
        let Some(cursor) = tab.view.hit(x as f32, y as f32) else {
            return;
        };
        match count {
            1 => tab.document.select(cursor, shift),
            2 => {
                let (start, end) = word_bounds(&tab.document.text, cursor);
                tab.document.anchor = start;
                tab.document.cursor = end;
            }
            _ => {
                let text = &tab.document.text;
                let line = text.char_to_line(cursor.min(text.len_chars()));
                tab.document.anchor = text.line_to_char(line);
                tab.document.cursor = if line + 1 < text.len_lines() {
                    text.line_to_char(line + 1)
                } else {
                    text.len_chars()
                };
            }
        }
        // A drag would move the cursor and shrink a word or line selection.
        if count == 1 {
            self.drag = Some(Drag::Selection(id));
        }
    }
    fn mouse_down(&mut self, button: MouseButton) {
        self.dirty_session();
        self.hover_since = None;
        let (x, y) = (self.mouse.x, self.mouse.y);
        let blocked = self.modal();
        if !blocked {
            if let Some((pane, _)) = self.pane_rects.iter().find(|(_, rect)| contains(*rect, x, y)) {
                self.active_pane = *pane;
            }
        }
        let found = self.hit_at(x, y);
        let hit = found.as_ref().map(|(_, hit)| hit.clone());
        // A click outside the focused title renames from it. Menus keep the title focused,
        // so that Edit > Paste goes to the title.
        let on_title = matches!(&hit, Some(Hit::Title(id, ..)) if self.title_edit.as_ref().is_some_and(|e| e.tab == *id));
        let menu = self.popup.is_some() || matches!(&hit, Some(Hit::Do(Act::Menu(_))));
        if !on_title && !menu {
            self.commit_title(false);
        }
        if button == MouseButton::Right {
            if blocked {
                self.popup = None;
            } else {
                match &hit {
                    Some(Hit::Tab(pane, index)) => {
                        if let Some(p) = self.split.pane_mut(*pane) {
                            p.active = *index;
                        }
                    }
                    Some(Hit::Tree(path, _)) => self.tree_selected = Some(path.clone()),
                    None if self.over_editor(x, y) => {
                        let empty = self
                            .active_id()
                            .and_then(|id| self.tabs.get(&id))
                            .is_none_or(|t| t.document.selection().is_empty());
                        if empty {
                            self.editor_click(x, y);
                            self.drag = None;
                        }
                    }
                    _ => {}
                }
                self.popup_for(hit.as_ref());
            }
            self.title();
            self.redraw();
            return;
        }
        let rect = found.map_or(
            Rect { x: 0, y: 0, width: 0, height: 0 },
            |(rect, _)| rect,
        );
        match hit {
            Some(Hit::Do(act)) => self.act(act, rect),
            Some(Hit::Command(command)) => self.command(command),
            Some(Hit::Tab(pane, index)) => {
                if let Some(p) = self.split.pane_mut(pane) {
                    p.active = index;
                    self.active_pane = pane;
                    if let Some(tab) = p.tab() {
                        if button == MouseButton::Middle {
                            self.close_tab(tab, false);
                        } else {
                            self.drag = Some(Drag::Tab(tab, pane, self.mouse));
                        }
                    }
                }
            }
            Some(Hit::Close(id)) => self.close_tab(id, false),
            Some(Hit::Tree(path, directory)) => {
                self.tree_selected = Some(path.clone());
                if directory {
                    if self.expanded.contains(&path) {
                        self.expanded.remove(&path);
                    } else {
                        self.expanded.insert(path.clone());
                        if !self.tree.contains_key(&path) {
                            self.list(path);
                        }
                    }
                } else {
                    self.open_relative(path, None);
                }
            }
            Some(Hit::Heading(line, fold)) => {
                if fold {
                    if let Some(id) = self.active_id() {
                        if !self.folded.remove(&(id, line)) {
                            self.folded.insert((id, line));
                        }
                    }
                } else {
                    self.jump_to_heading(line);
                }
            }
            Some(Hit::Row(index)) => {
                if let Some(o) = &mut self.overlay {
                    o.selected = index;
                }
                if let Some(row) = self
                    .overlay
                    .as_ref()
                    .and_then(|o| o.rows.get(index))
                    .cloned()
                {
                    self.activate_row(row);
                }
            }
            Some(Hit::TreeResize) => self.drag = Some(Drag::TreeResize),
            Some(Hit::OutlineResize) => self.drag = Some(Drag::OutlineResize),
            Some(Hit::Divider(index)) => self.drag = Some(Drag::Divider(index)),
            Some(Hit::Scrollbar(id)) => {
                self.drag = Some(Drag::Scrollbar(id));
                self.mouse_move(self.mouse);
            }
            Some(Hit::Title(id, text_x, first)) => {
                if button == MouseButton::Left {
                    self.title_click(id, text_x, first, x, y);
                }
            }
            None => self.editor_click(x, y),
        }
        self.title();
        self.redraw();
    }
    fn update_cursor(&mut self) {
        let icon = match self.hover.and_then(|i| self.hits.get(i)).map(|(_, hit)| hit) {
            Some(Hit::TreeResize | Hit::OutlineResize) => CursorIcon::ColResize,
            Some(Hit::Divider(i)) if self.dividers.get(*i).is_some_and(|d| d.down) => {
                CursorIcon::RowResize
            }
            Some(Hit::Divider(_)) => CursorIcon::ColResize,
            Some(Hit::Do(Act::Field(_)) | Hit::Title(..)) => CursorIcon::Text,
            Some(Hit::Do(Act::Block | Act::Dismiss)) => CursorIcon::Default,
            Some(_) => CursorIcon::Pointer,
            None if !self.modal() && self.over_editor(self.mouse.x, self.mouse.y) => {
                CursorIcon::Text
            }
            None => CursorIcon::Default,
        };
        if icon != self.cursor_icon {
            self.cursor_icon = icon;
            if let Some(window) = &self.window {
                window.set_cursor(icon);
            }
        }
    }
    fn mouse_move(&mut self, position: PhysicalPosition<f64>) {
        self.mouse = position;
        match self.drag.clone() {
            Some(Drag::Selection(id)) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    if let Some(rect) = tab.view.rect {
                        if position.y < rect.y as f64 {
                            tab.view.scroll(&tab.document, -2);
                        }
                        if position.y > (rect.y + rect.height as i32) as f64 {
                            tab.view.scroll(&tab.document, 2);
                        }
                    }
                    if let Some(cursor) = tab.view.hit(position.x as f32, position.y as f32) {
                        tab.document.select(cursor, true);
                    }
                }
            }
            Some(Drag::TreeResize) => {
                let left = self.tree_rect.map_or(0, |r| r.x) as f32;
                self.tree_width = ((position.x as f32 - left) / self.scale).clamp(130., 420.)
            }
            Some(Drag::OutlineResize) => {
                if let Some(window) = &self.window {
                    self.outline_width = ((window.inner_size().width as f32 - position.x as f32)
                        / self.scale)
                        .clamp(130., 420.);
                }
            }
            Some(Drag::Divider(index)) => {
                if let Some(divider) = self.dividers.get(index).cloned() {
                    let ratio = if divider.down {
                        (position.y - divider.parent.y as f64) / divider.parent.height.max(1) as f64
                    } else {
                        (position.x - divider.parent.x as f64) / divider.parent.width.max(1) as f64
                    };
                    if let Some(target) = self.split.ratio_mut(&divider.path) {
                        *target = ratio.clamp(0.15, 0.85) as f32;
                    }
                }
            }
            Some(Drag::Scrollbar(id)) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    if let Some(rect) = tab.view.rect {
                        let fraction =
                            ((position.y - rect.y as f64) / rect.height as f64).clamp(0., 1.);
                        let position = (fraction * tab.document.text.len_chars() as f64) as usize;
                        let line = tab
                            .document
                            .text
                            .char_to_line(position.min(tab.document.text.len_chars()));
                        let start = tab.document.text.line_to_char(line);
                        tab.view.top = if position - start > 512 {
                            position
                        } else {
                            start
                        };
                    }
                }
            }
            _ => {}
        }
        if self.drag.is_some() {
            self.redraw();
            return;
        }
        // Slide between menu-bar menus while one is open.
        let over_menu = self
            .hits
            .iter()
            .find(|(rect, hit)| matches!(hit, Hit::Do(Act::Menu(_))) && contains(*rect, position.x, position.y))
            .map(|(rect, hit)| (*rect, hit.clone()));
        if let (Some((rect, Hit::Do(Act::Menu(index)))), Some(Popup { menu: Some(open), .. })) =
            (over_menu, &self.popup)
        {
            if index != *open {
                self.open_menu(index, rect);
                self.redraw();
            }
        }
        let top = self
            .hits
            .iter()
            .rposition(|(rect, _)| contains(*rect, position.x, position.y));
        if top != self.hover {
            // The pointer moved to another menu item: mouse hover takes over from the
            // keyboard highlight.
            if let Some(popup) = &mut self.popup {
                if top.is_some_and(|index| !matches!(self.hits[index].1, Hit::Do(Act::Dismiss))) {
                    popup.selected = None;
                }
            }
            self.hover = top;
            self.hover_since = Some(Instant::now());
            self.update_cursor();
            self.redraw();
        } else if top.is_none() {
            self.update_cursor();
        }
    }
    fn mouse_up(&mut self) {
        if let Some(Drag::Tab(tab, source, origin)) = self.drag.take() {
            if (self.mouse.x - origin.x).abs() + (self.mouse.y - origin.y).abs() < 8. {
                return;
            }
            if let Some((target, rect)) = self
                .pane_rects
                .iter()
                .find(|(_, rect)| contains(*rect, self.mouse.x, self.mouse.y))
                .copied()
            {
                if let Some((down, before)) = self.drop_zone(target, rect, self.mouse.x, self.mouse.y) {
                    if source == target
                        && self.split.pane(source).is_some_and(|p| p.tabs.len() == 1)
                    {
                        return;
                    }
                    self.active_pane = target;
                    self.split_pane_at(down, before, Some((tab, source)));
                } else if let Some(index) = self
                    .split
                    .pane(target)
                    .and_then(|pane| self.tab_drop_index(pane, rect, self.mouse.x, self.mouse.y))
                {
                    self.move_tab(tab, source, target, index);
                }
            }
        }
        self.drag = None;
        self.redraw();
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let saved = self.config_storage.read_complete(Path::new("session.toml"))
            .ok()
            .and_then(|text| toml::from_str::<Session>(&text.to_string()).ok())
            .and_then(|session| session.window)
            .filter(|w| w.width >= 300 && w.height >= 200);
        self.saved_window = saved;
        let mut attributes = Window::default_attributes()
            .with_visible(!cfg!(test))
            .with_title(APP_NAME)
            .with_window_icon(platform::app_icon())
            .with_theme(None)
            .with_inner_size(LogicalSize::new(1280., 800.))
            .with_min_inner_size(LogicalSize::new(440., 300.));
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes.with_taskbar_icon(platform::app_icon());
        }
        if let Some(state) = saved {
            // Only reuse the position if it is still on a connected monitor.
            let on_screen = event_loop.available_monitors().any(|monitor| {
                let (p, s) = (monitor.position(), monitor.size());
                state.x + 80 > p.x
                    && state.y >= p.y
                    && state.x + 80 < p.x + s.width as i32
                    && state.y + 40 < p.y + s.height as i32
            });
            attributes = attributes.with_inner_size(winit::dpi::PhysicalSize::new(state.width, state.height));
            if on_screen {
                attributes = attributes.with_position(winit::dpi::PhysicalPosition::new(state.x, state.y));
            }
            attributes = attributes.with_maximized(state.maximized);
        }
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .expect("Cannot create editor window"),
        );
        window.set_ime_allowed(true);
        self.system_light = window.theme() == Some(Theme::Light);
        self.settings.system_light = self.system_light;
        let context =
            softbuffer::Context::new(window.clone()).expect("Cannot initialize CPU renderer");
        self.surface = Some(
            softbuffer::Surface::new(&context, window.clone())
                .expect("Cannot create render surface"),
        );
        self.window = Some(window);
        self.redraw();
    }
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if matches!(cause, StartCause::ResumeTimeReached { .. }) {
            self.autosave(event_loop);
            self.redraw();
        }
    }
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if !self.dropped.is_empty() {
            let dropped = std::mem::take(&mut self.dropped);
            self.open_paths(dropped);
        }
        self.autosave(event_loop);
    }
    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        // Each file operation, save or export thread sends one result, also for an older
        // workspace or a closed tab.
        if matches!(event, UserEvent::Operation(..) | UserEvent::Saved(..) | UserEvent::Exported(_)) {
            self.write_threads = self.write_threads.saturating_sub(1);
        }
        match event {
            UserEvent::OpenResolved(resolved) => self.open_resolved(resolved),
            UserEvent::Chosen(Some(root), Choose::Folder) => self.switch_workspace(root),
            UserEvent::Chosen(Some(path), Choose::File) => self.open_paths(vec![path]),
            UserEvent::Chosen(Some(path), Choose::Save(id)) => {
                self.save_dialog = None;
                let flow = std::mem::take(&mut self.flow_dialog);
                // The tab can close while the dialog is open.
                let Some(tab) = self.tabs.get(&id) else {
                    self.dialog_not_saved(flow);
                    return;
                };
                if tab.saving {
                    self.status =
                        "A save is in progress. Please retry Save as when it finishes.".into();
                    self.dialog_not_saved(flow);
                    self.redraw();
                    return;
                }
                let (root, relative) = self
                    .root
                    .as_ref()
                    .and_then(|root| {
                        // The dialog folder is canonical; the root may be written differently.
                        let relative = platform::relative_to(root, &path)
                            .or_else(|| platform::relative_to(&root.canonicalize().ok()?, &path))?;
                        Some((root.clone(), relative))
                    })
                    .unwrap_or_else(|| {
                        (
                            path.parent().unwrap_or(Path::new(".")).to_path_buf(),
                            path.file_name().map(PathBuf::from).unwrap_or_default(),
                        )
                    });
                if self.root.is_none() {
                    self.set_workspace(root.clone());
                }
                let storage: Arc<LocalStorage> = if self.root.as_ref() == Some(&root) {
                    self.storage.clone().unwrap()
                } else {
                    Arc::new(LocalStorage::new(root.clone()))
                };
                if let Some(tab) = self.tabs.get_mut(&id) {
                    tab.path = Some(relative);
                    tab.root = Some(root);
                    // Stopping a watcher can wait for its thread.
                    if let Some(old) = tab.watcher.take() {
                        std::thread::spawn(move || drop(old));
                    }
                    tab.storage = Some(storage);
                    tab.guard_save = false;
                    tab.disk_epoch += 1;
                    self.save(id, false);
                    self.watch_tab(id);
                }
            }
            UserEvent::Chosen(None, Choose::Save(id)) => {
                self.save_dialog = None;
                let flow = std::mem::take(&mut self.flow_dialog);
                if let Some(tab) = self.tabs.get_mut(&id).filter(|t| t.document.dirty()) {
                    tab.edited = Some(Instant::now());
                }
                self.dialog_not_saved(flow);
            }
            UserEvent::Read(id, event) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    match event {
                        ReadEvent::Chunk(chunk) => {
                            if tab.document.text.len_chars() == 0 {
                                tab.document.line_ending =
                                    if chunk.chars().take(8192).any(|c| c == '\r') {
                                        "\r\n"
                                    } else {
                                        "\n"
                                    };
                            }
                            tab.document.append_loaded(chunk);
                            if let Some(cursor) = tab.restore_cursor {
                                if cursor <= tab.document.text.len_chars() {
                                    tab.document.select(cursor, false);
                                    tab.restore_cursor = None;
                                    // A restored session sets top; a fresh open scrolls to the cursor.
                                    if tab.view.top == 0 {
                                        tab.view.ensure_cursor();
                                    }
                                }
                            }
                        }
                        ReadEvent::Complete => {
                            tab.loading = false;
                            if let Some(cursor) = tab.restore_cursor.take() {
                                tab.document.select(cursor, false);
                                if tab.view.top == 0 {
                                    tab.view.ensure_cursor();
                                }
                            }
                            self.scan(id, true);
                        }
                        ReadEvent::Error(error) => {
                            tab.loading = false;
                            tab.failed = true;
                            self.status = format!("Cannot load {}: {error}", tab.name());
                        }
                    }
                }
            }
            UserEvent::Saved(id, epoch, revision, snapshot, result) => {
                // A title rename that waited for this save starts before any later save, so
                // that save waits for the rename and writes to the new path. When the save
                // found that the file changed on disk (the `External` event comes first), the
                // rename is dropped, like a rename asked for during such a conflict.
                let mut not_renamed = false;
                if let Some(rename) = self.pending_renames.remove(&id) {
                    match waited_rename(self.tabs.get(&id), &rename.from) {
                        WaitedRename::Drop => {}
                        WaitedRename::Refuse => not_renamed = true,
                        WaitedRename::Start => self.start_rename(id, rename),
                    }
                }
                if let Some(tab) = self.tabs.get_mut(&id) {
                    tab.saving = false;
                    // True when a clean disk version replaced the text while the save ran.
                    let mut reloaded = false;
                    match result {
                        // The snapshot and revision belong to the replaced text, so they must
                        // not mark this text as saved. Compare with the disk again instead.
                        Ok(()) if tab.disk_epoch != epoch => {
                            if tab.document.dirty() {
                                // A later save compares with the disk and finds any conflict.
                                tab.edited = Some(Instant::now());
                            } else {
                                reloaded = true;
                            }
                            self.status = "Saved".into();
                        }
                        Ok(()) => {
                            tab.document.mark_saved(revision, snapshot);
                            tab.guard_save = true;
                            tab.disk_epoch += 1;
                            // A save does not change the text, so find results stay valid.
                            if let Some(source) =
                                self.find_source.as_mut().filter(|s| s.0 == id && s.1 == epoch)
                            {
                                source.1 = tab.disk_epoch;
                            }
                            tab.external = None;
                            if tab.document.dirty() {
                                tab.edited = Some(Instant::now());
                            }
                            self.status = "Saved".into();
                        }
                        Err(error) => {
                            self.status = format!("Save failed: {error}");
                            self.after_save = None;
                            tab.edited = None;
                        }
                    }
                    if not_renamed {
                        self.status = "Not renamed: the file changed on disk. \
                                       Ctrl+S keeps edits · Ctrl+R loads the disk version"
                            .into();
                    }
                    self.scan(id, false);
                    if reloaded {
                        self.check_external(id);
                    }
                    if let Some(after) = self.after_save.clone() {
                        let done = match after {
                            Kind::Close(id) => {
                                self.tabs.get(&id).is_none_or(|t| !t.document.dirty())
                            }
                            _ => self.tabs.values().all(|t| !t.document.dirty()),
                        };
                        let target = match after {
                            Kind::Close(close) => close == id,
                            _ => true,
                        };
                        if done {
                            self.after_save = None;
                            self.unsaved(after, true);
                        } else if target && self.tabs.get(&id).is_some_and(|t| t.document.dirty()) {
                            // This save was for an older revision; save again so the dialog can finish.
                            self.save(id, false);
                        }
                        self.save_next_untitled();
                    }
                }
            }
            UserEvent::Indexed(id, epoch, revision, blocks) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    if tab.document.revision == revision && tab.disk_epoch == epoch {
                        let old = std::mem::replace(&mut tab.blocks, blocks);
                        std::thread::spawn(move || drop(old));
                        // The outline folds and the outline scroll hold lines of the shown
                        // index, so they move with it: by all edits since the last index.
                        // Results for older revisions are dropped above, so the edits wait here
                        // until the index shows them.
                        let edits = tab.document.take_line_edits();
                        shift_folds(&mut self.folded, id, &edits);
                        if self.outline_tab == Some(id) {
                            self.outline_top = shift_line(self.outline_top, &edits);
                        }
                        // The heading search rows hold lines of the old index, and the edits
                        // that move them are taken now: search the new index.
                        let headings = self.overlay.as_ref().is_some_and(|o| o.kind == Kind::Headings);
                        if headings && !edits.is_empty() && self.active_id() == Some(id) {
                            self.refresh_overlay();
                        }
                    }
                }
            }
            UserEvent::Fonts(db) => {
                self.font_names = db
                    .faces()
                    .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
                    .collect();
                self.font_names.sort();
                self.font_names.dedup();
                self.fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
                // Font IDs belong to a database; cached glyph IDs must not cross this swap.
                self.renderer = CpuRenderer::default();
                self.widths.clear();
                self.invalidate_text();
                // The same font names can now have other glyphs, so rows start at other places.
                for tab in self.tabs.values_mut() {
                    tab.view.fonts_changed();
                }
            }
            UserEvent::Watched(version, result) if version == self.watch_version => match result {
                Ok(watcher) => {
                    // Stopping a watcher can wait for its thread.
                    let old = self.watcher.replace(watcher);
                    std::thread::spawn(move || drop(old));
                }
                Err(error) => self.status = error,
            },
            // A watcher of an older start. Stopping it can wait for its thread.
            UserEvent::Watched(_, Ok(watcher)) => {
                std::thread::spawn(move || drop(watcher));
            }
            UserEvent::Changed(generation, path) if generation == self.generation => {
                // One save or one git checkout gives many events: collect them and refresh
                // once, when `autosave` finds the batch due.
                let now = Instant::now();
                if self.changes.as_ref().is_none_or(|c| c.generation != generation) {
                    self.changes = Some(workspace::ChangeBatch::new(generation, now));
                }
                if let Some(changes) = &mut self.changes {
                    changes.add(path, now);
                }
            }
            UserEvent::External(id, epoch, revision, text) => {
                if let Some(tab) = self.tabs.get_mut(&id).filter(|tab| tab.disk_epoch == epoch) {
                    if tab.document.dirty() || tab.document.revision != revision {
                        tab.external = Some(text);
                        tab.edited = None;
                    } else {
                        self.load_disk(id, text);
                    }
                }
            }
            UserEvent::Listed(generation, folder, entries) if generation == self.generation => {
                self.tree.insert(folder, entries);
            }
            UserEvent::TabWatched(id, watcher) => {
                // Stopping a watcher can wait for its thread: the old one, or this one when
                // its tab is closed.
                let old = match self.tabs.get_mut(&id) {
                    Some(tab) => tab.watcher.replace(watcher),
                    None => Some(watcher),
                };
                if old.is_some() {
                    std::thread::spawn(move || drop(old));
                }
            }
            UserEvent::TabChanged(id) => {
                // Read the file once the events stop, in `autosave`.
                let now = Instant::now();
                self.tab_changes.get_or_insert_with(|| TabChanges::new(now)).add(id, now);
            }
            UserEvent::Files(generation, files, note) if generation == self.generation => {
                self.files = files;
                self.index_partial = note.is_some();
                if let Some(note) = note {
                    self.status = note;
                }
                if self
                    .overlay
                    .as_ref()
                    .is_some_and(|o| matches!(o.kind, Kind::QuickOpen))
                {
                    self.refresh_overlay();
                }
            }
            UserEvent::Rows(version, rows) => {
                let arrived = self.overlay.as_mut().filter(|o| o.version == version).map(|overlay| {
                    overlay.rows = rows;
                    overlay.pending = false;
                    overlay.selected = overlay.selected.min(overlay.rows.len().saturating_sub(1));
                    overlay.docked()
                });
                if arrived == Some(true) {
                    if !self.find_current() {
                        // The text or the active tab changed during the search.
                        self.refresh_stale_find();
                    } else if self.find_preview {
                        self.preview_match();
                    } else {
                        // Show the count from the caret, and leave the caret where it is.
                        let from = self
                            .active_id()
                            .and_then(|id| self.tabs.get(&id))
                            .map_or(0, |tab| tab.document.selection().start);
                        if let Some(overlay) = &mut self.overlay {
                            let ranges: Vec<_> = overlay.rows.iter().filter_map(match_range).collect();
                            if !ranges.is_empty() {
                                overlay.selected = next_match(&ranges, from, true);
                                overlay.reveal();
                            }
                        }
                    }
                }
            }
            UserEvent::Config(settings, session, error) => {
                {
                    self.config_loaded = true;
                    if let Some(error) = error {
                        self.status = format!("Settings error: {error}");
                        self.settings_error = true;
                    }
                    self.adopt(settings);
                    self.labels.clear();
                    self.apply_window_theme();
                    let argument = std::env::args_os()
                        .skip(1)
                        .find(|s| !s.to_string_lossy().starts_with("--"));
                    if self.tabs.values().all(|t| !t.document.dirty()) {
                        if let Some(session) = &session {
                            self.tree_width = if (130.0..=420.0).contains(&session.tree_width) {
                                session.tree_width
                            } else {
                                218.
                            };
                            self.outline_width = if (130.0..=420.0).contains(&session.outline_width)
                            {
                                session.outline_width
                            } else {
                                200.
                            };
                            self.recent = session.recent.clone();
                            self.show_tree = session.show_tree;
                            self.show_outline = session.show_outline;
                        }
                        // A file argument replaces the saved workspace and tabs, not the panels.
                        if let Some(path) = argument {
                            self.open_paths(vec![PathBuf::from(path)]);
                        } else if let Some(session) = session {
                            if let Some(root) = session.workspace {
                                self.set_workspace(root);
                            }
                            if let Some(split) = session.split {
                                for &id in self.tabs.keys() {
                                    self.forget_scan(id);
                                }
                                self.tabs.clear();
                                self.folded.clear();
                                self.split = self.restore_split(split);
                                self.active_pane = self.split.first_pane();
                            }
                        }
                    }
                }
            }
            UserEvent::Operation(generation, work, result) => self.operation_done(generation, work, result),
            UserEvent::SessionSaved(closing, result) => match result {
                Ok(()) if closing => event_loop.exit(),
                // Writing works again, so a later failed quit warns again.
                Ok(()) => self.quit_anyway = false,
                // The documents are saved or discarded, and the user saw the error once.
                Err(_) if closing && self.quit_anyway => event_loop.exit(),
                Err(error) if closing => {
                    self.session_closing = false;
                    self.quit_anyway = true;
                    self.status = format!("{error}. Quit again to close anyway.");
                }
                Err(error) => self.status = error,
            },
            UserEvent::Error(error) | UserEvent::Exported(error) => self.status = error,
            UserEvent::Replaced(id, document, revision, carets, result) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    if tab.document.revision != revision || tab.document.id != document {
                        self.status =
                            "The document changed during replace-all. Please run it again.".into();
                    } else if let Some(done) = result {
                        // One edit, so one undo step, that covers only the first to the last match.
                        let doc = &mut tab.document;
                        let before = doc.text.clone();
                        let range = done.range.clone();
                        // The caret can move (without an edit) while the replace runs.
                        let now = [doc.cursor, doc.anchor];
                        // Search text has no line breaks, so every line keeps its number.
                        doc.replace_within_lines(done.range, done.text, |after| {
                            if now == carets {
                                (done.carets[0], done.carets[1])
                            } else {
                                let place = |at| caret_after_replace(&before, after, &range, at);
                                (place(now[0]), place(now[1]))
                            }
                        });
                        // `top` is a char index, so changes above it would start the view
                        // in the middle of a line.
                        tab.view.top = same_line_column(&before, &tab.document.text, tab.view.top);
                        self.edited(id);
                        // Search again, but do not move the caret to a result.
                        self.refresh_overlay();
                        self.find_preview = false;
                        let noun = if done.count == 1 { "match" } else { "matches" };
                        self.status = format!("Replaced {} {noun}.", done.count);
                    } else {
                        self.status = "No matches to replace.".into();
                    }
                }
            }
            UserEvent::ConfigWatch(watcher) => self.config_watcher = Some(watcher),
            UserEvent::ConfigChanged => {
                let storage = self.config_storage.clone();
                let proxy = self.proxy.clone();
                let current = self.settings.clone();
                let written = self.config_writer().settings_done.clone();
                std::thread::spawn(move || {
                    let done = || written.load(Ordering::Acquire);
                    let before = done();
                    let mut removed = false;
                    let result = match storage.read_complete(Path::new("settings.toml")) {
                        Ok(text) => Settings::parse(&text.to_string()),
                        // Keep the current settings. The next change writes the file again.
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            removed = true;
                            Ok(current)
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    // The app wrote the file during this read, so the text can be old.
                    // That write causes its own change event.
                    if done() != before {
                        return;
                    }
                    if removed {
                        let _ = proxy.send_event(UserEvent::Error(
                            "settings.toml was removed. The next settings change creates it again."
                                .into(),
                        ));
                    }
                    let _ = proxy.send_event(UserEvent::SettingsUpdated(result));
                });
            }
            // A settings write is still waiting, so the file is about to change again and this
            // text is older than the settings in memory.
            UserEvent::SettingsUpdated(_)
                if self.config_writer.as_ref().is_some_and(ConfigWriter::settings_pending) => {}
            UserEvent::SettingsUpdated(result) => match result {
                Ok(settings) => {
                    self.settings_error = false;
                    self.adopt(settings);
                    self.invalidate_text();
                    self.apply_window_theme();
                }
                Err(error) => {
                    self.settings_error = true;
                    self.status = format!("Settings error: {error}");
                }
            },
            _ => {}
        }
        self.title();
        self.redraw();
    }
    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.command(Command::Quit),
            WindowEvent::Resized(_) => {
                self.remember_window();
                self.dirty_session();
                self.redraw()
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.dirty_session();
                self.redraw()
            }
            WindowEvent::Moved(_) => {
                self.remember_window();
                self.dirty_session();
            }
            WindowEvent::ThemeChanged(theme) => {
                self.system_light = theme == Theme::Light;
                self.settings.system_light = self.system_light;
                self.invalidate_text();
                self.redraw();
            }
            WindowEvent::RedrawRequested => self.frame(event_loop),
            WindowEvent::ModifiersChanged(modifiers) => {
                let alt = self.modifiers.alt_key();
                self.modifiers = modifiers.state();
                if alt != self.modifiers.alt_key() {
                    self.redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let shortcut = match &event.logical_key {
                    Key::Character(c) => c.to_lowercase(),
                    Key::Named(key) => format!("{key:?}").to_lowercase(),
                    _ => String::new(),
                };
                let shortcut = match event.physical_key {
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Digit8) => {
                        "8".into()
                    }
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Digit7) => {
                        "7".into()
                    }
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Digit5) => {
                        "5".into()
                    }
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Backslash) => {
                        "\\".into()
                    }
                    _ => shortcut,
                };
                self.key(event.logical_key, shortcut, event.text.as_deref());
            }
            WindowEvent::Ime(Ime::Preedit(text, _)) => {
                self.preedit = text;
                self.redraw();
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.preedit.clear();
                if let Some(overlay) = self.overlay.as_mut().filter(|o| o.focused) {
                    overlay.type_text(&text);
                    self.refresh_overlay();
                } else if self.title_edit.is_some() {
                    self.title_type(&text);
                } else if let Some(id) = self.editable_id() {
                    self.tabs.get_mut(&id).unwrap().document.insert(&text);
                    self.edited(id);
                }
                self.redraw();
            }
            WindowEvent::Ime(Ime::Disabled) => {
                self.preedit.clear();
                self.redraw();
            }
            WindowEvent::CursorMoved { position, .. } => self.mouse_move(position),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button,
                ..
            } if matches!(
                button,
                MouseButton::Left | MouseButton::Middle | MouseButton::Right
            ) =>
            {
                self.mouse_down(button)
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                ..
            } => self.mouse_up(),
            WindowEvent::MouseWheel { delta, .. } => {
                self.wheel += match delta {
                    MouseScrollDelta::LineDelta(_, y) => -y * 3.,
                    MouseScrollDelta::PixelDelta(position) => {
                        -position.y as f32 / (self.settings.font_size * self.scale)
                    }
                };
                let rows = self.wheel.trunc() as i32;
                self.wheel -= rows as f32;
                if rows == 0 {
                    return;
                }
                let (x, y) = (self.mouse.x, self.mouse.y);
                let tab_strip = self.hit_at(x, y).and_then(|(_, hit)| match hit {
                    Hit::Tab(pane, _) => Some(pane),
                    Hit::Close(id) => self
                        .split
                        .pane(self.active_pane)
                        .filter(|p| p.tabs.contains(&id))
                        .map(|p| p.id),
                    _ => None,
                });
                let settings_step = self.s(16.);
                if let Some(o) = self.overlay.as_mut().filter(|o| !o.docked()) {
                    if o.kind == Kind::Settings {
                        // Pixels here; painting clamps the value to the dialog's overflow.
                        o.scroll = (o.scroll as i32 + rows * settings_step).max(0) as usize;
                    } else {
                        let last = o.rows.len().saturating_sub(o.visible);
                        o.scroll = (o.scroll as i32 + rows).clamp(0, last as i32) as usize;
                    }
                } else if let Some(pane) = tab_strip {
                    self.active_pane = pane;
                    self.command(if rows > 0 { Command::NextTab } else { Command::PreviousTab });
                } else if self.tree_rect.is_some_and(|r| contains(r, x, y)) {
                    self.tree_top = (self.tree_top as i32 + rows).max(0) as usize;
                } else if self.outline_rect.is_some_and(|r| contains(r, x, y)) {
                    self.scroll_outline(rows);
                } else if let Some((pane, _)) = self
                    .pane_rects
                    .iter()
                    .find(|(_, rect)| contains(*rect, x, y))
                {
                    if let Some(id) = self.split.pane(*pane).and_then(Pane::tab) {
                        if let Some(tab) = self.tabs.get_mut(&id) {
                            tab.view.scroll(&tab.document, rows);
                        }
                    }
                }
                self.redraw();
            }
            // Opened in `about_to_wait`, together with the other files of the drop.
            WindowEvent::DroppedFile(path) => self.dropped.push(path),
            WindowEvent::Focused(false) => {
                self.commit_title(false);
                self.drag = None;
                self.modifiers = ModifiersState::empty();
                // Paint again so a tab drag ghost or a tooltip does not stay on screen.
                self.hover_since = None;
                self.redraw();
            }
            WindowEvent::CursorLeft { .. } => {
                // Forget the pointer so no control stays highlighted. A drag keeps it,
                // because the window still gets the pointer moves while a button is held.
                if self.drag.is_none() {
                    self.mouse = PhysicalPosition::new(-1e6, -1e6);
                    self.hover = None;
                    self.hover_since = None;
                    self.redraw();
                }
            }
            _ => {}
        }
    }
}

/// A write for the config writer thread.
enum ConfigJob {
    /// The settings.toml text, and its number in `ConfigWriter::settings_sent`.
    Settings(u64, String),
    /// The session to write, and whether the app quits after the write.
    Session(Box<Session>, bool),
}
/// Writes settings.toml and session.toml on one thread, in the order of the changes.
/// One thread per write could finish out of order and leave an older text on disk.
struct ConfigWriter {
    jobs: mpsc::Sender<ConfigJob>,
    /// Settings writes sent to the thread.
    settings_sent: u64,
    /// The number of the last settings write that the thread finished.
    settings_done: Arc<AtomicU64>,
    /// Session writes sent to the thread. Each one sends one `SessionSaved` event.
    sessions_sent: u64,
}
impl ConfigWriter {
    fn start(storage: Arc<LocalStorage>, notify: impl Fn(UserEvent) + Send + 'static) -> Self {
        let (jobs, receiver) = mpsc::channel();
        let settings_done = Arc::new(AtomicU64::new(0));
        let done = settings_done.clone();
        std::thread::spawn(move || {
            // The error of the last settings write. The quit result includes it, because that
            // change is not on disk.
            let mut settings_error: Option<String> = None;
            for job in receiver {
                match job {
                    ConfigJob::Settings(number, text) => {
                        let result =
                            storage.write(Path::new("settings.toml"), &Rope::from_str(&text));
                        done.store(number, Ordering::Release);
                        settings_error = result.err().map(|e| format!("Cannot save settings: {e}"));
                        if let Some(error) = &settings_error {
                            notify(UserEvent::Error(error.clone()));
                        }
                    }
                    ConfigJob::Session(session, close) => {
                        let result = toml::to_string_pretty(&session)
                            .map_err(|e| e.to_string())
                            .and_then(|text| {
                                storage
                                    .write(Path::new("session.toml"), &Rope::from_str(&text))
                                    .map_err(|e| e.to_string())
                            })
                            .map_err(|e| format!("Cannot save session: {e}"));
                        let result = match &settings_error {
                            Some(error) if close => result.and(Err(error.clone())),
                            _ => result,
                        };
                        notify(UserEvent::SessionSaved(close, result));
                    }
                }
            }
        });
        Self {
            jobs,
            settings_sent: 0,
            settings_done,
            sessions_sent: 0,
        }
    }
    /// Queues a settings.toml write. An error means that the thread stopped.
    fn settings(&mut self, text: String) -> Result<(), ()> {
        self.settings_sent += 1;
        let job = ConfigJob::Settings(self.settings_sent, text);
        self.jobs.send(job).map_err(drop)
    }
    /// Queues a session.toml write. An error means that the thread stopped.
    fn session(&mut self, session: Session, close: bool) -> Result<(), ()> {
        self.sessions_sent += 1;
        self.jobs.send(ConfigJob::Session(Box::new(session), close)).map_err(drop)
    }
    /// A settings write is queued or running.
    fn settings_pending(&self) -> bool {
        self.settings_done.load(Ordering::Acquire) < self.settings_sent
    }
}
/// Reads session.toml. A file that does not parse is copied to session.toml.bad first, because
/// the next session save replaces it. The error is a message for the status bar.
fn read_session(storage: &LocalStorage) -> Result<Option<Session>, String> {
    let text = match storage.read_complete(Path::new("session.toml")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Cannot read session.toml, so the last session is not restored: {error}"
            ));
        }
    };
    match toml::from_str::<Session>(&text.to_string()) {
        Ok(session) => Ok(Some(session)),
        Err(error) => Err(match storage.write(Path::new("session.toml.bad"), &text) {
            Ok(()) => "session.toml has an error, so the last session is not restored. \
                       A copy is in session.toml.bad."
                .into(),
            Err(_) => format!(
                "session.toml has an error, so the last session is not restored: {}",
                error.message()
            ),
        }),
    }
}

#[cfg(test)]
mod config_tests {
    use super::*;
    /// Starts a writer in `folder` and returns it with the receiver of its events.
    fn writer(folder: &Path) -> (ConfigWriter, mpsc::Receiver<UserEvent>) {
        let (sender, events) = mpsc::channel();
        let storage = Arc::new(LocalStorage::new(folder.to_path_buf()));
        let writer = ConfigWriter::start(storage, move |event| {
            let _ = sender.send(event);
        });
        (writer, events)
    }
    /// Waits for the next `SessionSaved` event and returns (close, result).
    fn session_saved(events: &mpsc::Receiver<UserEvent>) -> (bool, Result<(), String>) {
        loop {
            match events.recv_timeout(Duration::from_secs(10)).expect("writer stopped") {
                UserEvent::SessionSaved(close, result) => return (close, result),
                UserEvent::Error(_) => {}
                _ => panic!("unexpected event"),
            }
        }
    }
    #[test]
    fn rapid_writes_finish_in_order_and_the_newest_text_stays() {
        let folder = tempfile::tempdir().unwrap();
        let (mut writer, events) = writer(folder.path());
        for size in 1..=40 {
            let mut settings = Settings::default();
            settings.font_size = size as f32;
            writer.settings(settings.serialize()).unwrap();
            let session = Session { tree_width: size as f32, ..Session::default() };
            writer.session(session, false).unwrap();
        }
        writer.session(Session { tree_width: 99., ..Session::default() }, true).unwrap();
        for _ in 0..40 {
            assert_eq!(session_saved(&events), (false, Ok(())));
        }
        assert_eq!(session_saved(&events), (true, Ok(())));
        // The quit result comes after all settings writes that were sent before it.
        assert!(!writer.settings_pending());
        let text = std::fs::read_to_string(folder.path().join("settings.toml")).unwrap();
        assert_eq!(Settings::parse(&text).unwrap().font_size, 40.);
        let session = read_session(&LocalStorage::new(folder.path().to_path_buf()));
        assert_eq!(session.unwrap().unwrap().tree_width, 99.);
    }
    #[test]
    fn a_failed_settings_write_is_reported_at_quit() {
        let folder = tempfile::tempdir().unwrap();
        // A folder with the name of the file makes the settings write fail.
        std::fs::create_dir(folder.path().join("settings.toml")).unwrap();
        let (mut writer, events) = writer(folder.path());
        writer.settings(Settings::default().serialize()).unwrap();
        writer.session(Session::default(), false).unwrap();
        assert_eq!(session_saved(&events), (false, Ok(())));
        writer.session(Session::default(), true).unwrap();
        let (close, result) = session_saved(&events);
        assert!(close);
        assert!(result.unwrap_err().starts_with("Cannot save settings"));
        assert!(!writer.settings_pending());
    }
    #[test]
    fn a_failed_session_write_is_reported() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir(folder.path().join("session.toml")).unwrap();
        let (mut writer, events) = writer(folder.path());
        writer.session(Session::default(), true).unwrap();
        let (close, result) = session_saved(&events);
        assert!(close);
        assert!(result.unwrap_err().starts_with("Cannot save session"));
    }
    #[test]
    fn a_bad_session_file_is_kept_and_reported() {
        let folder = tempfile::tempdir().unwrap();
        let storage = LocalStorage::new(folder.path().to_path_buf());
        assert!(read_session(&storage).unwrap().is_none());
        let bad = "workspace = 5\n";
        std::fs::write(folder.path().join("session.toml"), bad).unwrap();
        let Err(problem) = read_session(&storage) else {
            panic!("a bad session.toml must be reported");
        };
        assert!(problem.contains("session.toml.bad"), "{problem}");
        let kept = std::fs::read_to_string(folder.path().join("session.toml.bad")).unwrap();
        assert_eq!(kept, bad);
        std::fs::write(folder.path().join("session.toml"), "show_tree = true\n").unwrap();
        assert!(read_session(&storage).unwrap().unwrap().show_tree);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    struct Smoke {
        app: App,
        folder: tempfile::TempDir,
        outside: tempfile::TempDir,
        phase: u8,
        first: u64,
        second: u64,
        /// Untitled tabs that get their file from the note title.
        fresh: u64,
        twin: u64,
        /// `SessionSaved` events seen, and the count that phase 7 waits for.
        sessions_saved: u64,
        wait_for_sessions: u64,
        started: Instant,
    }
    impl ApplicationHandler<UserEvent> for Smoke {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            self.app.resumed(event_loop);
            self.app.first_frame = true; // Use isolated fixtures, never the user's settings or session.
            self.app.config_loaded = true;
            self.app
                .set_workspace(self.folder.path().canonicalize().unwrap());
            self.first = self.app.open_relative("first.md".into(), Some(0)).unwrap();
        }
        fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
            if let UserEvent::SessionSaved(_, result) = &event {
                assert_eq!(result, &Ok(()));
                self.sessions_saved += 1;
            }
            self.app.user_event(event_loop, event);
        }
        fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
            self.app.window_event(event_loop, id, event);
            self.about_to_wait(event_loop);
        }
        fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
            assert!(
                self.started.elapsed() < Duration::from_secs(15),
                "Native smoke test timed out at phase {}: {}",
                self.phase,
                self.app.status
            );
            self.app.autosave(event_loop);
            match self.phase {
                0 if !self.app.tabs[&self.first].loading => {
                    self.app
                        .user_event(event_loop, UserEvent::Fonts(platform::fallback_fonts()));
                    self.app.frame(event_loop);
                    assert!(!self.app.tabs[&self.first].view.tiles.is_empty());
                    let before = self.app.tabs[&self.first].document.text.clone();
                    let end = before.len_chars();
                    self.app
                        .tabs
                        .get_mut(&self.first)
                        .unwrap()
                        .document
                        .select(end, false);
                    let window = self.app.window.as_ref().unwrap().id();
                    self.app.window_event(
                        event_loop,
                        window,
                        WindowEvent::Ime(Ime::Preedit("日本語".into(), Some((0, 9)))),
                    );
                    assert_eq!(self.app.tabs[&self.first].document.text, before);
                    self.app.window_event(
                        event_loop,
                        window,
                        WindowEvent::Ime(Ime::Commit("日本語".into())),
                    );
                    assert!(
                        self.app.tabs[&self.first]
                            .document
                            .text
                            .to_string()
                            .ends_with("日本語")
                    );
                    self.app.command(Command::Undo);
                    assert_eq!(self.app.tabs[&self.first].document.text, before);
                    self.app.command(Command::Redo);
                    self.app.key(Key::Named(NamedKey::Space), "space".into(), Some(" "));
                    let typed = self.app.tabs[&self.first].document.text.to_string();
                    assert!(typed.ends_with("日本語 "), "space key did not type");
                    self.app.command(Command::Undo);
                    self.app.split_pane_at(false, false, None);
                    self.second = self.app.open_relative("second.md".into(), Some(0)).unwrap();
                    self.phase = 1;
                }
                1 if !self.app.tabs[&self.second].loading => {
                    let source = self.app.active_pane;
                    let target = self.app.split.first_pane();
                    self.app.move_tab(self.second, source, target, 1);
                    self.app.move_tab(self.first, target, target, 2);
                    assert_eq!(
                        self.app.split.pane(target).unwrap().tabs,
                        vec![self.second, self.first]
                    );
                    self.app.split_pane_at(true, false, None);
                    let empty = self.app.active_id().unwrap();
                    self.app.close_tab(empty, true);
                    assert!(matches!(self.app.split, Split::Pane(_)));
                    self.app.open_relative("first.md".into(), Some(0));
                    self.app.show(Kind::Replace);
                    self.app.modifiers = ModifiersState::CONTROL;
                    let before = self.app.tabs[&self.first].document.text.clone();
                    self.app.overlay_key(&Key::Named(NamedKey::Enter), None);
                    assert_eq!(self.app.tabs[&self.first].document.text, before);
                    self.app.modifiers = ModifiersState::empty();
                    let overlay = self.app.overlay.as_mut().unwrap();
                    overlay.query = "body".into();
                    overlay.replacement = "changed".into();
                    overlay.secondary = true;
                    overlay.rows = vec![Row {
                        label: String::new(),
                        hint: String::new(),
                        action: Action::Match(workspace::Match {
                            path: "first.md".into(),
                            start: 1000,
                            end: 1004,
                            line: 0,
                            preview: String::new(),
                        }),
                    }];
                    self.app.overlay_key(&Key::Named(NamedKey::Enter), None);
                    assert_eq!(self.app.tabs[&self.first].document.text, before);
                    self.phase = 2;
                }
                2 if self
                    .app
                    .overlay
                    .as_ref()
                    .is_some_and(|o| !o.pending && !o.rows.is_empty()) =>
                {
                    self.app.overlay_key(&Key::Named(NamedKey::Enter), None);
                    assert!(
                        self.app.tabs[&self.first]
                            .document
                            .text
                            .to_string()
                            .contains("changed")
                    );
                    self.app.overlay = None;
                    self.phase = 3;
                }
                3 if !self.app.tabs[&self.first].document.dirty() && self.app.watcher.is_some() => {
                    let saved = self.app.storage.as_ref().unwrap()
                        .read_complete(Path::new("first.md"))
                        .unwrap();
                    assert_eq!(saved, self.app.tabs[&self.first].document.text);
                    self.app
                        .storage
                        .as_ref()
                        .unwrap()
                        .write(
                            Path::new("first.md"),
                            &Rope::from_str("# Disk\r\nclean reload\r\n"),
                        )
                        .unwrap();
                    self.phase = 4;
                }
                4 if self.app.tabs[&self.first]
                    .document
                    .text
                    .to_string()
                    .contains("clean reload") =>
                {
                    self.app
                        .tabs
                        .get_mut(&self.first)
                        .unwrap()
                        .document
                        .select(0, false);
                    self.app
                        .tabs
                        .get_mut(&self.first)
                        .unwrap()
                        .document
                        .insert("mine ");
                    self.app.edited(self.first);
                    self.app
                        .storage
                        .as_ref()
                        .unwrap()
                        .write(
                            Path::new("first.md"),
                            &Rope::from_str("the external version"),
                        )
                        .unwrap();
                    self.phase = 5;
                }
                5 if self.app.tabs[&self.first].external.is_some() => {
                    assert!(
                        self.app.tabs[&self.first]
                            .document
                            .text
                            .to_string()
                            .starts_with("mine ")
                    );
                    assert!(self.app.tabs[&self.first].edited.is_none());
                    self.app.save(self.first, false);
                    self.phase = 6;
                }
                6 if !self.app.tabs[&self.first].document.dirty()
                    && !self.app.tabs[&self.first].saving =>
                {
                    assert!(self.app.tabs[&self.first].external.is_none());
                    let destination =
                        platform::save_destination(&self.outside.path().join("first.md")).unwrap();
                    self.app.user_event(
                        event_loop,
                        UserEvent::Chosen(Some(destination), Choose::Save(self.first)),
                    );
                    self.phase = 10;
                }
                10 if !self.app.tabs[&self.first].saving
                    && self.app.tabs[&self.first].watcher.is_some() =>
                {
                    self.app.tabs[&self.first]
                        .storage
                        .as_ref()
                        .unwrap()
                        .write(
                            Path::new("first.md"),
                            &Rope::from_str("mine outside document\r\n"),
                        )
                        .unwrap();
                    self.phase = 11;
                }
                11 if self.app.tabs[&self.first]
                    .document
                    .text
                    .to_string()
                    .contains("outside document") =>
                {
                    self.app
                        .operation(FileOp::Rename("first.md".into(), "renamed.md".into()));
                    self.phase = 12;
                }
                12 if self.app.files.iter().any(|p| p == Path::new("renamed.md")) => {
                    assert_eq!(
                        self.app.tabs[&self.first].path.as_deref(),
                        Some(Path::new("first.md"))
                    );
                    // Go to line clamps, word count reports, export writes next to the file.
                    self.app.goto_line("2");
                    let doc = &self.app.tabs[&self.first].document;
                    assert_eq!(doc.cursor, doc.text.line_to_char(1));
                    self.app.goto_line("99999");
                    let doc = &self.app.tabs[&self.first].document;
                    assert_eq!(doc.cursor, doc.text.line_to_char(doc.text.len_lines() - 1));
                    self.app.goto_line("abc");
                    self.app.command(Command::WordCount);
                    assert!(self.app.status.starts_with("3 words"), "{}", self.app.status);
                    self.app.command(Command::ExportHtml);
                    self.phase = 13;
                }
                13 if self.app.status.starts_with("Exported") => {
                    let html =
                        std::fs::read_to_string(self.outside.path().join("first.html")).unwrap();
                    assert!(html.contains("<p>mine outside document</p>"), "{html}");
                    // The title renames a workspace file. While a save runs, the rename
                    // waits for it.
                    let second = self.second;
                    self.app.activate_tab(second);
                    let tab = self.app.tabs.get_mut(&second).unwrap();
                    tab.document.select(0, false);
                    tab.document.insert("x");
                    self.app.edited(second);
                    self.app.save(second, false);
                    assert!(self.app.tabs[&second].saving);
                    self.app.frame(event_loop);
                    assert!(self.app.hits.iter().any(|(_, hit)| matches!(hit, Hit::Title(id, ..) if *id == second)));
                    self.app.tabs.get_mut(&second).unwrap().document.select(3, false);
                    self.app.begin_title(second);
                    assert_eq!(self.app.title_edit.as_ref().unwrap().input.text, "second");
                    self.app.command(Command::SelectAll);
                    self.app.key(Key::Character("T".into()), "t".into(), Some("Titled: note"));
                    assert_eq!(self.app.status, workspace::REFUSED_CHARACTERS);
                    assert_eq!(self.app.shown_name(&self.app.tabs[&second]), "Titled note.md");
                    self.app.key(Key::Named(NamedKey::Enter), "enter".into(), None);
                    assert!(self.app.title_edit.is_none());
                    assert!(self.app.pending_renames.contains_key(&second));
                    assert_eq!(self.app.tabs[&second].document.cursor, 0);
                    // The old name typed back drops the waiting rename; then ask again.
                    self.app.begin_title(second);
                    assert_eq!(self.app.title_edit.as_ref().unwrap().input.text, "Titled note");
                    self.app.command(Command::SelectAll);
                    self.app.title_type("second");
                    self.app.commit_title(false);
                    assert!(!self.app.pending_renames.contains_key(&second));
                    assert_eq!(self.app.shown_title(second), "second");
                    self.app.begin_title(second);
                    self.app.command(Command::SelectAll);
                    self.app.title_type("Titled note");
                    self.app.key(Key::Named(NamedKey::Enter), "enter".into(), None);
                    assert!(self.app.tabs[&second].saving);
                    assert!(self.app.pending_renames.contains_key(&second));
                    self.phase = 14;
                }
                14 if self.app.tabs[&self.second].path.as_deref() == Some(Path::new("Titled note.md"))
                    && !self.app.tabs[&self.second].saving
                    && !self.app.tabs[&self.second].document.dirty() =>
                {
                    let second = self.second;
                    let disk = std::fs::read_to_string(self.folder.path().join("Titled note.md")).unwrap();
                    assert!(disk.starts_with("x# Second"), "{disk}");
                    assert!(!self.folder.path().join("second.md").exists());
                    // Edits made while the rename runs are saved to the new path.
                    self.app.tabs.get_mut(&second).unwrap().document.insert("y");
                    self.app.edited(second);
                    self.app.begin_title(second);
                    self.app.command(Command::SelectAll);
                    self.app.key(Key::Character("F".into()), "f".into(), Some("Final"));
                    self.app.key(Key::Named(NamedKey::ArrowDown), "arrowdown".into(), None);
                    assert!(self.app.in_operation(second));
                    self.app.save(second, false);
                    assert!(self.app.waiting_saves.contains(&second));
                    // While the rename runs, the title refuses every name, also the old one.
                    self.app.begin_title(second);
                    assert_eq!(self.app.title_edit.as_ref().unwrap().input.text, "Final");
                    self.app.command(Command::SelectAll);
                    self.app.title_type("Titled note");
                    self.app.commit_title(false);
                    assert!(self.app.status.starts_with("Not renamed: a rename"), "{}", self.app.status);
                    // Export waits for the rename, so that the HTML file is not put beside
                    // the old name.
                    self.app.command(Command::ExportHtml);
                    assert!(self.app.status.starts_with("Wait until the file operation"), "{}", self.app.status);
                    self.phase = 15;
                }
                15 if self.app.tabs[&self.second].path.as_deref() == Some(Path::new("Final.md"))
                    && !self.app.tabs[&self.second].saving
                    && !self.app.tabs[&self.second].document.dirty() =>
                {
                    let disk = std::fs::read_to_string(self.folder.path().join("Final.md")).unwrap();
                    assert!(disk.starts_with("yx# Second"), "{disk}");
                    // Title renames keep the tree selection of the Rename dialog in phase 11.
                    assert_eq!(self.app.tree_selected.as_deref(), Some(Path::new("renamed.md")));
                    assert!(!self.folder.path().join("Titled note.md").exists());
                    // The title of an untitled tab makes its file in the workspace, and the
                    // tab gets the file. A save asked for meanwhile waits for the create.
                    self.app.tree_selected = None;
                    let fresh = self.app.new_tab(self.app.active_pane);
                    assert!(self.app.title_editable(fresh));
                    self.app.tabs.get_mut(&fresh).unwrap().document.insert("fresh text");
                    self.app.edited(fresh);
                    self.app.begin_title(fresh);
                    assert_eq!(self.app.title_edit.as_ref().unwrap().input.text, "");
                    self.app.key(Key::Character("F".into()), "f".into(), Some("Fresh note"));
                    assert_eq!(self.app.shown_name(&self.app.tabs[&fresh]), "Fresh note.md");
                    self.app.key(Key::Named(NamedKey::Enter), "enter".into(), None);
                    assert!(self.app.title_edit.is_none());
                    assert!(self.app.in_operation(fresh));
                    assert_eq!(self.app.shown_title(fresh), "Fresh note");
                    self.app.save(fresh, false);
                    assert!(self.app.waiting_saves.contains(&fresh));
                    // While the file is created, an empty title does not take the name away,
                    // so the tab cannot be used for another file.
                    self.app.begin_title(fresh);
                    self.app.command(Command::SelectAll);
                    self.app.key(Key::Named(NamedKey::Backspace), "backspace".into(), None);
                    self.app.key(Key::Named(NamedKey::Enter), "enter".into(), None);
                    assert!(self.app.status.starts_with("Not named: the file of this note"), "{}", self.app.status);
                    assert_eq!(self.app.tabs[&fresh].suggested_name.as_deref(), Some("Fresh note.md"));
                    self.fresh = fresh;
                    self.phase = 16;
                }
                16 if self.app.tabs[&self.fresh].path.as_deref() == Some(Path::new("Fresh note.md"))
                    && !self.app.tabs[&self.fresh].saving
                    && !self.app.tabs[&self.fresh].document.dirty() =>
                {
                    let disk = std::fs::read_to_string(self.folder.path().join("Fresh note.md")).unwrap();
                    assert_eq!(disk, "fresh text");
                    assert_eq!(self.app.tabs[&self.fresh].root, self.app.root);
                    // Scrolling the title out of view ends the edit.
                    let fresh = self.fresh;
                    self.app.begin_title(fresh);
                    self.app.tabs.get_mut(&fresh).unwrap().view.top = 1;
                    self.app.title_follow_focus();
                    assert!(self.app.title_edit.is_none());
                    self.app.tabs.get_mut(&fresh).unwrap().view.top = 0;
                    // Esc goes to the title, not to the find bar without focus.
                    self.app.show(Kind::Find);
                    self.app.overlay.as_mut().unwrap().focused = false;
                    self.app.begin_title(fresh);
                    self.app.title_type("Other");
                    self.app.key(Key::Named(NamedKey::Escape), "escape".into(), None);
                    assert!(self.app.title_edit.is_none());
                    assert!(self.app.overlay.is_some());
                    assert_eq!(self.app.shown_title(fresh), "Fresh note");
                    self.app.overlay = None;
                    // A second untitled tab with the same name does not replace the file. A
                    // focus loss also creates the file.
                    let twin = self.app.new_tab(self.app.active_pane);
                    self.app.begin_title(twin);
                    self.app.title_type("Fresh note");
                    self.app.commit_title(false);
                    self.twin = twin;
                    self.phase = 17;
                }
                17 if !self.app.in_operation(self.twin) && self.app.status.starts_with("Cannot create Fresh note.md") => {
                    let (fresh, twin, first) = (self.fresh, self.twin, self.first);
                    assert_eq!(self.app.tabs[&twin].path, None);
                    assert_eq!(self.app.shown_title(twin), "Fresh note");
                    let disk = std::fs::read_to_string(self.folder.path().join("Fresh note.md")).unwrap();
                    assert_eq!(disk, "fresh text");
                    self.app.close_tab(twin, true);
                    self.app.close_tab(fresh, true);
                    // The title renames a file outside the workspace in its own folder. It
                    // does not hold workspace tabs or move the tree selection.
                    self.app.activate_tab(first);
                    let tab = self.app.tabs.get_mut(&first).unwrap();
                    tab.document.select(0, false);
                    tab.view.top = 0;
                    self.app.tree_selected = Some("renamed.md".into());
                    assert!(self.app.title_editable(first));
                    self.app.begin_title(first);
                    self.app.command(Command::SelectAll);
                    self.app.title_type("Outside title");
                    self.app.key(Key::Named(NamedKey::Enter), "enter".into(), None);
                    assert!(self.app.in_operation(first));
                    assert!(!self.app.in_operation(self.second));
                    // A tab closed while its rename runs reopens with the new name.
                    self.app.close_tab(first, true);
                    self.phase = 18;
                }
                18 if self.app.closed.last().is_some_and(|c| c.path == Path::new("Outside title.md")) => {
                    assert!(self.outside.path().join("Outside title.md").exists());
                    assert!(!self.outside.path().join("first.md").exists());
                    assert_eq!(self.app.tree_selected.as_deref(), Some(Path::new("renamed.md")));
                    self.app.command(Command::Reopen);
                    let reopened = self.app.active_id().unwrap();
                    assert_eq!(self.app.tabs[&reopened].path.as_deref(), Some(Path::new("Outside title.md")));
                    self.first = reopened;
                    self.phase = 19;
                }
                19 if !self.app.tabs[&self.first].loading => {
                    // Rename it back, so that the session phases find first.md.
                    let first = self.first;
                    let tab = self.app.tabs.get_mut(&first).unwrap();
                    tab.document.select(0, false);
                    tab.view.top = 0;
                    self.app.begin_title(first);
                    assert_eq!(self.app.title_edit.as_ref().unwrap().input.text, "Outside title");
                    self.app.command(Command::SelectAll);
                    self.app.title_type("first");
                    self.app.key(Key::Named(NamedKey::Enter), "enter".into(), None);
                    self.phase = 20;
                }
                20 if self.app.tabs[&self.first].path.as_deref() == Some(Path::new("first.md"))
                    && !self.app.in_operation(self.first) =>
                {
                    assert!(self.outside.path().join("first.md").exists());
                    // Later phases expect the cursor where the earlier phases left it.
                    self.app.tabs.get_mut(&self.first).unwrap().document.select(5, false);
                    self.app.persist_session(false);
                    // Writes finish in order, so the save above is the last one to report.
                    self.wait_for_sessions = self.app.config_writer.as_ref().unwrap().sessions_sent;
                    self.phase = 7;
                }
                7 if self.sessions_saved >= self.wait_for_sessions => {
                    let text = self.app.config_storage.read_complete(Path::new("session.toml"))
                        .unwrap();
                    let session: Session = toml::from_str(&text.to_string()).unwrap();
                    self.app.clear_tabs();
                    let split = session.split.unwrap();
                    self.app.split = self.app.restore_split(split);
                    self.app.active_pane = self.app.split.first_pane();
                    // While the tabs load, a session save keeps the restored cursor.
                    let SessionSplit::Pane { tabs, .. } = self.app.session_split(&self.app.split)
                    else {
                        panic!("the restored session has one pane");
                    };
                    let first = tabs.iter().find(|t| t.path == Path::new("first.md")).unwrap();
                    assert_eq!(first.cursor, 5);
                    self.phase = 8;
                }
                8 if self
                    .app
                    .tabs
                    .values()
                    .filter(|t| t.path.is_some())
                    .all(|t| !t.loading) =>
                {
                    let restored = self
                        .app
                        .tabs
                        .values()
                        .find(|t| t.path.as_deref() == Some(Path::new("first.md")))
                        .unwrap();
                    assert_eq!(restored.document.cursor, 5);
                    assert!(restored.document.text.to_string().starts_with("mine "));
                    assert!(
                        restored
                            .document
                            .text
                            .to_string()
                            .contains("outside document")
                    );
                    assert_eq!(
                        restored.root,
                        Some(self.outside.path().canonicalize().unwrap())
                    );
                    assert_eq!(
                        self.app
                            .split
                            .pane(self.app.active_pane)
                            .unwrap()
                            .tabs
                            .len(),
                        2
                    );
                    event_loop.exit();
                    self.phase = 9;
                }
                _ => {}
            }
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(10),
            ));
        }
    }
    #[test]
    fn native_window_edit_save_conflict_tabs_and_session() {
        let folder = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let store = LocalStorage::new(folder.path().to_path_buf());
        store
            .write(
                Path::new("first.md"),
                &Rope::from_str("# First\r\nbody\r\n"),
            )
            .unwrap();
        store
            .write(Path::new("second.md"), &Rope::from_str("# Second\n"))
            .unwrap();
        let event_loop = platform::test_event_loop();
        let mut app = App::new(event_loop.create_proxy(), Instant::now());
        app.config_storage = Arc::new(LocalStorage::new(config.path().to_path_buf()));
        let mut smoke = Smoke {
            app,
            folder,
            outside: tempfile::tempdir().unwrap(),
            phase: 0,
            first: 0,
            second: 0,
            fresh: 0,
            twin: 0,
            sessions_saved: 0,
            wait_for_sessions: 0,
            started: Instant::now(),
        };
        event_loop.run_app(&mut smoke).unwrap();
        assert_eq!(smoke.phase, 9);
    }
}
