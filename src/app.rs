//! JafteApp: window shell, document tabs, open/close, unsaved-changes guard,
//! find bar, go-to-line, save, status bar.
//!
//! Each open file lives in a [`Tab`] (document, editor view, save job); the
//! app's methods act on the active tab. Modals always concern the active tab
//! and block switching while open.

use std::path::{Path, PathBuf};
use std::time::Duration;

use egui::{Align, Key, Layout, Modifiers, RichText, Ui, ViewportCommand};

use crate::save::{changed_on_disk, resolve_target, SaveJob};
use crate::search::{CountJob, Dir, Query, SearchJob};
use crate::tabs::{file_name, Tab, TabId};
use crate::text::document::Document;
use crate::text::text::LineLookup;
use crate::ui::find_bar::{FindAction, FindBar};
use crate::ui::goto_line::{GotoAction, GotoLine};
use crate::ui::tab_strip::{self, TabAction, TabLabel, TabStrip};
use crate::view::cursor;
use crate::view::editor::EditorView;

/// Longest selection used to prefill the find bar.
const FIND_PREFILL_MAX: u64 = 200;
/// Seconds a transient status message stays.
const FLASH_SECS: f64 = 4.0;
/// Seconds without edits before match counting restarts.
const RECOUNT_DELAY: f64 = 0.3;
/// Poll interval for background jobs.
const POLL: Duration = Duration::from_millis(30);

/// Caret line/column for the status bar, cached per (version, head) so a
/// giant line isn't rescanned every frame.
struct CaretInfo {
    version: u64,
    head: u64,
    line: Option<u64>,
    col: usize,
}

pub struct JafteApp {
    tabs: Vec<Tab>,
    /// Index of the active tab (0 when there are none).
    active: usize,
    next_id: TabId,
    /// How many untitled documents this window has created.
    untitled_seq: u32,
    strip: TabStrip,
    /// Editor shown when no tab is open (keeps the raw-bytes clipboard
    /// between the last closed tab and the next opened one).
    spare: EditorView,
    /// Status-bar message.
    status: Option<String>,
    /// When a transient `status` disappears (`None`: stays until replaced).
    status_until: Option<f64>,
    /// Unsaved-changes modal for this tab (made active), open while `Some`.
    /// Answering it closes the tab.
    guard: Option<TabId>,
    /// ⌘Q / window close: guard the dirty tabs one by one, then close the
    /// window. Cancel stops it.
    quitting: bool,
    /// "File changed on disk" modal for this path; `true` when asked from
    /// the unsaved-changes guard (run its action once saved).
    disk_modal: Option<(PathBuf, bool)>,
    /// "Can't save" modal: the mapped file was rewritten in place, so the
    /// buffer mixes both versions. `true` when asked from the guard.
    taint_modal: Option<bool>,
    allow_close: bool,
    title: String,

    find: FindBar,
    /// Running search of the active tab: (job, document version it
    /// searches, direction). Cancelled on switching tabs.
    search: Option<(SearchJob, u64, Dir)>,
    /// Match count of the active tab: (job, document version it counts).
    count: Option<(CountJob, u64)>,
    /// Last seen document version and when it changed (recount debounce).
    seen_version: (u64, f64),

    goto: GotoLine,
    caret: Option<CaretInfo>,
    /// Widget focused at the end of the last frame (egui drops focus on Esc
    /// before the app sees the key).
    last_focus: Option<egui::Id>,
    /// Files to open, waiting for any dialog to close.
    pending_open: Vec<PathBuf>,
}

/// `1234567` → `1,234,567`.
fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn human_size(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.0} {}", UNITS[u])
    }
}

impl JafteApp {
    /// Opens each of `paths` in a tab (the last one active).
    pub fn new(cc: &eframe::CreationContext, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        crate::fonts::install(&cc.egui_ctx);
        let mut app = JafteApp {
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            untitled_seq: 0,
            strip: TabStrip::new(),
            spare: EditorView::new(),
            status: None,
            status_until: None,
            guard: None,
            quitting: false,
            disk_modal: None,
            taint_modal: None,
            allow_close: false,
            title: String::new(),
            find: FindBar::new(),
            search: None,
            count: None,
            seen_version: (0, 0.0),
            goto: GotoLine::new(),
            caret: None,
            last_focus: None,
            pending_open: Vec::new(),
        };
        for p in paths {
            app.open_now(&p);
        }
        app
    }

    // ---- accessors (the active tab) --------------------------------------

    pub fn document(&self) -> Option<&Document> {
        self.tab().map(|t| &t.doc)
    }

    pub fn editor(&self) -> &EditorView {
        self.tab().map_or(&self.spare, |t| &t.editor)
    }

