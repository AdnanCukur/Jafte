//! Find bar (⌘F): query field, case toggle, next/prev, match info.
//!
//! Only widget state lives here; the app runs the search and count jobs and
//! fills [`FindBar::info`].

use egui::text::CCursorRange;
use egui::text_edit::TextEditState;
use egui::{Id, Key, Modifiers, TextEdit, Ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindAction {
    Next,
    Prev,
    /// The query or the case toggle changed.
    Changed,
    Close,
}

#[derive(Default)]
pub struct FindBar {
    pub open: bool,
    pub query: String,
    pub case_sensitive: bool,
    /// Match info shown at the right ("3 matches", "counting…").
    pub info: String,
    /// Focus (and select all in) the field on the next `show`.
    focus: bool,
}

impl FindBar {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn field_id() -> Id {
        Id::unique("jafte_find_field")
    }

    /// Opens the bar and focuses its field. `prefill` replaces the query.
    /// Returns true if the query changed.
    pub fn open_with(&mut self, prefill: Option<String>) -> bool {
        self.open = true;
        self.focus = true;
        match prefill {
            Some(p) if p != self.query => {
                self.query = p;
                true
            }
            _ => false,
        }
    }

    pub fn show(&mut self, ui: &mut Ui) -> Option<FindAction> {
        let id = Self::field_id();
        let mut act = None;
        // Enter / Shift+Enter / Esc in the field (consumed before the
        // TextEdit sees them; it has no return key).
        if ui.memory(|m| m.has_focus(id)) {
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::SHIFT, Key::Enter) {
                    act = Some(FindAction::Prev);
                } else if i.consume_key(Modifiers::NONE, Key::Enter) {
                    act = Some(FindAction::Next);
                } else if i.consume_key(Modifiers::NONE, Key::Escape) {
                    act = Some(FindAction::Close);
                }
            });
        }
        let mut refocus = false;
        ui.horizontal(|ui| {
            ui.label("Find");
            let r = ui.add(
                TextEdit::singleline(&mut self.query)
                    .id(id)
                    .desired_width(280.0)
                    .hint_text("Search")
                    .return_key(None),
            );
            if self.focus {
                self.focus = false;
                r.request_focus();
                if let Some(mut st) = TextEditState::load(ui.ctx(), id) {
                    st.cursor
                        .set_char_range(Some(CCursorRange::select_all_str(&self.query)));
                    st.store(ui.ctx(), id);
                }
            }
            if r.changed() {
                act = Some(FindAction::Changed);
            }
            if ui
                .selectable_label(self.case_sensitive, "Aa")
                .on_hover_text("Match case")
                .clicked()
            {
                self.case_sensitive = !self.case_sensitive;
                act = Some(FindAction::Changed);
                refocus = true;
            }
            if ui.button("Prev").on_hover_text("⇧⌘G").clicked() {
                act = Some(FindAction::Prev);
                refocus = true;
            }
            if ui.button("Next").on_hover_text("⌘G").clicked() {
                act = Some(FindAction::Next);
                refocus = true;
            }
            ui.label(&self.info);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Done").clicked() {
                    act = Some(FindAction::Close);
                }
            });
        });
        // A click on a button takes focus off the field, and the editor
        // grabs it when nothing is focused: typing would then overwrite the
        // selected match. Keep the keyboard in the field.
        if refocus {
            ui.memory_mut(|m| m.request_focus(id));
        }
        if act == Some(FindAction::Close) {
            self.close(ui.ctx());
        }
        act
    }

    pub fn close(&mut self, ctx: &egui::Context) {
        self.open = false;
        self.info.clear();
        ctx.memory_mut(|m| m.surrender_focus(Self::field_id()));
    }
}
