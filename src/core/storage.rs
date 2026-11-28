use super::workspace::{name_problem, valid_relative};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use ropey::{Rope, RopeBuilder};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

pub enum ReadEvent {
    Chunk(Rope),
    Complete,
    Error(io::Error),
}
pub type ReadSink = Arc<dyn Fn(ReadEvent) + Send + Sync>;
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub directory: bool,
    pub link: bool,
    /// Has the Windows hidden or system attribute. Always false on other platforms.
    pub hidden: bool,
}

pub struct LocalStorage {
    root: PathBuf,
}
impl LocalStorage {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
    fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        if !valid_relative(path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A workspace-relative path is required",
            ));
        }
        // Canonicalizing the parent also prevents symlinks from escaping the workspace.
        let root = self.root.canonicalize()?;
        let path: PathBuf = path
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect();
        if path.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The workspace root cannot be changed as a file",
            ));
        }
        let target = root.join(path);
        let parent = target
            .parent()
            .ok_or_else(|| io::Error::other("Missing parent folder"))?
            .canonicalize()?;
        if !parent.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Path leaves the workspace",
            ));
        }
        if target.exists() && !target.canonicalize()?.starts_with(&root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Symlink leaves the workspace",
            ));
        }
        Ok(target)
    }
    pub fn read(&self, path: &Path, sink: ReadSink) {
        let storage = Self::new(self.root.clone());
        let path = path.to_path_buf();
        std::thread::spawn(move || {
            let result = storage
                .resolve(&path)
                .and_then(|target| stream_utf8(File::open(target)?, &*sink));
            match result {
                Ok(()) => sink(ReadEvent::Complete),
                Err(error) => sink(ReadEvent::Error(error)),
            }
        });
    }
    pub fn write(&self, path: &Path, text: &Rope) -> io::Result<()> {
        let mut target = self.resolve(path)?;
        // Write through a symlink to its file instead of replacing the link.
        if target.is_symlink() {
            target = target.canonicalize()?;
        }
        // A read-only file is not replaced: report it at once instead of retrying.
        if fs::metadata(&target).is_ok_and(|m| m.permissions().readonly()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The file is read-only. Clear the read-only flag or use Save as.",
            ));
        }
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        // A fixed-length name keeps long file names under the 255-character component limit.
        let name = format!(".{}-{}.tmp", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed));
        target.file_name().ok_or_else(|| io::Error::other("Missing file name"))?;
        let temporary = target.with_file_name(name);
        let file = OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        let result = (|| {
            // The rope gives small chunks; buffering avoids one system call per chunk.
            let mut writer = BufWriter::with_capacity(text.len_bytes().clamp(8 << 10, 1 << 20), &file);
            text.write_to(&mut writer)?;
            writer.flush()?;
            drop(writer);
            file.sync_all()?;
            // The handle must be closed before the rename on Windows.
            drop(file);
            if target.exists() {
                fs::set_permissions(&temporary, fs::metadata(&target)?.permissions())?;
            }
            // A short-lived reader or antivirus handle can delay replacement on Windows.
            let mut attempt = 0;
            loop {
                match replace(&temporary, &target) {
                    Err(error) if attempt < 4 && busy(&error) => {
                        std::thread::sleep(std::time::Duration::from_millis(10 << attempt));
                        attempt += 1;
                    }
                    // The last try is a plain rename, in case only the Windows replace call is refused.
                    Err(error) if busy(&error) => return fs::rename(&temporary, &target).map_err(|_| error),
                    result => return result,
                }
            }
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
    pub fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let directory = if valid_relative(path)
            && path.components().all(|c| c == std::path::Component::CurDir)
        {
            self.root.canonicalize()?
        } else {
            self.resolve(path)?
        };
        fs::read_dir(directory)?
            .map(|entry| {
                let entry = entry?;
                let path = path
                    .join(entry.file_name())
                    .components()
                    .filter_map(|c| match c {
                        std::path::Component::Normal(name) => Some(name),
                        _ => None,
                    })
                    .collect();
                Ok(Entry {
                    path,
                    // fs::metadata follows junctions and directory symlinks.
                    directory: entry.file_type()?.is_dir()
                        || fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()),
                    link: entry.file_type()?.is_symlink(),
                    hidden: hidden_or_system(&entry),
                })
            })
            .collect()
    }
    /// Whether `path` exists and is a file (not a folder).
    pub fn is_file(&self, path: &Path) -> bool {
        self.resolve(path).is_ok_and(|target| target.is_file())
    }
    /// Watches the root folder, and all folders below it if `recursive` is set.
    /// `changed` gets each changed path relative to the root. An empty path means that
    /// events were lost (an error or a buffer overflow), so everything must be checked again.
    /// Temporary files from `write` are not reported.
    pub fn watch(
        &self,
        recursive: bool,
        changed: Arc<dyn Fn(PathBuf) + Send + Sync>,
    ) -> io::Result<RecommendedWatcher> {
        let root = self.root.canonicalize()?;
        let base = root.clone();
        let mut watcher =
            notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                let event = match event {
                    Ok(event) if !event.need_rescan() => event,
                    _ => return changed(PathBuf::new()),
                };
                if event.kind.is_modify() || event.kind.is_create() || event.kind.is_remove() {
                    for path in event.paths {
                        let Ok(relative) = path.strip_prefix(&base) else {
                            continue;
                        };
                        if !relative.as_os_str().is_empty() && !temporary_file(relative) {
                            changed(relative.to_path_buf());
                        }
                    }
                }
            })
            .map_err(io::Error::other)?;
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        watcher.watch(&root, mode).map_err(io::Error::other)?;
        Ok(watcher)
    }
    /// Like `watch` without `recursive`, but also watches each of `folders` (relative to the
    /// root) without the folders below it. A folder that does not exist or that leaves the
    /// workspace is not watched.
    pub fn watch_folders(
        &self,
        folders: &[PathBuf],
        changed: Arc<dyn Fn(PathBuf) + Send + Sync>,
    ) -> io::Result<RecommendedWatcher> {
        let mut watcher = self.watch(false, changed)?;
        for folder in folders {
            if let Ok(path) = self.resolve(folder) {
                let _ = watcher.watch(&path, RecursiveMode::NonRecursive);
            }
        }
        Ok(watcher)
    }
    pub fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        check_name(to)?;
        let target = self.resolve(to)?;
        let source = self.resolve(from)?;
        // A case-only rename finds the same file on Windows.
        let same = source.canonicalize().ok() == target.canonicalize().ok();
        if target.exists() && !same {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "A file with that name already exists",
            ));
        }
        fs::rename(source, target)
    }
    pub fn trash(&self, path: &Path) -> io::Result<()> {
        crate::platform::recycle(&self.resolve(path)?)
    }
    pub fn create(&self, path: &Path, folder: bool) -> io::Result<()> {
        check_name(path)?;
        let target = self.resolve(path)?;
        let created = if folder {
            fs::create_dir(target)
        } else {
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(target)
                .and_then(|file| file.sync_all())
        };
        created.map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => {
                io::Error::new(io::ErrorKind::AlreadyExists, "A file or folder with that name already exists")
            }
            _ => error,
        })
    }
    /// Removes the file `path` only when it is empty, and returns true when it was removed.
    /// A file with text is kept. It is for an empty file that the app made and no longer
    /// needs, so nothing can be lost and the file does not go to the Recycle Bin.
    pub fn remove_empty(&self, path: &Path) -> io::Result<bool> {
        let target = self.resolve(path)?;
        let metadata = fs::metadata(&target)?;
        if !metadata.is_file() || metadata.len() != 0 {
            return Ok(false);
        }
        fs::remove_file(target)?;
        Ok(true)
    }
    pub fn write_checked(&self, path: &Path, text: &Rope, expected: &Rope) -> io::Result<Option<Rope>> {
        let disk = match self.read_complete(path) {
            Ok(disk) => disk,
            // The file was deleted outside the app: write it again so the edits are kept.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return self.write(path, text).map(|_| None);
            }
            Err(error) => return Err(error),
        };
        if disk != *expected {
            return Ok(Some(disk));
        }
        self.write(path, text)?;
        Ok(None)
    }
    pub fn read_complete(&self, path: &Path) -> io::Result<Rope> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.read(
            path,
            Arc::new(move |event| {
                let _ = sender.send(event);
            }),
        );
        let mut text = Rope::new();
        while let Ok(event) = receiver.recv() {
            match event {
                ReadEvent::Chunk(chunk) => text.append(chunk),
                ReadEvent::Complete => return Ok(text),
                ReadEvent::Error(error) => return Err(error),
            }
        }
        Err(io::Error::other("File loader stopped"))
    }
}