    pub fn editor_mut(&mut self) -> &mut EditorView {
        match self.tabs.get_mut(self.active) {
            Some(t) => &mut t.editor,
            None => &mut self.spare,
        }
    }

    /// All open tabs, in strip order.
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    /// Index of the active tab (meaningless without tabs).
    pub fn active_tab(&self) -> usize {
        self.active
    }

    /// Activates the tab at `i` (ignored while a dialog is open).
    pub fn activate_tab(&mut self, i: usize) {
        if !self.modal_open() && i < self.tabs.len() && i != self.active {
            self.set_active(i);
        }
    }

    pub fn status(&self) -> Option<&str> {
        self.status.as_deref()
    }

    pub fn find_bar(&self) -> &FindBar {
        &self.find
    }

    pub fn goto_line(&self) -> &GotoLine {
        &self.goto
    }

    /// True while a save of the active tab runs.
    pub fn is_saving(&self) -> bool {
        self.tab().is_some_and(|t| t.save.is_some())
    }

    /// The status-bar text right of the message: `Ln …, Col …`, size,
    /// lines / indexing, encoding, line ending.
    pub fn status_fields(&self) -> Vec<String> {
        let Some(doc) = self.document() else {
            return Vec::new();
        };
        let text = doc.text();
        let mut v = Vec::with_capacity(5);
        v.push(match &self.caret {
            Some(c) => match c.line {
                Some(l) => format!("Ln {}, Col {}", group(l + 1), group(c.col as u64 + 1)),
                None => format!("Ln …, Col {}", group(c.col as u64 + 1)),
            },
            None => "Ln …".into(),
        });
        v.push(human_size(text.len()));
        v.push(match text.line_count() {
            Some(1) => "1 line".into(),
            Some(n) => format!("{} lines", group(n)),
            None => format!("indexing {}%", (text.index_progress() * 100.0) as u32),
        });
        v.push("UTF-8".into());
        // The line ending is free to look up once the index is complete
        // (before that it could scan a giant first line).
        if text.index_progress() >= 1.0 {
            v.push(if doc.eol() == b"\r\n" { "CRLF" } else { "LF" }.into());
        }
        v
    }

    fn tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    fn tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    fn index_of(&self, id: TabId) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn modal_open(&self) -> bool {
        self.guard.is_some() || self.disk_modal.is_some() || self.taint_modal.is_some()
    }

    /// Refuses to save a buffer whose mapped file was rewritten in place
    /// (see [`Document::orig_changed`]): opens the explanation instead.
    /// `then`: asked from the unsaved-changes guard.
    fn refuse_tainted(&mut self, then: bool) -> bool {
        if self.document().is_some_and(Document::orig_changed) {
            self.taint_modal = Some(then);
            true
        } else {
            false
        }
    }

    /// Notices an in-place rewrite of the active tab's mapped file early (at
    /// most once a second; one `fstat`), so the user learns before editing
    /// further.
    fn check_taint(&mut self, now: f64) {
        let Some(t) = self.tab_mut() else { return };
        if t.taint_check.1 || now - t.taint_check.0 < 1.0 {
            return;
        }
        t.taint_check.0 = now;
        if t.doc.orig_changed() {
            t.taint_check.1 = true;
            self.sticky(
                "the file was rewritten by another program while open: \
                 reload it before editing (edits can't be saved faithfully)",
            );
        }
    }

    /// A transient status message.
    fn flash(&mut self, now: f64, msg: impl Into<String>) {
        self.status = Some(msg.into());
        self.status_until = Some(now + FLASH_SECS);
    }

    /// A status message that stays until replaced (errors).
    fn sticky(&mut self, msg: impl Into<String>) {
        self.status = Some(msg.into());
        self.status_until = None;
    }

    // ---- tabs ------------------------------------------------------------

    /// Opens `path` in a new tab, or switches to its tab if already open.
    pub fn request_open(&mut self, path: PathBuf) {
        self.open_now(&path);
    }

    /// ⌘N / File > New: an empty, never-saved document in a new tab. The
    /// first save asks where to put it.
    pub fn new_tab(&mut self) {
        let clip = self.editor_mut().clip.take();
        let mut tab = Tab::new(self.next_id, Document::empty());
        self.next_id += 1;
        self.untitled_seq += 1;
        tab.untitled = self.untitled_seq;
        tab.editor.clip = clip;
        self.tabs.push(tab);
        self.set_active(self.tabs.len() - 1);
        self.status = None;
    }

