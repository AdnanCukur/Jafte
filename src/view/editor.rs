//! EditorView egui widget: rows, gutter, scrollbar, input.
//!
//! Only visible rows are read and painted. The scroll position is the byte
//! offset of the first row's line start (`top`) plus a sub-row pixel offset,
//! so scrolling never waits on the line index. Each row reads a bounded
//! window of its line (enough bytes for the visible columns, at most about
//! [`MAX_LINE_SCAN`]), so a giant line never stalls a frame.

use std::ops::Range;

use egui::{
    pos2, vec2, Align2, CornerRadius, Event, EventFilter, FontId, Id, Key, Modifiers, Rect, Sense,
    Stroke, Ui,
};

use crate::text::document::Document;
use crate::text::text::Text;
use crate::view::cursor::{self, Selection, MAX_LINE_SCAN};
use crate::view::layout::{
    advance_to_col, byte_at_col_from, char_cols, cols_from, render_slice_from, safe_cut, unit_at,
    TAB_WIDTH,
};

/// Font size of the editor text and gutter.
pub const FONT_SIZE: f32 = 13.0;
/// Largest selection copied to the clipboard.
pub const COPY_CAP: u64 = 64 * 1024 * 1024;

const SCROLLBAR_W: f32 = 12.0;
const MIN_THUMB: f32 = 24.0;
const TEXT_PAD: f32 = 6.0;
const GUTTER_PAD: f32 = 10.0;
/// Caret blink half-period, seconds.
const BLINK: f64 = 0.5;
/// Bytes scanned by ⌥←/⌥→ word jumps.
const WORD_JUMP_SCAN: u64 = 4096;
/// While the line index is still building, a newline search over the
/// original bytes is a plain `memchr` with no index to skip ahead with. On a
/// giant line that is a scan of the whole file inside one frame, so the row
/// builder and the last-page estimate look at most this many bytes until
/// the index is complete.
const UNINDEXED_SCAN: u64 = MAX_LINE_SCAN;
/// Tail bytes read for the last-page estimate before the index completes.
const LAST_PAGE_SCAN: u64 = 64 * 1024;
/// Bytes read at a time while skipping a row to its first visible column.
const SKIP_READ: u64 = 64 * 1024;

#[derive(Default)]
pub struct EditorResponse {
    /// A transient message for the status bar (e.g. copy too large).
    pub status: Option<String>,
}

/// One visible row: a bounded window of one line.
struct Row {
    /// Line start.
    start: u64,
    /// Offset where `bytes` begins: a unit boundary at or just before the
    /// first visible column (or the line end, if the line ends before it).
    bs: u64,
    /// Display column of `bs`: a multiple of the tab width, or one less
    /// when a wide char straddles that tab stop (then `bytes` starts with
    /// it), or anything if `bs` is the line end and `bytes` is empty.
    base_col: usize,
    /// Line content from `bs`, cut at the line end (before `\r\n`/`\n`) when
    /// that lies inside the window.
    bytes: Vec<u8>,
    /// `bs + bytes.len()` is the line end.
    complete: bool,
    /// Rendered columns `h_col ..` of the row.
    shown: String,
    /// Last column of the row (exact if complete, else a lower bound).
    end_col: usize,
}

impl Row {
    fn line_end(&self) -> Option<u64> {
        self.complete.then(|| self.bs + self.bytes.len() as u64)
    }

    /// Where `p` falls relative to this row's window.
    fn col_of(&self, p: u64) -> Place {
        if p < self.bs {
            Place::Left
        } else if p - self.bs > self.bytes.len() as u64 {
            Place::Right
        } else {
            Place::At(cols_from(
                self.base_col,
                &self.bytes[..(p - self.bs) as usize],
            ))
        }
    }

    /// Offset of the boundary nearest display column `col` in this row.
    fn offset_at(&self, text: &Text, col: usize) -> u64 {
        if col < self.base_col {
            return cursor::offset_at_col(text, self.start, col);
        }
        let i = byte_at_col_from(&self.bytes, self.base_col, col);
        if i == self.bytes.len() && !self.complete {
            return cursor::offset_at_col(text, self.start, col);
        }
        self.bs + i as u64
    }

    /// Offset of the unit boundary nearest display column `h_col + dx` (a
    /// click; `dx` in columns, may be fractional or negative): the start or
    /// end of the unit under it, whichever is closer, so a click on the right
    /// half of a wide char or a tab lands after it.
    fn offset_near(&self, text: &Text, h_col: usize, dx: f32) -> u64 {
        let fl = dx.floor();
        let col = if fl < 0.0 {
            h_col.saturating_sub(-fl as usize)
        } else {
            h_col.saturating_add(fl as usize)
        };
        let frac = if fl < 0.0 && col == 0 { 0.0 } else { dx - fl };
        if col >= self.base_col {
            let i = byte_at_col_from(&self.bytes, self.base_col, col);
            if i < self.bytes.len() {
                let s = cols_from(self.base_col, &self.bytes[..i]);
                let (n, w) = unit_at(&self.bytes, i, s);
                return if (col - s) as f32 + frac >= w as f32 / 2.0 {
                    // The canonical boundary at its end (past any
                    // zero-width chars attached to it).
                    let after = self.offset_at(text, s + w);
                    after.max(self.bs + (i + n) as u64)
                } else {
                    self.bs + i as u64
                };
            }
        }
        self.offset_at(text, col + usize::from(frac >= 0.5))
    }
}

enum Place {
    Left,
    At(usize),
    Right,
}

#[derive(PartialEq, Clone, Copy)]
struct RowsKey {
    version: u64,
    len: u64,
    top: u64,
    h_col: usize,
    vis_cols: usize,
    n: usize,
}

struct RowCache {
    key: RowsKey,
    rows: Vec<Row>,
    /// 0-based line of `top`; `None` while the index hasn't reached it.
    top_line: Option<u64>,
    /// Rows stop early because a line's end was not found within
    /// [`UNINDEXED_SCAN`] before the index completed; rebuilt once it has.
    partial: bool,
}

/// Skip checkpoints of the visible rows, so a row far right on a long line
/// isn't recounted from its block start on every rebuild (each keystroke or
/// scroll step): (line start, block) → sorted (offset, column relative to
/// the block start) at unit boundaries, about [`SKIP_READ`] apart. Valid for
/// `version`; [`EditorView::edit`] shifts them across an edit.
#[derive(Default)]
struct RowScan {
    version: u64,
    marks: std::collections::HashMap<(u64, u64), Vec<(u64, usize)>>,
    buf: Vec<u8>,
}

impl RowScan {
    /// Keeps the checkpoints an edit replacing `a..b` with `n` bytes left
    /// valid: those before the edit on lines starting at or before it, and
    /// (shifted) those on lines starting after it.
    fn shift(&mut self, a: u64, b: u64, n: u64) {
        let old = std::mem::take(&mut self.marks);
        for ((ls, k), mut v) in old {
            if ls >= b && ls > a {
                for m in &mut v {
                    m.0 = m.0 - b + a + n;
                }
                self.marks.insert((ls - b + a + n, k), v);
            } else if ls <= a {
                v.retain(|m| m.0 <= a);
                if !v.is_empty() {
                    self.marks.insert((ls, k), v);
                }
            }
        }
    }
}

/// Per-frame geometry.
#[derive(Clone, Copy)]
struct Geom {
    row_h: f32,
    char_w: f32,
    text: Rect,
    /// Rows that fit fully.
    full_rows: usize,
    /// Rows painted (including partial ones).
    n_rows: usize,
    vis_cols: usize,
}

pub struct EditorView {
    pub sel: Selection,
    /// Line start of the first row.
    top: u64,
    /// Pixels of the first row scrolled above the view, `0..row_h`.
    top_px: f32,
    /// Horizontal scroll in pixels.
    h_scroll: f64,
    /// Widest row seen so far, in columns.
    width_cols: usize,
    preferred_col: Option<usize>,
    rows: Option<RowCache>,
    reveal: Option<u64>,
    selecting: bool,
    /// Scrollbar drag: (pointer offset inside thumb, thumb height).
    sb_drag: Option<(f32, f32)>,
    blink_t0: f64,
    status: Option<String>,
    /// Largest `top` that still fills the view:
    /// ((version, len, full rows, index complete), top).
    max_top: Option<((u64, u64, usize, bool), u64)>,
    /// The last copy when it wasn't valid UTF-8: (the lossy text put on the
    /// system clipboard, the raw bytes). Pasting that exact text inserts the
    /// raw bytes, so moving Latin-1 or binary-ish text doesn't turn invalid
    /// bytes into U+FFFD.
    pub(crate) clip: Option<(String, Vec<u8>)>,
    /// IME composition text (shown at the caret until committed).
    preedit: String,
    scan: RowScan,
}

impl Default for EditorView {
    fn default() -> Self {
        Self::new()
    }
}

