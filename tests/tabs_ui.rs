//! Headless tests for document tabs (egui_kittest): opening, switching,
//! closing with the unsaved-changes guard, quitting, background saves.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use egui::{Event, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use jafte::app::JafteApp;
use jafte::view::cursor::Selection;

type H = Harness<'static, JafteApp>;

fn tmp_file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn app(paths: &[&Path]) -> H {
    let ps: Vec<PathBuf> = paths.iter().map(|p| p.to_path_buf()).collect();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1000.0, 600.0))
        .build_eframe(move |cc| JafteApp::new(cc, ps.clone()));
    h.run_steps(3);
    h
}

fn press(h: &mut H, m: Modifiers, k: Key) {
    h.key_press_modifiers(m, k);
    h.run_steps(2);
}

fn typ(h: &mut H, s: &str) {
    h.event(Event::Text(s.into()));
    h.run_steps(2);
}

fn until(h: &mut H, f: impl Fn(&JafteApp) -> bool) {
    for _ in 0..500 {
        h.run_steps(1);
        if f(h.state()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("condition not reached");
}

fn names(h: &H) -> Vec<String> {
    h.state().tabs().iter().map(|t| t.name()).collect()
}

fn active_name(h: &H) -> String {
    h.state().tabs()[h.state().active_tab()].name()
}

#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

#[test]
fn open_two_files_gives_two_tabs_second_active() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = app(&[&a]);
    assert_eq!(names(&h), ["a.txt"]);
    h.state_mut().request_open(b.clone());
    h.run_steps(3);
    assert_eq!(names(&h), ["a.txt", "b.txt"]);
    assert_eq!(h.state().active_tab(), 1);
    assert_eq!(h.state().document().unwrap().path(), Some(b.as_path()));
    // Both tabs are in the strip; clicking one activates it.
    h.get_by_label("a.txt").click();
    h.run_steps(3);
    assert_eq!(active_name(&h), "a.txt");
    assert_eq!(h.state().document().unwrap().path(), Some(a.as_path()));
}

#[test]
fn opening_an_open_file_switches_to_its_tab() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = app(&[&a, &b]);
    assert_eq!(h.state().active_tab(), 1);
    // Another spelling of the same path (compared canonicalized).
    let a2 = dir.path().join(".").join("a.txt");
    h.state_mut().request_open(a2);
    h.run_steps(3);
    assert_eq!(names(&h), ["a.txt", "b.txt"]);
    assert_eq!(h.state().active_tab(), 0);
    h.state_mut().request_open(b.clone());
    h.run_steps(3);
    assert_eq!(h.state().tabs().len(), 2);
    assert_eq!(h.state().active_tab(), 1);
}

#[test]
fn cmd_w_on_dirty_tab_asks_and_dont_save_closes() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = app(&[&a, &b]);
    typ(&mut h, "Z");
    assert!(h.state().document().unwrap().is_dirty());
    press(&mut h, Modifiers::COMMAND, Key::W);
    h.get_by_label("Save changes to “b.txt”?");
    h.get_by_label("Don't Save").click();
    h.run_steps(3);
    assert_eq!(names(&h), ["a.txt"]);
    assert_eq!(std::fs::read(&b).unwrap(), b"beta\n");
    // A clean tab closes without asking.
    press(&mut h, Modifiers::COMMAND, Key::W);
    assert!(h.state().tabs().is_empty());
}

#[test]
fn closing_the_last_tab_leaves_the_empty_window() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let mut h = app(&[&a]);
    h.get_by_label("a.txt");
    // The close button of the active tab.
    h.get_by_label("Close a.txt").click();
    h.run_steps(3);
    assert!(h.state().tabs().is_empty());
    assert!(h.state().document().is_none());
    h.get_by_label("Open a file (⌘O), start a new one (⌘N), or drop one here");
    assert!(h.query_by_label("a.txt").is_none());
    // Typing goes nowhere and nothing panics; reopening works.
    typ(&mut h, "x");
    h.state_mut().request_open(a.clone());
    h.run_steps(3);
    assert_eq!(names(&h), ["a.txt"]);
}

