//! The document tab strip: compact tabs with a dirty dot and a close button,
//! scrolled horizontally (wheel / trackpad) when they don't fit.
//!
//! Only widget state lives here; the app owns the tabs and acts on the
//! returned [`TabAction`].

use egui::text::{LayoutJob, TextWrapping};
use egui::{
    Color32, CornerRadius, FontId, Id, Pos2, Rect, Sense, Stroke, Ui, Vec2,
    Role, WidgetInfo,
};

/// Strip height in points.
pub const HEIGHT: f32 = 30.0;
const PAD_L: f32 = 12.0;
const PAD_R: f32 = 6.0;
const GAP: f32 = 6.0;
/// Square slot at the right of a tab for the dirty dot / close button.
const SLOT: f32 = 16.0;
const MIN_W: f32 = 96.0;
const MAX_W: f32 = 220.0;
const ACCENT_H: f32 = 2.0;
const FONT_SIZE: f32 = 13.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAction {
    Activate(usize),
    Close(usize),
    /// Drag to reorder: move the tab at `from` to `to`.
    Move { from: usize, to: usize },
}

/// What the strip shows for one tab.
pub struct TabLabel {
    pub id: u64,
    pub name: String,
    pub tooltip: String,
    pub dirty: bool,
}

#[derive(Default)]
pub struct TabStrip {
    /// Horizontal scroll in points.
    offset: f32,
    /// Scroll the active tab into view on the next `show`.
    reveal: bool,
}

struct Colors {
    strip: Color32,
    active: Color32,
    hover: Color32,
    text: Color32,
    text_active: Color32,
    line: Color32,
    accent: Color32,
    button_hover: Color32,
}

fn colors(ui: &Ui) -> Colors {
    let v = ui.visuals();
    let dark = v.dark_mode;
    // The editor fills its text area with `extreme_bg_color`: the active tab
    // uses it too, so it reads as the front sheet.
    let active = v.extreme_bg_color;
    // Behind the tabs: a step away from the editor (lighter in dark mode,
    // darker in light mode).
    let strip = if dark {
        v.panel_fill.lerp_to_gamma(Color32::WHITE, 0.035)
    } else {
        v.panel_fill.lerp_to_gamma(Color32::BLACK, 0.055)
    };
    Colors {
        strip,
        active,
        hover: strip.lerp_to_gamma(active, 0.5),
        text: v.text_color().gamma_multiply(0.72),
        text_active: v.strong_text_color(),
        line: v.widgets.noninteractive.bg_stroke.color,
        accent: if dark {
            Color32::from_rgb(0x4c, 0x9a, 0xff)
        } else {
            Color32::from_rgb(0x1f, 0x6f, 0xeb)
        },
        button_hover: if dark {
            Color32::from_white_alpha(28)
        } else {
            Color32::from_black_alpha(22)
        },
    }
}

impl TabStrip {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scrolls the active tab into view on the next frame.
    pub fn reveal_active(&mut self) {
        self.reveal = true;
    }