fn digits(n: u64) -> usize {
    n.max(1).ilog10() as usize + 1
}

impl EditorView {
    pub fn new() -> Self {
        EditorView {
            sel: Selection::default(),
            top: 0,
            top_px: 0.0,
            h_scroll: 0.0,
            width_cols: 0,
            preferred_col: None,
            rows: None,
            reveal: None,
            selecting: false,
            sb_drag: None,
            blink_t0: 0.0,
            status: None,
            max_top: None,
            clip: None,
            preedit: String::new(),
            scan: RowScan::default(),
        }
    }

    /// The widget's focus id.
    pub fn id() -> Id {
        Id::unique("jafte_editor")
    }

    /// Byte offset of the first visible row's line start.
    pub fn top(&self) -> u64 {
        self.top
    }

    /// First visible column (horizontal scroll).
    pub fn h_col(&self, char_w: f32) -> usize {
        (self.h_scroll / char_w as f64) as usize
    }

    /// Rendered text of the rows painted last frame (line start, text).
    pub fn visible_rows(&self) -> Vec<(u64, String)> {
        self.rows.as_ref().map_or_else(Vec::new, |c| {
            c.rows.iter().map(|r| (r.start, r.shown.clone())).collect()
        })
    }

    /// Scroll so `off` is visible (roughly centered if far away).
    pub fn reveal(&mut self, off: u64) {
        self.reveal = Some(off);
    }

    /// Select `range` (caret at its end) and keep it visible.
    pub fn select(&mut self, range: Range<u64>) {
        self.sel = Selection {
            anchor: range.start,
            head: range.end,
        };
        self.preferred_col = None;
        self.reveal(range.end);
    }

