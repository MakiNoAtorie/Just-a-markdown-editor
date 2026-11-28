# MDMaki

A portable native Rust Markdown editor for Windows 10/11. It uses winit, cosmic-text and softbuffer to draw on the CPU, with no webview or GUI framework.

## Run

Double-click `dist/MDMaki.exe`, or pass a Markdown file:

```powershell
& './dist/MDMaki.exe' './examples/welcome.md'
```

Everything is reachable with the mouse. The menu bar (File, Edit, Format, View, Help) lists every command with its shortcut and also opens from the keyboard: hold **Alt** to see the underlined letters, press **Alt+F** for File, then use the arrow keys, **Enter** and **Esc**. Right-click opens context menus in the editor, the folder tree and on tabs. The toolbar lights up the formatting at the cursor (bold, italic, lists, heading level), and resting on any button shows a tooltip with its shortcut.

**Ctrl+F** opens a find bar above the text with a live match count, previous/next buttons (**Enter** / **Shift+Enter**, from the cursor when it has moved), a match-case toggle and every match highlighted; results refresh after edits, undo, reload and tab switches. The Replace button expands a replace row. **Replace all** changes only the matched text as one undo step, keeps the cursor and scroll position and reports the count; with no matches the file is not changed. App shortcuts such as **Ctrl+S** also work while the find bar has focus. **Ctrl+click** opens a link. Relative links resolve `..` and `%20`, ignore `#section` and `?query`, and do not open files above the workspace folder. Web links with spaces or quotes are percent-encoded before they go to the browser. **Ctrl+K** wraps the selection as a link and selects the address for typing. **Settings** (Edit menu, **Ctrl+,**) is a dialog with a Light/Dark/System theme, accent swatches, font pickers that preview each font, steppers and toggles; on a short window its rows scroll with the mouse wheel between a fixed title and footer. **Edit > Keyboard shortcuts** remaps a command by clicking it and pressing the new keys. Drag the dividers between split panes to resize them, or drag a tab to any pane edge to split there. **File > Open recent folder** reopens earlier workspaces.

**Ctrl+G** goes to a line, **Word count** (View menu) counts words with a letter or digit in the selection or the whole file (very large texts are counted in the background), **Ctrl+Backspace** and **Ctrl+Delete** delete a word and stop at line breaks, and **File > Export as HTML** writes `name.html` beside the Markdown file; if that file already exists, the export stops and tells you. A failed export leaves no empty file. Other shortcuts: **Ctrl+O** opens a workspace, **Ctrl+P** or **Ctrl+Shift+L** opens files, **Ctrl+Shift+P** lists commands, **F11** enters focus mode and **Esc** exits.

The session (tabs, splits, panel sizes, recent folders, window position and size) is saved a few seconds after each change, so a crash loses almost nothing. The normal window size is kept while the window is maximized, minimized or in focus mode. If `session.toml` cannot be written at quit (for example, the folder is read-only), the app shows the error and stays open; quit again to close without saving the session. A `session.toml` that does not parse is not restored: the app reports it and keeps a copy as `session.toml.bad`.

The editor includes inline preview, clickable tasks, Unicode and composed-input handling, operation-based undo (typing undoes one word at a time; keeps the newest 50 MB of changes; set `undo_limit_mb` in `settings.toml` to change it), tabs and nested splits, tab dragging, a folder tree, a collapsible outline, fuzzy navigation, file find/replace and workspace search. Pipe tables are drawn as a grid (monospace, aligned columns, bold header); the row holding the cursor shows its source so you can edit it. Autosave runs after a 700 ms pause; **Ctrl+S** saves immediately. Saving uses atomic replacement and checks for external changes. **Load disk version** is refused while a save is running; use it again when the save is done. Changes made outside the app (folder tree, quick open, open files) are applied about 250 ms after the file system becomes quiet, and at most 2 s later. When a conflict appears, **Ctrl+S** keeps your edits and **Ctrl+R** loads the external version; both commands can be remapped.

