//! Headless interaction tests for EditorView and JafteApp (egui_kittest).

use std::time::Instant;

use egui::{
    Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, TouchPhase,
};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use jafte::app::JafteApp;
use jafte::text::document::Document;
use jafte::view::cursor::Selection;
use jafte::view::editor::EditorView;

struct St {
    ed: EditorView,
    doc: Document,
    status: Option<String>,
    editable: bool,
}

fn harness(bytes: Vec<u8>) -> Harness<'static, St> {
    let st = St {
        ed: EditorView::new(),
        doc: Document::from_bytes(bytes),
        status: None,
        editable: true,
    };
    let mut h = Harness::builder()
        .with_size(egui::vec2(800.0, 600.0))
        // Invalid bytes render as U+FFFD, which the test fonts lack.
        .allow_missing_glyphs()
        .build_ui_state(
            |ui, st: &mut St| {
                let r = st.ed.show(ui, &mut st.doc, st.editable);
                if r.status.is_some() {
                    st.status = r.status;
                }
            },
            st,
        );
    // Focus is requested on the first frame and granted on the next.
    h.run_steps(3);
    h
}

fn content(doc: &Document) -> Vec<u8> {
    let mut v = Vec::new();
    doc.text().read(0..doc.text().len(), &mut v);
    v
}

fn press(h: &mut Harness<'static, St>, m: Modifiers, k: Key) {
    h.key_press_modifiers(m, k);
    h.run_steps(2);
}

fn text(h: &mut Harness<'static, St>, s: &str) {
    h.event(Event::Text(s.into()));
    h.run_steps(2);
}

fn lines(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| format!("line {i}\n").into_bytes())
        .collect()
}

#[test]
fn typing_enter_backspace_undo() {
    let mut h = harness(b"hello\nworld\n".to_vec());
    text(&mut h, "X");
    text(&mut h, "Y");
    assert_eq!(content(&h.state().doc), b"XYhello\nworld\n");
    assert_eq!(h.state().ed.sel, Selection::caret(2));
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(content(&h.state().doc), b"XY\nhello\nworld\n");
    press(&mut h, Modifiers::NONE, Key::Backspace);
    assert_eq!(content(&h.state().doc), b"XYhello\nworld\n");
    press(&mut h, Modifiers::NONE, Key::Tab);
    assert_eq!(content(&h.state().doc), b"XY\thello\nworld\n");
    press(&mut h, Modifiers::NONE, Key::Delete);
    assert_eq!(content(&h.state().doc), b"XY\tello\nworld\n");
    // Undo everything back to the original.
    for _ in 0..10 {
        press(&mut h, Modifiers::COMMAND, Key::Z);
    }
    assert_eq!(content(&h.state().doc), b"hello\nworld\n");
    assert!(!h.state().doc.is_dirty());
    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    assert_eq!(content(&h.state().doc), b"XYhello\nworld\n");
}

#[test]
fn crlf_enter_and_motion() {
    let mut h = harness(b"ab\r\ncd\r\n".to_vec());
    press(&mut h, Modifiers::NONE, Key::End);
    assert_eq!(h.state().ed.sel.head, 2);
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    assert_eq!(h.state().ed.sel.head, 4);
    press(&mut h, Modifiers::NONE, Key::ArrowLeft);
    assert_eq!(h.state().ed.sel.head, 2);
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(content(&h.state().doc), b"ab\r\n\r\ncd\r\n");
    // Paste converts newlines to the document's line ending.
    h.event(Event::Paste("x\ny".into()));
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), b"ab\r\nx\r\ny\r\ncd\r\n");
}

#[test]
fn arrows_selection_and_select_all() {
    let mut h = harness(b"abc\nde\nfghij\n".to_vec());
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    assert_eq!(h.state().ed.sel.head, 3);
    // Down through the shorter line keeps the preferred column.
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    assert_eq!(h.state().ed.sel.head, 6);
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    assert_eq!(h.state().ed.sel.head, 10);
    press(&mut h, Modifiers::SHIFT, Key::ArrowLeft);
    press(&mut h, Modifiers::SHIFT, Key::ArrowLeft);
    assert_eq!(h.state().ed.sel.range(), 8..10); // "gh"
    text(&mut h, "Z");
    assert_eq!(content(&h.state().doc), b"abc\nde\nfZij\n");
    press(&mut h, Modifiers::COMMAND, Key::ArrowUp);
    assert_eq!(h.state().ed.sel.head, 0);
    press(
        &mut h,
        Modifiers::COMMAND | Modifiers::SHIFT,
        Key::ArrowRight,
    );
    assert_eq!(h.state().ed.sel.range(), 0..3);
    press(&mut h, Modifiers::ALT, Key::ArrowRight);
    assert_eq!(h.state().ed.sel, Selection::caret(6));
    press(&mut h, Modifiers::COMMAND, Key::A);
    assert_eq!(h.state().ed.sel.range(), 0..12);
    press(&mut h, Modifiers::NONE, Key::Backspace);
    assert_eq!(content(&h.state().doc), b"");
}

