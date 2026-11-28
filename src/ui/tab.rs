use crate::core::{buffer::Document, markdown::BlockIndex, storage::LocalStorage};
use crate::ui::editor::EditorView;
use ropey::Rope;
use std::{path::PathBuf, sync::Arc, time::Instant};

#[derive(Default)]
pub struct Tab {
    pub id: u64,
    pub document: Document,
    pub view: EditorView,
    pub blocks: BlockIndex,
    pub storage: Option<Arc<LocalStorage>>,
    pub path: Option<PathBuf>,
    pub root: Option<PathBuf>,
    pub watcher: Option<notify::RecommendedWatcher>,
    pub loading: bool,
    pub failed: bool,
    pub saving: bool,
    pub edited: Option<Instant>,
    pub external: Option<Rope>,
    pub restore_cursor: Option<usize>,
    pub guard_save: bool,
    pub disk_epoch: u64,
    /// The file name from the note title of an untitled tab. The title and the tab strip
    /// show it, and Save as suggests it. A file gets it only when the tab is saved.
    pub suggested_name: Option<String>,
}
impl Tab {
    pub fn new(id: u64) -> Self {
        Self { id, ..Default::default() }
    }
    pub fn name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .or_else(|| self.suggested_name.clone())
            .unwrap_or_else(|| "Untitled.md".into())
    }
}
