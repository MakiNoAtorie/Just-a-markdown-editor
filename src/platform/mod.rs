use cosmic_text::{FontSystem, fontdb};
use std::path::{Path, PathBuf};
use winit::keyboard::ModifiersState;

#[cfg(all(test, windows))]
pub fn test_event_loop<T: 'static>() -> winit::event_loop::EventLoop<T> {
    use winit::platform::windows::EventLoopBuilderExtWindows;
    winit::event_loop::EventLoop::<T>::with_user_event()
        .with_any_thread(true)
        .build()
        .unwrap()
}

pub fn primary(modifiers: ModifiersState) -> bool {
    if cfg!(target_os = "macos") {
        modifiers.super_key()
    } else {
        modifiers.control_key()
    }
}
pub fn font_system() -> FontSystem {
    let mut db = fontdb::Database::new();
    #[cfg(windows)]
    for name in [
        "segoeui.ttf",
        "segoeuib.ttf",
        "segoeuii.ttf",
        "seguisym.ttf",
        "consola.ttf",
    ] {
        let folder = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        let _ = db.load_font_file(folder.join("Fonts").join(name));
    }
    #[cfg(target_os = "macos")]
    for path in [
        "/System/Library/Fonts/SFNS.ttf",
        "/System/Library/Fonts/Menlo.ttc",
    ] {
        let _ = db.load_font_file(path);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    db.load_system_fonts();
    db.set_sans_serif_family(if cfg!(windows) {
        "Segoe UI"
    } else {
        "Helvetica"
    });
    db.set_monospace_family(if cfg!(windows) { "Consolas" } else { "Menlo" });
    FontSystem::new_with_locale_and_db("en-US".into(), db)
}
pub fn fallback_fonts() -> fontdb::Database {
    let mut db = fontdb::Database::new();
    db.load_system_fonts();
    db.set_sans_serif_family(if cfg!(windows) {
        "Segoe UI"
    } else {
        "Helvetica"
    });
    db.set_monospace_family(if cfg!(windows) { "Consolas" } else { "Menlo" });
    db
}
/// Finds the workspace root and the relative path for a file opened by an absolute path.
/// `current` (the open workspace) stays the root when it holds the file, also when the two
/// paths are written differently (letter case, short names). Otherwise the folder of the
/// file becomes the root. Returns None when `path` is not a file. This reads the disk.
pub fn workspace_file(path: &Path, current: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
    let file = path.canonicalize().ok().filter(|file| file.is_file())?;
    if let Some(current) = current {
        let inside = current
            .canonicalize()
            .ok()
            .and_then(|root| relative_to(&root, &file));
        if let Some(relative) = inside {
            return Some((current.to_path_buf(), relative));
        }
    }
    let file = plain_path(&file);
    Some((file.parent()?.to_path_buf(), PathBuf::from(file.file_name()?)))
}

/// Gives the full path for a Save as choice, with the folder in its canonical form.
pub fn save_destination(path: &Path) -> Option<PathBuf> {
    let folder = path.parent()?.canonicalize().ok()?;
    Some(plain_path(&folder).join(path.file_name()?))
}

/// The part of `path` below `root`, or None when `path` is not a file or folder inside `root`.
/// A verbatim prefix (`\\?\`) on one side only does not prevent a match.
/// This does not read the disk, so it does not resolve links, letter case or `..`.
pub fn relative_to(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = match path.strip_prefix(root) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => comparable(path)
            .strip_prefix(comparable(root))
            .ok()?
            .to_path_buf(),
    };
    let normal = relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    (normal && !relative.as_os_str().is_empty()).then_some(relative)
}

/// Removes the verbatim prefix that `canonicalize` adds on Windows, so paths match the
/// form that dialogs and Explorer give: `\\?\C:\a` becomes `C:\a` and
/// `\\?\UNC\server\share` becomes `\\server\share`. The path stays verbatim when the
/// plain form could name a different file (see `plain_is_safe`).
pub fn plain_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if let Some(plain) = without_verbatim(&wide).filter(|plain| plain_is_safe(plain)) {
            return PathBuf::from(std::ffi::OsString::from_wide(&plain));
        }
    }
    path.to_path_buf()
}