#[test]
fn copy_cut_and_cap() {
    let mut h = harness(b"one two".to_vec());
    press(&mut h, Modifiers::COMMAND, Key::A);
    h.event(Event::Copy);
    h.step();
    let copied = h
        .output()
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(t) if t == "one two"));
    assert!(copied, "{:?}", h.output().platform_output.commands);
    h.event(Event::Cut);
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), b"");

    let big = vec![b'a'; 64 * 1024 * 1024 + 1];
    let mut h = harness(big);
    press(&mut h, Modifiers::COMMAND, Key::A);
    h.event(Event::Cut);
    h.run_steps(2);
    assert_eq!(h.state().doc.text().len(), 64 * 1024 * 1024 + 1);
    assert_eq!(
        h.state().status.as_deref(),
        Some("selection too large to copy")
    );
}

#[test]
fn read_only_ignores_edits() {
    let mut h = harness(b"abc".to_vec());
    h.state_mut().editable = false;
    text(&mut h, "X");
    press(&mut h, Modifiers::NONE, Key::Backspace);
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    assert_eq!(content(&h.state().doc), b"abc");
    assert_eq!(h.state().ed.sel.head, 1);
}

fn wheel(h: &mut Harness<'static, St>, dy: f32) {
    h.event(Event::PointerMoved(Pos2::new(400.0, 300.0)));
    h.event(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: egui::vec2(0.0, dy),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    });
    // Smooth scrolling spreads the delta over a few frames.
    h.run_steps(30);
}

#[test]
fn wheel_scroll_moves_top_by_lines() {
    let mut h = harness(lines(10_000));
    assert_eq!(h.state().ed.top(), 0);
    wheel(&mut h, -2000.0);
    let top = h.state().ed.top();
    assert!(top > 0);
    let t = h.state().doc.text();
    assert_eq!(t.line_start(top), top, "top is a line start");
    wheel(&mut h, 4000.0);
    assert_eq!(h.state().ed.top(), 0);
}

#[test]
fn cmd_down_reveals_end_and_page_down() {
    let mut h = harness(lines(100_000));
    press(&mut h, Modifiers::NONE, Key::PageDown);
    let head = h.state().ed.sel.head;
    let line = h.state().doc.text().line_of_offset(head).unwrap();
    assert!(line > 10, "page down moved {line} lines");
    assert!(h.state().ed.top() > 0);
    press(&mut h, Modifiers::COMMAND, Key::ArrowDown);
    let len = h.state().doc.text().len();
    assert_eq!(h.state().ed.sel.head, len);
    let t = h.state().doc.text();
    let top_line = t.line_of_offset(h.state().ed.top()).unwrap();
    let last = t.line_count().unwrap() - 1;
    assert!(
        last - top_line < 60,
        "end visible: top {top_line} last {last}"
    );
    // Typing at the end keeps it visible and edits there.
    text(&mut h, "!");
    assert_eq!(h.state().doc.text().len(), len + 1);
    press(&mut h, Modifiers::COMMAND, Key::ArrowUp);
    assert_eq!(h.state().ed.top(), 0);
}

fn click(h: &mut Harness<'static, St>, p: Pos2, m: Modifiers) {
    h.event(Event::PointerMoved(p));
    h.event_modifiers(
        Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: m,
        },
        m,
    );
    h.event_modifiers(
        Event::PointerButton {
            pos: p,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: m,
        },
        m,
    );
    h.run_steps(2);
}

#[test]
fn click_and_shift_click_place_caret() {
    let mut h = harness(lines(50));
    // Row 3 (0-based 2), far right of the text: end of "line 2".
    click(&mut h, Pos2::new(700.0, 2.5 * 17.0), Modifiers::NONE);
    let t = h.state().doc.text();
    let head = h.state().ed.sel.head;
    assert_eq!(t.line_of_offset(head), Some(2));
    assert_eq!(head, cursor_line_end(t, head));
    // Shift-click on row 1 extends the selection.
    click(&mut h, Pos2::new(700.0, 0.5 * 17.0), Modifiers::SHIFT);
    let r = h.state().ed.sel.range();
    assert!(r.start < r.end);
    assert_eq!(h.state().doc.text().line_of_offset(r.start), Some(0));
}

fn cursor_line_end(t: &jafte::text::text::Text, off: u64) -> u64 {
    jafte::view::cursor::line_end(t, off)
}

