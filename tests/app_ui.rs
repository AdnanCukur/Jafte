//! Headless interaction tests for the find bar, go-to-line, save wiring and
//! status bar of JafteApp (egui_kittest).

use std::path::{Path, PathBuf};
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

/// Steps until `f` holds (background jobs), at most ~5 s.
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

fn sel(h: &H) -> std::ops::Range<u64> {
    h.state().editor().sel.range()
}

#[test]
fn find_next_prev_count_and_close() {
    let dir = tempfile::tempdir().unwrap();
    // "beta" at 6, 22, 27; "BETA" at 17.
    let a = tmp_file(&dir, "a.txt", b"alpha\nbeta\ngamma\nBETA beta\nbeta\n");
    let mut h = app(&a);
    press(&mut h, Modifiers::COMMAND, Key::F);
    assert!(h.state().find_bar().open);
    typ(&mut h, "beta");
    // Incremental: the first match from the caret is selected.
    until(&mut h, |s| s.editor().sel.range() == (6..10));
    until(&mut h, |s| s.find_bar().info == "4 matches");
    h.get_by_label("4 matches");

    press(&mut h, Modifiers::NONE, Key::Enter);
    until(&mut h, |s| s.editor().sel.range() == (17..21));
    // ⌘G works from the field too, and wraps around.
    press(&mut h, Modifiers::COMMAND, Key::G);
    until(&mut h, |s| s.editor().sel.range() == (22..26));
    press(&mut h, Modifiers::COMMAND, Key::G);
    until(&mut h, |s| s.editor().sel.range() == (27..31));
    press(&mut h, Modifiers::COMMAND, Key::G);
    until(&mut h, |s| s.editor().sel.range() == (6..10));
    press(&mut h, Modifiers::SHIFT, Key::Enter);
    until(&mut h, |s| s.editor().sel.range() == (27..31));
    press(&mut h, Modifiers::COMMAND | Modifiers::SHIFT, Key::G);
    until(&mut h, |s| s.editor().sel.range() == (22..26));

    // Case toggle excludes "BETA".
    h.get_by_label("Aa").click();
    h.run_steps(2);
    until(&mut h, |s| s.find_bar().info == "3 matches");
    h.get_by_label("Aa").click();
    h.run_steps(2);
    until(&mut h, |s| s.find_bar().info == "4 matches");
    assert_eq!(sel(&h), 22..26);

    // Esc closes the bar and gives focus back to the editor: typing
    // replaces the selected match.
    press(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().find_bar().open);
    h.run_steps(2);
    typ(&mut h, "X");
    assert_eq!(content(&h), b"alpha\nbeta\ngamma\nBETA X\nbeta\n");
    assert_eq!(h.state().editor().sel, Selection::caret(23));
}

#[test]
fn find_no_matches_and_prefill() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"one two three\ntwo\n");
    let mut h = app(&a);
    // Select "two" (4..7) then ⌘F prefills it.
    h.state_mut().editor_mut().select(4..7);
    h.run_steps(2);
    press(&mut h, Modifiers::COMMAND, Key::F);
    assert_eq!(h.state().find_bar().query, "two");
    until(&mut h, |s| s.find_bar().info == "2 matches");
    // Selection stays on the prefilled match.
    until(&mut h, |s| s.editor().sel.range() == (4..7));
    // The field has the query selected: typing replaces it.
    typ(&mut h, "zzz");
    assert_eq!(h.state().find_bar().query, "zzz");
    until(&mut h, |s| s.status() == Some("no matches"));
    // The old match is no longer shown as selected.
    assert_eq!(sel(&h), 4..4);
    until(&mut h, |s| s.find_bar().info == "0 matches");
    h.get_by_label("no matches"); // status bar
    h.get_by_label("0 matches"); // find bar
}

#[test]
fn no_match_clears_stale_selection_and_cmd_f_keeps_query() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"alpha\nbeta\ngamma\nbeta\n");
    let mut h = app(&a);
    press(&mut h, Modifiers::COMMAND, Key::F);
    typ(&mut h, "beta");
    until(&mut h, |s| s.editor().sel.range() == (6..10));
    typ(&mut h, "x");
    assert_eq!(h.state().find_bar().query, "betax");
    until(&mut h, |s| s.status() == Some("no matches"));
    assert!(h.state().editor().sel.is_empty());
    press(&mut h, Modifiers::COMMAND, Key::F);
    h.run_steps(3);
    assert_eq!(h.state().find_bar().query, "betax");
}

