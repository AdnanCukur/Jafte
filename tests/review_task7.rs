//! Regression tests from the Task 7 review: saves vs. open/close, the
//! changed-on-disk check on the unsaved-changes path, find-bar focus.

use std::path::{Path, PathBuf};
use std::time::Duration;

use egui::{Event, Key, Modifiers};
use egui_kittest::kittest::Queryable;
use egui_kittest::Harness;
use jafte::app::JafteApp;

type H = Harness<'static, JafteApp>;

fn tmp_file(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.path().join(name);
    std::fs::write(&p, bytes).unwrap();
    p
}

fn app(path: &Path) -> H {
    let p = path.to_path_buf();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1000.0, 600.0))
        .build_eframe(move |cc| JafteApp::new(cc, Some(p.clone())));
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

fn content(h: &H) -> Vec<u8> {
    let t = h.state().document().unwrap().text();
    let mut v = Vec::new();
    t.read(0..t.len(), &mut v);
    v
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

fn doc_path(h: &H) -> PathBuf {
    h.state().document().unwrap().path().unwrap().to_path_buf()
}

/// Opening another file while a save of a clean document runs must not let
/// that save's completion rename / mark the newly opened document.
#[test]
fn open_while_saving_keeps_new_document() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"aaa\n");
    let b = tmp_file(&dir, "b.txt", b"bbb\n");
    let mut h = app(&a);
    h.state_mut().save(0.0);
    assert!(h.state().is_saving());
    h.state_mut().request_open(b.clone());
    // The save goes on in the first (now background) tab.
    until(&mut h, |s| s.tabs()[0].save.is_none());
    until(&mut h, |s| {
        s.document().unwrap().path() == Some(b.as_path())
    });
    h.run_steps(3);
    assert_eq!(doc_path(&h), b);
    assert_eq!(content(&h), b"bbb\n");
    assert_eq!(std::fs::read(&a).unwrap(), b"aaa\n");
    // ⌘S now saves b, not a.
    typ(&mut h, "X");
    press(&mut h, Modifiers::COMMAND, Key::S);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&b).unwrap(), b"Xbbb\n");
    assert_eq!(std::fs::read(&a).unwrap(), b"aaa\n");
}

/// ⌘S then open another file: it opens in a new tab right away and the
/// save finishes in the background, writing the first file.
#[test]
fn guard_proceeds_once_running_save_leaves_doc_clean() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"aaa\n");
    let b = tmp_file(&dir, "b.txt", b"bbb\n");
    let mut h = app(&a);
    typ(&mut h, "X");
    h.state_mut().save(0.0);
    h.state_mut().request_open(b.clone());
    // The save goes on in the first (now background) tab.
    until(&mut h, |s| s.tabs()[0].save.is_none());
    until(&mut h, |s| {
        s.document().unwrap().path() == Some(b.as_path())
    });
    assert_eq!(std::fs::read(&a).unwrap(), b"Xaaa\n");
    assert!(!h.state().tabs()[0].doc.is_dirty());
    assert_eq!(content(&h), b"bbb\n");
}

/// The unsaved-changes "Save" must not silently overwrite a file another
/// program changed (spec: refuse and offer Save As).
#[test]
fn guard_save_checks_changed_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"abc\n");
    let mut h = app(&a);
    typ(&mut h, "X");
    let other = tmp_file(&dir, "other.tmp", b"changed elsewhere\n");
    std::fs::rename(&other, &a).unwrap();
    press(&mut h, Modifiers::COMMAND, Key::W);
    h.get_by_label("Save").click();
    h.run_steps(3);
    h.get_by_label("File changed on disk");
    for _ in 0..20 {
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(std::fs::read(&a).unwrap(), b"changed elsewhere\n");
    // Cancel: nothing written, tab still open, still dirty.
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert_eq!(std::fs::read(&a).unwrap(), b"changed elsewhere\n");
    assert_eq!(doc_path(&h), a);
    assert!(h.state().document().unwrap().is_dirty());

    // Again, Overwrite: saves, then closes the tab.
    press(&mut h, Modifiers::COMMAND, Key::W);
    h.get_by_label("Save").click();
    h.run_steps(3);
    h.get_by_label("Overwrite").click();
    h.run_steps(1);
    until(&mut h, |s| s.document().is_none());
    assert_eq!(std::fs::read(&a).unwrap(), b"Xabc\n");
}

/// Clicking Next / Prev / Aa keeps the keyboard in the find field; typing
/// afterwards must not replace the selected match in the document.
#[test]
fn find_buttons_keep_focus_in_field() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"beta beta beta\n");
    let mut h = app(&a);
    press(&mut h, Modifiers::COMMAND, Key::F);
    typ(&mut h, "beta");
    until(&mut h, |s| s.editor().sel.range() == (0..4));
    h.get_by_label("Next").click();
    h.run_steps(2);
    until(&mut h, |s| s.editor().sel.range() == (5..9));
    h.run_steps(2);
    typ(&mut h, "s");
    assert_eq!(content(&h), b"beta beta beta\n");
    assert_eq!(h.state().find_bar().query, "betas");

    h.get_by_label("Aa").click();
    h.run_steps(3);
    typ(&mut h, "x");
    assert_eq!(content(&h), b"beta beta beta\n");
    assert_eq!(h.state().find_bar().query, "betasx");
}

/// With both bars open, Esc closes the one being typed in.
#[test]
fn esc_closes_the_focused_bar() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"one\ntwo\nthree\n");
    let mut h = app(&a);
    press(&mut h, Modifiers::COMMAND, Key::F);
    typ(&mut h, "t");
    press(&mut h, Modifiers::COMMAND, Key::L);
    assert!(h.state().find_bar().open && h.state().goto_line().open);
    press(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().goto_line().open);
    assert!(h.state().find_bar().open);
    h.run_steps(2);
    // Focus is back in the editor (nothing typed into the bars).
    press(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().find_bar().open);
}