#[test]
fn scrollbar_drag_jumps() {
    let mut h = harness(lines(100_000));
    // Press near the bottom of the scrollbar track (right edge).
    let p = Pos2::new(795.0, 590.0);
    h.event(Event::PointerMoved(p));
    h.event(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    let len = h.state().doc.text().len();
    let top = h.state().ed.top();
    assert!(top > len / 2, "top {top} of {len}");
    h.event(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
}

#[test]
fn giant_tabbed_line_end_shows_text_and_caret_row() {
    // Tabs make columns outrun bytes, so the last block's columns run past
    // its nominal block range (here the last block is nearly 1 MiB, so its
    // columns pass 50 * MAX_LINE_SCAN); the row must still render there.
    let unit = b"0123456789abcdefghij\t";
    let mut big: Vec<u8> = unit.iter().copied().cycle().take((50 << 20) - 11).collect();
    big.extend_from_slice(b"END");
    let len = big.len() as u64;
    let mut h = harness(big);
    press(&mut h, Modifiers::NONE, Key::End);
    assert_eq!(h.state().ed.sel.head, len);
    let rows = h.state().ed.visible_rows();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].1.trim_end().ends_with("END"),
        "row: {:?}",
        rows[0].1
    );
    // Home goes back and shows the start.
    press(&mut h, Modifiers::NONE, Key::Home);
    assert!(h.state().ed.visible_rows()[0]
        .1
        .starts_with("0123456789abcdefghij    0123"));
}

#[test]
fn scrolled_far_right_short_rows_are_empty() {
    let mut big = vec![b'x'; 3 << 20];
    big.extend_from_slice(b"\nshort\n");
    let mut h = harness(big);
    press(&mut h, Modifiers::NONE, Key::End);
    let rows = h.state().ed.visible_rows();
    assert!(rows[0].1.starts_with("xxx"));
    assert_eq!(rows[1].1, "");
    assert_eq!(rows[1].0, (3 << 20) + 1);
}

#[test]
fn giant_line_end_is_fast_and_scrolls_horizontally() {
    let mut big = vec![b'x'; 50 << 20];
    big.push(b'\n');
    big.extend_from_slice(b"tail\n");
    let mut h = harness(big);
    let t0 = Instant::now();
    press(&mut h, Modifiers::NONE, Key::End);
    assert_eq!(h.state().ed.sel.head, 50 << 20);
    assert!(h.state().ed.h_col(1.0) > 0, "scrolled right");
    // Type at the far end of the line.
    text(&mut h, "Q");
    assert_eq!(h.state().doc.text().len(), (50 << 20) + 7);
    press(&mut h, Modifiers::NONE, Key::Home);
    assert_eq!(h.state().ed.sel.head, 0);
    assert_eq!(h.state().ed.h_col(1.0), 0);
    let dt = t0.elapsed();
    assert!(dt.as_millis() < 2000, "giant line frames took {dt:?}");
}

// ---- app -------------------------------------------------------------------

fn tmp_file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> std::path::PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

#[test]
fn app_opens_second_file_in_tab_and_guards_close() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 600.0))
        .build_eframe(|cc| JafteApp::new(cc, Some(a.clone())));
    h.run_steps(3);
    assert_eq!(h.state().document().unwrap().path(), Some(a.as_path()));
    h.event(Event::Text("Z".into()));
    h.run_steps(2);
    assert!(h.state().document().unwrap().is_dirty());

    // Opening another file adds a tab without asking; a keeps its edit.
    h.state_mut().request_open(b.clone());
    h.run_steps(3);
    assert_eq!(h.state().tabs().len(), 2);
    assert_eq!(h.state().document().unwrap().path(), Some(b.as_path()));
    assert!(h.state().tabs()[0].doc.is_dirty());

    // Closing the dirty tab asks first; Cancel keeps it.
    h.state_mut().activate_tab(0);
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::W);
    h.run_steps(3);
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert_eq!(h.state().tabs().len(), 2);
    assert_eq!(h.state().document().unwrap().path(), Some(a.as_path()));

    // Don't Save closes it and drops the edit.
    h.key_press_modifiers(Modifiers::COMMAND, Key::W);
    h.run_steps(3);
    h.get_by_label("Don't Save").click();
    h.run_steps(3);
    assert_eq!(h.state().tabs().len(), 1);
    assert_eq!(h.state().document().unwrap().path(), Some(b.as_path()));
    assert_eq!(std::fs::read(&a).unwrap(), b"alpha\n");
}

