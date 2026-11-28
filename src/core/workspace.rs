use std::{
    collections::BTreeSet,
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub fn valid_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|p| matches!(p, Component::Normal(_) | Component::CurDir))
}

/// Why a name with a character that `title_char_allowed` refuses cannot be used.
pub const REFUSED_CHARACTERS: &str = r#"Names cannot contain < > : " / \ | ? * or control characters."#;

/// False for the characters that Windows does not allow in a file name: `< > : " / \ | ? *`
/// and control characters.
pub fn title_char_allowed(c: char) -> bool {
    !c.is_control() && !r#"<>:"/\|?*"#.contains(c)
}

/// The file name for a note title: the title without spaces at the ends and without dots or
/// spaces at the end, with the Markdown extension of `old_name` (`.md` when there is none).
/// Returns why the name cannot be used, for example a reserved name such as `con`.
pub fn title_file_name(title: &str, old_name: Option<&str>) -> Result<String, &'static str> {
    let stem = title.trim().trim_end_matches(['.', ' ']);
    if stem.is_empty() {
        return Err("Enter a name.");
    }
    if !stem.chars().all(title_char_allowed) {
        return Err(REFUSED_CHARACTERS);
    }
    let extension = old_name
        .map(Path::new)
        .filter(|old| markdown_file(old))
        .and_then(Path::extension)
        .map_or_else(|| "md".into(), |e| e.to_string_lossy());
    let name = format!("{stem}.{extension}");
    if let Some(problem) = name_problem(Path::new(&name)) {
        return Err(problem);
    }
    // Windows allows 255 UTF-16 units in one name.
    if name.encode_utf16().count() > 255 {
        return Err("The name is too long.");
    }
    Ok(name)
}

/// The title of a note file: its name without the Markdown extension.
pub fn title_of(name: &str) -> &str {
    let path = Path::new(name);
    if markdown_file(path) {
        path.file_stem().and_then(OsStr::to_str).unwrap_or(name)
    } else {
        name
    }
}

/// Returns why Windows cannot use `path` as a new file or folder name, or `None` if it can.
/// Workspace paths are verbatim (`\\?\`), so Windows does not reject these names itself:
/// a `:` makes an alternate data stream, and `con` or `name.` make files that Explorer cannot open.
pub fn name_problem(path: &Path) -> Option<&'static str> {
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let name = name.to_string_lossy();
        if !name.chars().all(title_char_allowed) {
            return Some(REFUSED_CHARACTERS);
        }
        if name.ends_with('.') || name.ends_with(' ') {
            return Some("Names cannot end with a dot or a space.");
        }
        // Windows reserves device names, also with an extension, such as "con.md".
        let stem = name.split('.').next().unwrap_or_default().trim_end();
        let numbered = stem.len() == 4
            && ["COM", "LPT"].iter().any(|d| stem.get(..3).is_some_and(|s| s.eq_ignore_ascii_case(d)))
            && matches!(stem.as_bytes()[3], b'1'..=b'9');
        if numbered || ["CON", "PRN", "AUX", "NUL"].iter().any(|d| stem.eq_ignore_ascii_case(d)) {
            return Some("That name is reserved by Windows.");
        }
    }
    None
}