`settings.toml` and `session.toml` are created beside the executable. Keep the program in a writable folder. Settings are human-editable TOML and reload when changed. `max_width = 0` means unlimited line width; if the key is missing, the default 920 px is used. If `settings.toml` is deleted while the app runs, the current settings stay and the next settings change creates the file again. If `settings.toml` has an error, the app uses defaults, shows the error in the status bar and does not overwrite the file until you fix it. A file that is deleted outside the app while open is written again on the next save, so your edits are kept. Session state restores the workspace, tabs, splits and cursors, including files saved outside the workspace. Unsaved drafts ask to be saved or discarded on close. Markdown files are the only document storage. Open file, drag and drop and the command-line argument open only Markdown files (`.md`, `.markdown`, `.mdown`, `.mkd`). Opening a file that is inside the current workspace keeps the workspace and its tabs, and a file that is already open keeps its cursor and scroll position. New file, New folder and Rename refuse names that Windows cannot use (`< > : " | ? *`, control characters, a trailing dot or space, and reserved names such as `con` or `nul`). Rename is refused while an affected file has unsaved edits or is being saved.

## Build and check

Install stable Rust and Visual Studio C++ Build Tools, then run:

```powershell
./build.ps1 -Test -Benchmark
```

This workspace has a project-local Rust toolchain under `.tools`; the build script detects it. Rust is not needed to run the executable.

Local CI: run `git config core.hooksPath .githooks` once per clone. Then each `git push` runs the full check first and stops the push if a test, the build or the performance gate fails. The push is also stopped if there are uncommitted changes, so the check tests what you push. On Windows the hook runs `build.ps1 -Test -Benchmark`; on macOS and Linux it runs `cargo test`, a type-check for the Windows target and the performance gate.

The unit tests cover Unicode and line endings, undo and saved-state tracking, list continuation, parsing and incremental indexes, byte order marks, editor layout of CRLF and separator characters, shortcut remapping, storage boundaries, split layout, search (case-insensitive by default), menus and config. A hidden native-window test exercises composition events, tab moves, autosave, external-change conflicts, folder-tree updates and session restore against isolated temporary files. It never opens the user's settings or documents.

The release benchmark uses a 1 MiB and a 100 MiB multi-line fixture and a 10 MiB single-line fixture, at 1100x760 and 2560x1440. The fixture text does not repeat. Each case includes a full block index and measures 400 warmed edit and 400 warmed scroll samples through viewport parsing, shaping, CPU rasterization and framebuffer copy. Each edit types a new letter, so the changed text is parsed and shaped again. `performance-results.json` records the edit p50, p99 and max, and the scroll p99 and max. The gate fails if the edit p99 is 5 ms or more, the edit max is 20 ms or more, the scroll p99 is at or above the 60 Hz budget (16.7 ms), or the scroll max is 66.7 ms or more. OS presentation, background scanning, display latency and truly cold disk caches are outside that benchmark.

`mdmaki --measure-startup` presents a native first frame, prints process-internal startup timing and exits. Idle uses an event-driven wait loop, with no animation or continuous redraw timer.

## Implementation limits

Tables ignore the `:--:` alignment markers, are drawn only when the whole grid fits the pane width (wider ones stay as source) and pad by character count, so wide CJK text may misalign. Preview is bounded to physical lines and to chunks of 256 to 512 characters; a long line is cut after a space where possible, so a row in a very long line can end early there, and Markdown at the start of a later chunk can be drawn as a new block. Code fences inside list items indented 4 or more spaces, or inside `>` quotes, are not tracked as code. Inline formatting crossing those boundaries and Setext headings do not have complete CommonMark styling; the original source stays intact. Fenced code state and ATX headings are indexed across the document. Large-file processing measurements are machine-specific and do not certify every possible document or frame.

The platform module includes macOS paths and Cmd shortcuts, but this build has only been compiled and tested on Windows. Actual Japanese/Chinese/Korean OS input-method interaction still needs manual validation; automated tests cover preedit/commit handling. Images, math, PDF export, sync and the other excluded v1 features are omitted.