#[test]
fn app_guard_save_writes_then_closes_tab() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 600.0))
        .build_eframe(|cc| JafteApp::new(cc, [a.clone(), b.clone()]));
    h.run_steps(3);
    h.state_mut().activate_tab(0);
    h.run_steps(2);
    h.event(Event::Text("Z".into()));
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::W);
    h.run_steps(3);
    h.get_by_label("Save").click();
    for _ in 0..200 {
        h.run_steps(1);
        if h.state().tabs().len() == 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(h.state().tabs().len(), 1);
    assert_eq!(h.state().document().unwrap().path(), Some(b.as_path()));
    assert_eq!(std::fs::read(&a).unwrap(), b"Zalpha\n");
}

#[test]
fn app_open_error_in_status_and_empty_state() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.txt");
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 600.0))
        .build_eframe(|cc| JafteApp::new(cc, Some(missing.clone())));
    h.run_steps(3);
    assert!(h.state().document().is_none());
    assert!(h.state().status().unwrap().starts_with("cannot open"));
    h.get_by_label("Open a file (⌘O), start a new one (⌘N), or drop one here");
}

/// Renders the app with wgpu to PNGs for eyeballing:
/// `JAFTE_SHOT_DIR=/some/dir cargo test --test editor_ui render_shots -- --ignored`
#[test]
#[ignore]
fn render_shots() {
    let dir = std::path::PathBuf::from(std::env::var("JAFTE_SHOT_DIR").expect("JAFTE_SHOT_DIR"));
    let file = std::path::PathBuf::from(std::env::var("JAFTE_SHOT_FILE").expect("JAFTE_SHOT_FILE"));
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut h = Harness::builder()
            .with_size(egui::vec2(1100.0, 750.0))
            .with_theme(theme)
            .wgpu()
            // Until the CJK fallback is in, CJK renders as tofu.
            .allow_missing_glyphs()
            .build_eframe(|cc| JafteApp::new(cc, Some(file.clone())));
        // The app loads its CJK fallback in the background; have it now.
        jafte::fonts::install_blocking(&h.ctx);
        h.run_steps(5);
        let name = format!("{theme:?}").to_lowercase();
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_open.png")))
            .unwrap();
        // Select a word, move down, type, scroll.
        for _ in 0..3 {
            h.key_press(Key::ArrowDown);
        }
        h.key_press_modifiers(Modifiers::SHIFT | Modifiers::ALT, Key::ArrowRight);
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_select.png")))
            .unwrap();
        h.event(Event::Text("TYPED".into()));
        h.key_press(Key::Enter);
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_typed.png")))
            .unwrap();
        h.key_press_modifiers(Modifiers::COMMAND, Key::ArrowDown);
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_end.png")))
            .unwrap();
        h.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
        h.key_press_modifiers(Modifiers::NONE, Key::End);
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_line_end.png")))
            .unwrap();
        // Select a CJK name ("8,李雷,…" is 10 lines down after the typed
        // line), then park the caret right after it.
        h.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
        for _ in 0..10 {
            h.key_press(Key::ArrowDown);
        }
        h.key_press(Key::Home);
        for _ in 0..2 {
            h.key_press(Key::ArrowRight);
        }
        for _ in 0..2 {
            h.key_press_modifiers(Modifiers::SHIFT, Key::ArrowRight);
        }
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_cjk_select.png")))
            .unwrap();
        h.key_press(Key::ArrowRight);
        h.run_steps(3);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_cjk_caret.png")))
            .unwrap();
        // Unsaved-changes guard.
        h.key_press_modifiers(Modifiers::COMMAND, Key::W);
        h.run_steps(5);
        h.render()
            .unwrap()
            .save(dir.join(format!("{name}_guard.png")))
            .unwrap();
    }
}

// ---- review: task 6 ----------------------------------------------------------

fn full_rows_visible(h: &Harness<'static, St>) -> usize {
    h.state().ed.visible_rows().len()
}

#[test]
fn review_caret_never_between_cr_lf_after_edit() {
    // A lone `\r` joined with `\n` by a delete must not leave the caret
    // between them.
    let mut h = harness(b"a\rX\nb".to_vec());
    for _ in 0..3 {
        press(&mut h, Modifiers::NONE, Key::ArrowRight);
    }
    assert_eq!(h.state().ed.sel.head, 3);
    press(&mut h, Modifiers::NONE, Key::Backspace);
    assert_eq!(content(&h.state().doc), b"a\r\nb");
    let head = h.state().ed.sel.head;
    assert_ne!(head, 2, "caret between \\r and \\n");
    // A second Backspace must delete the whole line break, not just `\r`.
    press(&mut h, Modifiers::NONE, Key::End);
    press(&mut h, Modifiers::NONE, Key::Delete);
    assert_eq!(content(&h.state().doc), b"ab");

    // Pasting text ending in `\r` before `\n`.
    let mut h = harness(b"a\nb".to_vec());
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    h.event(Event::Paste("x\r".into()));
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), b"ax\r\nb");
    assert_ne!(h.state().ed.sel.head, 3);

    // External selection inside `\r\n`.
    let mut h = harness(b"ab\r\ncd".to_vec());
    h.state_mut().ed.select(3..3);
    h.run_steps(2);
    assert_ne!(h.state().ed.sel.head, 3);
}