/// Like `plain_path`, but always removes the prefix. Use it only to compare paths.
fn comparable(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if let Some(plain) = without_verbatim(&wide) {
            return PathBuf::from(std::ffi::OsString::from_wide(&plain));
        }
    }
    path.to_path_buf()
}

/// The plain form of a verbatim disk or UNC path in UTF-16. None for other paths.
#[cfg(any(windows, test))]
fn without_verbatim(wide: &[u16]) -> Option<Vec<u16>> {
    let utf16 = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    if let Some(rest) = wide.strip_prefix(utf16(r"\\?\UNC\").as_slice()) {
        return (!rest.is_empty()).then(|| [utf16(r"\\"), rest.to_vec()].concat());
    }
    let rest = wide.strip_prefix(utf16(r"\\?\").as_slice())?;
    // Only a drive path such as C:\ (not \\?\Volume{...} or \\?\GLOBALROOT).
    let drive = rest.first().is_some_and(|c| u8::try_from(*c).is_ok_and(|c| c.is_ascii_alphabetic()));
    (drive && rest.get(1..3) == Some(utf16(r":\").as_slice())).then(|| rest.to_vec())
}

/// True when Windows reads the plain path as the same file as the verbatim one.
/// Plain paths are limited to 259 characters, and Windows changes names that end with
/// a dot or a space, names with `/`, and device names such as `NUL` or `com1.md`.
#[cfg(any(windows, test))]
fn plain_is_safe(plain: &[u16]) -> bool {
    const DEVICES: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
    let text = String::from_utf16_lossy(plain);
    let name_is_safe = |name: &str| {
        let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let numbered = (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit();
        !name.ends_with(['.', ' ']) && !name.contains('/') && !DEVICES.contains(&stem.as_str()) && !numbered
    };
    plain.len() < 260 && text.split('\\').filter(|name| !name.is_empty()).all(name_is_safe)
}

/// Resolves a relative link in a note to a workspace-relative Markdown path.
/// `folder` is the folder of the note inside the workspace. The `#fragment` and `?query`
/// parts are removed and `%XX` escapes are decoded. Returns None for absolute links,
/// links with a scheme, links that go above the workspace root and non-Markdown files.
pub fn note_link(folder: &Path, url: &str) -> Option<PathBuf> {
    use std::path::Component;
    let end = url.find(['#', '?']).unwrap_or(url.len());
    let decoded = percent_decode(&url[..end]);
    // A colon is a scheme, a drive or an NTFS stream; none of them is a note.
    if decoded.is_empty() || decoded.contains(':') {
        return None;
    }
    let mut target = PathBuf::new();
    for component in folder.join(&decoded).components() {
        match component {
            Component::Normal(name) => target.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !target.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    crate::core::workspace::markdown_file(&target).then_some(target)
}

/// Decodes `%XX` escapes. A `%` without two hex digits stays as it is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit));
        match (bytes[i], hex) {
            (b'%', Some(hex)) => {
                let digit = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
                decoded.push(digit(hex[0]) * 16 + digit(hex[1]));
                i += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// Modern Explorer-style folder picker (IFileOpenDialog).
#[cfg(windows)]
pub fn choose_folder(owner: usize) -> Option<PathBuf> {
    use std::{ffi::OsString, ffi::c_void, os::windows::ffi::OsStringExt};
    use windows_sys::{
        Win32::System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoTaskMemFree, CoUninitialize,
        },
        core::GUID,
    };
    type This = *mut c_void;
    // Slots in the COM vtables: IUnknown is 0-2, then IModalWindow::Show, then IFileDialog.
    const RELEASE: usize = 2;
    const SHOW: usize = 3;
    const SET_OPTIONS: usize = 9;
    const GET_OPTIONS: usize = 10;
    const SET_TITLE: usize = 17;
    const GET_RESULT: usize = 20;
    const ITEM_GET_DISPLAY_NAME: usize = 5;
    const FOS_PICKFOLDERS: u32 = 0x20;
    const FOS_FORCEFILESYSTEM: u32 = 0x40;
    const SIGDN_FILESYSPATH: i32 = 0x8005_8000_u32 as i32;
    unsafe fn slot<T: Copy>(object: This, index: usize) -> T {
        unsafe {
            let table = *(object as *const *const usize);
            std::mem::transmute_copy(&*table.add(index))
        }
    }
    unsafe {
        let initialized = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0;
        let clsid = GUID::from_u128(0xDC1C5A9C_E88A_4DDE_A5A1_60F82A20AEF7);
        let iid = GUID::from_u128(0xD57C7288_D4AD_4768_BE02_9D969532D960);
        let mut dialog: This = std::ptr::null_mut();
        let created = CoCreateInstance(&clsid, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, &iid, &mut dialog);
        let mut result = None;
        if created >= 0 && !dialog.is_null() {
            let release: unsafe extern "system" fn(This) -> u32 = slot(dialog, RELEASE);
            let get_options: unsafe extern "system" fn(This, *mut u32) -> i32 = slot(dialog, GET_OPTIONS);
            let set_options: unsafe extern "system" fn(This, u32) -> i32 = slot(dialog, SET_OPTIONS);
            let set_title: unsafe extern "system" fn(This, *const u16) -> i32 = slot(dialog, SET_TITLE);
            let show: unsafe extern "system" fn(This, This) -> i32 = slot(dialog, SHOW);
            let get_result: unsafe extern "system" fn(This, *mut This) -> i32 = slot(dialog, GET_RESULT);
            let mut options = 0u32;
            get_options(dialog, &mut options);
            set_options(dialog, options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
            let title: Vec<u16> = "Choose your Markdown workspace\0".encode_utf16().collect();
            set_title(dialog, title.as_ptr());
            if show(dialog, owner as This) >= 0 {
                let mut item: This = std::ptr::null_mut();
                if get_result(dialog, &mut item) >= 0 && !item.is_null() {
                    let name: unsafe extern "system" fn(This, i32, *mut *mut u16) -> i32 =
                        slot(item, ITEM_GET_DISPLAY_NAME);
                    let item_release: unsafe extern "system" fn(This) -> u32 = slot(item, RELEASE);
                    let mut text: *mut u16 = std::ptr::null_mut();
                    if name(item, SIGDN_FILESYSPATH, &mut text) >= 0 && !text.is_null() {
                        let mut length = 0;
                        while *text.add(length) != 0 {
                            length += 1;
                        }
                        result = Some(PathBuf::from(OsString::from_wide(std::slice::from_raw_parts(text, length))));
                        CoTaskMemFree(text.cast());
                    }
                    item_release(item);
                }
            }
            release(dialog);
        }
        if initialized {
            CoUninitialize();
        }
        result
    }
}
#[cfg(target_os = "macos")]
pub fn choose_folder(_: usize) -> Option<PathBuf> {
    let output = std::process::Command::new("osascript")
        .args(["-e", "POSIX path of (choose folder)"])
        .output()
        .ok()?;
    if output.status.success() {
        Some(PathBuf::from(String::from_utf8(output.stdout).ok()?.trim()))
    } else {
        None
    }
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn choose_folder(_: usize) -> Option<PathBuf> {
    None
}

/// Moves a file or folder to the Recycle Bin without UI.
#[cfg(windows)]
pub fn recycle(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::*;
    // SHFileOperationW does not accept verbatim (\\?\) paths. When the plain form is not
    // safe, the verbatim path is kept and the call fails instead of deleting another file.
    let mut from: Vec<u16> = plain_path(path).as_os_str().encode_wide().collect();
    // pFrom is a list that ends with two NULs.
    from.extend([0, 0]);
    let mut operation: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    operation.wFunc = FO_DELETE;
    operation.pFrom = from.as_ptr();
    // Ask before a permanent delete when the Recycle Bin cannot take the file.
    operation.fFlags =
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING) as u16;
    let code = unsafe { SHFileOperationW(&mut operation) };
    if code != 0 || operation.fAnyOperationsAborted != 0 {
        return Err(std::io::Error::other(format!("Could not move to the Recycle Bin (code {code})")));
    }
    Ok(())
}
#[cfg(not(windows))]
pub fn recycle(_: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "No Recycle Bin on this platform"))
}

/// Replaces the contents of `target` with the file `replacement` (on the same volume) and
/// removes `replacement`. Unlike a rename, Windows keeps the attributes, security settings,
/// alternate data streams and creation time of `target`. On a failure, the caller can still
/// rename `replacement` to `target`: Windows either keeps both names, or has already removed
/// `target` (error 1176). Other platforms return `Unsupported`.
#[cfg(windows)]
pub fn replace_file(target: &Path, replacement: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        REPLACEFILE_IGNORE_ACL_ERRORS, REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
    };
    let wide = |path: &Path| path.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (target, replacement) = (wide(target), wide(replacement));
    // Without the two flags, a file system that cannot copy every attribute or ACL refuses
    // the whole save.
    let replaced = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            replacement.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
#[cfg(not(windows))]
pub fn replace_file(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "No replace call on this platform"))
}

pub fn data_directory() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[derive(Default)]
pub struct Clipboard(Option<arboard::Clipboard>);
impl Clipboard {
    fn get(&mut self) -> Result<&mut arboard::Clipboard, String> {
        if self.0.is_none() {
            self.0 = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
        }
        Ok(self.0.as_mut().unwrap())
    }
    pub fn read(&mut self) -> Result<String, String> {
        self.get()?.get_text().map_err(|e| e.to_string())
    }
    pub fn write(&mut self, text: String) -> Result<(), String> {
        self.get()?.set_text(text).map_err(|e| e.to_string())
    }
}

/// What a Save as dialog shows: its title and the file name it starts with.
pub struct SaveDialog {
    pub title: String,
    pub name: String,
}

/// Shows the Open file dialog, or the Save as dialog when `save` is given.
#[cfg(windows)]
pub fn choose_file(save: Option<&SaveDialog>, owner: usize) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Controls::Dialogs::*;
    let mut name = vec![0u16; 32768];
    if let Some(save) = save {
        // Keep the closing NUL inside the buffer.
        for (slot, c) in name.iter_mut().zip(save.name.encode_utf16().take(32767)) {
            *slot = c;
        }
    }
    let title: Option<Vec<u16>> = save.map(|save| save.title.encode_utf16().chain([0]).collect());
    let filter: Vec<u16> = "Markdown (*.md;*.markdown;*.mdown;*.mkd)\0*.md;*.markdown;*.mdown;*.mkd\0All files\0*.*\0\0"
        .encode_utf16()
        .collect();
    let extension: Vec<u16> = "md\0".encode_utf16().collect();
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = owner as _;
    dialog.lpstrFile = name.as_mut_ptr();
    dialog.nMaxFile = name.len() as u32;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.lpstrDefExt = extension.as_ptr();
    dialog.lpstrTitle = title.as_ref().map_or(std::ptr::null(), |title| title.as_ptr());
    dialog.Flags = OFN_EXPLORER
        | OFN_NOCHANGEDIR
        | OFN_PATHMUSTEXIST
        | if save.is_some() {
            OFN_OVERWRITEPROMPT
        } else {
            OFN_FILEMUSTEXIST
        };
    let selected = unsafe {
        if save.is_some() {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if selected == 0 {
        None
    } else {
        let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        Some(PathBuf::from(std::ffi::OsString::from_wide(&name[..end])))
    }
}
#[cfg(target_os = "macos")]
pub fn choose_file(save: Option<&SaveDialog>, _: usize) -> Option<PathBuf> {
    let script = match save {
        Some(save) => format!(
            "POSIX path of (choose file name with prompt {} default name {})",
            applescript_text(&save.title),
            applescript_text(&save.name)
        ),
        None => "POSIX path of (choose file)".into(),
    };
    let result = std::process::Command::new("osascript")
        .args(["-e", &script])
        .output()
        .ok()?;
    if result.status.success() {
        Some(PathBuf::from(String::from_utf8(result.stdout).ok()?.trim()))
    } else {
        None
    }
}
#[cfg(not(any(windows, target_os = "macos")))]
pub fn choose_file(_: Option<&SaveDialog>, _: usize) -> Option<PathBuf> {
    None
}
/// `text` as an AppleScript string literal.
#[cfg(any(target_os = "macos", test))]
fn applescript_text(text: &str) -> String {
    let mut literal = String::from('"');
    for c in text.chars().filter(|c| !c.is_control()) {
        if matches!(c, '"' | '\\') {
            literal.push('\\');
        }
        literal.push(c);
    }
    literal.push('"');
    literal
}

/// The icon that build.rs embeds as resource 1.
pub fn app_icon() -> Option<winit::window::Icon> {
    #[cfg(windows)]
    {
        use winit::platform::windows::IconExtWindows;
        return winit::window::Icon::from_resource(1, None).ok();
    }
    #[allow(unreachable_code)]
    None
}

pub fn window_owner(window: &winit::window::Window) -> usize {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as usize,
        _ => 0,
    }
}

/// Opens a web or mail link in the default app. Other schemes are refused.
pub fn open_url(url: &str) -> bool {
    let allowed = ["http://", "https://", "mailto:"].iter().any(|s| url.to_lowercase().starts_with(s));
    if !allowed || url.chars().any(char::is_control) {
        return false;
    }
    let url: &str = &shell_safe_url(url);
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (verb, target) = (wide("open"), wide(url));
        // Values above 32 mean success.
        return unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), 1) as usize > 32
        };
    }
    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("open").arg(url).status().is_ok_and(|s| s.success());
    }
    #[allow(unreachable_code)]
    false
}

/// Percent-encodes spaces, quotes and other characters that are not valid in a URL.
/// ShellExecute puts the URL into the command line of the browser, so a raw `"` could
/// end the quoted argument and add switches.
fn shell_safe_url(url: &str) -> String {
    let mut safe = String::with_capacity(url.len());
    for c in url.chars() {
        if c.is_whitespace() || matches!(c, '"' | '<' | '>' | '^' | '|' | '\\' | '`' | '{' | '}') {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                safe.push_str(&format!("%{byte:02X}"));
            }
        } else {
            safe.push(c);
        }
    }
    safe
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }
    fn plain(text: &str) -> Option<String> {
        without_verbatim(&utf16(text))
            .filter(|plain| plain_is_safe(plain))
            .map(|plain| String::from_utf16_lossy(&plain))
    }

    #[test]
    fn verbatim_prefix_is_removed_only_when_safe() {
        assert_eq!(plain(r"\\?\C:\notes\a.md").as_deref(), Some(r"C:\notes\a.md"));
        assert_eq!(plain(r"\\?\d:\").as_deref(), Some(r"d:\"));
        assert_eq!(
            plain(r"\\?\UNC\server\share\a.md").as_deref(),
            Some(r"\\server\share\a.md")
        );
        // Already plain, or a verbatim form with no plain equivalent.
        assert_eq!(plain(r"C:\notes"), None);
        assert_eq!(plain(r"\\server\share"), None);
        assert_eq!(plain(r"\\?\Volume{1234}\a.md"), None);
        assert_eq!(plain(r"\\?\GLOBALROOT\Device\x"), None);
        assert_eq!(plain(r"\\?\UNC\"), None);
        assert_eq!(plain(r"\\?\C:"), None);
        // Names that Windows changes in plain form.
        assert_eq!(plain(r"\\?\C:\notes.\a.md"), None);
        assert_eq!(plain(r"\\?\C:\notes \a.md"), None);
        assert_eq!(plain(r"\\?\C:\notes\nul"), None);
        assert_eq!(plain(r"\\?\C:\notes\Com1.md"), None);
        assert_eq!(plain(r"\\?\C:\a/b"), None);
        assert_eq!(plain(r"\\?\C:\notes\console.md").as_deref(), Some(r"C:\notes\console.md"));
        assert_eq!(plain(r"\\?\C:\notes\com10.md").as_deref(), Some(r"C:\notes\com10.md"));
        // Plain paths are limited to 259 characters.
        let long = format!(r"\\?\C:\{}", "a".repeat(260));
        assert_eq!(plain(&long), None);
        assert!(without_verbatim(&utf16(&long)).is_some());
    }

    #[test]
    fn note_links_resolve_inside_the_workspace() {
        let docs = Path::new("docs");
        let link = |folder: &Path, url: &str| note_link(folder, url);
        assert_eq!(link(docs, "b.md"), Some(PathBuf::from("docs/b.md")));
        assert_eq!(link(docs, "../b.md"), Some(PathBuf::from("b.md")));
        assert_eq!(link(docs, "./sub/../c.md"), Some(PathBuf::from("docs/c.md")));
        assert_eq!(link(docs, "b.md#part-two"), Some(PathBuf::from("docs/b.md")));
        assert_eq!(link(docs, "b.md?x=1#y"), Some(PathBuf::from("docs/b.md")));
        assert_eq!(link(docs, "my%20note.md"), Some(PathBuf::from("docs/my note.md")));
        assert_eq!(link(docs, "caf%C3%A9.md"), Some(PathBuf::from("docs/café.md")));
        assert_eq!(link(docs, "100%.md"), Some(PathBuf::from("docs/100%.md")));
        assert_eq!(link(Path::new(""), "b.MD"), Some(PathBuf::from("b.MD")));
        // Above the root, absolute, with a scheme or a stream, or not a note.
        assert_eq!(link(docs, "../../b.md"), None);
        assert_eq!(link(Path::new(""), "../b.md"), None);
        assert_eq!(link(docs, "/etc/b.md"), None);
        assert_eq!(link(docs, "C:/b.md"), None);
        assert_eq!(link(docs, "a%3Ab.md"), None);
        assert_eq!(link(docs, "file:b.md"), None);
        assert_eq!(link(docs, "#heading"), None);
        assert_eq!(link(docs, "image.png"), None);
        assert_eq!(link(docs, "b.md.png#x.md"), None);
    }

    #[test]
    fn urls_for_the_shell_have_no_quotes_or_spaces() {
        assert_eq!(shell_safe_url("https://a.b/c?d=1&e=%20"), "https://a.b/c?d=1&e=%20");
        assert_eq!(shell_safe_url(r#"https://a" -arg x"#), "https://a%22%20-arg%20x");
        assert_eq!(shell_safe_url("https://a/<b>^|\\`{}"), "https://a/%3Cb%3E%5E%7C%5C%60%7B%7D");
        assert_eq!(shell_safe_url("https://a/\u{a0}é"), "https://a/%C2%A0é");
    }

    #[test]
    fn dialog_texts_are_quoted_for_applescript() {
        assert_eq!(applescript_text("Save a.md as"), r#""Save a.md as""#);
        assert_eq!(applescript_text(r#"say "hi" \ x"#), r#""say \"hi\" \\ x""#);
        assert_eq!(applescript_text("a\nb"), r#""ab""#);
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_match_with_and_without_verbatim_prefix() {
        let relative = |root: &str, path: &str| relative_to(Path::new(root), Path::new(path));
        let expected = Some(PathBuf::from(r"sub\a.md"));
        assert_eq!(relative(r"C:\notes", r"C:\notes\sub\a.md"), expected);
        assert_eq!(relative(r"\\?\C:\notes", r"C:\notes\sub\a.md"), expected);
        assert_eq!(relative(r"C:\notes", r"\\?\C:\notes\sub\a.md"), expected);
        assert_eq!(relative(r"\\?\UNC\server\share", r"\\server\share\sub\a.md"), expected);
        assert_eq!(relative(r"\\?\C:\notes", r"C:\other\a.md"), None);
        assert_eq!(relative(r"C:\notes", r"C:\notes"), None);
        assert_eq!(relative(r"C:\notes", r"C:\notes\..\other\a.md"), None);
        assert_eq!(plain_path(Path::new(r"\\?\C:\notes")), PathBuf::from(r"C:\notes"));
        assert_eq!(plain_path(Path::new(r"\\?\C:\nul")), PathBuf::from(r"\\?\C:\nul"));
        assert_eq!(plain_path(Path::new(r"C:\notes")), PathBuf::from(r"C:\notes"));
    }

    #[test]
    fn opened_files_keep_the_workspace_that_holds_them() {
        let folder = std::env::temp_dir().join(format!("mdmaki-platform-{}", std::process::id()));
        let file = folder.join("sub").join("a.md");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(&file, "a").unwrap();
        let (root, relative) = workspace_file(&file, Some(&folder)).unwrap();
        assert_eq!(root, folder);
        assert_eq!(relative, Path::new("sub").join("a.md"));
        // Outside the open workspace, the folder of the file becomes the root.
        let other = folder.join("sub").join("deeper");
        let (root, relative) = workspace_file(&file, Some(&other)).unwrap();
        assert_eq!(root, plain_path(&folder.join("sub").canonicalize().unwrap()));
        assert_eq!(relative, PathBuf::from("a.md"));
        // A folder is not a file.
        assert_eq!(workspace_file(&folder.join("sub"), None), None);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