#[test]
fn cmd_q_asks_for_each_dirty_tab_and_cancel_aborts() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let c = tmp_file(&dir, "c.txt", b"gamma\n");
    let mut h = app(&[&a, &b, &c]);
    // Dirty a and c; b stays clean.
    h.state_mut().activate_tab(0);
    h.run_steps(2);
    typ(&mut h, "A");
    h.state_mut().activate_tab(2);
    h.run_steps(2);
    typ(&mut h, "C");
    h.state_mut().activate_tab(1);
    h.run_steps(2);

    press(&mut h, Modifiers::COMMAND, Key::Q);
    // First question: a (made active).
    h.get_by_label("Save changes to “a.txt”?");
    assert_eq!(active_name(&h), "a.txt");
    h.get_by_label("Don't Save").click();
    h.run_steps(3);
    // Second question: c.
    h.get_by_label("Save changes to “c.txt”?");
    assert_eq!(active_name(&h), "c.txt");
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    // Quitting stopped: c is still open and dirty, nothing else asked.
    assert!(h.query_by_label("Don't Save").is_none());
    assert_eq!(names(&h), ["b.txt", "c.txt"]);
    assert!(h.state().document().unwrap().is_dirty());
    assert_eq!(std::fs::read(&c).unwrap(), b"gamma\n");

    // ⌘Q again asks only about c; Don't Save then closes everything dirty.
    press(&mut h, Modifiers::COMMAND, Key::Q);
    h.get_by_label("Save changes to “c.txt”?");
    h.get_by_label("Don't Save").click();
    h.run_steps(3);
    assert!(h.query_by_label("Don't Save").is_none());
    assert_eq!(names(&h), ["b.txt"]);
}

#[test]
fn keyboard_switching_cycles_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let c = tmp_file(&dir, "c.txt", b"gamma\n");
    let mut h = app(&[&a, &b, &c]);
    assert_eq!(h.state().active_tab(), 2);
    press(&mut h, Modifiers::CTRL, Key::Tab);
    assert_eq!(h.state().active_tab(), 0, "⌃Tab wraps to the first tab");
    press(&mut h, Modifiers::CTRL, Key::Tab);
    assert_eq!(h.state().active_tab(), 1);
    press(&mut h, Modifiers::CTRL | Modifiers::SHIFT, Key::Tab);
    assert_eq!(h.state().active_tab(), 0);
    press(&mut h, Modifiers::CTRL | Modifiers::SHIFT, Key::Tab);
    assert_eq!(h.state().active_tab(), 2, "⌃⇧Tab wraps to the last tab");
    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::CloseBracket);
    assert_eq!(h.state().active_tab(), 0);
    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenBracket);
    assert_eq!(h.state().active_tab(), 2);
    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::OpenCurlyBracket);
    assert_eq!(h.state().active_tab(), 1);
    press(&mut h, Modifiers::COMMAND, Key::Num1);
    assert_eq!(h.state().active_tab(), 0);
    press(&mut h, Modifiers::COMMAND, Key::Num9);
    assert_eq!(h.state().active_tab(), 2, "⌘9 is the last tab");
    press(&mut h, Modifiers::COMMAND, Key::Num2);
    assert_eq!(h.state().active_tab(), 1);
    press(&mut h, Modifiers::COMMAND, Key::Num8);
    assert_eq!(h.state().active_tab(), 1, "no 8th tab: stays");
    // ⌃Tab never inserts a tab character.
    assert!(h.state().tabs().iter().all(|t| !t.doc.is_dirty()));
}

#[test]
fn caret_and_scroll_are_kept_per_tab() {
    let dir = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0..3000)
        .flat_map(|i| format!("line {i}\n").into_bytes())
        .collect();
    let a = tmp_file(&dir, "a.txt", &body);
    let b = tmp_file(&dir, "b.txt", &body);
    let mut h = app(&[&a, &b]);
    until(&mut h, |s| {
        s.document().unwrap().text().line_count().is_some()
    });
    // In b: jump to line 2000, select a word.
    press(&mut h, Modifiers::COMMAND, Key::L);
    typ(&mut h, "2000");
    press(&mut h, Modifiers::NONE, Key::Enter);
    press(&mut h, Modifiers::SHIFT | Modifiers::ALT, Key::ArrowRight);
    h.run_steps(2);
    let (b_sel, b_top) = (h.state().editor().sel, h.state().editor().top());
    assert!(b_top > 0 && !b_sel.is_empty());
    // In a: caret at line 3, top of file.
    press(&mut h, Modifiers::CTRL, Key::Tab);
    assert_eq!(h.state().document().unwrap().path(), Some(a.as_path()));
    assert_eq!(h.state().editor().top(), 0);
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    let a_sel = h.state().editor().sel;
    assert_eq!(a_sel, Selection::caret(14));
    // Back and forth: each tab kept its own caret, selection and scroll.
    press(&mut h, Modifiers::CTRL, Key::Tab);
    h.run_steps(2);
    assert_eq!(h.state().editor().sel, b_sel);
    assert_eq!(h.state().editor().top(), b_top);
    assert_eq!(h.state().status_fields()[0], "Ln 2,000, Col 5");
    press(&mut h, Modifiers::CTRL, Key::Tab);
    h.run_steps(2);
    assert_eq!(h.state().editor().sel, a_sel);
    assert_eq!(h.state().editor().top(), 0);
    assert_eq!(h.state().status_fields()[0], "Ln 3, Col 1");
}