#[test]
fn find_count_updates_after_edit() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"ab ab\n");
    let mut h = app(&a);
    press(&mut h, Modifiers::COMMAND, Key::F);
    typ(&mut h, "ab");
    until(&mut h, |s| s.find_bar().info == "2 matches");
    // Click into the editor area (below the bars) and type another "ab".
    h.state_mut().editor_mut().select(6..6);
    h.get_by_label("Done").click();
    h.run_steps(2);
    typ(&mut h, "ab");
    press(&mut h, Modifiers::COMMAND, Key::F);
    until(&mut h, |s| s.find_bar().info == "3 matches");
}

#[test]
fn goto_line_moves_caret_and_past_end() {
    let dir = tempfile::tempdir().unwrap();
    let body: Vec<u8> = (0..5000)
        .flat_map(|i| format!("row {i}\n").into_bytes())
        .collect();
    let a = tmp_file(&dir, "a.txt", &body);
    let mut h = app(&a);
    until(&mut h, |s| {
        s.document().unwrap().text().line_count().is_some()
    });
    press(&mut h, Modifiers::COMMAND, Key::L);
    assert!(h.state().goto_line().open);
    typ(&mut h, "1x0a00"); // non-digits are dropped
    assert_eq!(h.state().goto_line().input, "1000");
    press(&mut h, Modifiers::NONE, Key::Enter);
    let want = body
        .iter()
        .enumerate()
        .filter(|(_, &b)| b == b'\n')
        .nth(998)
        .unwrap()
        .0 as u64
        + 1;
    assert_eq!(h.state().editor().sel, Selection::caret(want));
    assert!(!h.state().goto_line().open);
    h.run_steps(3);
    // The line is on screen and the status bar shows it.
    let rows = h.state().editor().visible_rows();
    assert!(rows.iter().any(|(s, t)| *s == want && t == "row 999"));
    assert_eq!(h.state().status_fields()[0], "Ln 1,000, Col 1");

    // Past the end → last line (the empty one after the final newline).
    press(&mut h, Modifiers::COMMAND, Key::L);
    typ(&mut h, "999999");
    press(&mut h, Modifiers::NONE, Key::Enter);
    assert_eq!(h.state().editor().sel, Selection::caret(body.len() as u64));

    // Esc cancels without moving.
    press(&mut h, Modifiers::COMMAND, Key::L);
    typ(&mut h, "5");
    press(&mut h, Modifiers::NONE, Key::Escape);
    assert!(!h.state().goto_line().open);
    assert_eq!(h.state().editor().sel, Selection::caret(body.len() as u64));
}

#[test]
fn cmd_s_saves_and_marks_clean() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"hello\r\nworld\r\n");
    let mut h = app(&a);
    typ(&mut h, "X");
    assert!(h.state().document().unwrap().is_dirty());
    press(&mut h, Modifiers::COMMAND, Key::S);
    until(&mut h, |s| !s.is_saving());
    assert!(!h.state().document().unwrap().is_dirty());
    assert_eq!(std::fs::read(&a).unwrap(), b"Xhello\r\nworld\r\n");
    assert_eq!(h.state().status(), Some("saved a.txt"));
    let f = h.state().status_fields();
    assert_eq!(f[2], "3 lines");
    assert_eq!(f[3], "UTF-8");
    assert_eq!(f[4], "CRLF");

    // Editing continues; a second ⌘S saves again (stamp was refreshed, so no
    // "changed on disk" question).
    typ(&mut h, "Y");
    press(&mut h, Modifiers::COMMAND, Key::S);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&a).unwrap(), b"XYhello\r\nworld\r\n");
    assert!(!h.state().document().unwrap().is_dirty());
}

#[test]
fn second_save_while_running_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"abc\n");
    let mut h = app(&a);
    typ(&mut h, "X");
    h.state_mut().save(0.0);
    h.state_mut().save(0.0);
    assert_eq!(h.state().status(), Some("already saving"));
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&a).unwrap(), b"Xabc\n");
}