    fn open_now(&mut self, path: &Path) {
        if let Ok(canon) = std::fs::canonicalize(path) {
            if let Some(i) = self.tabs.iter().position(|t| t.is_file(&canon)) {
                if i != self.active {
                    self.set_active(i);
                }
                self.strip.reveal_active();
                return;
            }
        }
        match Document::open(path) {
            Ok(doc) => {
                // Keep the raw-bytes clipboard so text can move between files.
                let clip = self.editor_mut().clip.take();
                let mut tab = Tab::new(self.next_id, doc);
                self.next_id += 1;
                tab.editor.clip = clip;
                self.tabs.push(tab);
                self.set_active(self.tabs.len() - 1);
                self.status = None;
            }
            Err(e) => self.sticky(format!("cannot open {}: {e}", path.display())),
        }
    }

    /// Makes tab `i` active and resets the state that belongs to the shown
    /// document (search, count, caret cache, pending go-to-line).
    fn set_active(&mut self, i: usize) {
        let clip = self.editor_mut().clip.take();
        self.active = i;
        let ed = self.editor_mut();
        ed.clip = clip.or(ed.clip.take());
        self.reset_view_state();
        self.strip.reveal_active();
    }

    fn reset_view_state(&mut self) {
        // Dropping the jobs cancels them.
        self.search = None;
        self.count = None;
        self.caret = None;
        self.seen_version = (u64::MAX, 0.0);
        self.goto.set_pending(None);
        self.goto.info.clear();
        self.find.info.clear();
    }