    pub fn show(&mut self, ui: &mut Ui, doc: &mut Document, editable: bool) -> EditorResponse {
        let font = FontId::monospace(FONT_SIZE);
        let (row_h, char_w) = ui
            .ctx()
            .fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, 'M')));
        let row_h = row_h.round().max(1.0);
        let char_w = char_w.max(1.0);
        let id = Self::id();

        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let len = doc.text().len();
        if self.top > len {
            self.top = doc.text().line_start(len);
            self.top_px = 0.0;
        }
        self.fix_sel(doc.text());

        // Gutter wide enough for the last line number (estimated until known).
        let max_line = doc.text().line_count().unwrap_or(len / 40 + 1);
        let gutter_w = digits(max_line).max(3) as f32 * char_w + 2.0 * GUTTER_PAD;
        let gutter = Rect::from_min_max(rect.min, pos2(rect.left() + gutter_w, rect.bottom()));
        let sb = Rect::from_min_max(pos2(rect.right() - SCROLLBAR_W, rect.top()), rect.max);
        let text_rect = Rect::from_min_max(
            pos2(gutter.right(), rect.top()),
            pos2(sb.left(), rect.bottom()),
        );
        let geom = |top_px: f32| {
            let h = text_rect.height().max(0.0);
            Geom {
                row_h,
                char_w,
                text: text_rect,
                full_rows: ((h / row_h).floor() as usize).max(1),
                n_rows: ((h + top_px) / row_h).ceil() as usize + 1,
                vis_cols: (((text_rect.width() - TEXT_PAD) / char_w).ceil().max(1.0)) as usize,
            }
        };

        // ---- focus ------------------------------------------------------
        let resp = ui.interact(text_rect, id, Sense::click_and_drag());
        let no_modal = ui.memory(|m| m.top_modal_layer().is_none());
        if no_modal && ui.memory(|m| m.focused().is_none()) {
            ui.memory_mut(|m| m.request_focus(id));
        }
        if resp.is_pointer_button_down_on() {
            resp.request_focus();
        }
        let focused = ui.memory(|m| m.has_focus(id));
        if focused {
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: false,
                    },
                )
            });
        }
        let now = ui.input(|i| i.time);

        // ---- wheel / trackpad --------------------------------------------
        if ui.rect_contains_pointer(rect) {
            let d = ui.input(|i| i.smooth_scroll_delta);
            if d.y != 0.0 {
                let mt = self.max_top(doc.text(), doc.version(), geom(0.0).full_rows);
                self.scroll_v(doc.text(), -d.y, row_h, mt);
            }
            if d.x != 0.0 {
                self.scroll_h(-d.x as f64, char_w, geom(self.top_px).vis_cols);
            }
        }

        // ---- scrollbar ---------------------------------------------------
        let sb_resp = ui.interact(sb, id.with("sb"), Sense::click_and_drag());
        let vis_bytes = self.visible_bytes(len);
        let thumb_h = if len == 0 {
            sb.height()
        } else {
            (sb.height() * (vis_bytes as f32 / len as f32))
                .clamp(MIN_THUMB.min(sb.height()), sb.height())
        };
        let travel = (sb.height() - thumb_h).max(1.0);
        let mt = self.max_top(doc.text(), doc.version(), geom(0.0).full_rows);
        let frac = thumb_frac(self.top, mt);
        let thumb = Rect::from_min_size(
            pos2(sb.left() + 2.0, sb.top() + frac * travel),
            vec2(SCROLLBAR_W - 4.0, thumb_h),
        );
        if sb_resp.is_pointer_button_down_on() {
            if let Some(p) = sb_resp.interact_pointer_pos() {
                let (grab, th) = *self.sb_drag.get_or_insert_with(|| {
                    if thumb.contains(p) {
                        (p.y - thumb.top(), thumb_h)
                    } else {
                        (thumb_h / 2.0, thumb_h)
                    }
                });
                let tr = (sb.height() - th).max(1.0);
                let f = ((p.y - grab - sb.top()) / tr).clamp(0.0, 1.0) as f64;
                // Byte-proportional over the scrollable range, so the
                // bottom of the track shows a full last page.
                let target = ((f * mt as f64) as u64).min(mt);
                self.top = doc.text().line_start(target);
                self.top_px = 0.0;
            }
        } else {
            self.sb_drag = None;
        }

        // ---- mouse in text -----------------------------------------------
        let g = geom(self.top_px);
        self.ensure_rows(doc.text(), &g, doc.version());
        if resp.is_pointer_button_down_on() {
            if let Some(p) = resp.interact_pointer_pos() {
                let (pressed, mods) = ui.input(|i| (i.pointer.primary_pressed(), i.modifiers));
                // Autoscroll when dragging past the top or bottom edge.
                if self.selecting && !pressed {
                    let dy = if p.y < text_rect.top() {
                        (p.y - text_rect.top()).max(-3.0 * row_h)
                    } else if p.y > text_rect.bottom() {
                        (p.y - text_rect.bottom()).min(3.0 * row_h)
                    } else {
                        0.0
                    };
                    if dy != 0.0 {
                        let mt = self.max_top(doc.text(), doc.version(), g.full_rows);
                        self.scroll_v(doc.text(), dy, row_h, mt);
                        let g = geom(self.top_px);
                        self.ensure_rows(doc.text(), &g, doc.version());
                        ui.ctx().request_repaint();
                    }
                    // And past the left or right edge.
                    let left = text_rect.left() + TEXT_PAD;
                    let dx = if p.x < left && self.h_scroll > 0.0 {
                        (p.x - left).max(-8.0 * char_w)
                    } else if p.x > text_rect.right() {
                        (p.x - text_rect.right()).min(8.0 * char_w)
                    } else {
                        0.0
                    };
                    if dx != 0.0 {
                        let before = self.h_scroll;
                        self.scroll_h(dx as f64, char_w, g.vis_cols);
                        if self.h_scroll != before {
                            let g = geom(self.top_px);
                            self.ensure_rows(doc.text(), &g, doc.version());
                            ui.ctx().request_repaint();
                        }
                    }
                }
                let g = geom(self.top_px);
                let off = self.offset_at_pos(doc.text(), &g, p);
                if pressed {
                    if mods.shift {
                        self.sel.head = off;
                    } else {
                        self.sel = Selection::caret(off);
                    }
                    self.selecting = true;
                } else if self.selecting {
                    self.sel.head = off;
                }
                self.preferred_col = None;
                self.blink_t0 = now;
            }
        } else {
            self.selecting = false;
        }
        if resp.double_clicked() {
            if let Some(p) = resp.interact_pointer_pos() {
                let g = geom(self.top_px);
                let off = self.offset_at_pos(doc.text(), &g, p);
                let w = cursor::word_bounds(doc.text(), off);
                self.sel = Selection {
                    anchor: w.start,
                    head: w.end,
                };
                self.selecting = false;
            }
        }

        // ---- keyboard ----------------------------------------------------
        if focused {
            let events = ui.input(|i| i.events.clone());
            for ev in events {
                self.handle_event(ui, doc, editable, &geom(self.top_px), ev, now);
                self.fix_sel(doc.text());
            }
        }

        // ---- reveal ------------------------------------------------------
        if let Some(off) = self.reveal.take() {
            let g = geom(self.top_px);
            self.ensure_rows(doc.text(), &g, doc.version());
            self.do_reveal(doc.text(), &g, off.min(doc.text().len()));
        }
        // Never scroll past the last full page.
        let mt = self.max_top(doc.text(), doc.version(), geom(0.0).full_rows);
        if self.top > mt || (self.top == mt && self.top_px > 0.0) {
            self.top = mt;
            self.top_px = 0.0;
        }
        let g = geom(self.top_px);
        self.ensure_rows(doc.text(), &g, doc.version());

        // ---- paint -------------------------------------------------------
        let caret = self.paint(ui, doc.text(), &g, gutter, sb, focused, now, mt);

        // ---- IME ---------------------------------------------------------
        // Asking for IME output keeps the platform IME on while the editor
        // has focus (egui-winit turns it off otherwise), so composed input
        // (CJK, dead keys) arrives as `Ime` events.
        if focused && editable {
            let to_global = ui
                .ctx()
                .layer_transform_to_global(ui.layer_id())
                .unwrap_or_default();
            let cursor_rect = caret.unwrap_or(Rect::from_min_size(g.text.min, vec2(2.0, row_h)));
            ui.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Normal,
                    rect: to_global * g.text,
                    cursor_rect: to_global * cursor_rect,
                    should_interrupt_composition: false,
                });
            });
        } else {
            self.preedit.clear();
        }

        if doc.text().index_progress() < 1.0 {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
        EditorResponse {
            status: self.status.take(),
        }
    }

    // ---- scrolling -------------------------------------------------------

    /// Scrolls by `dy` pixels, walking lines; never past `max_top`.
    fn scroll_v(&mut self, text: &Text, dy: f32, row_h: f32, max_top: u64) {
        self.top_px += dy;
        while self.top_px < 0.0 {
            if self.top == 0 {
                self.top_px = 0.0;
                break;
            }
            self.top = text.line_start(self.top - 1);
            self.top_px += row_h;
        }
        while self.top_px >= row_h || self.top >= max_top {
            if self.top >= max_top {
                self.top_px = 0.0;
                break;
            }
            match text.next_line_start(self.top) {
                Some(n) => {
                    self.top = n;
                    self.top_px -= row_h;
                }
                None => {
                    self.top_px = 0.0;
                    break;
                }
            }
        }
    }

    fn scroll_h(&mut self, dx: f64, char_w: f32, vis_cols: usize) {
        let max_cols = self.width_cols.saturating_sub(vis_cols / 2);
        let max = max_cols as f64 * char_w as f64;
        self.h_scroll = (self.h_scroll + dx).clamp(0.0, max.max(0.0));
    }

    /// Largest `top` that still fills the view with `full_rows` lines: the
    /// start of the last page. Cached per document version.
    fn max_top(&mut self, text: &Text, version: u64, full_rows: usize) -> u64 {
        let complete = text.line_count().is_some();
        let key = (version, text.len(), full_rows, complete);
        if let Some((k, v)) = self.max_top {
            if k == key {
                return v;
            }
        }
        let v = if complete {
            walk_up(
                text,
                text.line_start(text.len()),
                full_rows.saturating_sub(1),
            )
        } else {
            last_page_estimate(text, full_rows)
        };
        self.max_top = Some((key, v));
        v
    }

    /// Clamps the selection to the text and keeps both ends off the middle
    /// of a `\r\n` pair.
    fn fix_sel(&mut self, text: &Text) {
        self.sel.anchor = cursor::snap_crlf(text, self.sel.anchor);
        self.sel.head = cursor::snap_crlf(text, self.sel.head);
    }

    /// Bytes from `top` to the end of the cached rows.
    fn visible_bytes(&self, len: u64) -> u64 {
        match &self.rows {
            Some(c) if c.key.top == self.top => {
                let end = c.rows.last().map_or(self.top, |r| {
                    r.line_end().unwrap_or(r.bs + r.bytes.len() as u64)
                });
                end.saturating_sub(self.top).max(1)
            }
            _ => len.max(1),
        }
    }

    fn do_reveal(&mut self, text: &Text, g: &Geom, off: u64) {
        let ls = text.line_start(off);
        let rows: Vec<u64> = self
            .rows
            .as_ref()
            .map(|c| c.rows.iter().map(|r| r.start).collect())
            .unwrap_or_default();
        // Rows fully inside the view.
        let first_full = usize::from(self.top_px > 0.0);
        let fully = |i: usize| {
            let y = i as f32 * g.row_h - self.top_px;
            y >= 0.0 && y + g.row_h <= g.text.height() + 0.5
        };
        let pos = rows.iter().position(|&s| s == ls);
        match pos {
            Some(i) if fully(i) => {}
            Some(0) => self.top_px = 0.0,
            _ => {
                let near_below = rows.last().is_some_and(|&last| {
                    ls > last && {
                        let mut cur = last;
                        let mut hit = false;
                        for _ in 0..g.full_rows {
                            match text.next_line_start(cur) {
                                Some(n) if n <= ls => {
                                    cur = n;
                                    if n == ls {
                                        hit = true;
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                        hit
                    }
                }) || pos.is_some_and(|i| i >= first_full);
                let near_above = ls < self.top && {
                    let mut cur = self.top;
                    let mut hit = false;
                    for _ in 0..g.full_rows / 2 {
                        if cur == 0 {
                            break;
                        }
                        cur = text.line_start(cur - 1);
                        if cur <= ls {
                            hit = cur == ls;
                            break;
                        }
                    }
                    hit
                };
                if near_above {
                    self.top = ls;
                } else if near_below {
                    self.top = walk_up(text, ls, g.full_rows.saturating_sub(1));
                } else {
                    // Center, but don't leave blank space below the last line.
                    let mut top = walk_up(text, ls, g.full_rows / 2);
                    let mut cur = top;
                    let mut lines = 1;
                    while lines < g.full_rows {
                        match text.next_line_start(cur) {
                            Some(n) => cur = n,
                            None => break,
                        }
                        lines += 1;
                    }
                    if lines < g.full_rows {
                        top = walk_up(text, top, g.full_rows - lines);
                    }
                    self.top = top;
                }
                self.top_px = 0.0;
            }
        }
        // Horizontal.
        let c = cursor::col_of(text, off);
        let h = self.h_col(g.char_w);
        let vis = g.vis_cols.max(4);
        let new_h = if c < h {
            if c < vis * 3 / 4 {
                0
            } else {
                c - vis / 4
            }
        } else if c + 2 > h + vis {
            (c + 3).saturating_sub(vis)
        } else {
            h
        };
        self.width_cols = self.width_cols.max(c + 3);
        if new_h != h {
            self.h_scroll = new_h as f64 * g.char_w as f64;
        }
    }

    // ---- rows ------------------------------------------------------------

    fn ensure_rows(&mut self, text: &Text, g: &Geom, version: u64) {
        let key = RowsKey {
            version,
            len: text.len(),
            top: self.top,
            h_col: self.h_col(g.char_w),
            vis_cols: g.vis_cols,
            n: g.n_rows,
        };
        if let Some(c) = &mut self.rows {
            if c.key == key && !(c.partial && text.line_count().is_some()) {
                if c.top_line.is_none() {
                    c.top_line = text.line_of_offset(self.top);
                }
                return;
            }
        }
        let mut rows: Vec<Row> = Vec::with_capacity(key.n);
        if self.scan.version != version {
            self.scan.marks.clear();
            self.scan.version = version;
        }
        let mut ls = Some(self.top);
        let mut partial = false;
        while let Some(s) = ls {
            if rows.len() >= key.n {
                break;
            }
            let (row, next) = build_row(text, s, key.h_col, key.vis_cols, &mut self.scan);
            self.width_cols = self.width_cols.max(row.end_col);
            rows.push(row);
            ls = match next {
                Next::At(n) => Some(n),
                Next::End => None,
                Next::Unknown => {
                    partial = true;
                    None
                }
            };
        }
        self.scan
            .marks
            .retain(|(ls, _), _| rows.iter().any(|r| r.start == *ls));
        self.rows = Some(RowCache {
            key,
            rows,
            top_line: text.line_of_offset(self.top),
            partial,
        });
    }

    fn offset_at_pos(&self, text: &Text, g: &Geom, p: egui::Pos2) -> u64 {
        let Some(c) = &self.rows else { return 0 };
        if c.rows.is_empty() {
            return 0;
        }
        let i = ((p.y - g.text.top() + self.top_px) / g.row_h).floor();
        let i = (i.max(0.0) as usize).min(c.rows.len() - 1);
        let x = p.x - g.text.left() - TEXT_PAD + self.h_sub(g.char_w);
        c.rows[i].offset_near(text, self.h_col(g.char_w), x / g.char_w)
    }

    fn h_sub(&self, char_w: f32) -> f32 {
        (self.h_scroll - self.h_col(char_w) as f64 * char_w as f64) as f32
    }

    // ---- input -----------------------------------------------------------

    fn handle_event(
        &mut self,
        ui: &Ui,
        doc: &mut Document,
        editable: bool,
        g: &Geom,
        ev: Event,
        now: f64,
    ) {
        match ev {
            Event::Text(t) if editable => {
                if !t.is_empty() && !t.chars().all(char::is_control) {
                    self.replace_sel(doc, t.as_bytes());
                }
            }
            Event::Ime(egui::ImeEvent::Preedit { text, .. }) if editable => {
                self.preedit = text;
            }
            Event::Ime(egui::ImeEvent::Commit(t)) if editable => {
                self.preedit.clear();
                // Enter while composing commits "\n" on some platforms; the
                // key event handles real line breaks.
                if !t.is_empty() && !t.chars().all(char::is_control) {
                    self.replace_sel(doc, t.as_bytes());
                }
            }
            Event::Paste(t) if editable => {
                let eol = doc.eol();
                if let Some(raw) = self.clip.as_ref().filter(|c| c.0 == t).map(|c| c.1.clone()) {
                    self.replace_sel(doc, &raw);
                } else if eol == b"\r\n" {
                    let fixed = t.replace("\r\n", "\n").replace('\n', "\r\n");
                    self.replace_sel(doc, fixed.as_bytes());
                } else {
                    self.replace_sel(doc, t.as_bytes());
                }
            }
            Event::Copy => {
                self.copy(ui, doc.text());
            }
            Event::Cut => {
                if self.copy(ui, doc.text()) && editable && !self.sel.is_empty() {
                    self.replace_sel(doc, b"");
                }
            }
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                self.handle_key(doc, editable, g, key, modifiers);
            }
            _ => return,
        }
        self.blink_t0 = now;
    }

    /// Copies the selection; `false` if it is too large.
    fn copy(&mut self, ui: &Ui, text: &Text) -> bool {
        let r = self.sel.range();
        if r.is_empty() {
            return true;
        }
        if r.end - r.start > COPY_CAP {
            self.status = Some("selection too large to copy".into());
            return false;
        }
        let mut buf = Vec::new();
        text.read(r, &mut buf);
        let s = match String::from_utf8(buf) {
            Ok(s) => {
                self.clip = None;
                s
            }
            Err(e) => {
                let raw = e.into_bytes();
                let s = String::from_utf8_lossy(&raw).into_owned();
                self.clip = Some((s.clone(), raw));
                s
            }
        };
        ui.ctx().copy_text(s);
        true
    }

    fn replace_sel(&mut self, doc: &mut Document, bytes: &[u8]) {
        let r = self.sel.range();
        self.edit(doc, r, bytes);
    }

    /// Replace `r` with `bytes`, keep `top` on the same text, caret after.
    fn edit(&mut self, doc: &mut Document, r: Range<u64>, bytes: &[u8]) {
        let len = doc.text().len();
        let a = r.start.min(len);
        let b = r.end.clamp(a, len);
        if a == b && bytes.is_empty() {
            return;
        }
        let v0 = doc.version();
        doc.replace(a..b, bytes);
        let n = bytes.len() as u64;
        if self.scan.version == v0 {
            self.scan.shift(a, b, n);
            self.scan.version = doc.version();
        }
        if self.top > a {
            self.top = if self.top >= b {
                self.top - (b - a) + n
            } else {
                a
            };
            self.top = doc.text().line_start(self.top.min(doc.text().len()));
        }
        self.sel = Selection::caret(a + n);
        self.preferred_col = None;
        self.reveal(a + n);
    }

    fn after_history(&mut self, doc: &Document, cursor: Option<u64>) {
        if let Some(c) = cursor {
            let len = doc.text().len();
            self.top = doc.text().line_start(self.top.min(len));
            self.sel = Selection::caret(c.min(len));
            self.preferred_col = None;
            self.reveal(c.min(len));
        }
    }

    fn move_to(&mut self, head: u64, extend: bool, keep_col: bool) {
        if extend {
            self.sel.head = head;
        } else {
            self.sel = Selection::caret(head);
        }
        if !keep_col {
            self.preferred_col = None;
        }
        self.reveal(head);
    }

    fn handle_key(&mut self, doc: &mut Document, editable: bool, g: &Geom, key: Key, m: Modifiers) {
        let shift = m.shift;
        let cmd = m.command;
        let text = doc.text().clone();
        let head = self.sel.head;
        let len = text.len();
        match key {
            Key::ArrowLeft => {
                let to = if cmd {
                    text.line_start(head)
                } else if m.alt {
                    word_left(&text, head)
                } else if !shift && !self.sel.is_empty() {
                    self.sel.range().start
                } else {
                    cursor::prev_char(&text, head)
                };
                self.move_to(to, shift, false);
            }
            Key::ArrowRight => {
                let to = if cmd {
                    cursor::line_end(&text, head)
                } else if m.alt {
                    word_right(&text, head)
                } else if !shift && !self.sel.is_empty() {
                    self.sel.range().end
                } else {
                    cursor::next_char(&text, head)
                };
                self.move_to(to, shift, false);
            }
            Key::ArrowUp | Key::ArrowDown if cmd => {
                let to = if key == Key::ArrowUp { 0 } else { len };
                self.move_to(to, shift, false);
            }
            Key::ArrowUp | Key::ArrowDown | Key::PageUp | Key::PageDown => {
                let step = g.full_rows.saturating_sub(1).max(1) as i64;
                let delta = match key {
                    Key::ArrowUp => -1,
                    Key::ArrowDown => 1,
                    Key::PageUp => -step,
                    _ => step,
                };
                let pc = *self
                    .preferred_col
                    .get_or_insert_with(|| cursor::col_of(&text, head));
                let to = cursor::move_lines(&text, head, delta, pc);
                if key == Key::PageUp || key == Key::PageDown {
                    // Scroll the view by the same amount.
                    if delta > 0 {
                        let mt = self.max_top(&text, doc.version(), g.full_rows);
                        for _ in 0..delta {
                            if self.top >= mt {
                                break;
                            }
                            match text.next_line_start(self.top) {
                                Some(n) => self.top = n,
                                None => break,
                            }
                        }
                    } else {
                        self.top = walk_up(&text, self.top, delta.unsigned_abs() as usize);
                    }
                }
                self.move_to(to, shift, true);
            }
            Key::Home => self.move_to(text.line_start(head), shift, false),
            Key::End => self.move_to(cursor::line_end(&text, head), shift, false),
            Key::A if cmd => {
                self.sel = Selection {
                    anchor: 0,
                    head: len,
                };
                self.preferred_col = None;
            }
            Key::Z if cmd && editable => {
                let c = if shift { doc.redo() } else { doc.undo() };
                self.after_history(doc, c);
            }
            Key::Enter if editable && !cmd => {
                let eol = doc.eol();
                self.replace_sel(doc, eol);
            }
            Key::Tab if editable && !cmd && !shift => self.replace_sel(doc, b"\t"),
            Key::Backspace if editable => {
                let r = if !self.sel.is_empty() {
                    self.sel.range()
                } else if cmd {
                    text.line_start(head)..head
                } else if m.alt {
                    word_left(&text, head)..head
                } else {
                    cursor::prev_char(&text, head)..head
                };
                self.edit(doc, r, b"");
            }
            Key::Delete if editable => {
                let r = if !self.sel.is_empty() {
                    self.sel.range()
                } else if m.alt {
                    head..word_right(&text, head)
                } else {
                    head..cursor::next_char(&text, head)
                };
                self.edit(doc, r, b"");
            }
            _ => {}
        }
    }

    // ---- paint -----------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        ui: &Ui,
        text: &Text,
        g: &Geom,
        gutter: Rect,
        sb: Rect,
        focused: bool,
        now: f64,
        max_top: u64,
    ) -> Option<Rect> {
        let v = ui.visuals();
        let font = FontId::monospace(FONT_SIZE);
        let bg = v.extreme_bg_color;
        let fg = v.text_color();
        let weak = v.weak_text_color();
        let sel_bg = v.selection.bg_fill;
        let caret_c = v.text_cursor.stroke.color;
        let gutter_bg = v.panel_fill;

        let painter = ui.painter();
        painter.rect_filled(g.text, CornerRadius::ZERO, bg);
        painter.rect_filled(gutter, CornerRadius::ZERO, gutter_bg);
        painter.rect_filled(sb, CornerRadius::ZERO, bg);

        let Some(cache) = &self.rows else {
            return None;
        };
        let mut caret_rect = None;
        let h_col = self.h_col(g.char_w);
        let x0 = g.text.left() + TEXT_PAD - self.h_sub(g.char_w);
        let col_x = |c: usize| x0 + (c as f64 - h_col as f64) as f32 * g.char_w;
        let tp = ui.painter().with_clip_rect(g.text);
        let gp = ui.painter().with_clip_rect(gutter);
        let sel = self.sel.range();
        let blink_on = ((now - self.blink_t0) / BLINK) as i64 % 2 == 0;
        let window_focused = ui.input(|i| i.focused);
        let show_caret = focused && (blink_on || !window_focused);

        for (i, row) in cache.rows.iter().enumerate() {
            let y = g.text.top() + i as f32 * g.row_h - self.top_px;
            // Selection.
            if !sel.is_empty() {
                let le = row.line_end();
                let past_end = le.is_some_and(|le| sel.end > le);
                let starts_after = le.is_some_and(|le| sel.start > le);
                if sel.end > row.start && !starts_after {
                    let sc = match row.col_of(sel.start.max(row.start)) {
                        Place::Left => Some(h_col.saturating_sub(1)),
                        Place::At(c) => Some(c),
                        Place::Right => None,
                    };
                    let ec = if past_end {
                        Some(row.end_col + 1)
                    } else {
                        match row.col_of(sel.end) {
                            Place::Left => None,
                            Place::At(c) => Some(c),
                            Place::Right => Some(h_col + g.vis_cols + 2),
                        }
                    };
                    if let (Some(sc), Some(ec)) = (sc, ec) {
                        if ec > sc {
                            let r = Rect::from_min_max(
                                pos2(col_x(sc).max(g.text.left()), y),
                                pos2(col_x(ec).min(g.text.right()), y + g.row_h),
                            );
                            tp.rect_filled(r, CornerRadius::ZERO, sel_bg.gamma_multiply(0.6));
                        }
                    }
                }
            }
            if !row.shown.is_empty() {
                paint_row_text(&tp, &row.shown, h_col, y, &col_x, g.char_w, &font, fg);
            }
            // Caret (and IME composition text).
            let head = self.sel.head;
            if focused && head >= row.start && row.line_end().is_none_or(|le| head <= le) {
                if let Place::At(c) = row.col_of(head) {
                    let mut x = col_x(c).round();
                    if !self.preedit.is_empty() {
                        let w = crate::view::layout::str_cols(&self.preedit) as f32 * g.char_w;
                        let r = Rect::from_min_size(pos2(x, y), vec2(w, g.row_h));
                        tp.rect_filled(r, CornerRadius::ZERO, bg);
                        tp.text(
                            pos2(x, y),
                            Align2::LEFT_TOP,
                            &self.preedit,
                            font.clone(),
                            fg,
                        );
                        tp.line_segment(
                            [pos2(x, y + g.row_h - 1.0), pos2(x + w, y + g.row_h - 1.0)],
                            Stroke::new(1.0, fg),
                        );
                        x += w;
                    }
                    caret_rect = Some(Rect::from_min_size(pos2(x - 1.0, y), vec2(2.0, g.row_h)));
                    if show_caret {
                        tp.line_segment(
                            [pos2(x, y), pos2(x, y + g.row_h)],
                            Stroke::new(2.0, caret_c),
                        );
                    }
                }
            }
            // Gutter.
            let label = match cache.top_line {
                Some(l) => (l + i as u64 + 1).to_string(),
                None => "…".to_string(),
            };
            gp.text(
                pos2(gutter.right() - GUTTER_PAD, y),
                Align2::RIGHT_TOP,
                label,
                font.clone(),
                weak,
            );
        }

        // Scrollbar thumb.
        let len = text.len();
        if len > 0 {
            let vis = self.visible_bytes(len);
            let th = (sb.height() * (vis as f32 / len as f32))
                .clamp(MIN_THUMB.min(sb.height()), sb.height());
            if th < sb.height() {
                let travel = (sb.height() - th).max(1.0);
                let frac = thumb_frac(self.top, max_top);
                let r = Rect::from_min_size(
                    pos2(sb.left() + 3.0, sb.top() + frac * travel),
                    vec2(SCROLLBAR_W - 6.0, th),
                );
                let c = if self.sb_drag.is_some() {
                    v.widgets.active.bg_fill
                } else {
                    v.widgets.inactive.bg_fill
                };
                painter.rect_filled(r, CornerRadius::same(3), c);
            }
        }

        if focused && window_focused {
            let phase = (now - self.blink_t0) % BLINK;
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(BLINK - phase + 0.001));
        }
        caret_rect
    }
}