#[test]
fn dropping_several_files_opens_a_tab_each() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let c = tmp_file(&dir, "c.txt", b"gamma\n");
    let mut h = app(&[]);
    h.get_by_label("Open a file (⌘O), start a new one (⌘N), or drop one here");
    for p in [&a, &b, &c] {
        h.input_mut()
            .dropped_files
            .push(Arc::new(Dropped(p.to_path_buf())));
    }
    h.run_steps(3);
    assert_eq!(names(&h), ["a.txt", "b.txt", "c.txt"]);
    assert_eq!(active_name(&h), "c.txt");
    // Dropping an open file again just switches to it.
    h.input_mut().dropped_files.push(Arc::new(Dropped(a.clone())));
    h.run_steps(3);
    assert_eq!(h.state().tabs().len(), 3);
    assert_eq!(active_name(&h), "a.txt");
}

#[test]
fn save_finishing_in_background_tab_marks_it_clean() {
    let dir = tempfile::tempdir().unwrap();
    // Big enough that the save is still running when we switch away.
    let body: Vec<u8> = (0..400_000)
        .flat_map(|i| format!("row {i}\n").into_bytes())
        .collect();
    let a = tmp_file(&dir, "a.txt", &body);
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = app(&[&a, &b]);
    h.state_mut().activate_tab(0);
    h.run_steps(2);
    typ(&mut h, "X");
    assert!(h.state().tabs()[0].doc.is_dirty());
    h.state_mut().save(0.0);
    h.state_mut().activate_tab(1);
    h.run_steps(1);
    assert_eq!(active_name(&h), "b.txt");
    until(&mut h, |s| s.tabs()[0].save.is_none());
    assert!(!h.state().tabs()[0].doc.is_dirty());
    assert_eq!(h.state().status(), Some("saved a.txt"));
    let on_disk = std::fs::read(&a).unwrap();
    assert_eq!(on_disk.len(), body.len() + 1);
    assert!(on_disk.starts_with(b"Xrow 0\n"));
    // b was untouched.
    assert_eq!(h.state().document().unwrap().path(), Some(b.as_path()));
    assert!(!h.state().document().unwrap().is_dirty());
}

#[test]
fn closing_a_saving_tab_waits() {
    let dir = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0..400_000)
        .flat_map(|i| format!("row {i}\n").into_bytes())
        .collect();
    let a = tmp_file(&dir, "a.txt", &body);
    let mut h = app(&[&a]);
    typ(&mut h, "X");
    h.state_mut().save(0.0);
    press(&mut h, Modifiers::COMMAND, Key::W);
    if h.state().is_saving() {
        // Still saving: the tab stays, with a message.
        assert_eq!(h.state().tabs().len(), 1);
        assert!(h.state().status().unwrap().contains("saving"));
    }
    until(&mut h, |s| !s.is_saving());
    press(&mut h, Modifiers::COMMAND, Key::W);
    assert!(h.state().tabs().is_empty());
    assert!(std::fs::read(&a).unwrap().starts_with(b"Xrow 0\n"));
}

#[test]
fn middle_click_closes_a_background_tab() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\n");
    let b = tmp_file(&dir, "b.txt", b"beta\n");
    let mut h = app(&[&a, &b]);
    let r = h.get_by_label("a.txt").rect();
    let p = r.center();
    h.event(Event::PointerMoved(p));
    for pressed in [true, false] {
        h.event(Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Middle,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.run_steps(1);
    }
    h.run_steps(2);
    assert_eq!(names(&h), ["b.txt"]);
}