#[test]
fn review_page_down_at_end_keeps_view_full() {
    let mut h = harness(lines(200));
    for _ in 0..12 {
        press(&mut h, Modifiers::NONE, Key::PageDown);
    }
    assert_eq!(h.state().ed.sel.head, h.state().doc.text().len());
    assert!(
        full_rows_visible(&h) >= 30,
        "only {} rows visible",
        full_rows_visible(&h)
    );
    for _ in 0..12 {
        press(&mut h, Modifiers::NONE, Key::PageUp);
    }
    assert_eq!(h.state().ed.sel.head, 0);
    assert_eq!(h.state().ed.top(), 0);
}

#[test]
fn review_scrollbar_to_bottom_shows_full_last_page() {
    let mut h = harness(lines(100_000));
    let p = Pos2::new(795.0, 590.0);
    h.event(Event::PointerMoved(p));
    h.event(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    // Drag well past the bottom.
    h.event(Event::PointerMoved(Pos2::new(795.0, 900.0)));
    h.run_steps(2);
    h.event(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    let rows = h.state().ed.visible_rows();
    assert!(rows.len() >= 30, "only {} rows visible", rows.len());
    let t = h.state().doc.text();
    assert_eq!(
        rows.last().unwrap().0,
        t.line_start(t.len()),
        "last line shown"
    );
    // And back to the top.
    let p = Pos2::new(795.0, 10.0);
    h.event(Event::PointerMoved(p));
    h.event(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    h.event(Event::PointerMoved(Pos2::new(795.0, -300.0)));
    h.run_steps(2);
    h.event(Event::PointerButton {
        pos: p,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    assert_eq!(h.state().ed.top(), 0);
    // The editor keeps keyboard focus after using the scrollbar.
    text(&mut h, "Q");
    assert_eq!(h.state().doc.text().len(), lines(100_000).len() as u64 + 1);
}

#[test]
fn review_wheel_past_end_keeps_view_full() {
    let mut h = harness(lines(200));
    wheel(&mut h, -100_000.0);
    assert!(
        full_rows_visible(&h) >= 30,
        "only {} rows visible",
        full_rows_visible(&h)
    );
    // Short document: nothing to scroll.
    let mut h = harness(lines(5));
    wheel(&mut h, -1000.0);
    assert_eq!(h.state().ed.top(), 0);
}

#[test]
fn review_empty_doc_and_out_of_range_no_panic() {
    let mut h = harness(Vec::new());
    for k in [
        Key::ArrowLeft,
        Key::ArrowRight,
        Key::ArrowUp,
        Key::ArrowDown,
        Key::Home,
        Key::End,
        Key::PageUp,
        Key::PageDown,
        Key::Backspace,
        Key::Delete,
    ] {
        for m in [
            Modifiers::NONE,
            Modifiers::SHIFT,
            Modifiers::COMMAND,
            Modifiers::ALT,
        ] {
            press(&mut h, m, k);
        }
    }
    press(&mut h, Modifiers::COMMAND, Key::A);
    h.event(Event::Cut);
    h.event(Event::Copy);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    wheel(&mut h, -500.0);
    click(&mut h, Pos2::new(400.0, 400.0), Modifiers::NONE);
    assert_eq!(h.state().ed.sel, Selection::caret(0));
    h.state_mut().ed.select(100..200);
    h.state_mut().ed.reveal(u64::MAX);
    h.run_steps(2);
    text(&mut h, "x");
    assert_eq!(content(&h.state().doc), b"x");
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert_eq!(content(&h.state().doc), b"");
    assert_eq!(h.state().ed.sel, Selection::caret(0));
}

#[test]
fn review_undo_restores_caret_and_view() {
    let mut h = harness(lines(1000));
    press(&mut h, Modifiers::COMMAND, Key::ArrowDown);
    text(&mut h, "END");
    press(&mut h, Modifiers::COMMAND, Key::ArrowUp);
    assert_eq!(h.state().ed.top(), 0);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    let len = h.state().doc.text().len();
    assert_eq!(h.state().ed.sel, Selection::caret(len));
    let rows = h.state().ed.visible_rows();
    assert!(rows
        .iter()
        .any(|r| r.0 == h.state().doc.text().line_start(len)));
}

#[test]
fn review_app_cmd_q_asks_when_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let mut h = Harness::builder()
        .with_size(egui::vec2(900.0, 600.0))
        .build_eframe(|cc| JafteApp::new(cc, Some(a.clone())));
    h.run_steps(3);
    h.event(Event::Text("Z".into()));
    h.run_steps(2);
    h.key_press_modifiers(Modifiers::COMMAND, Key::Q);
    h.run_steps(3);
    h.get_by_label("Don't Save");
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(h.state().document().unwrap().is_dirty());
}

fn copied_text(h: &Harness<'static, St>) -> Option<String> {
    h.output()
        .platform_output
        .commands
        .iter()
        .find_map(|c| match c {
            egui::OutputCommand::CopyText(t) => Some(t.clone()),
            _ => None,
        })
}

#[test]
fn cut_paste_keeps_invalid_utf8_bytes() {
    let mut h = harness(b"caf\xE9 x\n".to_vec());
    h.state_mut().ed.sel = Selection { anchor: 0, head: 4 };
    h.event(Event::Cut);
    h.step();
    let clip = copied_text(&h).expect("copied");
    assert_eq!(clip, "caf\u{FFFD}");
    h.run_steps(1);
    assert_eq!(content(&h.state().doc), b" x\n");
    h.state_mut().ed.sel = Selection::caret(3);
    h.event(Event::Paste(clip.clone()));
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), b" x\ncaf\xE9");
    // Copy + paste duplicates the raw bytes too.
    h.state_mut().ed.sel = Selection { anchor: 3, head: 7 };
    h.event(Event::Copy);
    h.run_steps(1);
    h.state_mut().ed.sel = Selection::caret(0);
    h.event(Event::Paste(clip));
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), b"caf\xE9 x\ncaf\xE9");
    // Other pasted text is inserted as is.
    h.event(Event::Paste("é".into()));
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), b"caf\xE9\xC3\xA9 x\ncaf\xE9");
}