    /// Closes tab `i` now, unsaved changes or not.
    fn remove_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let mut tab = self.tabs.remove(i);
        if i < self.active {
            self.active -= 1;
        } else if i == self.active {
            let clip = tab.editor.clip.take();
            // The right neighbour takes its place (else the left one).
            self.active = i.min(self.tabs.len().saturating_sub(1));
            let ed = self.editor_mut();
            ed.clip = clip.or(ed.clip.take());
            self.reset_view_state();
            self.strip.reveal_active();
        }
    }

    /// Close button, middle click, ⌘W: closes tab `i`, asking first if it
    /// has unsaved changes. A tab whose save is running stays open.
    fn request_close(&mut self, i: usize, now: f64) {
        let Some(t) = self.tabs.get(i) else { return };
        if t.save.is_some() {
            let msg = format!("{} is still saving: close it once saved", t.name());
            self.flash(now, msg);
            return;
        }
        if t.dirty() {
            let id = t.id;
            if i != self.active {
                self.set_active(i);
            }
            self.guard = Some(id);
        } else {
            self.remove_tab(i);
        }
    }

    /// ⌘W / File > Close Tab: the active tab, or the window when empty.
    fn close_command(&mut self, ctx: &egui::Context, now: f64) {
        if self.tabs.is_empty() {
            self.quit(ctx);
        } else {
            self.request_close(self.active, now);
        }
    }

    /// Next (`+1`) / previous (`-1`) tab, wrapping around.
    fn cycle(&mut self, step: isize) {
        let n = self.tabs.len();
        if n > 1 {
            let i = (self.active as isize + step).rem_euclid(n as isize) as usize;
            self.set_active(i);
        }
    }

    fn tab_action(&mut self, act: TabAction, now: f64) {
        match act {
            TabAction::Activate(i) => self.activate_tab(i),
            TabAction::Close(i) => self.request_close(i, now),
            TabAction::Move { from, to } => {
                if from < self.tabs.len() && to < self.tabs.len() {
                    let active_id = self.tab().map(|t| t.id);
                    let t = self.tabs.remove(from);
                    self.tabs.insert(to, t);
                    if let Some(i) = active_id.and_then(|id| self.index_of(id)) {
                        self.active = i;
                    }
                }
            }
        }
    }

    fn tab_strip(&mut self, ui: &mut Ui, now: f64) {
        if self.tabs.is_empty() {
            return;
        }
        let labels: Vec<TabLabel> = self
            .tabs
            .iter()
            .map(|t| TabLabel {
                id: t.id,
                name: t.name(),
                tooltip: t.full_path(),
                dirty: t.dirty(),
            })
            .collect();
        let active = self.active;
        let strip = &mut self.strip;
        let act = egui::Panel::top("jafte_tabs")
            .frame(egui::Frame::NONE)
            .exact_size(tab_strip::HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .show(ui, |ui| strip.show(ui, &labels, active))
            .inner;
        if let Some(act) = act {
            if !self.modal_open() {
                self.tab_action(act, now);
                ui.ctx().request_repaint();
            }
        }
    }

    // ---- close / quit ----------------------------------------------------

    /// The guard was answered "Don't Save", or its save finished: close the
    /// tab, and go on quitting if that's what we're doing.
    fn run_pending(&mut self, ctx: &egui::Context, id: TabId) {
        if let Some(i) = self.index_of(id) {
            self.remove_tab(i);
        }
        if self.quitting {
            self.continue_quit(ctx);
        }
    }

    /// The guard was cancelled (or its save failed / was cancelled).
    fn cancel_guard(&mut self) {
        self.guard = None;
        self.quitting = false;
    }

    /// ⌘Q / window close: ask about each tab with unsaved changes, then
    /// close the window.
    fn quit(&mut self, ctx: &egui::Context) {
        if self.guard.is_some() {
            return;
        }
        self.quitting = true;
        self.continue_quit(ctx);
    }

    fn continue_quit(&mut self, ctx: &egui::Context) {
        match self.tabs.iter().position(Tab::needs_guard) {
            Some(i) => {
                if i != self.active {
                    self.set_active(i);
                }
                self.guard = Some(self.tabs[i].id);
            }
            None => {
                self.quitting = false;
                self.allow_close = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
        }
    }

    fn update_title(&mut self, ctx: &egui::Context) {
        let t = match self.tab() {
            Some(t) => {
                let dot = if t.dirty() { "• " } else { "" };
                format!("{dot}{} — jafte", t.name())
            }
            None => "jafte".into(),
        };
        if t != self.title {
            ctx.send_viewport_cmd(ViewportCommand::Title(t.clone()));
            self.title = t;
        }
    }

    // ---- save ------------------------------------------------------------

    /// ⌘O / File > Open…: pick any files.
    fn open_dialog(&mut self) {
        let mut dlg = rfd::FileDialog::new();
        if let Some(dir) = self.document().and_then(|d| d.path()).and_then(Path::parent) {
            dlg = dlg.set_directory(dir);
        }
        if let Some(ps) = dlg.pick_files() {
            for p in ps {
                self.open_now(&p);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn menu_command(&mut self, cmd: crate::macos::MenuCommand, ctx: &egui::Context, now: f64) {
        use crate::macos::MenuCommand as M;
        if self.modal_open() && cmd != M::Quit {
            return;
        }
        match cmd {
            M::New => self.new_tab(),
            M::Open => self.open_dialog(),
            M::Save => self.save(now),
            M::SaveAs => {
                if !self.tabs.is_empty() {
                    self.save_as_dialog(now);
                }
            }
            M::Close => self.close_command(ctx, now),
            M::NextTab => self.cycle(1),
            M::PrevTab => self.cycle(-1),
            M::Quit => self.quit(ctx),
        }
    }

    /// ⌘S: save to the document's path (Save As if it has none), asking
    /// first if the file changed on disk since it was opened or saved.
    pub fn save(&mut self, now: f64) {
        if self.is_saving() {
            self.flash(now, "already saving");
            return;
        }
        if self.refuse_tainted(false) {
            return;
        }
        let Some(doc) = self.document() else { return };
        let Some(path) = doc.path().map(Path::to_path_buf) else {
            self.save_as_dialog(now);
            return;
        };
        if doc.stamp().is_some_and(|s| changed_on_disk(&path, s)) {
            self.disk_modal = Some((path, false));
            return;
        }
        self.start_save(path, false);
    }

    /// Save As to `path` (symlinks resolved to their target).
    pub fn save_as(&mut self, path: PathBuf, now: f64) {
        if self.is_saving() {
            self.flash(now, "already saving");
            return;
        }
        self.start_save(resolve_target(&path), false);
    }

    /// Asks for a path and saves there.
    fn save_as_dialog(&mut self, now: f64) {
        self.save_as_dialog_then(now, false);
    }

    /// `then`: run the guard's action once saved (the guard is cancelled if
    /// the dialog is).
    fn save_as_dialog_then(&mut self, now: f64, then: bool) {
        if self.is_saving() {
            self.flash(now, "already saving");
            return;
        }
        if self.refuse_tainted(then) {
            return;
        }
        let mut dlg = rfd::FileDialog::new();
        if let Some(p) = self.document().and_then(|d| d.path()) {
            if let Some(dir) = p.parent() {
                dlg = dlg.set_directory(dir);
            }
            dlg = dlg.set_file_name(file_name(p));
        } else {
            dlg = dlg.set_file_name("untitled.txt");
        }
        match dlg.save_file() {
            Some(p) => self.start_save(resolve_target(&p), then),
            None if then => self.cancel_guard(),
            None => {}
        }
    }

    fn start_save(&mut self, path: PathBuf, then: bool) {
        // Last gate for every save path (⌘S, Save As, guard, Overwrite).
        if self.refuse_tainted(then) {
            return;
        }
        let Some(t) = self.tab_mut() else { return };
        t.save = Some(SaveJob::spawn(&t.doc, path));
        t.save_then = then;
    }

    /// Polls the saves of all tabs: one finishing in a background tab marks
    /// that tab clean.
    fn poll_saves(&mut self, ctx: &egui::Context, now: f64) {
        // Outcome of a save started by the guard: true = saved.
        let mut guard_save = None;
        let mut msgs = Vec::new();
        for t in &mut self.tabs {
            let Some(job) = &t.save else { continue };
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(Ok(stamp)) => {
                    let job = t.save.take().expect("job");
                    t.doc.mark_saved(job.version, job.path.clone(), stamp);
                    msgs.push(Ok(format!("saved {}", file_name(&job.path))));
                    if std::mem::take(&mut t.save_then) {
                        guard_save = Some(true);
                    }
                    ctx.request_repaint();
                }
                Some(Err(e)) => {
                    let job = t.save.take().expect("job");
                    msgs.push(Err(format!("save failed: {}: {e}", job.path.display())));
                    if std::mem::take(&mut t.save_then) {
                        guard_save = Some(false);
                    }
                    ctx.request_repaint();
                }
            }
        }
        for m in msgs {
            match m {
                Ok(m) => self.flash(now, m),
                Err(m) => self.sticky(m),
            }
        }
        match guard_save {
            Some(true) => {
                if let Some(id) = self.guard.take() {
                    self.run_pending(ctx, id);
                }
            }
            Some(false) => self.cancel_guard(),
            None => {}
        }
    }

    fn disk_modal(&mut self, ctx: &egui::Context, now: f64) {
        let Some((path, then)) = self.disk_modal.clone() else {
            return;
        };
        ctx.memory_mut(|m| m.surrender_focus(EditorView::id()));
        let mut choice = None;
        let resp = egui::Modal::new(egui::Id::unique("jafte_disk_changed")).show(ctx, |ui| {
            ui.set_width(340.0);
            ui.label(RichText::new("File changed on disk").strong());
            ui.label(format!(
                "“{}” was changed by another program since it was opened.",
                file_name(&path)
            ));
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Overwrite").clicked() {
                    choice = Some(1);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(2);
                }
                if ui.button("Save As…").clicked() {
                    choice = Some(0);
                }
            });
        });
        if resp.should_close() && choice.is_none() {
            choice = Some(2);
        }
        match choice {
            Some(0) => {
                self.disk_modal = None;
                self.save_as_dialog_then(now, then);
            }
            Some(1) => {
                self.disk_modal = None;
                self.start_save(path, then);
            }
            Some(_) => {
                self.disk_modal = None;
                if then {
                    self.cancel_guard();
                }
            }
            None => {}
        }
    }

    /// Reloads the active tab from disk, dropping its edits.
    fn reload_active(&mut self) {
        let Some(t) = self.tab_mut() else { return };
        match t.path_buf() {
            Some(p) => match Document::open(&p) {
                Ok(doc) => {
                    let clip = t.editor.clip.take();
                    let id = t.id;
                    *t = Tab::new(id, doc);
                    t.editor.clip = clip;
                }
                Err(e) => {
                    self.sticky(format!("cannot open {}: {e}", p.display()));
                    return;
                }
            },
            None => t.doc = Document::empty(),
        }
        self.status = None;
        self.reset_view_state();
    }

    /// The mapped file was rewritten in place: the buffer can't be saved.
    fn taint_modal(&mut self, ctx: &egui::Context) {
        let Some(then) = self.taint_modal else { return };
        ctx.memory_mut(|m| m.surrender_focus(EditorView::id()));
        let name = self
            .document()
            .and_then(|d| d.path())
            .map_or_else(|| "this document".into(), file_name);
        let mut choice = None;
        let resp = egui::Modal::new(egui::Id::unique("jafte_tainted")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(RichText::new("Can't save: file rewritten while open").strong());
            ui.label(
                "Another program rewrote the file jafte opened, in place. The \
                 parts you didn't edit now show that program's bytes, so \
                 saving would write a mix of both versions.",
            );
            ui.label(format!(
                "Reload “{name}” from disk (your edits are discarded), or \
                 cancel and copy what you need first."
            ));
            ui.add_space(8.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    choice = Some(1);
                }
                if ui.button("Reload").clicked() {
                    choice = Some(0);
                }
            });
        });
        if resp.should_close() && choice.is_none() {
            choice = Some(1);
        }
        match choice {
            Some(0) => {
                self.taint_modal = None;
                self.cancel_guard();
                self.reload_active();
            }
            Some(_) => {
                self.taint_modal = None;
                if then {
                    self.cancel_guard();
                }
            }
            None => {}
        }
    }

    fn guard_modal(&mut self, ctx: &egui::Context, now: f64) {
        // The changed-on-disk question asked from "Save" comes first.
        let Some(id) = self.guard else { return };
        if self.disk_modal.is_some() || self.taint_modal.is_some() {
            return;
        }
        let Some(i) = self.index_of(id) else {
            // The tab is gone already.
            self.guard = None;
            if self.quitting {
                self.continue_quit(ctx);
            }
            return;
        };
        if i != self.active {
            self.set_active(i);
        }
        let t = &self.tabs[i];
        // Nothing left to lose (e.g. a save that was already running when
        // the guard opened has finished): go ahead without asking.
        if !t.needs_guard() {
            self.guard = None;
            self.run_pending(ctx, id);
            return;
        }
        ctx.memory_mut(|m| m.surrender_focus(EditorView::id()));
        let name = t.name();
        let saving = t.save_percent();
        let mut choice = None;
        let resp = egui::Modal::new(egui::Id::unique("jafte_unsaved")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.label(RichText::new(format!("Save changes to “{name}”?")).strong());
            ui.label("Your changes will be lost if you don't save them.");
            ui.add_space(8.0);
            if let Some(pct) = saving {
                ui.label(format!("Saving… {pct}%"));
                return;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Save").clicked() {
                    choice = Some(0);
                }
                if ui.button("Cancel").clicked() {
                    choice = Some(2);
                }
                if ui.button("Don't Save").clicked() {
                    choice = Some(1);
                }
            });
        });
        if saving.is_none() && resp.should_close() && choice.is_none() {
            choice = Some(2);
        }
        match choice {
            Some(0) => {
                let t = &self.tabs[i];
                let (path, stamp) = (t.path_buf(), t.doc.stamp());
                if self.refuse_tainted(true) {
                    return;
                }
                match path {
                    Some(path) => {
                        // Same check as ⌘S: never overwrite another
                        // program's changes without asking.
                        if stamp.is_some_and(|s| changed_on_disk(&path, s)) {
                            self.disk_modal = Some((path, true));
                        } else {
                            self.start_save(path, true);
                        }
                    }
                    None => self.save_as_dialog_then(now, true),
                }
            }
            Some(1) => {
                self.guard = None;
                self.run_pending(ctx, id);
            }
            Some(_) => self.cancel_guard(),
            None => {}
        }
    }

    // ---- find ------------------------------------------------------------

    fn query(&self) -> Option<Query> {
        (!self.find.query.is_empty()).then(|| Query {
            needle: self.find.query.as_bytes().to_vec(),
            case_sensitive: self.find.case_sensitive,
        })
    }

    /// ⌘F: open the bar, prefilled with a short single-line selection.
    fn open_find(&mut self) {
        let prefill = self.tab().and_then(|t| {
            let r = t.editor.sel.range();
            if r.is_empty() || r.end - r.start > FIND_PREFILL_MAX {
                return None;
            }
            let mut buf = Vec::new();
            t.doc.text().read(r, &mut buf);
            if buf.contains(&b'\n') {
                return None;
            }
            String::from_utf8(buf).ok()
        });
        if self.find.open_with(prefill) {
            self.find_changed();
        } else if self.count.is_none() {
            self.start_count();
        }
    }

    /// Searches from the caret: forward from the selection end, backward
    /// from its start. Replaces (cancels) a running search.
    fn find_step(&mut self, dir: Dir) {
        let r = self.editor().sel.range();
        let from = match dir {
            Dir::Forward => r.end,
            Dir::Backward => r.start,
        };
        self.start_search(from, dir);
    }

    /// The query changed: search again from the selection start (so the
    /// current match stays if it still matches) and recount.
    fn find_changed(&mut self) {
        let from = self.editor().sel.range().start;
        self.start_search(from, Dir::Forward);
        self.start_count();
    }

    fn start_search(&mut self, from: u64, dir: Dir) {
        self.search = None;
        let (Some(doc), Some(q)) = (self.document(), self.query()) else {
            return;
        };
        let job = SearchJob::spawn(doc.text().clone(), q, from, dir);
        self.search = Some((job, doc.version(), dir));
    }

    fn start_count(&mut self) {
        self.count = None;
        let (Some(doc), Some(q)) = (self.document(), self.query()) else {
            return;
        };
        self.count = Some((CountJob::spawn(doc.text().clone(), q), doc.version()));
    }

    fn poll_find(&mut self, ctx: &egui::Context, now: f64) {
        let Some(version) = self.document().map(Document::version) else {
            return;
        };
        if let Some((job, v, dir)) = &self.search {
            match job.poll() {
                None => ctx.request_repaint_after(POLL),
                Some(r) => {
                    let (v, dir) = (*v, *dir);
                    self.search = None;
                    if v != version {
                        // Edited meanwhile: the offsets are stale.
                        self.find_step(dir);
                        ctx.request_repaint_after(POLL);
                    } else {
                        match r {
                            Some(range) => self.editor_mut().select(range),
                            None => {
                                // Don't leave an old match selected as if it
                                // were current (⌘F would also prefill it
                                // over the query).
                                let ed = self.editor_mut();
                                let at = ed.sel.range().start;
                                ed.sel = cursor::Selection::caret(at);
                                self.flash(now, "no matches");
                            }
                        }
                        ctx.request_repaint();
                    }
                }
            }
        }

        if !self.find.open || self.find.query.is_empty() {
            self.count = None;
            self.find.info.clear();
            return;
        }
        let stale = self.count.as_ref().is_none_or(|(_, v)| *v != version);
        if stale {
            let wait = self.seen_version.1 + RECOUNT_DELAY - now;
            if wait <= 0.0 || self.count.is_none() {
                self.start_count();
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(wait));
            }
        }
        if let Some((job, _)) = &self.count {
            self.find.info = match job.poll() {
                None => {
                    ctx.request_repaint_after(POLL);
                    "counting…".into()
                }
                Some(Some(0)) => "0 matches".into(),
                Some(Some(1)) => "1 match".into(),
                Some(Some(n)) => format!("{} matches", group(n)),
                Some(None) => String::new(),
            };
        }
    }

    // ---- go to line ------------------------------------------------------

    /// Resolves a pending go-to-line; retried every frame while indexing.
    fn poll_goto(&mut self, ctx: &egui::Context) {
        let Some(n) = self.goto.pending() else { return };
        let Some(t) = self.tabs.get_mut(self.active) else {
            return;
        };
        let text = t.doc.text();
        let off = match text.offset_of_line(n - 1) {
            LineLookup::Found(off) => off,
            LineLookup::PastEnd => text.line_start(text.len()),
            LineLookup::Pending => {
                self.goto.info = format!("indexing… {}%", (text.index_progress() * 100.0) as u32);
                ctx.request_repaint_after(Duration::from_millis(16));
                return;
            }
        };
        t.editor.select(off..off);
        self.goto.close(ctx);
        ctx.request_repaint();
    }

    fn update_caret(&mut self, ctx: &egui::Context) {
        let Some(t) = self.tabs.get(self.active) else {
            return;
        };
        let doc = &t.doc;
        let (version, head) = (doc.version(), t.editor.sel.head);
        match &mut self.caret {
            Some(c) if c.version == version && c.head == head => {
                if c.line.is_none() {
                    c.line = doc.text().line_of_offset(head);
                }
            }
            _ => {
                let text = doc.text();
                self.caret = Some(CaretInfo {
                    version,
                    head,
                    line: text.line_of_offset(head),
                    col: cursor::col_of(text, head),
                });
                // The status bar was laid out before the editor moved the
                // caret: show the new position on the next frame.
                ctx.request_repaint();
            }
        }
    }

    // ---- shortcuts -------------------------------------------------------

    fn shortcuts(&mut self, ctx: &egui::Context, now: f64) {
        if self.modal_open() {
            return;
        }
        let key = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        let cmd_shift = Modifiers::COMMAND | Modifiers::SHIFT;
        let has_doc = !self.tabs.is_empty();
        if key(cmd_shift, Key::S) {
            if has_doc {
                self.save_as_dialog(now);
            }
        } else if key(Modifiers::COMMAND, Key::S) {
            self.save(now);
        }
        if key(Modifiers::COMMAND, Key::N) {
            self.new_tab();
        }
        if key(Modifiers::COMMAND, Key::W) {
            self.close_command(ctx, now);
        }
        // Tabs: ⌃Tab / ⌃⇧Tab, ⇧⌘] / ⇧⌘[ (the shifted keys may arrive as
        // braces), ⌘1…⌘8, ⌘9 = last.
        let ctrl_shift = Modifiers::CTRL | Modifiers::SHIFT;
        if key(ctrl_shift, Key::Tab) {
            self.cycle(-1);
        } else if key(Modifiers::CTRL, Key::Tab) {
            self.cycle(1);
        }
        if key(cmd_shift, Key::CloseBracket) || key(cmd_shift, Key::CloseCurlyBracket) {
            self.cycle(1);
        }
        if key(cmd_shift, Key::OpenBracket) || key(cmd_shift, Key::OpenCurlyBracket) {
            self.cycle(-1);
        }
        const NUMS: [Key; 9] = [
            Key::Num1,
            Key::Num2,
            Key::Num3,
            Key::Num4,
            Key::Num5,
            Key::Num6,
            Key::Num7,
            Key::Num8,
            Key::Num9,
        ];
        for (n, k) in NUMS.into_iter().enumerate() {
            if key(Modifiers::COMMAND, k) && has_doc {
                let i = if n == 8 { self.tabs.len() - 1 } else { n };
                self.activate_tab(i);
            }
        }
        if key(Modifiers::COMMAND, Key::F) && has_doc {
            self.open_find();
        }
        if key(cmd_shift, Key::G) {
            self.find_step(Dir::Backward);
        } else if key(Modifiers::COMMAND, Key::G) {
            self.find_step(Dir::Forward);
        }
        if key(Modifiers::COMMAND, Key::L) && has_doc {
            self.goto.open();
        }
        // Esc closes the bar being typed in (else the find bar, then
        // go-to-line). egui drops text-field focus on Esc before the bars
        // see the key, so use last frame's focus and handle it here.
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            let in_goto = self.last_focus == Some(GotoLine::field_id());
            if self.goto.open && (in_goto || !self.find.open) {
                self.goto.close(ctx);
            } else if self.find.open {
                self.find.close(ctx);
                self.search = None;
                self.count = None;
            }
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let msg = if self.search.is_some() {
            "searching…".to_string()
        } else if let Some(p) = self.tab().and_then(Tab::save_percent) {
            format!("saving… {p}%")
        } else {
            self.status.clone().unwrap_or_default()
        };
        let fields = self.status_fields();
        egui::Panel::bottom("jafte_status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(msg);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    for (i, f) in fields.iter().rev().enumerate() {
                        if i > 0 {
                            ui.add_space(12.0);
                        }
                        ui.label(RichText::new(f).weak());
                    }
                });
            });
        });
    }
}