pub fn markdown_file(path: &Path) -> bool {
    path.extension().is_some_and(|e| {
        ["md", "markdown", "mdown", "mkd"]
            .iter()
            .any(|extension| e.eq_ignore_ascii_case(extension))
    })
}
pub fn fuzzy(query: &str, candidate: &str) -> Option<i32> {
    let query = query.to_lowercase();
    let candidate = candidate.to_lowercase();
    let mut score = 0;
    let mut offset = 0;
    for character in query.chars() {
        let position = candidate[offset..].find(character)?;
        score += if position == 0 { 12 } else { 1 };
        score -= position.min(64) as i32;
        offset += position + character.len_utf8();
    }
    Some(score - candidate.len().min(100) as i32 / 8)
}
/// Folders that `index` does not enter: hidden folders such as `.git`, build output, and
/// Windows system folders that exist when a drive root or a user folder is the workspace.
fn skipped_folder(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with(['.', '$'])
        || ["node_modules", "target", "AppData", "System Volume Information"].contains(&name.as_ref())
}
/// Whether a change at `path` can add or remove files in the result of `index`.
/// Changes inside skipped folders, such as `.git`, cannot.
pub fn may_change_index(path: &Path) -> bool {
    let mut names: Vec<&OsStr> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    let Some(last) = names.pop() else {
        return true;
    };
    if names.into_iter().any(skipped_folder) {
        return false;
    }
    // The last name can be a file or a folder. With a skipped name, only a Markdown file is indexed.
    !skipped_folder(last) || markdown_file(path)
}
/// Whether the folder tree lists `entry`: folders and Markdown files, but not dot-names and
/// not folders with the Windows hidden or system attribute, which `index` does not enter either.
pub fn shown_in_tree(entry: &super::storage::Entry) -> bool {
    let dot = entry.path.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
    if entry.directory {
        !dot && !entry.hidden
    } else {
        !dot && markdown_file(&entry.path)
    }
}
/// The folders to watch, without the root, when the index is partial and a recursive watch
/// of the whole tree would be too large: the folders that the tree lists or shows, and the
/// folders of open files. `files` are workspace-relative file paths.
pub fn partial_watch<'a>(
    folders: impl IntoIterator<Item = &'a Path>,
    files: impl IntoIterator<Item = &'a Path>,
) -> BTreeSet<PathBuf> {
    let parents = files.into_iter().filter_map(Path::parent);
    folders
        .into_iter()
        .chain(parents)
        .map(|folder| folder.components().filter(|c| matches!(c, Component::Normal(_))).collect::<PathBuf>())
        .filter(|folder| !folder.as_os_str().is_empty())
        .collect()
}
/// A file name for the Save as dialog of an untitled note, made from its first line:
/// "# Shopping list" gives "Shopping list.md". Characters that Windows refuses are removed.
/// None when the line gives no name that Windows accepts.
pub fn suggested_name(first_line: &str) -> Option<String> {
    let text = first_line.trim().trim_start_matches(['#', '>', '-', '*', '+', ' ', '\t']);
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { ' ' } else { c })
        .collect();
    let words: Vec<&str> = cleaned.split_whitespace().collect();
    let mut name = String::new();
    for word in words {
        // Long first lines give long names; keep about 60 characters of whole words.
        if !name.is_empty() && name.chars().count() + 1 + word.chars().count() > 60 {
            break;
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(word);
    }
    let name: String = name.chars().take(60).collect();
    let name = name.trim_end_matches(['.', ' ']);
    if name.is_empty() {
        return None;
    }
    let file = format!("{name}.md");
    name_problem(Path::new(&file)).is_none().then_some(file)
}
/// Limits for `index`, so that a large folder (a drive root, a user folder or a network
/// share) cannot keep the index busy.
pub struct IndexLimits {
    /// Most Markdown files in the result.
    pub files: usize,
    /// Most folder entries (files and folders of any type) that are read.
    pub entries: usize,
    /// Longest time for one walk.
    pub time: Duration,
}
impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            files: 20_000,
            entries: 200_000,
            time: Duration::from_secs(10),
        }
    }
}
/// The Markdown files of a workspace, sorted.
pub struct Index {
    pub files: Vec<PathBuf>,
    /// False when a limit stopped the walk, so some files can be missing.
    pub complete: bool,
}
impl Index {
    /// A status bar note for an incomplete index, or None.
    pub fn note(&self) -> Option<String> {
        (!self.complete).then(|| {
            format!(
                "This folder is very large: only {} Markdown files are indexed for quick open and folder search.",
                self.files.len()
            )
        })
    }
}
/// The Markdown files of the workspace, within the default limits.
pub fn index(storage: &super::storage::LocalStorage) -> Vec<PathBuf> {
    index_within(storage, &IndexLimits::default()).files
}
/// Walks the workspace breadth-first, so that files near the root are kept when a limit stops
/// the walk. Skipped folders, hidden or system folders and folder links are not entered.
pub fn index_within(storage: &super::storage::LocalStorage, limits: &IndexLimits) -> Index {
    let started = Instant::now();
    let mut files = Vec::new();
    let mut read = 0;
    let mut complete = true;
    let mut pending = std::collections::VecDeque::from([PathBuf::from(".")]);
    'walk: while let Some(folder) = pending.pop_front() {
        if started.elapsed() > limits.time {
            complete = false;
            break;
        }
        let Ok(entries) = storage.list(&folder) else {
            continue;
        };
        for entry in entries {
            read += 1;
            let note = !entry.directory && markdown_file(&entry.path);
            if read > limits.entries || (note && files.len() >= limits.files) {
                complete = false;
                break 'walk;
            }
            if entry.directory {
                // Folder links can point back up the tree and loop forever.
                let skipped = entry.link
                    || entry.hidden
                    || skipped_folder(entry.path.file_name().unwrap_or_default());
                if !skipped {
                    pending.push_back(entry.path);
                }
            } else if note {
                files.push(entry.path);
            }
        }
    }
    files.sort();
    Index { files, complete }
}
/// Watcher events collected so that a burst of changes causes one refresh.
pub struct ChangeBatch {
    /// The workspace generation that the paths belong to.
    pub generation: u64,
    /// Changed workspace-relative paths. An empty path asks for a full rescan.
    pub paths: BTreeSet<PathBuf>,
    first: Instant,
    last: Instant,
}
impl ChangeBatch {
    /// Time without events before the batch is refreshed.
    const QUIET: Duration = Duration::from_millis(250);
    /// Longest wait while events keep arriving.
    const MAX_WAIT: Duration = Duration::from_secs(2);
    pub fn new(generation: u64, now: Instant) -> Self {
        Self {
            generation,
            paths: BTreeSet::new(),
            first: now,
            last: now,
        }
    }
    pub fn add(&mut self, path: PathBuf, now: Instant) {
        self.paths.insert(path);
        self.last = now;
    }
    pub fn due(&self) -> Instant {
        (self.last + Self::QUIET).min(self.first + Self::MAX_WAIT)
    }
    pub fn rescan(&self) -> bool {
        self.paths.contains(Path::new(""))
    }
}
#[derive(Clone)]
pub struct Match {
    pub path: std::path::PathBuf,
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub preview: String,
}
/// ASCII lowercasing keeps byte offsets identical, so match positions stay valid in the original text.
fn fold(text: &str, case: bool) -> std::borrow::Cow<'_, str> {
    if case {
        text.into()
    } else {
        text.to_ascii_lowercase().into()
    }
}
/// The part of a text that Replace All changes.
pub struct Replacement {
    /// Chars of the old text, from the start of the first match to the end of the last match.
    pub range: std::ops::Range<usize>,
    /// The new text for `range`.
    pub text: ropey::Rope,
    /// Number of replaced matches.
    pub count: usize,
    /// The caret positions given to `replace_all`, moved to the same places in the new text.
    pub carets: [usize; 2],
}
/// Replaces every match of `query` with `with`. Only the changed part is returned, so the
/// rest of the document and its undo history stay small. `None` when nothing matches.
/// `carets` are char positions; a caret inside a match goes to the end of its replacement.
pub fn replace_all(
    text: &str,
    query: &str,
    with: &str,
    case: bool,
    carets: [usize; 2],
) -> Option<Replacement> {
    if query.is_empty() {
        return None;
    }
    let (haystack, needle) = (fold(text, case), fold(query, case));
    let (query_chars, with_chars) = (query.chars().count(), with.chars().count());
    let mut out = String::new();
    let mut moved: [Option<usize>; 2] = [None; 2];
    let mut first = 0;
    let mut count = 0;
    // `last` is the byte after the previous match. `old` and `new` are the char positions
    // of that byte in the old text and in the new text.
    let (mut last, mut old, mut new) = (0, 0, 0);
    for (start, _) in haystack.match_indices(needle.as_ref()) {
        let gap = &text[last..start];
        let gap_chars = gap.chars().count();
        let start_char = old + gap_chars;
        if count == 0 {
            first = start_char;
        } else {
            out.push_str(gap);
        }
        for (caret, moved) in carets.iter().zip(&mut moved) {
            if moved.is_none() && *caret < start_char + query_chars {
                *moved = Some(if *caret <= start_char {
                    new + (caret - old)
                } else {
                    new + gap_chars + with_chars
                });
            }
        }
        out.push_str(with);
        last = start + needle.len();
        old = start_char + query_chars;
        new += gap_chars + with_chars;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    let carets = [0, 1].map(|i| moved[i].unwrap_or_else(|| new + (carets[i] - old)));
    Some(Replacement {
        range: first..old,
        text: ropey::Rope::from_str(&out),
        count,
        carets,
    })
}
/// Most matches the find bar lists and highlights in one file.
pub const FIND_LIMIT: usize = 100_000;
pub fn find(
    text: &ropey::Rope,
    query: &str,
    case: bool,
    limit: usize,
) -> Vec<(usize, usize, usize, String)> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle = fold(query, case).into_owned();
    // Keep a small overlap so matches can cross rope chunk boundaries.
    let mut matches = Vec::new();
    let mut carry = String::new();
    let mut offset = 0;
    // Bytes at the start of `carry` that belong to a match already reported.
    // Searching after them keeps the matches non-overlapping, as in `replace_all`.
    let mut reported = 0;
    for chunk in text.chunks() {
        carry.push_str(chunk);
        let safe = carry.len().saturating_sub(query.len());
        let mut until = safe;
        while !carry.is_char_boundary(until) {
            until = until.saturating_sub(1);
        }
        let haystack = fold(&carry, case).into_owned();
        let from = reported;
        for (relative, _) in haystack[from..].match_indices(needle.as_str()) {
            let byte = from + relative;
            if byte >= until && offset + carry.chars().count() < text.len_chars() {
                break;
            }
            reported = byte + needle.len();
            let start = offset + carry[..byte].chars().count();
            let end = start + query.chars().count();
            let line = text.char_to_line(start);
            let preview: String = text
                .slice(start.saturating_sub(24)..(end + 64).min(text.len_chars()))
                .chars()
                .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c })
                .collect();
            matches.push((start, end, line, preview));
            if matches.len() >= limit {
                return matches;
            }
        }
        let consumed = carry[..until].chars().count();
        carry.drain(..until);
        offset += consumed;
        reported = reported.saturating_sub(until);
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_matches_cross_rope_chunks_and_map_to_character_offsets() {
        let text =
            ropey::Rope::from_str(&("é".repeat(1023) + "日本語\n" + &"é".repeat(1300) + "日本語"));
        let matches = find(&text, "日本語", true, 100);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].0, 1023);
        for (start, end, _, _) in matches {
            assert_eq!(text.slice(start..end).to_string(), "日本語");
        }
        assert!(fuzzy("jme", "Just a markdown editor").is_some());
        assert!(fuzzy("zzz", "Just a markdown editor").is_none());
    }
    #[test]
    fn case_insensitive_find_and_replace_keep_offsets() {
        let text = ropey::Rope::from_str("Hello é hello HELLO");
        assert_eq!(find(&text, "hello", false, 10).len(), 3);
        assert_eq!(find(&text, "hello", true, 10).len(), 1);
        let all = replace_all("Hello é hello", "hello", "x", false, [0, 0]).unwrap();
        assert_eq!((all.range, all.text.to_string(), all.count), (0..13, "x é x".into(), 2));
        let one = replace_all("Hello é hello", "hello", "x", true, [0, 0]).unwrap();
        assert_eq!((one.range, one.text.to_string(), one.count), (8..13, "x".into(), 1));
    }
    #[test]
    fn replace_all_changes_only_the_matched_part_and_keeps_carets() {
        assert!(replace_all("nothing here", "foo", "bar", false, [3, 3]).is_none());
        assert!(replace_all("text", "", "bar", false, [0, 0]).is_none());
        // Before, inside, after a match, and at the end of the text.
        let text = "é foo é foo é";
        let r = replace_all(text, "foo", "barbaz", true, [1, 3]).unwrap();
        assert_eq!((r.range.clone(), r.text.to_string(), r.count), (2..11, "barbaz é barbaz".into(), 2));
        assert_eq!(r.carets, [1, 8]);
        let r = replace_all(text, "foo", "barbaz", true, [6, 13]).unwrap();
        assert_eq!(r.carets, [9, 19]);
        let mut rebuilt = ropey::Rope::from_str(text);
        rebuilt.remove(r.range.clone());
        rebuilt.insert(r.range.start, &r.text.to_string());
        assert_eq!(rebuilt.to_string(), "é barbaz é barbaz é");
        // A shorter replacement moves later carets back.
        let r = replace_all("aaXXbbXXcc", "xx", "", false, [5, 10]).unwrap();
        assert_eq!((r.range, r.text.to_string(), r.carets), (2..8, "bb".into(), [3, 6]));
    }
    #[test]
    fn find_does_not_report_overlapping_matches_at_chunk_edges() {
        for (unit, query) in [("a", "aa"), ("a", "aaa"), ("ab", "aba"), ("é", "éé")] {
            let source = unit.repeat(5000);
            let text = ropey::Rope::from_str(&source);
            assert!(text.chunks().count() > 1);
            let matches = find(&text, query, true, usize::MAX);
            assert_eq!(matches.len(), source.matches(query).count(), "query {query}");
            for pair in matches.windows(2) {
                assert!(pair[0].1 <= pair[1].0, "query {query} overlaps");
            }
        }
    }
    #[test]
    fn windows_names_are_checked() {
        for bad in ["a:b.md", "x/con.md", "Nul", "com1.txt", "LPT9", "name.", "name ", "a*b", "a\u{1}b"] {
            assert!(name_problem(Path::new(bad)).is_some(), "{bad}");
        }
        for good in ["notes.md", "sub/notes.md", "console.md", "com10.md", "com.md", "a€.md", "aux-notes"] {
            assert!(name_problem(Path::new(good)).is_none(), "{good}");
        }
    }
    #[test]
    fn note_titles_become_file_names() {
        let name = |title: &str, old: Option<&str>| title_file_name(title, old);
        // Spaces at the ends and dots or spaces at the end are removed.
        assert_eq!(name("  Plan  ", Some("old.md")), Ok("Plan.md".into()));
        assert_eq!(name("a.", Some("old.md")), Ok("a.md".into()));
        assert_eq!(name("a. . ", None), Ok("a.md".into()));
        assert_eq!(name("v1.2 notes", None), Ok("v1.2 notes.md".into()));
        // The old Markdown extension stays, also its case; other names get .md.
        assert_eq!(name("Plan", Some("old.markdown")), Ok("Plan.markdown".into()));
        assert_eq!(name("Plan", Some("old.MD")), Ok("Plan.MD".into()));
        assert_eq!(name("Plan", Some("old.txt")), Ok("Plan.md".into()));
        // A case-only change is a new name.
        assert_eq!(name("Note", Some("note.md")), Ok("Note.md".into()));
        for bad in ["", "   ", "...", "x:y", "a/b", "a\\b", "what?", "con", "LPT1", "nul "] {
            assert!(name(bad, Some("old.md")).is_err(), "{bad:?}");
        }
        assert_eq!(name("x:y", None), Err(REFUSED_CHARACTERS));
        // At most 255 UTF-16 units with the extension.
        assert!(name(&"a".repeat(252), None).is_ok());
        assert!(name(&"a".repeat(253), None).is_err());
        assert!(name(&"😀".repeat(126), None).is_ok());
        assert!(name(&"😀".repeat(127), None).is_err());
    }
    #[test]
    fn refused_title_characters_match_the_name_rules() {
        for c in ['<', '>', ':', '"', '/', '\\', '|', '?', '*', '\n', '\t', '\u{7f}'] {
            assert!(!title_char_allowed(c), "{c:?}");
        }
        for c in ['a', ' ', '.', '-', 'é', '日', '😀'] {
            assert!(title_char_allowed(c), "{c:?}");
        }
        assert_eq!(title_of("Plan.md"), "Plan");
        assert_eq!(title_of("a.b.markdown"), "a.b");
        assert_eq!(title_of("notes.txt"), "notes.txt");
    }
    #[test]
    fn changes_in_skipped_folders_do_not_change_the_index() {
        assert!(!may_change_index(Path::new(".git/index")));
        assert!(!may_change_index(Path::new(".git")));
        assert!(!may_change_index(Path::new("a/node_modules/x.md")));
        assert!(may_change_index(Path::new(".hidden.md")));
        assert!(may_change_index(Path::new("notes")));
        assert!(may_change_index(Path::new("notes/a.md")));
        assert!(may_change_index(Path::new("")));
    }
    #[test]
    fn change_batch_waits_for_quiet_but_not_forever() {
        let start = Instant::now();
        let mut batch = ChangeBatch::new(1, start);
        batch.add("a.md".into(), start);
        assert_eq!(batch.due(), start + ChangeBatch::QUIET);
        let later = start + Duration::from_millis(1900);
        batch.add("b.md".into(), later);
        assert_eq!(batch.due(), start + ChangeBatch::MAX_WAIT);
        assert!(!batch.rescan());
        batch.add(PathBuf::new(), later);
        assert!(batch.rescan());
        assert_eq!(batch.paths.len(), 3);
    }
    #[test]
    fn index_stops_at_its_limits_and_keeps_files_near_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("deep").join("deeper")).unwrap();
        for name in ["a.md", "b.md", "deep/c.md", "deep/deeper/d.md"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        for skipped in [".git", "$Recycle.Bin", "AppData", "node_modules"] {
            std::fs::create_dir(root.join(skipped)).unwrap();
            std::fs::write(root.join(skipped).join("hidden.md"), "x").unwrap();
        }
        let storage = super::super::storage::LocalStorage::new(root.to_path_buf());
        let all = index_within(&storage, &IndexLimits::default());
        assert!(all.complete && all.note().is_none());
        assert_eq!(all.files.len(), 4);
        let limits = IndexLimits { files: 2, ..IndexLimits::default() };
        let some = index_within(&storage, &limits);
        assert!(!some.complete);
        assert_eq!(some.files, vec![PathBuf::from("a.md"), PathBuf::from("b.md")]);
        assert!(some.note().unwrap().contains("only 2 Markdown files"));
        // Exactly at the file limit is still complete.
        let exact = index_within(&storage, &IndexLimits { files: 4, ..IndexLimits::default() });
        assert!(exact.complete);
        let few = index_within(&storage, &IndexLimits { entries: 3, ..IndexLimits::default() });
        assert!(!few.complete);
        // With no time, the walk stops before the first folder (unless the clock did not move).
        let none = index_within(&storage, &IndexLimits { time: Duration::ZERO, ..IndexLimits::default() });
        assert!(none.files.is_empty() || none.complete);
        assert!(!may_change_index(Path::new("$Recycle.Bin/x.md")));
        assert!(!may_change_index(Path::new("AppData/Local/cache.dat")));
    }
    #[test]
    fn the_tree_hides_dot_names_hidden_folders_and_other_files() {
        let entry = |path: &str, directory: bool, hidden: bool| super::super::storage::Entry {
            path: PathBuf::from(path),
            directory,
            link: false,
            hidden,
        };
        assert!(shown_in_tree(&entry("notes", true, false)));
        assert!(shown_in_tree(&entry("a/b.md", false, false)));
        // A hidden file is indexed, so the tree shows it too.
        assert!(shown_in_tree(&entry("b.md", false, true)));
        assert!(!shown_in_tree(&entry("AppData", true, true)));
        assert!(!shown_in_tree(&entry(".git", true, false)));
        assert!(!shown_in_tree(&entry(".a.md", false, false)));
        assert!(!shown_in_tree(&entry("image.png", false, false)));
    }
    #[test]
    fn a_partial_watch_covers_listed_folders_and_folders_of_open_files() {
        let folders = [Path::new("."), Path::new("docs"), Path::new("./docs/sub")];
        let files = [Path::new("top.md"), Path::new("docs/a.md"), Path::new("other/deep/b.md")];
        let watched = partial_watch(folders, files);
        let expected: BTreeSet<PathBuf> = ["docs", "docs/sub", "other/deep"].into_iter().map(PathBuf::from).collect();
        assert_eq!(watched, expected);
        assert!(partial_watch([Path::new(".")], [Path::new("a.md")]).is_empty());
    }
    #[test]
    fn untitled_notes_get_a_name_from_their_first_line() {
        assert_eq!(suggested_name("# Shopping list").as_deref(), Some("Shopping list.md"));
        assert_eq!(suggested_name("  - [x] a/b: c?  ").as_deref(), Some("[x] a b c.md"));
        assert_eq!(suggested_name("End with dots...").as_deref(), Some("End with dots.md"));
        assert_eq!(suggested_name("Café 日本語").as_deref(), Some("Café 日本語.md"));
        assert_eq!(suggested_name("con"), None);
        assert_eq!(suggested_name("###"), None);
        assert_eq!(suggested_name(""), None);
        let long = suggested_name(&"word ".repeat(40)).unwrap();
        assert!(long.chars().count() <= 63 && long.ends_with("word.md"), "{long}");
        let one = suggested_name(&"x".repeat(100)).unwrap();
        assert_eq!(one.chars().count(), 63);
    }
    #[test]
    fn index_skips_folder_links() {
        let dir = tempfile::tempdir().unwrap();
        let (root, sub) = (dir.path(), dir.path().join("a"));
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(root.join("n.md"), "x").unwrap();
        let link = sub.join("loop");
        #[cfg(windows)]
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(root)
            .output()
            .is_ok_and(|o| o.status.success());
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink(root, &link).is_ok();
        if !made {
            return;
        }
        let storage = super::super::storage::LocalStorage::new(root.to_path_buf());
        assert_eq!(index(&storage), vec![std::path::PathBuf::from("n.md")]);
    }
}