#[test]
fn ime_is_enabled_and_commit_inserts() {
    let mut h = harness(b"ab\n".to_vec());
    h.step();
    assert!(
        h.output().platform_output.ime.is_some(),
        "IME output not set"
    );
    h.state_mut().ed.sel = Selection::caret(1);
    h.event(Event::Ime(egui::ImeEvent::Preedit {
        text: "にほ".into(),
        active_range_chars: None,
    }));
    h.run_steps(1);
    assert_eq!(content(&h.state().doc), b"ab\n");
    h.event(Event::Ime(egui::ImeEvent::Commit("日本".into())));
    h.run_steps(2);
    assert_eq!(content(&h.state().doc), "a日本b\n".as_bytes());
    // Read-only: no IME, no edits.
    h.state_mut().editable = false;
    h.run_steps(2);
    assert!(h.output().platform_output.ime.is_none());
}

#[test]
fn drag_past_right_and_left_edges_scrolls_horizontally() {
    let line: String = (0..400).map(|i| format!("{i:04}|")).collect();
    let mut h = harness(format!("{line}\nshort\n").into_bytes());
    let y = 8.0;
    h.event(Event::PointerMoved(Pos2::new(200.0, y)));
    h.event(Event::PointerButton {
        pos: Pos2::new(200.0, y),
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
    let start = h.state().ed.sel.head;
    // Hold the pointer past the right edge.
    h.event(Event::PointerMoved(Pos2::new(900.0, y)));
    h.run_steps(20);
    let far = h.state().ed.sel.head;
    assert!(far > start + 200, "head {far} (start {start})");
    let row = h.state().ed.visible_rows()[0].1.clone();
    assert!(!row.starts_with("0000|"), "view did not scroll: {row}");
    // Then past the left edge: scrolls back.
    h.event(Event::PointerMoved(Pos2::new(-100.0, y)));
    h.run_steps(40);
    let back = h.state().ed.sel.head;
    assert!(back + 200 < far, "head {back} (far {far})");
    h.event(Event::PointerButton {
        pos: Pos2::new(-100.0, y),
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(2);
}

// ---- wide glyphs (CJK) -------------------------------------------------------

/// Text left edge padding inside the text area (editor's `TEXT_PAD`).
const TEXT_PAD: f32 = 6.0;

/// A harness with the app's real fonts (Menlo, CJK fallback) when present.
fn wide_harness(bytes: Vec<u8>) -> Harness<'static, St> {
    let mut h = harness(bytes);
    jafte::fonts::install_blocking(&h.ctx);
    h.run_steps(3);
    h
}

struct Grid {
    left: f32,
    top: f32,
    char_w: f32,
    row_h: f32,
}

impl Grid {
    fn x(&self, col: f32) -> f32 {
        self.left + TEXT_PAD + col * self.char_w
    }
    fn y(&self, row: f32) -> f32 {
        self.top + row * self.row_h
    }
}

fn grid(h: &Harness<'static, St>) -> Grid {
    let font = egui::FontId::monospace(jafte::view::editor::FONT_SIZE);
    let (row_h, char_w) = h
        .ctx
        .fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, 'M')));
    let ime = h.output().platform_output.ime.expect("ime output");
    Grid {
        left: ime.rect.left(),
        top: ime.rect.top(),
        char_w,
        row_h: row_h.round(),
    }
}

