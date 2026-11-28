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

/// Returns why Windows cannot use `path` as a new file or folder name, or `None` if it can.
/// Workspace paths are verbatim (`\\?\`), so Windows does not reject these names itself:
/// a `:` makes an alternate data stream, and `con` or `name.` make files that Explorer cannot open.
pub fn name_problem(path: &Path) -> Option<&'static str> {
    for component in path.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        let name = name.to_string_lossy();
        if name.chars().any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c)) {
            return Some(r#"Names cannot contain < > : " / \ | ? * or control characters."#);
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
/// Folders that `index` does not enter.
fn skipped_folder(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with('.') || ["node_modules", "target"].contains(&name.as_ref())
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
pub fn index(storage: &super::storage::LocalStorage) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![std::path::PathBuf::from(".")];
    while let Some(folder) = pending.pop() {
        if let Ok(entries) = storage.list(&folder) {
            for entry in entries {
                // Folder links can point back up the tree and loop forever.
                if entry.directory && entry.link {
                    continue;
                }
                if entry.directory {
                    if !skipped_folder(entry.path.file_name().unwrap_or_default()) {
                        pending.push(entry.path);
                    }
                } else if markdown_file(&entry.path) {
                    files.push(entry.path);
                }
            }
        }
    }
    files.sort();
    files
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