/// One piece of a row's rendered text, painted as one galley.
struct Seg {
    /// Byte range in the row text.
    bytes: Range<usize>,
    col: usize,
    cols: usize,
    /// A single 2-column char (and its zero-width chars).
    wide: bool,
}

/// Splits rendered row text (starting at column `col`) into runs of 1-column
/// chars and single wide chars; zero-width chars stay with the char before.
fn row_segments(shown: &str, mut col: usize) -> Vec<Seg> {
    let mut segs: Vec<Seg> = Vec::new();
    for (i, ch) in shown.char_indices() {
        let end = i + ch.len_utf8();
        let w = char_cols(ch);
        match segs.last_mut() {
            Some(s) if w == 0 || (w == 1 && !s.wide) => {
                s.bytes.end = end;
                s.cols += w;
            }
            _ => segs.push(Seg {
                bytes: i..end,
                col,
                cols: w,
                wide: w == 2,
            }),
        }
        col += w;
    }
    segs
}

/// Paints a row's rendered text (`shown`, starting at column `h_col`) so
/// every char lands on its column grid (`col_x`): an all-ASCII row is one
/// galley; otherwise runs of 1-column chars are one galley each (painted
/// char by char if a fallback font's advances would drift off the grid) and
/// each wide char is centered in its 2-column cell.
#[allow(clippy::too_many_arguments)]
fn paint_row_text(
    p: &egui::Painter,
    shown: &str,
    h_col: usize,
    y: f32,
    col_x: &dyn Fn(usize) -> f32,
    char_w: f32,
    font: &FontId,
    fg: egui::Color32,
) {
    if shown.is_ascii() {
        p.text(
            pos2(col_x(h_col), y),
            Align2::LEFT_TOP,
            shown,
            font.clone(),
            fg,
        );
        return;
    }
    // Paints `text` centered in `cols` cells at column `col`.
    let cell = |text: &str, col: usize, cols: usize| {
        let gal = p.layout_no_wrap(text.to_owned(), font.clone(), fg);
        let dx = ((cols as f32 * char_w - gal.size().x) / 2.0).max(0.0);
        p.galley(pos2(col_x(col) + dx, y), gal, fg);
    };
    for seg in row_segments(shown, h_col) {
        let text = &shown[seg.bytes.clone()];
        if seg.wide {
            cell(text, seg.col, 2);
            continue;
        }
        let gal = p.layout_no_wrap(text.to_owned(), font.clone(), fg);
        if (gal.size().x - seg.cols as f32 * char_w).abs() <= 0.5 {
            p.galley(pos2(col_x(seg.col), y), gal, fg);
            continue;
        }
        // Off the grid: one char (with its zero-width chars) per cell.
        let mut col = seg.col;
        let mut chars = text.char_indices().peekable();
        while let Some((i, c0)) = chars.next() {
            while chars.peek().is_some_and(|&(_, c)| char_cols(c) == 0) {
                chars.next();
            }
            let end = chars.peek().map_or(text.len(), |&(j, _)| j);
            let w = char_cols(c0);
            cell(&text[i..end], col, w.max(1));
            col += w;
        }
    }
}