/// Left edge of the caret line painted last frame.
fn caret_x(h: &Harness<'static, St>) -> f32 {
    let ime = h.output().platform_output.ime.expect("ime output");
    ime.cursor_rect.left() + 1.0
}

/// Text shapes painted last frame: (text, position, width).
fn text_shapes(h: &Harness<'static, St>) -> Vec<(String, Pos2, f32)> {
    h.output()
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos, t.galley.size().x)),
            _ => None,
        })
        .collect()
}

#[test]
fn wide_click_places_caret_after_cjk() {
    // "8," cols 0-1, 李 cols 2-3 (bytes 2..5), 四 cols 4-5 (5..8), "," col 6.
    let mut h = wide_harness("8,李四,Paris\nabc\n".as_bytes().to_vec());
    let g = grid(&h);
    let y = g.y(0.5);
    for (col, want) in [
        (6.1, 8),   // right after 李四
        (5.4, 8),   // right half of 四 → after it
        (4.6, 5),   // left half of 四 → before it
        (3.2, 5),   // right half of 李
        (2.4, 2),   // left half of 李
        (1.6, 2),   // nearest boundary before 李
        (40.0, 14), // past the line end
    ] {
        click(&mut h, Pos2::new(g.x(col), y), Modifiers::NONE);
        assert_eq!(h.state().ed.sel.head, want, "click at col {col}");
    }
    click(&mut h, Pos2::new(g.x(6.1), y), Modifiers::NONE);
    assert_eq!(h.state().ed.sel.head, 8);
    // The caret is drawn at column 6, not 4 (two columns per wide char).
    assert!(
        (caret_x(&h) - g.x(6.0).round()).abs() <= 1.0,
        "caret x {} vs {}",
        caret_x(&h),
        g.x(6.0)
    );
    // Typing there inserts after 四.
    text(&mut h, "!");
    assert_eq!(content(&h.state().doc), "8,李四!,Paris\nabc\n".as_bytes());
}

#[test]
fn wide_home_end_and_arrows() {
    // 李 0..3 (cols 0-1), 四 3..6 (2-3), a 6 (4), tab 7 (5..8), 日 8..11
    // (8-9), e + U+0301 11..14 (10), line end 14 (col 11).
    let mut h = wide_harness("李四a\t日e\u{301}\nabcdefghijkl\n".as_bytes().to_vec());
    let g = grid(&h);
    let mut stops = vec![h.state().ed.sel.head];
    for _ in 0..6 {
        press(&mut h, Modifiers::NONE, Key::ArrowRight);
        stops.push(h.state().ed.sel.head);
    }
    assert_eq!(stops, vec![0, 3, 6, 7, 8, 11, 14]);
    let cols = [0.0, 2.0, 4.0, 5.0, 8.0, 10.0, 11.0];
    for (i, &want) in stops.iter().enumerate().rev() {
        // Walk back with ArrowLeft, checking the caret's x on the grid.
        assert_eq!(h.state().ed.sel.head, want);
        assert!(
            (caret_x(&h) - g.x(cols[i]).round()).abs() <= 1.0,
            "stop {want}: caret x {} vs col {}",
            caret_x(&h),
            cols[i]
        );
        press(&mut h, Modifiers::NONE, Key::ArrowLeft);
    }
    assert_eq!(h.state().ed.sel.head, 0);
    press(&mut h, Modifiers::NONE, Key::End);
    assert_eq!(h.state().ed.sel.head, 14);
    assert!((caret_x(&h) - g.x(11.0).round()).abs() <= 1.0);
    press(&mut h, Modifiers::NONE, Key::Home);
    assert_eq!(h.state().ed.sel.head, 0);
    // Down from after 四 (col 4) → col 4 of the ASCII line.
    for _ in 0..2 {
        press(&mut h, Modifiers::NONE, Key::ArrowRight);
    }
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    assert_eq!(h.state().ed.sel.head, 15 + 4);
    // Col 3 is inside 四: going up lands before it, and the preferred column
    // survives the round trip.
    press(&mut h, Modifiers::NONE, Key::ArrowLeft);
    press(&mut h, Modifiers::NONE, Key::ArrowUp);
    assert_eq!(h.state().ed.sel.head, 3);
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    assert_eq!(h.state().ed.sel.head, 15 + 3);
    // Backspace after é removes the e with its combining mark.
    press(&mut h, Modifiers::NONE, Key::ArrowUp);
    press(&mut h, Modifiers::NONE, Key::End);
    press(&mut h, Modifiers::NONE, Key::Backspace);
    assert_eq!(
        content(&h.state().doc),
        "李四a\t日\nabcdefghijkl\n".as_bytes()
    );
}