    pub fn show(&mut self, ui: &mut Ui, tabs: &[TabLabel], active: usize) -> Option<TabAction> {
        let c = colors(ui);
        let font = FontId::proportional(FONT_SIZE);
        let (rect, strip_resp) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), HEIGHT), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, c.strip);

        // Lay out: name galleys (elided to the max width) and tab widths.
        let max_text = MAX_W - PAD_L - GAP - SLOT - PAD_R;
        let galleys: Vec<_> = tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let color = if i == active { c.text_active } else { c.text };
                let mut job = LayoutJob::simple_singleline(t.name.clone(), font.clone(), color);
                job.wrap = TextWrapping::truncate_at_width(max_text);
                ui.fonts_mut(|f| f.layout_job(job))
            })
            .collect();
        let widths: Vec<f32> = galleys
            .iter()
            .map(|g| (PAD_L + g.size().x + GAP + SLOT + PAD_R).clamp(MIN_W, MAX_W).round())
            .collect();
        let total: f32 = widths.iter().sum();

        // Scroll: wheel / trackpad (either axis) while hovered.
        let max_off = (total - rect.width()).max(0.0);
        if strip_resp.hovered() || ui.rect_contains_pointer(rect) {
            let d = ui.input(|i| i.smooth_scroll_delta);
            let d = if d.x.abs() > d.y.abs() { d.x } else { d.y };
            if d != 0.0 {
                self.offset -= d;
                ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
            }
        }
        if self.reveal && active < widths.len() {
            self.reveal = false;
            let x0: f32 = widths[..active].iter().sum();
            let x1 = x0 + widths[active];
            if x0 < self.offset {
                self.offset = x0;
            } else if x1 > self.offset + rect.width() {
                self.offset = x1 - rect.width();
            }
        }
        self.offset = self.offset.clamp(0.0, max_off).round();

        // Bottom border; the active tab covers it so it joins the editor.
        let base_y = rect.bottom() - 0.5;
        painter.line_segment(
            [Pos2::new(rect.left(), base_y), Pos2::new(rect.right(), base_y)],
            Stroke::new(1.0, c.line),
        );

        let mut act = None;
        let pointer = ui.input(|i| i.pointer.interact_pos());
        let mut x = rect.left() - self.offset;
        let mut rects = Vec::with_capacity(tabs.len());
        let mut hovered_idx = None;
        for (i, t) in tabs.iter().enumerate() {
            let r = Rect::from_min_size(Pos2::new(x, rect.top()), Vec2::new(widths[i], HEIGHT));
            x += widths[i];
            rects.push(r);
            let vis = r.intersect(rect);
            if vis.width() <= 0.0 {
                continue;
            }
            let id = Id::unique(("jafte_tab", t.id));
            let resp = ui.interact(vis, id, Sense::click_and_drag());
            let selected = i == active;
            resp.widget_info(|| {
                WidgetInfo::selected(Role::Tab, true, selected, &t.name)
            });
            // Pointer over the tab, close button included.
            if ui.rect_contains_pointer(vis) {
                hovered_idx = Some(i);
            }
            if resp.clicked() || resp.drag_started() {
                act = Some(TabAction::Activate(i));
            }
            if resp.middle_clicked() {
                act = Some(TabAction::Close(i));
            }
            if resp.dragged() && pointer.is_some() {
                // The target (the tab under the pointer) is resolved below,
                // once all rects are known.
                act = Some(TabAction::Move { from: i, to: i });
            }
            resp.on_hover_text(&t.tooltip);

            // Close button (on top of the tab).
            let slot = Rect::from_center_size(
                Pos2::new(r.right() - PAD_R - SLOT / 2.0, r.center().y),
                Vec2::splat(SLOT),
            );
            let show_close = selected || hovered_idx == Some(i);
            if show_close && slot.intersects(rect) {
                let close = ui.interact(slot.intersect(rect), id.with("close"), Sense::click());
                close.widget_info(|| {
                    WidgetInfo::labeled(Role::Button, true, format!("Close {}", t.name))
                });
                if close.clicked() {
                    act = Some(TabAction::Close(i));
                }
                if close.hovered() {
                    painter.rect_filled(slot, CornerRadius::same(4), c.button_hover);
                }
            }
        }

        // Resolve a drag target from the pointer position.
        if let (Some(TabAction::Move { from, .. }), Some(p)) = (act, pointer) {
            let to = rects
                .iter()
                .position(|r| p.x >= r.left() && p.x < r.right())
                .unwrap_or(if p.x < rect.left() { 0 } else { tabs.len() - 1 });
            act = (to != from).then_some(TabAction::Move { from, to });
        }

        // Paint.
        for (i, (t, r)) in tabs.iter().zip(&rects).enumerate() {
            if !r.intersects(rect) {
                continue;
            }
            let selected = i == active;
            let hovered = hovered_idx == Some(i);
            if selected {
                painter.rect_filled(*r, CornerRadius::ZERO, c.active);
                painter.rect_filled(
                    Rect::from_min_size(r.min, Vec2::new(r.width(), ACCENT_H)),
                    CornerRadius::ZERO,
                    c.accent,
                );
                // Side edges, so the front sheet stands out from the strip.
                for xx in [r.left() + 0.5, r.right() - 0.5] {
                    painter.line_segment(
                        [Pos2::new(xx, r.top()), Pos2::new(xx, r.bottom())],
                        Stroke::new(1.0, c.line),
                    );
                }
            } else {
                if hovered {
                    painter.rect_filled(*r, CornerRadius::ZERO, c.hover);
                }
                // Separator to the right, unless next to the active tab.
                let next_active = i + 1 == active;
                if !hovered && !next_active && hovered_idx != Some(i + 1) {
                    let xx = r.right() - 0.5;
                    painter.line_segment(
                        [Pos2::new(xx, r.top() + 8.0), Pos2::new(xx, r.bottom() - 8.0)],
                        Stroke::new(1.0, c.line),
                    );
                }
            }
            let g = &galleys[i];
            let text_pos = Pos2::new(r.left() + PAD_L, r.center().y - g.size().y / 2.0);
            painter.galley(text_pos, g.clone(), c.text);

            // Slot: × on the active / hovered tab, ● when dirty otherwise.
            let center = Pos2::new(r.right() - PAD_R - SLOT / 2.0, r.center().y);
            let col = if selected { c.text_active } else { c.text };
            if selected || hovered {
                let close_hovered = ui
                    .input(|i| i.pointer.hover_pos())
                    .is_some_and(|p| Rect::from_center_size(center, Vec2::splat(SLOT)).contains(p));
                if t.dirty && !close_hovered {
                    painter.circle_filled(center, 3.5, col);
                } else {
                    let h = 3.5;
                    let s = Stroke::new(1.3, col);
                    painter.line_segment([center + Vec2::new(-h, -h), center + Vec2::new(h, h)], s);
                    painter.line_segment([center + Vec2::new(-h, h), center + Vec2::new(h, -h)], s);
                }
            } else if t.dirty {
                painter.circle_filled(center, 3.5, col);
            }
        }
        act
    }
}