#[test]
fn overflowing_strip_scrolls_active_tab_into_view() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<PathBuf> = (0..12)
        .map(|i| tmp_file(&dir, &format!("file_number_{i}.txt"), b"x\n"))
        .collect();
    let mut h = Harness::builder()
        .with_size(egui::vec2(500.0, 300.0))
        .build_eframe(move |cc| JafteApp::new(cc, files.clone()));
    h.run_steps(4);
    // The last (active) tab is scrolled into view; the first is off-strip.
    let r = h.get_by_label("file_number_11.txt").rect();
    assert!(r.right() <= 500.5, "{r:?}");
    assert!(h.query_by_label("file_number_0.txt").is_none());
    press(&mut h, Modifiers::COMMAND, Key::Num1);
    h.run_steps(2);
    let r = h.get_by_label("file_number_0.txt").rect();
    assert!(r.left() >= -0.5, "{r:?}");
    assert!(h.query_by_label("file_number_11.txt").is_none());
    // The wheel scrolls the strip.
    h.event(Event::PointerMoved(egui::pos2(250.0, 10.0)));
    h.event(Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -2000.0),
        modifiers: Modifiers::NONE,
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    // Smooth scrolling spreads the delta over a few frames.
    h.run_steps(30);
    assert!(h.query_by_label("file_number_11.txt").is_some());
    assert_eq!(h.state().active_tab(), 0);
}

/// Renders the tab strip with 3 tabs, light and dark:
/// `JAFTE_SHOT_DIR=/dir JAFTE_SHOT_FILES=a:b:c cargo test --test tabs_ui render_tabs -- --ignored`
#[test]
#[ignore]
fn render_tabs() {
    let dir = PathBuf::from(std::env::var("JAFTE_SHOT_DIR").expect("JAFTE_SHOT_DIR"));
    let files: Vec<PathBuf> = std::env::var("JAFTE_SHOT_FILES")
        .expect("JAFTE_SHOT_FILES")
        .split(':')
        .map(PathBuf::from)
        .collect();
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let fs = files.clone();
        let mut h = Harness::builder()
            .with_size(egui::vec2(1100.0, 500.0))
            .with_theme(theme)
            .wgpu()
            .allow_missing_glyphs()
            .build_eframe(move |cc| JafteApp::new(cc, fs.clone()));
        jafte::fonts::install_blocking(&h.ctx);
        h.run_steps(5);
        // Middle tab active and dirty, first tab hovered.
        h.state_mut().activate_tab(1);
        h.run_steps(2);
        typ(&mut h, "edited ");
        h.run_steps(5);
        let name = format!("{theme:?}").to_lowercase();
        h.render()
            .unwrap()
            .save(dir.join(format!("tabs_{name}.png")))
            .unwrap();
        // Hovering the first tab: its close button and the path tooltip.
        let r = h.get_by_label(&names(&h)[0]).rect();
        h.event(Event::PointerMoved(r.center()));
        h.run_steps(5);
        h.render()
            .unwrap()
            .save(dir.join(format!("tabs_{name}_hover.png")))
            .unwrap();
    }
}

#[test]
fn cmd_n_opens_untitled_tabs_and_empty_ones_close_silently() {
    let mut h = app(&[]);
    press(&mut h, Modifiers::COMMAND, Key::N);
    assert_eq!(names(&h), ["untitled"]);
    assert!(!h.state().document().unwrap().is_dirty());
    typ(&mut h, "hello");
    assert!(h.state().document().unwrap().is_dirty());
    press(&mut h, Modifiers::COMMAND, Key::N);
    assert_eq!(names(&h), ["untitled", "untitled 2"]);
    assert_eq!(h.state().active_tab(), 1);
    // Nothing typed: closes without asking.
    press(&mut h, Modifiers::COMMAND, Key::W);
    assert_eq!(names(&h), ["untitled"]);
    // Typed in: asks first.
    press(&mut h, Modifiers::COMMAND, Key::W);
    h.get_by_label("Save changes to “untitled”?");
    h.get_by_label("Don't Save").click();
    h.run_steps(3);
    assert!(h.state().tabs().is_empty());
}

#[test]
fn untitled_tab_saves_to_a_new_file_and_takes_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("notes.txt");
    let mut h = app(&[]);
    press(&mut h, Modifiers::COMMAND, Key::N);
    typ(&mut h, "first line");
    press(&mut h, Modifiers::NONE, Key::Enter);
    typ(&mut h, "second");
    h.state_mut().save_as(target.clone(), 0.0);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&target).unwrap(), b"first line\nsecond");
    assert_eq!(names(&h), ["notes.txt"]);
    assert!(!h.state().document().unwrap().is_dirty());
    // It is now a normal file tab: edits save in place, undo still works,
    // and opening the same path switches to it.
    typ(&mut h, "!");
    h.state_mut().save(0.0);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&target).unwrap(), b"first line\nsecond!");
    h.state_mut().request_open(target.clone());
    h.run_steps(3);
    assert_eq!(h.state().tabs().len(), 1);
    press(&mut h, Modifiers::COMMAND, Key::Z);
    assert!(h.state().document().unwrap().is_dirty());
}