#[test]
fn changed_on_disk_asks_cancel_then_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"abc\n");
    let mut h = app(&a);
    typ(&mut h, "X");
    // Replace the file the way other programs save (new inode); writing
    // in place would change the bytes under jafte's read-only mapping.
    let other = tmp_file(&dir, "other.tmp", b"changed elsewhere\n");
    std::fs::rename(&other, &a).unwrap();
    press(&mut h, Modifiers::COMMAND, Key::S);
    h.run_steps(2);
    h.get_by_label("File changed on disk");
    // Editing is off while the question is open.
    typ(&mut h, "Q");
    assert_eq!(content(&h), b"Xabc\n");
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(!h.state().is_saving());
    assert_eq!(std::fs::read(&a).unwrap(), b"changed elsewhere\n");

    press(&mut h, Modifiers::COMMAND, Key::S);
    h.run_steps(2);
    h.get_by_label("Overwrite").click();
    h.run_steps(1);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&a).unwrap(), b"Xabc\n");
    assert!(!h.state().document().unwrap().is_dirty());
}

#[test]
fn save_as_writes_new_path_and_failure_stays_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"abc\n");
    let b = dir.path().join("b.txt");
    let mut h = app(&a);
    typ(&mut h, "X");
    h.state_mut().save_as(b.clone(), 0.0);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&b).unwrap(), b"Xabc\n");
    assert_eq!(std::fs::read(&a).unwrap(), b"abc\n");
    assert_eq!(h.state().document().unwrap().path(), Some(b.as_path()));
    assert!(!h.state().document().unwrap().is_dirty());

    // A save into a missing directory fails: message, still dirty.
    typ(&mut h, "Y");
    h.state_mut().save_as(dir.path().join("missing/c.txt"), 0.0);
    until(&mut h, |s| !s.is_saving());
    assert!(h.state().status().unwrap().starts_with("save failed"));
    assert!(h.state().document().unwrap().is_dirty());
}

#[test]
fn status_bar_caret_position_and_lf() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "a.txt", b"ab\n\tcd\n");
    let mut h = app(&a);
    until(&mut h, |s| s.status_fields().len() == 5);
    assert_eq!(h.state().status_fields()[0], "Ln 1, Col 1");
    press(&mut h, Modifiers::NONE, Key::ArrowDown);
    press(&mut h, Modifiers::NONE, Key::End);
    h.run_steps(2);
    let f = h.state().status_fields();
    assert_eq!(f[0], "Ln 2, Col 7"); // tab = 4 columns
    assert_eq!(f[1], "7 B");
    assert_eq!(f[2], "3 lines");
    assert_eq!(f[4], "LF");
    h.get_by_label("Ln 2, Col 7");
}

#[test]
fn goto_line_waits_for_index_on_big_file() {
    let dir = tempfile::tempdir().unwrap();
    // ~96 MB, 4M lines: the background index takes a while to publish.
    let line = b"0123456789abcdefghijklmn\n";
    let n: u64 = 4 << 20;
    let mut body = Vec::with_capacity(line.len() * n as usize);
    for _ in 0..n {
        body.extend_from_slice(line);
    }
    let a = tmp_file(&dir, "big.txt", &body);
    drop(body);
    let p = a.clone();
    let mut h = Harness::builder()
        .with_size(egui::vec2(1000.0, 600.0))
        .build_eframe(move |cc| JafteApp::new(cc, Some(p.clone())));
    h.run_steps(1);
    press(&mut h, Modifiers::COMMAND, Key::L);
    typ(&mut h, &n.to_string());
    let t0 = std::time::Instant::now();
    press(&mut h, Modifiers::NONE, Key::Enter);
    let pending_seen = h.state().goto_line().pending().is_some();
    until(&mut h, |s| !s.goto_line().open);
    let want = (n - 1) * line.len() as u64;
    assert_eq!(h.state().editor().sel, Selection::caret(want));
    eprintln!(
        "goto last line: pending seen = {pending_seen}, resolved after {:?}",
        t0.elapsed()
    );
}