/// Whether Windows marks the entry as hidden or as a system file, such as `AppData` or
/// `System Volume Information`. The attributes come with the folder listing, so this does
/// not read the disk again.
fn hidden_or_system(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;
        entry.metadata().is_ok_and(|m| m.file_attributes() & HIDDEN_OR_SYSTEM != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

/// Refuses names that Windows cannot use, before a new file or folder gets that name.
fn check_name(path: &Path) -> io::Result<()> {
    match name_problem(path) {
        Some(problem) => Err(io::Error::new(io::ErrorKind::InvalidInput, problem)),
        None => Ok(()),
    }
}

/// Whether `path` has the name pattern of a temporary file from `write`: `.<number>-<number>.tmp`.
fn temporary_file(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let Some((process, counter)) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".tmp"))
        .and_then(|name| name.split_once('-'))
    else {
        return false;
    };
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    number(process) && number(counter)
}

/// Moves `temporary` over `target`. An existing target is replaced with the Windows
/// replace call, which keeps its attributes, security settings, streams and creation time.
/// If that call is not available (another platform, or a file system that does not support
/// it), a plain rename is used. Hard links to the old file are not kept in either case.
fn replace(temporary: &Path, target: &Path) -> io::Result<()> {
    if !target.exists() {
        return fs::rename(temporary, target);
    }
    match crate::platform::replace_file(target, temporary) {
        Err(error) if !busy(&error) => {
            // Also when the replace call removed the target but could not move the new file
            // into its place: the rename then puts the new file at the target path.
            fs::rename(temporary, target)
        }
        result => result,
    }
}