/// Thumb position `0..=1`: `top` over the scrollable range.
fn thumb_frac(top: u64, max_top: u64) -> f32 {
    if max_top == 0 {
        0.0
    } else {
        (top as f64 / max_top as f64).min(1.0) as f32
    }
}

/// Where the row after a line begins.
enum Next {
    At(u64),
    /// The line is the last one.
    End,
    /// Not found within [`UNINDEXED_SCAN`] while the index is incomplete.
    Unknown,
}

/// Start of the line after `off`. Exact once the index is complete (then
/// the search skips newline-free pieces); before that it scans at most
/// [`UNINDEXED_SCAN`] bytes.
fn next_start_bounded(text: &Text, off: u64) -> Next {
    if text.line_count().is_some() {
        return text.next_line_start(off).map_or(Next::End, Next::At);
    }
    let lim = off.saturating_add(UNINDEXED_SCAN);
    match text.find_forward(off, lim, b'\n') {
        Some(p) => Next::At(p + 1),
        None if lim >= text.len() => Next::End,
        None => Next::Unknown,
    }
}

/// Start of the last page while the index is still building, from at most
/// [`LAST_PAGE_SCAN`] bytes at the end of the text: the line start
/// `full_rows - 1` lines above the last line, or (if the window holds fewer
/// lines) the window start, which need not be a line start. Exact once the
/// window reaches offset 0.
fn last_page_estimate(text: &Text, full_rows: usize) -> u64 {
    let len = text.len();
    let lo = len.saturating_sub(LAST_PAGE_SCAN);
    let mut buf = Vec::new();
    text.read(lo..len, &mut buf);
    // The last line starts after the last `\n`; the line `full_rows - 1`
    // lines above it starts after the `full_rows`-th `\n` from the end.
    match memchr::memrchr_iter(b'\n', &buf).nth(full_rows.saturating_sub(1)) {
        Some(i) => lo + i as u64 + 1,
        None if lo == 0 => 0,
        None => lo,
    }
}