#[test]
fn wide_selection_and_glyphs_on_grid() {
    let mut h = wide_harness("x李四yz\nplain ascii row\n".as_bytes().to_vec());
    let g = grid(&h);
    // Select 李四y: bytes 1..8, cols 1..6.
    press(&mut h, Modifiers::NONE, Key::ArrowRight);
    for _ in 0..3 {
        press(&mut h, Modifiers::SHIFT, Key::ArrowRight);
    }
    assert_eq!(h.state().ed.sel.range(), 1..8);
    let sel = h
        .ctx
        .global_style()
        .visuals
        .selection
        .bg_fill
        .gamma_multiply(0.6);
    let rects: Vec<egui::Rect> = h
        .output()
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Rect(r) if r.fill == sel => Some(r.rect),
            _ => None,
        })
        .collect();
    assert_eq!(rects.len(), 1, "{rects:?}");
    let r = rects[0];
    assert!((r.left() - g.x(1.0)).abs() < 0.5, "{r:?}");
    assert!((r.right() - g.x(6.0)).abs() < 0.5, "{r:?}");
    assert!((r.top() - g.y(0.0)).abs() < 0.5, "{r:?}");

    let shapes = text_shapes(&h);
    let find = |s: &str| {
        shapes
            .iter()
            .find(|(t, p, _)| t == s && p.y < g.y(1.0) - 1.0)
            .unwrap_or_else(|| panic!("no text shape {s:?} in {shapes:?}"))
            .clone()
    };
    // Narrow runs start on their column; wide chars are centered in their
    // two cells.
    let (_, p, _) = find("x");
    assert!((p.x - g.x(0.0)).abs() < 0.5, "x at {p:?}");
    for (s, col) in [("李", 1.0), ("四", 3.0)] {
        let (_, p, w) = find(s);
        assert!(w <= 2.0 * g.char_w + 0.5, "{s} is {w} wide");
        let want = g.x(col) + (2.0 * g.char_w - w).max(0.0) / 2.0;
        assert!((p.x - want).abs() < 0.5, "{s} at {} want {want}", p.x);
    }
    let (_, p, w) = find("yz");
    assert!((p.x - g.x(5.0)).abs() < 0.5, "yz at {p:?}");
    assert!((w - 2.0 * g.char_w).abs() < 0.5);
    // An ASCII row stays one galley.
    assert!(shapes
        .iter()
        .any(|(t, p, _)| t == "plain ascii row" && (p.x - g.x(0.0)).abs() < 0.5));
    // Every rendered glyph of row 0 is accounted for.
    let row0: String = shapes
        .iter()
        .filter(|(_, p, _)| (p.y - g.y(0.0)).abs() < 2.0 && p.x >= g.left)
        .map(|(t, _, _)| t.as_str())
        .collect();
    assert_eq!(row0, "x李四yz");
}

#[test]
fn wide_horizontal_scroll_cuts_wide_char() {
    // Scrolled so column 1 (the second half of 李) is the first visible one:
    // the row shows a space there and 四 on its own columns.
    let mut h = wide_harness("李四abc\n".as_bytes().to_vec());
    let g = grid(&h);
    let line: String = "x".repeat(300);
    // A long second line so the view can scroll horizontally.
    h.state_mut().doc = Document::from_bytes(format!("李四abc\n{line}\n").into_bytes());
    h.run_steps(3);
    h.event(Event::PointerMoved(Pos2::new(400.0, 100.0)));
    h.event(Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: egui::vec2(-g.char_w, 0.0),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    });
    h.run_steps(30);
    let rows = h.state().ed.visible_rows();
    assert_eq!(rows[0].1, " 四abc", "{rows:?}");
    assert!(rows[1].1.starts_with("xx"));
    let shapes = text_shapes(&h);
    let (_, p, w) = shapes
        .iter()
        .find(|(t, _, _)| t == "四")
        .cloned()
        .expect("四 painted");
    // Column 2 is now the second visible column.
    let want = g.x(1.0) + (2.0 * g.char_w - w).max(0.0) / 2.0;
    assert!((p.x - want).abs() < 1.0, "四 at {} want {want}", p.x);
}