/// Whether a failed rename can work after a short wait. On Windows, a scanner or indexer
/// that holds the file open gives "access denied" or a sharing or lock violation (32, 33).
fn busy(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || (cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)))
}

fn stream_utf8(mut file: impl Read, sink: &dyn Fn(ReadEvent)) -> io::Result<()> {
    let mut bytes = vec![0; 8192];
    let mut pending = Vec::new();
    loop {
        let count = file.read(&mut bytes)?;
        if count == 0 {
            if !pending.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "File ends with incomplete UTF-8",
                ));
            }
            return Ok(());
        }
        pending.extend_from_slice(&bytes[..count]);
        let valid = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "This file is not UTF-8",
                ));
            }
        };
        if valid > 0 {
            let mut builder = RopeBuilder::new();
            builder.append(std::str::from_utf8(&pending[..valid]).map_err(io::Error::other)?);
            sink(ReadEvent::Chunk(builder.finish()));
            pending.drain(..valid);
        }
        // Send the first screen early, then amortize the rest in 1 MiB batches.
        if bytes.len() < 1024 * 1024 {
            bytes.resize(1024 * 1024, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn streaming_utf8_and_atomic_replace() {
        let mut data = "a".repeat(8191);
        data.push_str("日本語\r\n");
        let loaded = std::sync::Mutex::new(String::new());
        stream_utf8(data.as_bytes(), &|event| {
            if let ReadEvent::Chunk(chunk) = event {
                loaded.lock().unwrap().push_str(&chunk.to_string());
            }
        })
        .unwrap();
        assert_eq!(*loaded.lock().unwrap(), data);
        assert!(stream_utf8(&[0xff][..], &|_| {}).is_err());
        let root = std::env::temp_dir().join(format!("jame-test-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let store = LocalStorage::new(root.clone());
        store
            .write(Path::new("test.md"), &Rope::from_str("first"))
            .unwrap();
        store
            .write(Path::new("test.md"), &Rope::from_str(&data))
            .unwrap();
        assert_eq!(fs::read_to_string(root.join("test.md")).unwrap(), data);
        let conflict = store
            .write_checked(
                Path::new("test.md"),
                &Rope::from_str("wrong"),
                &Rope::from_str("first"),
            )
            .unwrap();
        assert_eq!(conflict.unwrap().to_string(), data);
        assert_eq!(fs::read_to_string(root.join("test.md")).unwrap(), data);
        let exists = store.create(Path::new("test.md"), false).unwrap_err();
        assert_eq!(exists.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(exists.to_string(), "A file or folder with that name already exists");
        let entries = store.list(Path::new(".")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, Path::new("test.md"));
        assert!(store.trash(Path::new(".")).is_err());
        assert!(
            store
                .write(Path::new("../escape.md"), &Rope::new())
                .is_err()
        );
        store.rename(Path::new("test.md"), Path::new("Test.md")).unwrap();
        fs::remove_file(root.join("Test.md")).unwrap();
        let kept = store
            .write_checked(Path::new("gone.md"), &Rope::from_str("mine"), &Rope::from_str("old"))
            .unwrap();
        assert!(kept.is_none());
        assert_eq!(fs::read_to_string(root.join("gone.md")).unwrap(), "mine");
        #[cfg(windows)]
        store.trash(Path::new("gone.md")).unwrap();
        #[cfg(not(windows))]
        fs::remove_file(root.join("gone.md")).unwrap();
        assert!(!root.join("gone.md").exists());
        fs::remove_dir(root).unwrap();
    }
    #[test]
    fn own_temporary_files_are_recognized() {
        assert!(temporary_file(Path::new(".1234-0.tmp")));
        assert!(temporary_file(Path::new("sub/.99-17.tmp")));
        for name in ["a.md", ".tmp", ".-.tmp", ".12-.tmp", ".a-1.tmp", "1-2.tmp", ".1-2.tmp.md"] {
            assert!(!temporary_file(Path::new(name)), "{name}");
        }
    }
    #[test]
    fn invalid_windows_names_are_refused_on_create_and_rename() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStorage::new(dir.path().to_path_buf());
        assert!(store.create(Path::new("a:b.md"), false).is_err());
        assert!(store.create(Path::new("con"), true).is_err());
        store.create(Path::new("ok.md"), false).unwrap();
        assert!(store.rename(Path::new("ok.md"), Path::new("nul.md")).is_err());
        assert!(store.rename(Path::new("ok.md"), Path::new("ok.md.")).is_err());
        assert!(store.is_file(Path::new("ok.md")));
        assert!(!store.is_file(Path::new("missing.md")));
    }
    #[test]
    fn only_empty_files_are_removed_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStorage::new(dir.path().to_path_buf());
        store.create(Path::new("empty.md"), false).unwrap();
        store.write(Path::new("text.md"), &Rope::from_str("text")).unwrap();
        store.create(Path::new("folder"), true).unwrap();
        assert!(!store.remove_empty(Path::new("text.md")).unwrap());
        assert!(!store.remove_empty(Path::new("folder")).unwrap());
        assert!(store.remove_empty(Path::new("empty.md")).unwrap());
        assert!(!store.is_file(Path::new("empty.md")));
        assert!(store.is_file(Path::new("text.md")));
        assert!(dir.path().join("folder").is_dir());
        assert!(store.remove_empty(Path::new("empty.md")).is_err());
    }
    #[test]
    fn listed_folders_are_watched_without_a_recursive_watch() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        let store = LocalStorage::new(dir.path().to_path_buf());
        let (sender, events) = std::sync::mpsc::channel();
        let sender = std::sync::Mutex::new(sender);
        let folders = [PathBuf::from("docs"), PathBuf::from("missing")];
        let _watcher = store
            .watch_folders(&folders, Arc::new(move |path| {
                let _ = sender.lock().unwrap().send(path);
            }))
            .unwrap();
        fs::write(dir.path().join("docs").join("a.md"), "x").unwrap();
        let wanted = Path::new("docs").join("a.md");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut seen = false;
        while !seen && std::time::Instant::now() < deadline {
            seen = events
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_ok_and(|path| path == wanted);
        }
        assert!(seen, "no event for the file in a watched folder");
    }
    #[test]
    fn large_rope_is_written_whole() {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (0..200_000).map(|i| format!("line {i}\n")).collect();
        LocalStorage::new(dir.path().to_path_buf())
            .write(Path::new("big.md"), &Rope::from_str(&text))
            .unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("big.md")).unwrap(), text);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    #[test]
    fn read_only_file_is_refused_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStorage::new(dir.path().to_path_buf());
        let file = dir.path().join("locked.md");
        fs::write(&file, "old").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();
        let started = std::time::Instant::now();
        let error = store.write(Path::new("locked.md"), &Rope::from_str("new")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("read-only"));
        // No retry delay and no temporary file left behind.
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(fs::read_to_string(&file).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&file, permissions).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn save_keeps_windows_attributes() {
        use std::os::windows::fs::MetadataExt;
        const HIDDEN: u32 = 2;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hidden.md");
        fs::write(&file, "old").unwrap();
        let marked = std::process::Command::new("attrib")
            .arg("+h")
            .arg(&file)
            .status()
            .is_ok_and(|s| s.success());
        if !marked {
            return;
        }
        LocalStorage::new(dir.path().to_path_buf())
            .write(Path::new("hidden.md"), &Rope::from_str("new"))
            .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert_ne!(fs::metadata(&file).unwrap().file_attributes() & HIDDEN, 0);
    }
    #[test]
    fn long_file_name_saves() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("{}.md", "a".repeat(250));
        LocalStorage::new(dir.path().to_path_buf())
            .write(Path::new(&name), &Rope::from_str("x"))
            .unwrap();
        assert_eq!(fs::read_to_string(dir.path().join(name)).unwrap(), "x");
    }
}