impl eframe::App for JafteApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);

        if let Some(t) = self.status_until {
            if now >= t {
                self.status = None;
                self.status_until = None;
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(t - now));
            }
        }
        if let Some(v) = self.document().map(Document::version) {
            if v != self.seen_version.0 {
                self.seen_version = (v, now);
            }
        }

        // Close request: ask first about each tab with unsaved changes.
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_close
            && self.tabs.iter().any(Tab::needs_guard)
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.quit(&ctx);
        }
        // ⌘Q. winit's default menu (disabled in main.rs) would quit through
        // `terminate:`, which skips the close request and the guard above.
        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Q)) {
            self.quit(&ctx);
        }
        // The menu bar, and files opened from Finder / the Dock.
        #[cfg(target_os = "macos")]
        {
            self.pending_open.extend(crate::macos::take_opened());
            for cmd in crate::macos::take_commands() {
                self.menu_command(cmd, &ctx, now);
            }
        }
        // Drag and drop (any number of files).
        ctx.input(|i| {
            for f in &i.raw.dropped_files {
                let p = f.path();
                if !p.as_os_str().is_empty() {
                    self.pending_open.push(p.to_path_buf());
                }
            }
        });
        if !self.modal_open() && !self.pending_open.is_empty() {
            for p in std::mem::take(&mut self.pending_open) {
                self.open_now(&p);
            }
            ctx.request_repaint();
        }
        // ⌘O.
        if !self.modal_open() && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O)) {
            self.open_dialog();
        }
        self.shortcuts(&ctx, now);
        self.poll_saves(&ctx, now);
        self.poll_goto(&ctx);
        self.poll_find(&ctx, now);

        self.status_bar(ui);
        self.tab_strip(ui, now);
        let has_doc = !self.tabs.is_empty();
        if self.find.open && has_doc {
            let act = egui::Panel::top("jafte_find")
                .show(ui, |ui| self.find.show(ui))
                .inner;
            match act {
                Some(FindAction::Next) => self.find_step(Dir::Forward),
                Some(FindAction::Prev) => self.find_step(Dir::Backward),
                Some(FindAction::Changed) => self.find_changed(),
                Some(FindAction::Close) => {
                    self.search = None;
                    self.count = None;
                }
                None => {}
            }
            if act.is_some() {
                ctx.request_repaint();
            }
        }
        if self.goto.open && has_doc {
            let act = egui::Panel::top("jafte_goto")
                .show(ui, |ui| self.goto.show(ui))
                .inner;
            if let Some(GotoAction::Go(n)) = act {
                self.goto.set_pending(Some(n));
                self.poll_goto(&ctx);
            }
        }
        let editable = !self.modal_open();
        let mut editor_status = None;
        egui::CentralPanel::no_frame().show(ui, |ui| match self.tabs.get_mut(self.active) {
            Some(t) => {
                editor_status = t.editor.show(ui, &mut t.doc, editable).status;
            }
            None => {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Open a file (⌘O), start a new one (⌘N), or drop one here")
                            .size(16.0)
                            .weak(),
                    );
                });
            }
        });
        if let Some(s) = editor_status {
            self.flash(now, s);
        }
        self.update_caret(&ctx);
        self.check_taint(now);
        self.guard_modal(&ctx, now);
        self.disk_modal(&ctx, now);
        self.taint_modal(&ctx);
        self.update_title(&ctx);
        self.last_focus = ctx.memory(|m| m.focused());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_and_size() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(1000), "1,000");
        assert_eq!(group(1234567), "1,234,567");
        assert_eq!(human_size(10), "10 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(1 << 30), "1.0 GB");
        assert_eq!(human_size(200 << 20), "200 MB");
    }
}
