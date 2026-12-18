//! Per-document state: one [`Tab`] per open file.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::save::SaveJob;
use crate::text::document::Document;
use crate::view::editor::EditorView;

/// Stable identity of a tab (survives reordering and closing others).
pub type TabId = u64;

pub struct Tab {
    pub id: TabId,
    pub doc: Document,
    /// Scroll, caret and selection of this document.
    pub editor: EditorView,
    /// The running save of this document (at most one).
    pub save: Option<SaveJob>,
    /// The running save was started by the unsaved-changes guard: run its
    /// action on success.
    pub save_then: bool,
    /// When the mapped file was last checked for in-place changes, and
    /// whether the user was already told.
    pub taint_check: (f64, bool),
    /// Number of a new, never-saved document ("untitled 2"); 0 for files.
    pub untitled: u32,
}

pub fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(
        || p.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

impl Tab {
    pub fn new(id: TabId, doc: Document) -> Tab {
        Tab {
            id,
            doc,
            editor: EditorView::new(),
            save: None,
            save_then: false,
            taint_check: (f64::NEG_INFINITY, false),
            untitled: 0,
        }
    }

    /// File name shown on the tab and in the title bar.
    pub fn name(&self) -> String {
        match self.doc.path() {
            Some(p) => file_name(p),
            None if self.untitled > 1 => format!("untitled {}", self.untitled),
            None => "untitled".into(),
        }
    }

    /// Full path (tab tooltip).
    pub fn full_path(&self) -> String {
        self.doc
            .path()
            .map_or_else(|| self.name(), |p| p.display().to_string())
    }

    pub fn dirty(&self) -> bool {
        self.doc.is_dirty()
    }

    /// Closing must wait: unsaved changes, or a save still running (its
    /// result belongs to this document).
    pub fn needs_guard(&self) -> bool {
        self.dirty() || self.save.is_some()
    }

    /// True if this tab shows the file at `canon` (a canonicalized path).
    pub fn is_file(&self, canon: &Path) -> bool {
        self.doc
            .path()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .is_some_and(|p| p == canon)
    }

    pub fn save_percent(&self) -> Option<u64> {
        self.save.as_ref().map(|j| {
            let w = j.written.load(Ordering::Relaxed);
            w.saturating_mul(100)
                .checked_div(j.total)
                .map_or(100, |p| p.min(100))
        })
    }

    pub fn path_buf(&self) -> Option<PathBuf> {
        self.doc.path().map(Path::to_path_buf)
    }
}
