//! Go-to-line box (⌘L): digits only, Enter goes, Esc cancels.
//!
//! The app resolves the line with `Text::offset_of_line`; while the index
//! hasn't reached it the request stays in [`GotoLine::pending`] and is
//! retried every frame.

use egui::text::CCursorRange;
use egui::text_edit::TextEditState;
use egui::{Id, Key, Modifiers, TextEdit, Ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GotoAction {
    /// 1-based line.
    Go(u64),
    Close,
}

#[derive(Default)]
pub struct GotoLine {
    pub open: bool,
    pub input: String,
    /// 1-based line waiting for the index.
    pending: Option<u64>,
    /// Shown at the right (e.g. "indexing… 40%").
    pub info: String,
    focus: bool,
}

/// Longest accepted input (keeps the number inside `u64`).
const MAX_DIGITS: usize = 18;

impl GotoLine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn field_id() -> Id {
        Id::unique("jafte_goto_field")
    }

    pub fn open(&mut self) {
        self.open = true;
        self.focus = true;
    }

    pub fn pending(&self) -> Option<u64> {
        self.pending
    }

    pub fn set_pending(&mut self, line: Option<u64>) {
        self.pending = line;
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<GotoAction> {
        let id = Self::field_id();
        let mut act = None;
        if ui.memory(|m| m.has_focus(id)) {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::NONE, Key::Enter) {
                    act = self
                        .input
                        .parse::<u64>()
                        .ok()
                        .map(|n| GotoAction::Go(n.max(1)));
                } else if i.consume_key(Modifiers::NONE, Key::Escape) {
                    act = Some(GotoAction::Close);
                }
            });
        }
        ui.horizontal(|ui| {
            ui.label("Go to line");
            let r = ui.add(
                TextEdit::singleline(&mut self.input)
                    .id(id)
                    .desired_width(120.0)
                    .hint_text("line number")
                    .return_key(None),
            );
            if r.changed() {
                self.input.retain(|c| c.is_ascii_digit());
                self.input.truncate(MAX_DIGITS);
            }
            if self.focus {
                self.focus = false;
                r.request_focus();
                if let Some(mut st) = TextEditState::load(ui.ctx(), id) {
                    st.cursor
                        .set_char_range(Some(CCursorRange::select_all_str(&self.input)));
                    st.store(ui.ctx(), id);
                }
            }
            if ui.button("Go").clicked() {
                act = self
                    .input
                    .parse::<u64>()
                    .ok()
                    .map(|n| GotoAction::Go(n.max(1)));
            }
            ui.label(&self.info);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Close").clicked() {
                    act = Some(GotoAction::Close);
                }
            });
        });
        if act == Some(GotoAction::Close) {
            self.close(ui.ctx());
        }
        act
    }

    pub fn close(&mut self, ctx: &egui::Context) {
        self.open = false;
        self.pending = None;
        self.info.clear();
        ctx.memory_mut(|m| m.surrender_focus(Self::field_id()));
    }
}