/// Start of the line `n` lines above the line starting at `ls`.
fn walk_up(text: &Text, mut ls: u64, n: usize) -> u64 {
    for _ in 0..n {
        if ls == 0 {
            break;
        }
        ls = text.line_start(ls - 1);
    }
    ls
}

/// Reads one row: the window of line `ls` covering columns
/// `h_col .. h_col + vis_cols`, and the next line's start.
///
/// Columns follow [`cursor::col_of`]: a line is split into
/// `MAX_LINE_SCAN`-byte blocks, block `k` starts at column `k * M`, and the
/// last block of a line may run past `(k + 1) * M`. The skip from the block
/// start to `h_col` counts columns 64 KiB at a time (vectorized, through
/// `scratch`), scanning at most about `MAX_LINE_SCAN + 4 * vis_cols` bytes;
/// only about `4 * vis_cols` bytes from there are kept for the row, so cost
/// per row stays small however far right the view is scrolled.
/// Max bytes read for one row's visible window (a row of columns made long
/// by many zero-width chars each is cut there).
const MAX_ROW_BYTES: u64 = 64 << 10;

fn build_row(
    text: &Text,
    ls: u64,
    h_col: usize,
    vis_cols: usize,
    scan: &mut RowScan,
) -> (Row, Next) {
    let m = MAX_LINE_SCAN as usize;
    let len = text.len();
    let k_req = (h_col / m) as u64;
    // Block holding `h_col`: the requested one, or the line's last block if
    // the line ends before it.
    let k = if k_req == 0 {
        0
    } else {
        let edge = ls + k_req * MAX_LINE_SCAN;
        let le = match text.find_forward(ls, (edge + 1).min(len), b'\n') {
            Some(nl) => Some(if nl > ls && cursor::byte_before_is_cr(text, nl) {
                nl - 1
            } else {
                nl
            }),
            None if edge >= len => Some(len),
            None => None,
        };
        match le {
            Some(le) => ((le - ls).saturating_sub(1) / MAX_LINE_SCAN).min(k_req),
            None => k_req,
        }
    };
    let bs = cursor::block_start(text, ls, k);
    let base_col = k as usize * m;
    let rel = h_col - base_col;
    // Scan bound of the skip: the block plus a visible window. (Not
    // `4 * rel`: zero-width chars make columns of any byte length.)
    let limit = bs.saturating_add((m + 4 * (vis_cols + 2)) as u64).min(len);
    // Skip to the boundary at the tab stop at or before `h_col`.
    let stop = rel / TAB_WIDTH * TAB_WIDTH;
    let marks = scan.marks.entry((ls, k)).or_default();
    let scratch = &mut scan.buf;
    // Resume from the last checkpoint at or before `stop`.
    let (mut ws, mut col) = marks
        .iter()
        .rev()
        .find(|m| m.1 <= stop && m.0 >= bs && m.0 <= limit)
        .copied()
        .unwrap_or((bs, 0));
    let mut line_ended = false;
    while col < stop && ws < limit {
        let end = (ws + SKIP_READ).min(limit);
        scratch.clear();
        text.read(ws..end, scratch);
        let nl = memchr::memchr(b'\n', scratch);
        let usable = match nl {
            Some(i) => {
                line_ended = true;
                if i > 0 && scratch[i - 1] == b'\r' {
                    i - 1
                } else {
                    i
                }
            }
            None if end == limit => scratch.len(),
            None => {
                // Keep a char or a `\r\n` split by the read for the next one.
                let mut c = safe_cut(scratch);
                if c > 0 && scratch[c - 1] == b'\r' {
                    c -= 1;
                }
                if c == 0 {
                    scratch.len()
                } else {
                    c
                }
            }
        };
        let (used, c) = advance_to_col(&scratch[..usable], col, stop);
        ws += used as u64;
        col = c;
        if used < usable || line_ended || end == limit {
            break;
        }
        // A whole read was skipped: remember where it ended.
        let i = marks.partition_point(|m| m.0 < ws);
        let near = |j: usize| {
            marks
                .get(j)
                .is_some_and(|m| m.0.abs_diff(ws) < SKIP_READ / 2)
        };
        if !(near(i) || i > 0 && near(i - 1)) {
            marks.insert(i, (ws, col));
        }
    }
    let ws_col = base_col + col;
    if col < stop && !line_ended && ws >= limit && ws < len {
        // The scan bound came first (a non-last block with fewer columns
        // than `rel`): nothing of this block is visible. (Stopping short of
        // `stop` otherwise means a wide char straddles it: `ws` is that
        // char, at `stop - 1`.)
        let next = next_start_bounded(text, ws);
        return (
            Row {
                start: ls,
                bs: ws,
                base_col: ws_col,
                bytes: Vec::new(),
                complete: false,
                shown: String::new(),
                end_col: h_col + vis_cols + 2,
            },
            next,
        );
    }
    // Enough bytes for the visible columns (4 bytes per column, more if
    // zero-width chars make the columns longer, up to [`MAX_ROW_BYTES`]),
    // plus a line ending (`\r\n`) right after them.
    let need = h_col + vis_cols + 2;
    let mut want = (4 * (need - ws_col) + 2) as u64;
    let mut bytes = Vec::new();
    let (hi, nl) = loop {
        let hi = ws.saturating_add(want).min(len);
        let nl = text.find_forward(ws, hi, b'\n');
        bytes.clear();
        text.read(ws..nl.unwrap_or(hi), &mut bytes);
        if nl.is_some()
            || hi >= len
            || want >= MAX_ROW_BYTES
            || cols_from(ws_col, &bytes[..safe_cut(&bytes)]) >= need
        {
            break (hi, nl);
        }
        want = (want * 2).min(MAX_ROW_BYTES);
    };
    let (complete, next) = match nl {
        Some(nl) => {
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            (true, Next::At(nl + 1))
        }
        None if hi >= len => (true, Next::End),
        None => {
            if bytes.last() == Some(&b'\r') {
                // Possibly the `\r` of a `\r\n` just past the window.
                bytes.pop();
            }
            (false, next_start_bounded(text, hi))
        }
    };
    let end_col = if complete {
        cols_from(ws_col, &bytes)
    } else {
        h_col + vis_cols + 2
    };
    let shown = render_slice_from(&bytes, ws_col, h_col, vis_cols + 2);
    (
        Row {
            start: ls,
            bs: ws,
            base_col: ws_col,
            bytes,
            complete,
            shown,
            end_col,
        },
        next,
    )
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// ⌥→: end of the next word (bounded scan; skips line breaks like macOS).
fn word_right(text: &Text, off: u64) -> u64 {
    let mut buf = Vec::new();
    text.read(off..off + WORD_JUMP_SCAN, &mut buf);
    if buf.is_empty() {
        return off;
    }
    let mut i = 0;
    while i < buf.len() && !is_word_byte(buf[i]) {
        i += 1;
    }
    while i < buf.len() && is_word_byte(buf[i]) {
        i += 1;
    }
    let p = off + i as u64;
    p + cursor::straddle(text, p)
}

/// ⌥←: start of the previous word (bounded scan; skips line breaks).
fn word_left(text: &Text, off: u64) -> u64 {
    let lo = off.saturating_sub(WORD_JUMP_SCAN);
    let mut buf = Vec::new();
    text.read(lo..off, &mut buf);
    let mut i = buf.len();
    while i > 0 && !is_word_byte(buf[i - 1]) {
        i -= 1;
    }
    while i > 0 && is_word_byte(buf[i - 1]) {
        i -= 1;
    }
    let p = lo + i as u64;
    p + cursor::straddle(text, p)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::text::line_index::LineIndex;

    /// A text whose index has scanned only `data[..upto]`.
    fn text_indexed_upto(data: Vec<u8>, upto: usize) -> Text {
        let idx = Arc::new(LineIndex::build_prefix(&data, upto));
        Text::new(Arc::new(data), idx)
    }

    fn complete(data: Vec<u8>) -> Text {
        let idx = Arc::new(LineIndex::build_sync(&data));
        Text::new(Arc::new(data), idx)
    }

    /// The row builder before the skip was vectorized (whole window read
    /// from the block start); the reference for `build_row`.
    fn build_row_ref(text: &Text, ls: u64, h_col: usize, vis_cols: usize) -> (Row, Next) {
        let m = MAX_LINE_SCAN as usize;
        let len = text.len();
        let k_req = (h_col / m) as u64;
        // Block holding `h_col`: the requested one, or the line's last block if
        // the line ends before it.
        let k = if k_req == 0 {
            0
        } else {
            let edge = ls + k_req * MAX_LINE_SCAN;
            let le = match text.find_forward(ls, (edge + 1).min(len), b'\n') {
                Some(nl) => Some(if nl > ls && cursor::byte_before_is_cr(text, nl) {
                    nl - 1
                } else {
                    nl
                }),
                None if edge >= len => Some(len),
                None => None,
            };
            match le {
                Some(le) => ((le - ls).saturating_sub(1) / MAX_LINE_SCAN).min(k_req),
                None => k_req,
            }
        };
        let bs = cursor::block_start(text, ls, k);
        let base_col = k as usize * m;
        let rel = h_col - base_col;
        let want = (4 * (rel + vis_cols + 2)).min(m + 4 * (vis_cols + 2)) as u64;
        let hi = bs.saturating_add(want).min(len);
        let nl = text.find_forward(bs, hi, b'\n');
        let mut bytes = Vec::new();
        text.read(bs..nl.unwrap_or(hi), &mut bytes);
        let (complete, next) = match nl {
            Some(nl) => {
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
                (true, Next::At(nl + 1))
            }
            None if hi >= len => (true, Next::End),
            None => {
                if bytes.last() == Some(&b'\r') {
                    // Possibly the `\r` of a `\r\n` just past the window.
                    bytes.pop();
                }
                (false, next_start_bounded(text, hi))
            }
        };
        let end_col = if complete {
            cols_from(base_col, &bytes)
        } else {
            h_col + vis_cols + 2
        };
        let shown = render_slice_from(&bytes, base_col, h_col, vis_cols + 2);
        (
            Row {
                start: ls,
                bs,
                base_col,
                bytes,
                complete,
                shown,
                end_col,
            },
            next,
        )
    }

    #[test]
    fn build_row_matches_reference() {
        let mut seed = 11u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // Wide chars straddle tab stops; marks stay at most 4 bytes per
        // column (the window bound both builders assume).
        let units: [&[u8]; 11] = [
            b"a",
            b"\t",
            "\u{e9}".as_bytes(),
            "\u{2713}".as_bytes(),
            "\u{1F600}".as_bytes(),
            b"\xFF",
            b"\r",
            b"xyzw",
            "\u{674E}".as_bytes(),
            "e\u{301}".as_bytes(),
            "\u{D55C}".as_bytes(),
        ];
        let m = MAX_LINE_SCAN as usize;
        let mut data = Vec::new();
        // Lines of many lengths, incl. ones spanning several blocks.
        for len in [0usize, 3, 70, 5000, 200_000, m + 300, 2 * m + 70_000, 90] {
            let start = data.len();
            while data.len() - start < len {
                data.extend_from_slice(units[rnd() as usize % units.len()]);
            }
            data.extend_from_slice(if rnd() % 2 == 0 { b"\n" } else { b"\r\n" });
        }
        data.extend_from_slice(b"tail without newline");
        let t = complete(data.clone());
        // Fresh checkpoints per call, and ones reused across calls.
        let mut kept = RowScan::default();
        let mut starts = vec![0u64];
        let mut ls = 0;
        while let Some(n) = t.next_line_start(ls) {
            starts.push(n);
            ls = n;
        }
        for &ls in &starts {
            for h_col in [
                0usize,
                1,
                2,
                3,
                5,
                77,
                4096,
                60_001,
                199_999,
                400_003,
                m - 3,
                m + 1,
                m + 250,
                2 * m + 17,
                3 * m + 5,
                300_001,
                70_002,
                2 * m + 9,
            ] {
                for vis in [1usize, 80] {
                    let (a, na) = build_row(&t, ls, h_col, vis, &mut RowScan::default());
                    let (a2, _) = build_row(&t, ls, h_col, vis, &mut kept);
                    assert_eq!(
                        (a.bs, a.base_col, &a.shown),
                        (a2.bs, a2.base_col, &a2.shown)
                    );
                    let (b, nb) = build_row_ref(&t, ls, h_col, vis);
                    let ctx = format!("ls {ls} h_col {h_col} vis {vis}");
                    assert_eq!(a.shown, b.shown, "{ctx}");
                    // The narrower window may not reach a line end the
                    // reference saw, but only one past the visible columns.
                    if b.complete && b.end_col <= h_col + vis + 2 {
                        assert!(a.complete, "{ctx}");
                    }
                    if a.complete && b.complete {
                        assert_eq!(a.line_end(), b.line_end(), "{ctx}");
                        assert_eq!(a.end_col, b.end_col, "{ctx}");
                    }
                    let next = |n: &Next| match n {
                        Next::At(p) => Some(*p),
                        Next::End => None,
                        Next::Unknown => Some(u64::MAX),
                    };
                    assert_eq!(next(&na), next(&nb), "{ctx}");
                    // Columns inside the window agree with the reference.
                    for i in (0..=a.bytes.len()).step_by(7) {
                        let p = a.bs + i as u64;
                        if let (Place::At(x), Place::At(y)) = (a.col_of(p), b.col_of(p)) {
                            assert_eq!(x, y, "{ctx} p {p}");
                        }
                    }
                    assert!(a.bytes.len() <= 4 * (vis + 2 + TAB_WIDTH) + 4, "{ctx}");
                }
            }
        }
    }

    #[test]
    fn row_segments_split_at_wide_chars() {
        let segs = |s: &str| -> Vec<(String, usize, usize, bool)> {
            row_segments(s, 10)
                .into_iter()
                .map(|g| (s[g.bytes].to_owned(), g.col, g.cols, g.wide))
                .collect()
        };
        assert_eq!(
            segs("8,李四,Ab\u{301}c😀\u{FE0F}ж"),
            vec![
                ("8,".into(), 10, 2, false),
                ("李".into(), 12, 2, true),
                ("四".into(), 14, 2, true),
                (",Ab\u{301}c".into(), 16, 4, false),
                ("😀\u{FE0F}".into(), 20, 2, true),
                ("ж".into(), 22, 1, false),
            ]
        );
        assert_eq!(segs("\u{301}x"), vec![("\u{301}x".into(), 10, 1, false)]);
        assert!(segs("").is_empty());
    }

    #[test]
    fn click_column_maps_to_nearest_boundary() {
        // a 0, 李 1-2, \t 3, b 4: "a李\tb"
        let t = complete("a李\tb\n".as_bytes().to_vec());
        let (row, _) = build_row(&t, 0, 0, 80, &mut RowScan::default());
        let at = |x: f32| row.offset_near(&t, 0, x);
        assert_eq!(at(-3.0), 0);
        assert_eq!(at(0.4), 0);
        assert_eq!(at(0.6), 1);
        assert_eq!(at(1.9), 1); // left half of 李
        assert_eq!(at(2.0), 4); // right half
        assert_eq!(at(2.9), 4);
        assert_eq!(at(3.4), 4); // tab spans 3..4 (1 column)
        assert_eq!(at(3.6), 5);
        assert_eq!(at(4.6), 6);
        assert_eq!(at(99.0), 6);
        // Scrolled one column right: x is relative to h_col.
        let (row, _) = build_row(&t, 0, 2, 80, &mut RowScan::default());
        assert_eq!(row.shown, " \tb".replace('\t', " "));
        assert_eq!(row.offset_near(&t, 2, 0.1), 4); // x = 2.1
        assert_eq!(row.offset_near(&t, 2, -0.2), 1); // x = 1.8
        assert_eq!(row.offset_near(&t, 2, -0.9), 1);
    }

    #[test]
    fn checkpoints_survive_edits() {
        let line = |c: u8, n: usize| {
            let mut v: Vec<u8> = (0..n).map(|i| if i % 7 == 0 { b'\t' } else { c }).collect();
            v.push(b'\n');
            v
        };
        let base: Vec<u8> = [
            line(b'a', 900_000),
            line(b'b', 700_000),
            line(b'c', 800_000),
        ]
        .concat();
        let starts = |t: &Text| {
            let mut v = vec![0u64];
            while let Some(n) = t.next_line_start(*v.last().unwrap()) {
                v.push(n);
            }
            v
        };
        // (edit range, inserted bytes)
        let edits: [(std::ops::Range<u64>, &[u8]); 6] = [
            (650_000..650_000, b"xyz"),
            (100..100, b"\n"),
            (899_990..900_010, b""),
            (900_001..900_001, b"q\tq"),
            (0..0, b"\xE2\x9C"),
            (1_000_000..1_000_005, b"\n\n"),
        ];
        for (r, ins) in edits {
            let t1 = complete(base.clone());
            let mut scan = RowScan::default();
            for &ls in &starts(&t1) {
                for h in [600_000usize, 640_000] {
                    build_row(&t1, ls, h, 80, &mut scan);
                }
            }
            let mut data = base.clone();
            data.splice(r.start as usize..r.end as usize, ins.iter().copied());
            let t2 = complete(data);
            scan.shift(r.start, r.end, ins.len() as u64);
            for &ls in &starts(&t2) {
                for h in [599_000usize, 650_000, 610_003] {
                    let (a, _) = build_row(&t2, ls, h, 80, &mut scan);
                    let (b, _) = build_row(&t2, ls, h, 80, &mut RowScan::default());
                    assert_eq!(
                        (a.bs, a.base_col, &a.shown),
                        (b.bs, b.base_col, &b.shown),
                        "edit {r:?} ls {ls} h {h}"
                    );
                }
            }
        }
    }

    #[test]
    fn last_page_estimate_matches_walk_up() {
        let mut cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"a".to_vec(),
            b"a\n".to_vec(),
            b"a\nb\nc".to_vec(),
        ];
        cases.push(
            (0..20_000)
                .flat_map(|i| format!("row {i}\n").into_bytes())
                .collect(),
        );
        cases.push(
            (0..20_000)
                .flat_map(|i| format!("row {i}\n").into_bytes())
                .chain(*b"tail")
                .collect(),
        );
        for data in cases {
            for rows in [1, 2, 45] {
                let t = complete(data.clone());
                let want = walk_up(&t, t.line_start(t.len()), rows - 1);
                let u = text_indexed_upto(data.clone(), 0);
                assert_eq!(
                    last_page_estimate(&u, rows),
                    want,
                    "{} bytes, {rows} rows",
                    data.len()
                );
            }
        }
    }

    #[test]
    fn last_page_estimate_on_giant_tail_line_is_bounded() {
        let mut data = b"head\n".to_vec();
        data.extend(std::iter::repeat_n(b'x', 3 << 20));
        let u = text_indexed_upto(data.clone(), 0);
        let len = data.len() as u64;
        assert_eq!(last_page_estimate(&u, 10), len - LAST_PAGE_SCAN);
    }

    #[test]
    fn next_start_is_bounded_until_indexed() {
        let mut data = vec![b'x'; 3 << 20];
        data.extend_from_slice(b"\nnext\n");
        let nl = 3u64 << 20;
        let u = text_indexed_upto(data.clone(), 0);
        assert!(matches!(next_start_bounded(&u, 0), Next::Unknown));
        assert!(matches!(next_start_bounded(&u, nl - 10), Next::At(p) if p == nl + 1));
        let c = complete(data.clone());
        assert!(matches!(next_start_bounded(&c, 0), Next::At(p) if p == nl + 1));
        assert!(matches!(next_start_bounded(&c, nl + 1), Next::At(p) if p == data.len() as u64));
        let short = text_indexed_upto(b"abc".to_vec(), 0);
        assert!(matches!(next_start_bounded(&short, 0), Next::End));
    }

    /// Click → byte → column round trips agree between the row builder,
    /// `cursor` and `layout` on random lines mixing ASCII, tabs, wide chars,
    /// combining marks, invalid UTF-8, lone `\r` and `\r\n`.
    #[test]
    fn columns_round_trip_between_row_cursor_and_layout() {
        let mut seed = 0x9E37_79B9u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let units: [&[u8]; 16] = [
            b"a",
            b"Zq",
            b"\t",
            "\u{e9}".as_bytes(),
            "e\u{301}".as_bytes(),
            "e\u{323}\u{302}".as_bytes(), // NFD Vietnamese: 5 bytes, 1 column
            "\u{674E}".as_bytes(),
            "\u{65E5}\u{672C}".as_bytes(),
            "\u{D55C}".as_bytes(),
            "\u{FF21}".as_bytes(),
            "\u{1F600}\u{FE0F}".as_bytes(),
            "\u{1F468}\u{200D}\u{1F469}".as_bytes(),
            b"\xFF",
            b"\xE2\x82",
            b"\r",
            "\u{301}".as_bytes(),
        ];
        for round in 0..300 {
            let mut data = Vec::new();
            for _ in 0..4 {
                for _ in 0..rnd() % 40 {
                    data.extend_from_slice(units[rnd() as usize % units.len()]);
                }
                data.extend_from_slice(if rnd() % 2 == 0 { b"\n" } else { b"\r\n" });
            }
            let t = complete(data.clone());
            let mut ls = 0u64;
            loop {
                let le = cursor::line_end(&t, ls);
                let mut ps = vec![ls];
                while *ps.last().unwrap() < le {
                    ps.push(cursor::next_char(&t, *ps.last().unwrap()));
                }
                assert_eq!(*ps.last().unwrap(), le, "round {round}");
                let cols: Vec<usize> = ps.iter().map(|&p| cursor::col_of(&t, p)).collect();
                for (j, &p) in ps.iter().enumerate() {
                    let c = cols[j];
                    let ctx = format!(
                        "round {round} ls {ls} p {p} c {c} {:?}",
                        &data[ls as usize..le as usize]
                    );
                    if j + 1 < ps.len() {
                        assert!(cols[j + 1] >= c, "{ctx}");
                        if cols[j + 1] == c {
                            // Only zero-width chars at a line start.
                            assert_eq!(p, ls, "{ctx}");
                            continue;
                        }
                    }
                    assert_eq!(cursor::offset_at_col(&t, ls, c), p, "{ctx}");
                    assert_eq!(cursor::move_lines(&t, p, 0, c), p, "{ctx}");
                    for h_col in [0, 1, 2, 3, 5, c.saturating_sub(1), c] {
                        let vis = 12;
                        let (row, _) = build_row(&t, ls, h_col, vis, &mut RowScan::default());
                        let ctx = format!("{ctx} h_col {h_col}");
                        if c < h_col || c > h_col + vis {
                            continue;
                        }
                        assert!(matches!(row.col_of(p), Place::At(x) if x == c), "{ctx}");
                        assert_eq!(row.offset_at(&t, c), p, "{ctx}");
                        let dx = (c - h_col) as f32;
                        assert_eq!(row.offset_near(&t, h_col, dx + 0.2), p, "{ctx}");
                        if c > h_col && j > 0 {
                            assert_eq!(row.offset_near(&t, h_col, dx - 0.1), p, "{ctx}");
                        }
                        // The rendered row shows the char at `p` on column `c`.
                        if p < le && c < h_col + vis {
                            let mut b = Vec::new();
                            t.read(p..next_char_raw(&t, p), &mut b);
                            if let Ok(s) = std::str::from_utf8(&b) {
                                let ch = s.chars().next().unwrap();
                                if ch != '\t' && ch != '\r' {
                                    let mut col = h_col;
                                    let mut found = None;
                                    for x in row.shown.chars() {
                                        if col == c && crate::view::layout::char_cols(x) > 0 {
                                            found = Some(x);
                                            break;
                                        }
                                        col += crate::view::layout::char_cols(x);
                                    }
                                    assert_eq!(found, Some(ch), "{ctx} shown {:?}", row.shown);
                                }
                            }
                        }
                    }
                }
                match t.next_line_start(ls) {
                    Some(n) => ls = n,
                    None => break,
                }
            }
        }
    }

    /// Columns of several bytes each (NFD Vietnamese, stacked marks, ZWJ
    /// sequences) still fill the row, also scrolled far right.
    #[test]
    fn rows_fill_with_long_zero_width_sequences() {
        for unit in [
            "e\u{323}\u{302}",
            "a\u{301}\u{302}\u{303}\u{304}",
            "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
        ] {
            let mut data = unit.repeat(5000).into_bytes();
            data.push(b'\n');
            let t = complete(data);
            let total = cursor::col_of(&t, cursor::line_end(&t, 0));
            for h in [0usize, 100, 2000, total - 40] {
                let (row, _) = build_row(&t, 0, h, 80, &mut RowScan::default());
                let want = (total - h).min(82);
                let got = crate::view::layout::str_cols(&row.shown);
                assert!(got >= want && got <= want + 1, "{unit:?} h {h}: {got}");
                assert_eq!(row.base_col, h / TAB_WIDTH * TAB_WIDTH, "{unit:?} h {h}");
            }
        }
        // Pathological stacks are cut at MAX_ROW_BYTES, not read whole.
        let mut data = b"x".to_vec();
        data.extend("\u{301}".repeat(200_000).as_bytes());
        data.extend(b"yz\n");
        let t = complete(data);
        let (row, _) = build_row(&t, 0, 0, 80, &mut RowScan::default());
        assert!(row.bytes.len() as u64 <= MAX_ROW_BYTES);
        assert!(!row.complete);
    }

    /// One UTF-8 unit (no mark grouping).
    fn next_char_raw(t: &Text, p: u64) -> u64 {
        let mut b = Vec::new();
        t.read(p..(p + 4).min(t.len()), &mut b);
        p + match b[0] {
            x if x < 0x80 => 1,
            _ => crate::view::layout::non_ascii_len(&b, 0).0 as u64,
        }
    }
}