/// Renders the find bar, go-to-line and status bar with wgpu to PNGs:
/// `JAFTE_SHOT_DIR=/dir JAFTE_SHOT_FILE=/file cargo test --test app_ui render_bars -- --ignored`
#[test]
#[ignore]
fn render_bars() {
    let dir = PathBuf::from(std::env::var("JAFTE_SHOT_DIR").expect("JAFTE_SHOT_DIR"));
    let file = PathBuf::from(std::env::var("JAFTE_SHOT_FILE").expect("JAFTE_SHOT_FILE"));
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let f = file.clone();
        let mut h = Harness::builder()
            .with_size(egui::vec2(1100.0, 750.0))
            .with_theme(theme)
            .wgpu()
            .build_eframe(move |cc| JafteApp::new(cc, Some(f.clone())));
        h.run_steps(5);
        let name = format!("{theme:?}").to_lowercase();
        let shot = |h: &mut H, what: &str| {
            h.render()
                .unwrap()
                .save(dir.join(format!("bars_{name}_{what}.png")))
                .unwrap();
        };
        press(&mut h, Modifiers::COMMAND, Key::F);
        typ(&mut h, "name_1234");
        until(&mut h, |s| s.find_bar().info.ends_with("matches"));
        h.run_steps(3);
        shot(&mut h, "find");
        press(&mut h, Modifiers::NONE, Key::Enter);
        until(&mut h, |s| s.editor().sel.range().start > 0);
        h.run_steps(3);
        shot(&mut h, "find_next");
        press(&mut h, Modifiers::NONE, Key::Escape);
        press(&mut h, Modifiers::COMMAND, Key::L);
        typ(&mut h, "1000");
        h.run_steps(3);
        shot(&mut h, "goto_typed");
        press(&mut h, Modifiers::NONE, Key::Enter);
        h.run_steps(3);
        shot(&mut h, "goto_done");
        typ(&mut h, "EDIT ");
        press(&mut h, Modifiers::COMMAND, Key::S);
        until(&mut h, |s| !s.is_saving());
        h.run_steps(3);
        shot(&mut h, "saved");
        // Undo the edit on disk for the next theme.
        press(&mut h, Modifiers::COMMAND, Key::Z);
        press(&mut h, Modifiers::COMMAND, Key::S);
        until(&mut h, |s| !s.is_saving());
    }
}

#[test]
fn in_place_rewrite_refuses_save_and_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "f.txt", b"AAAA\nBBBB\nCCCC\n");
    let mut h = app(&a);
    typ(&mut h, "mine:");
    std::thread::sleep(Duration::from_millis(20));
    // Truncate + write, same inode (like `cat > f` or many editors).
    std::fs::write(&a, b"xxxx\nyyyy\nzzzz\n").unwrap();
    press(&mut h, Modifiers::COMMAND, Key::S);
    h.run_steps(2);
    h.get_by_label("Can't save: file rewritten while open");
    assert!(h.query_by_label("Overwrite").is_none());
    assert!(!h.state().is_saving());
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    // Save As is refused as well (it would write the same mix).
    let b = dir.path().join("b.txt");
    h.state_mut().save_as(b.clone(), 0.0);
    h.run_steps(3);
    assert!(!b.exists());
    assert_eq!(std::fs::read(&a).unwrap(), b"xxxx\nyyyy\nzzzz\n");
    h.get_by_label("Reload").click();
    h.run_steps(3);
    assert_eq!(content(&h), b"xxxx\nyyyy\nzzzz\n");
    assert!(!h.state().document().unwrap().is_dirty());
    // The reloaded document saves normally.
    typ(&mut h, "Z");
    press(&mut h, Modifiers::COMMAND, Key::S);
    until(&mut h, |s| !s.is_saving());
    assert_eq!(std::fs::read(&a).unwrap(), b"Zxxxx\nyyyy\nzzzz\n");
}

#[test]
fn in_place_rewrite_is_reported_without_saving() {
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "f.txt", b"AAAA\n");
    let mut h = app(&a);
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&a, b"BBBBBB\n").unwrap();
    until(&mut h, |s| {
        s.status().is_some_and(|m| m.contains("rewritten"))
    });
}

#[test]
fn read_only_file_save_fails_without_replacing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let a = tmp_file(&dir, "ro.txt", b"protected\n");
    std::fs::set_permissions(&a, std::fs::Permissions::from_mode(0o444)).unwrap();
    let mut h = app(&a);
    typ(&mut h, "x");
    press(&mut h, Modifiers::COMMAND, Key::S);
    until(&mut h, |s| !s.is_saving());
    assert!(h.state().status().unwrap().contains("read-only"));
    assert_eq!(std::fs::read(&a).unwrap(), b"protected\n");
    assert!(h.state().document().unwrap().is_dirty());
}
