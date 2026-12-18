//! Frame-time checks for the editor on wide files (release only):
//! `cargo test --release --test editor_perf -- --ignored --nocapture`

use std::time::{Duration, Instant};

use egui::{
    pos2, vec2, Event, Key, Modifiers, MouseWheelSource, MouseWheelUnit, RawInput, Rect, TouchPhase,
};
use jafte::text::document::Document;
use jafte::view::cursor::Selection;
use jafte::view::editor::EditorView;

const W: f32 = 1100.0;
const H: f32 = 750.0;

struct Frames {
    ctx: egui::Context,
    ed: EditorView,
    t: f64,
}

impl Frames {
    fn frame(&mut self, doc: &mut Document, mut events: Vec<Event>) -> Duration {
        self.t += 1.0 / 60.0;
        events.insert(0, Event::PointerMoved(pos2(W / 2.0, H / 2.0)));
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(W, H))),
            time: Some(self.t),
            events,
            ..Default::default()
        };
        let ed = &mut self.ed;
        let s = Instant::now();
        let out = self.ctx.run_ui(raw, |ui| {
            ed.show(ui, doc, true);
        });
        let prims = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let el = s.elapsed();
        std::hint::black_box(prims);
        el
    }

    /// (avg, max) over `n` frames of `ev()`.
    fn run(&mut self, doc: &mut Document, n: usize, ev: impl Fn() -> Vec<Event>) -> (f64, f64) {
        let mut tot = 0.0;
        let mut max: f64 = 0.0;
        for _ in 0..n {
            let d = self.frame(doc, ev()).as_secs_f64() * 1e3;
            tot += d;
            max = max.max(d);
        }
        (tot / n as f64, max)
    }
}

fn wheel(dx: f32, dy: f32) -> Vec<Event> {
    vec![Event::MouseWheel {
        unit: MouseWheelUnit::Point,
        delta: vec2(dx, dy),
        phase: TouchPhase::Move,
        source: MouseWheelSource::Unknown,
        modifiers: Modifiers::NONE,
    }]
}

fn key(k: Key) -> Vec<Event> {
    vec![Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]
}

/// 80 lines of 1.5 MB each (like minified JSON lines), caret at column
/// ~900,000: every row is rebuilt per keystroke and scroll step.
#[test]
#[ignore]
fn deep_horizontal_scroll_on_many_long_rows() {
    let line_len = 1_500_000usize;
    let mut data = Vec::with_capacity(80 * (line_len + 1));
    for i in 0..80u32 {
        let start = data.len();
        while data.len() - start < line_len {
            data.extend_from_slice(format!("{{\"k{i}\":\"v\",").as_bytes());
        }
        data.truncate(start + line_len);
        data.push(b'\n');
    }
    let mut doc = Document::from_bytes(data);
    for col in [100_000u64, 500_000, 900_000] {
        let mut f = Frames {
            ctx: egui::Context::default(),
            ed: EditorView::new(),
            t: 0.0,
        };
        for _ in 0..5 {
            f.frame(&mut doc, vec![]);
        }
        f.ed.select(col..col);
        let reveal = f.frame(&mut doc, vec![]).as_secs_f64() * 1e3;
        f.ed.sel = Selection::caret(col);
        let typing = f.run(&mut doc, 30, || vec![Event::Text("x".into())]);
        let hwheel = f.run(&mut doc, 30, || wheel(-40.0, 0.0));
        let hleft = f.run(&mut doc, 30, || wheel(40.0, 0.0));
        let vwheel = f.run(&mut doc, 30, || wheel(0.0, -40.0));
        let down = f.run(&mut doc, 30, || key(Key::ArrowDown));
        println!(
            "col {col}: reveal {reveal:.2} ms, typing {typing:.2?}, hwheel {hwheel:.2?}, hleft {hleft:.2?}, \
             vwheel {vwheel:.2?}, down {down:.2?} (avg, max ms)"
        );
        for (name, (avg, max)) in [
            ("typing", typing),
            ("hwheel", hwheel),
            ("hleft", hleft),
            ("vwheel", vwheel),
            ("down", down),
        ] {
            assert!(
                avg < 8.0 && max < 16.0,
                "col {col} {name}: {avg:.2} / {max:.2} ms"
            );
        }
    }
}

fn click(x: f32, y: f32) -> Vec<Event> {
    let pos = pos2(x, y);
    let b = |pressed| Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    vec![Event::PointerMoved(pos), b(true), b(false)]
}

/// One 50 MB line of CJK, combining marks, tabs and emoji, and a screen of
/// dense CJK rows, with the real fonts (wide glyphs painted per cell).
#[test]
#[ignore]
fn giant_wide_line_and_cjk_screen() {
    let unit = "李雷,日本語\tcafe\u{301} 한국어😀\u{FE0F},Ｚ";
    let mut data = unit.repeat((50 << 20) / unit.len()).into_bytes();
    data.push(b'\n');
    data.extend("end".as_bytes());
    let len = data.len() as u64;
    let mut doc = Document::from_bytes(data);
    let mut f = Frames {
        ctx: egui::Context::default(),
        ed: EditorView::new(),
        t: 0.0,
    };
    jafte::fonts::install_blocking(&f.ctx);
    for _ in 0..5 {
        f.frame(&mut doc, vec![]);
    }
    let report = |name: &str, (avg, max): (f64, f64)| {
        println!("{name}: avg {avg:.2} ms, max {max:.2} ms");
        assert!(avg < 8.0 && max < 16.0, "{name}: {avg:.2} / {max:.2} ms");
    };
    for at in [len / 2, len - 10] {
        f.ed.select(at..at);
        let reveal = f.frame(&mut doc, vec![]).as_secs_f64() * 1e3;
        report(&format!("reveal @{at}"), (reveal, reveal));
        report(
            "typing",
            f.run(&mut doc, 30, || vec![Event::Text("李".into())]),
        );
        report("hwheel", f.run(&mut doc, 30, || wheel(-40.0, 0.0)));
        report("hleft", f.run(&mut doc, 30, || wheel(40.0, 0.0)));
        report("right", f.run(&mut doc, 30, || key(Key::ArrowRight)));
        report("backspace", f.run(&mut doc, 30, || key(Key::Backspace)));
        report("click", f.run(&mut doc, 10, || click(W / 3.0, 12.0)));
        report("down/up", f.run(&mut doc, 10, || key(Key::ArrowDown)));
        report("up", f.run(&mut doc, 10, || key(Key::ArrowUp)));
    }
    report("end", f.run(&mut doc, 4, || key(Key::End)));
    report("home", f.run(&mut doc, 4, || key(Key::Home)));

    // A screen of dense CJK rows (every glyph its own galley).
    let row = "日本語のテキスト李雷한국어Ｆｕｌｌ".repeat(12);
    let mut data = Vec::new();
    for _ in 0..2000 {
        data.extend(row.as_bytes());
        data.push(b'\n');
    }
    let mut doc = Document::from_bytes(data);
    f.ed = EditorView::new();
    for _ in 0..5 {
        f.frame(&mut doc, vec![]);
    }
    report("cjk screen idle", f.run(&mut doc, 30, Vec::new));
    report(
        "cjk screen wheel",
        f.run(&mut doc, 60, || wheel(0.0, -40.0)),
    );
    report(
        "cjk screen hwheel",
        f.run(&mut doc, 30, || wheel(-40.0, 0.0)),
    );
}
