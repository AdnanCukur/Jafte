//! Selection and cursor motion over a [`Text`] (pure).
//!
//! Positions are byte offsets. A `\r` directly before `\n` is part of the
//! line ending: motion steps over `\r\n` as one unit and `line_end` lands
//! before it. Column math for one call reads at most [`MAX_LINE_SCAN`] bytes;
//! lines longer than that use block-relative columns (see [`col_of`]).

use std::ops::Range;

use crate::text::text::Text;
use crate::view::layout::{byte_at_col, cols_of, is_zero_width_at, non_ascii_len};

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Selection {
    pub anchor: u64,
    pub head: u64,
}

impl Selection {
    /// An empty selection (caret) at `at`.
    pub fn caret(at: u64) -> Selection {
        Selection {
            anchor: at,
            head: at,
        }
    }

    /// The selected bytes, ordered.
    pub fn range(&self) -> Range<u64> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// Max bytes read for a single line's column math per call.
pub const MAX_LINE_SCAN: u64 = 1 << 20;

/// Max bytes of zero-width chars (combining marks, ZWJ, variation
/// selectors) that char motion steps over together with the char before
/// them.
const MARK_SCAN: u64 = 32;

/// Max bytes `word_bounds` looks at on each side of the click.
const WORD_SCAN: u64 = 4096;

#[cfg(test)]
thread_local! {
    static SCANNED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Reads `range` into `buf` (cleared first). All byte reads in this module
/// go through here so tests can bound them.
fn read_into(text: &Text, range: Range<u64>, buf: &mut Vec<u8>) {
    buf.clear();
    #[cfg(test)]
    SCANNED.with(|s| s.set(s.get() + range.end.saturating_sub(range.start)));
    text.read(range, buf);
}

fn byte_at(text: &Text, off: u64) -> Option<u8> {
    let mut b = Vec::with_capacity(1);
    read_into(text, off..off + 1, &mut b);
    b.first().copied()
}

/// Next unit boundary after `i` in `buf` (`i < buf.len()`).
fn next_in(buf: &[u8], i: usize) -> usize {
    match buf[i] {
        b'\r' if buf.get(i + 1) == Some(&b'\n') => i + 2,
        b if b < 0x80 => i + 1,
        _ => i + non_ascii_len(buf, i).0,
    }
}

/// Previous unit boundary before `i` in `buf` (`i > 0`).
fn prev_in(buf: &[u8], i: usize) -> usize {
    if buf[i - 1] < 0x80 {
        if buf[i - 1] == b'\n' && i >= 2 && buf[i - 2] == b'\r' {
            return i - 2;
        }
        return i - 1;
    }
    for n in 2..=4.min(i) {
        let s = i - n;
        if non_ascii_len(buf, s) == (n, true) {
            return s;
        }
    }
    i - 1
}

/// Previous cursor position: UTF-8 aware, `\r\n` is one step, and a char
/// is one step together with the zero-width chars after it (up to
/// [`MARK_SCAN`] bytes of them; ones at a line start stand alone).
pub fn prev_char(text: &Text, off: u64) -> u64 {
    let off = off.min(text.len());
    if off == 0 {
        return 0;
    }
    let lo = off.saturating_sub(4 + MARK_SCAN);
    let mut buf = Vec::with_capacity((4 + MARK_SCAN) as usize);
    read_into(text, lo..off, &mut buf);
    let mut p = prev_in(&buf, buf.len());
    while p > 0 && is_zero_width_at(&buf, p) {
        let q = prev_in(&buf, p);
        // The window may cut the char before; marks after a line break
        // have nothing to attach to (a lone `\r` is a char like any other,
        // as in `layout`).
        if (lo > 0 && q < 4) || buf[p - 1] == b'\n' {
            break;
        }
        p = q;
    }
    lo + p as u64
}

/// Next cursor position: UTF-8 aware, `\r\n` is one step, and a char is one
/// step together with the zero-width chars after it (see [`prev_char`]).
pub fn next_char(text: &Text, off: u64) -> u64 {
    let len = text.len();
    if off >= len {
        return len;
    }
    let mut buf = Vec::with_capacity((4 + MARK_SCAN) as usize);
    read_into(text, off..(off + 4 + MARK_SCAN).min(len), &mut buf);
    let mut i = next_in(&buf, 0);
    if buf[i - 1] != b'\n' {
        while i < buf.len() && is_zero_width_at(&buf, i) {
            i += non_ascii_len(&buf, i).0;
        }
    }
    off + i as u64
}

/// `p` (clamped to the text) moved off the middle of a `\r\n` pair, to
/// before the `\r`. A caret is never placed between `\r` and `\n`.
pub fn snap_crlf(text: &Text, p: u64) -> u64 {
    let p = p.min(text.len());
    if p > 0 && byte_at(text, p) == Some(b'\n') && byte_at(text, p - 1) == Some(b'\r') {
        p - 1
    } else {
        p
    }
}

/// The byte before `p` is `\r`.
pub(crate) fn byte_before_is_cr(text: &Text, p: u64) -> bool {
    p > 0 && byte_at(text, p - 1) == Some(b'\r')
}

/// End of the line containing `off`: before its `\r\n` / `\n`, or `len`.
pub fn line_end(text: &Text, off: u64) -> u64 {
    match text.find_forward(off, text.len(), b'\n') {
        Some(p) if p > 0 && byte_at(text, p - 1) == Some(b'\r') => p - 1,
        Some(p) => p,
        None => text.len(),
    }
}

/// Bytes from `p` to the end of a valid UTF-8 char that starts before `p`
/// and covers it (0 if `p` is a unit boundary). Reads at most 6 bytes.
pub(crate) fn straddle(text: &Text, p: u64) -> u64 {
    let lo = p.saturating_sub(3);
    let mut w = Vec::with_capacity(6);
    read_into(text, lo..(p + 3).min(text.len()), &mut w);
    let at = (p - lo) as usize;
    for s in (0..at).rev() {
        if w[s] >= 0xC0 {
            let (n, ok) = non_ascii_len(&w, s);
            return if ok && s + n > at {
                (s + n - at) as u64
            } else {
                0
            };
        }
        if w[s] < 0x80 {
            return 0;
        }
    }
    0
}

/// Effective start of block `k` of the line starting at `ls`: the first unit
/// boundary at or after `ls + k * MAX_LINE_SCAN`.
pub(crate) fn block_start(text: &Text, ls: u64, k: u64) -> u64 {
    let b = ls + k * MAX_LINE_SCAN;
    if k == 0 {
        b
    } else {
        b + straddle(text, b)
    }
}

/// `min(line_end(off), cap)`, reading only up to `cap + 1`.
fn line_end_capped(text: &Text, off: u64, cap: u64) -> u64 {
    let le = match text.find_forward(off, cap.saturating_add(1), b'\n') {
        Some(p) if p > off && byte_at(text, p - 1) == Some(b'\r') => p - 1,
        Some(p) => p,
        None => text.len(),
    };
    le.min(cap)
}

/// Display column of `off` within its line.
///
/// Exact for any line of at most [`MAX_LINE_SCAN`] bytes and for the last
/// block of any line. Longer lines are split into `MAX_LINE_SCAN`-byte blocks
/// (boundaries snapped forward to the next char boundary); block `k` owns
/// columns `k * MAX_LINE_SCAN ..` and columns inside it are exact relative to
/// its start. A block that is not the last is capped to its own column range
/// (`< (k + 1) * MAX_LINE_SCAN`), so heavy tab use near its end collapses to
/// one column instead of spilling into the next block. Every call reads at
/// most about `MAX_LINE_SCAN` bytes of the line.
pub fn col_of(text: &Text, off: u64) -> usize {
    let off = off.min(text.len());
    let ls = text.line_start(off);
    let k = (off - ls) / MAX_LINE_SCAN;
    let bs = block_start(text, ls, k);
    let base = (k * MAX_LINE_SCAN) as usize;
    if off <= bs {
        // At the block start, or inside a char straddling it.
        return base;
    }
    let mut buf = Vec::new();
    read_into(text, bs..off, &mut buf);
    let c = cols_of(&buf);
    let next = ls + (k + 1) * MAX_LINE_SCAN;
    let has_next = line_end_capped(text, off, next + 1) > next;
    if has_next {
        base + c.min(MAX_LINE_SCAN as usize - 1)
    } else {
        base + c
    }
}

/// Offset in the line starting at `line_start` covering display column `col`
/// (inside a tab → the tab), clamped to [`line_end`]. Inverse of [`col_of`].
pub fn offset_at_col(text: &Text, line_start: u64, col: usize) -> u64 {
    let le = line_end(text, line_start);
    if le <= line_start {
        return le;
    }
    let last = (le - line_start - 1) / MAX_LINE_SCAN;
    let k = (col as u64 / MAX_LINE_SCAN).min(last);
    let bs = block_start(text, line_start, k);
    let be = if k == last {
        le
    } else {
        block_start(text, line_start, k + 1).min(le)
    };
    if bs >= be {
        return be;
    }
    let mut buf = Vec::new();
    read_into(text, bs..be, &mut buf);
    let rel = col - (k * MAX_LINE_SCAN) as usize;
    // Past this block's content (multibyte chars): its end.
    bs + byte_at_col(&buf, rel) as u64
}

/// Moves `delta` lines up (negative) or down from `off`, landing at
/// `preferred_col` (clamped to the line's end). Past the first line → 0,
/// past the last line → `len`.
pub fn move_lines(text: &Text, off: u64, delta: i64, preferred_col: usize) -> u64 {
    let off = off.min(text.len());
    let mut ls = text.line_start(off);
    if delta > 0 {
        for _ in 0..delta {
            match text.next_line_start(ls) {
                Some(n) => ls = n,
                None => return text.len(),
            }
        }
    } else {
        for _ in 0..delta.unsigned_abs() {
            if ls == 0 {
                return 0;
            }
            ls = text.line_start(ls - 1);
        }
    }
    offset_at_col(text, ls, preferred_col)
}

fn is_word(unit: &[u8]) -> bool {
    match unit {
        [b] => b.is_ascii_alphanumeric() || *b == b'_',
        _ => std::str::from_utf8(unit)
            .ok()
            .and_then(|s| s.chars().next())
            .is_some_and(char::is_alphanumeric),
    }
}

/// Word around `off` for double-click: a run of alphanumeric/`_` chars
/// (bounded to 4 KiB each side). Off a word, the single unit at `off`.
pub fn word_bounds(text: &Text, off: u64) -> Range<u64> {
    let len = text.len();
    let off = off.min(len);
    let lo = off.saturating_sub(WORD_SCAN);
    let hi = (off + WORD_SCAN).min(len);
    let mut buf = Vec::new();
    read_into(text, lo..hi, &mut buf);
    // The window's first unit may be cut; skip leading continuation bytes.
    let floor = straddle(text, lo) as usize;
    let at = (off - lo) as usize;
    let unit = |i: usize| &buf[i..next_in(&buf, i)];

    let at_word = at < buf.len() && is_word(unit(at));
    let before_word = at > floor && {
        let p = prev_in(&buf, at);
        p >= floor && is_word(&buf[p..at])
    };
    if !at_word && !before_word {
        return off..next_char(text, off);
    }
    let mut s = at;
    while s > floor {
        let p = prev_in(&buf, s);
        if p < floor || !is_word(&buf[p..s]) {
            break;
        }
        s = p;
    }
    let mut e = at;
    while e < buf.len() {
        let n = next_in(&buf, e);
        if n > buf.len() || !is_word(&buf[e..n]) {
            break;
        }
        e = n;
    }
    lo + s as u64..lo + e as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::document::Document;
    use std::time::Instant;

    fn text(s: &[u8]) -> Text {
        Document::from_bytes(s.to_vec()).text().clone()
    }

    fn scanned() -> u64 {
        SCANNED.with(|s| s.get())
    }

    fn reset_scanned() {
        SCANNED.with(|s| s.set(0));
    }

    #[test]
    fn selection_basics() {
        let s = Selection { anchor: 5, head: 2 };
        assert_eq!(s.range(), 2..5);
        assert!(!s.is_empty());
        assert!(Selection::caret(3).is_empty());
        assert_eq!(Selection::caret(3).range(), 3..3);
        assert_eq!(Selection::default(), Selection::caret(0));
    }

    #[test]
    fn crlf_motion() {
        let t = text(b"ab\r\ncd");
        assert_eq!(next_char(&t, 2), 4);
        assert_eq!(prev_char(&t, 4), 2);
        assert_eq!(line_end(&t, 0), 2);
        assert_eq!(move_lines(&t, 1, 1, 1), 5);
        // More.
        assert_eq!(line_end(&t, 4), 6);
        assert_eq!(col_of(&t, 5), 1);
        assert_eq!(offset_at_col(&t, 0, 9), 2);
        assert_eq!(offset_at_col(&t, 4, 9), 6);
        assert_eq!(move_lines(&t, 5, -1, 1), 1);
        assert_eq!(move_lines(&t, 5, -1, 7), 2);
        // Walking forward and back visits the same stops.
        let fwd: Vec<u64> =
            std::iter::successors(Some(0), |&o| (o < t.len()).then(|| next_char(&t, o))).collect();
        assert_eq!(fwd, vec![0, 1, 2, 4, 5, 6]);
        let back: Vec<u64> =
            std::iter::successors(Some(6), |&o| (o > 0).then(|| prev_char(&t, o))).collect();
        assert_eq!(back, vec![6, 5, 4, 2, 1, 0]);
    }

    #[test]
    fn utf8_motion() {
        let s = "aé😀\u{FFFD}b";
        let mut bytes = s.as_bytes().to_vec();
        bytes.extend_from_slice(b"\xE2\x82x\xFF");
        let t = text(&bytes);
        let fwd: Vec<u64> =
            std::iter::successors(Some(0), |&o| (o < t.len()).then(|| next_char(&t, o))).collect();
        assert_eq!(fwd, vec![0, 1, 3, 7, 10, 11, 12, 13, 14, 15]);
        let mut back: Vec<u64> =
            std::iter::successors(Some(15), |&o| (o > 0).then(|| prev_char(&t, o))).collect();
        back.reverse();
        assert_eq!(back, fwd);
        // 😀 is 2 columns wide.
        assert_eq!(col_of(&t, 7), 4);
        assert_eq!(offset_at_col(&t, 0, 4), 7);
        assert_eq!(offset_at_col(&t, 0, 3), 3);
        let cols = [0, 1, 2, 4, 5, 6, 7, 8, 9, 10];
        for (&c, &o) in cols.iter().zip(&fwd) {
            assert_eq!(col_of(&t, o), c);
            assert_eq!(offset_at_col(&t, 0, c), o);
        }
    }

    #[test]
    fn wide_and_zero_width_motion() {
        // 李 and 四 are 2 columns each; é is e + U+0301 (0 columns).
        let s = "a李四e\u{301}\tb\n\u{301}x";
        let t = text(s.as_bytes());
        let fwd: Vec<u64> =
            std::iter::successors(Some(0), |&o| (o < t.len()).then(|| next_char(&t, o))).collect();
        // The mark goes with its e; at a line start it stands alone.
        assert_eq!(fwd, vec![0, 1, 4, 7, 10, 11, 12, 13, 15, 16]);
        let mut back: Vec<u64> =
            std::iter::successors(Some(16), |&o| (o > 0).then(|| prev_char(&t, o))).collect();
        back.reverse();
        assert_eq!(back, fwd);
        let cols: Vec<usize> = fwd.iter().map(|&o| col_of(&t, o)).collect();
        assert_eq!(cols, vec![0, 1, 3, 5, 6, 8, 9, 0, 0, 1]);
        for &o in &fwd[..7] {
            assert_eq!(offset_at_col(&t, 0, col_of(&t, o)), o);
        }
        // Inside a wide char → the wide char.
        assert_eq!(offset_at_col(&t, 0, 2), 1);
        assert_eq!(offset_at_col(&t, 0, 4), 4);
        // Inside the tab after the wide chars and the mark (cols 6..8).
        assert_eq!(offset_at_col(&t, 0, 7), 10);
        assert_eq!(line_end(&t, 0), 12);
        assert_eq!(col_of(&t, 12), 9);
        // Vertical motion keeps the display column across wide chars.
        let t = text("李四五\nabcdef\n日本".as_bytes());
        assert_eq!(move_lines(&t, 6, 1, col_of(&t, 6)), 10 + 4);
        assert_eq!(move_lines(&t, 14, -1, 4), 6);
        assert_eq!(move_lines(&t, 13, -1, 3), 3); // col 3 is inside 四
        assert_eq!(move_lines(&t, 14, 1, 4), t.len());
        assert_eq!(move_lines(&t, 13, 1, 3), 17 + 3); // inside 本 → 本
                                                      // A lone `\r` is a char: its marks go with it (as in `layout`).
        let t = text("a\r\u{301}b".as_bytes());
        assert_eq!(next_char(&t, 1), 4);
        assert_eq!(prev_char(&t, 4), 1);
        assert_eq!(offset_at_col(&t, 0, col_of(&t, 4)), 4);
        let t = text("a\r\n\u{301}b".as_bytes());
        assert_eq!(next_char(&t, 1), 3);
        assert_eq!(prev_char(&t, 5), 3);
        // Zero-width chars beyond MARK_SCAN are separate stops (bounded).
        let mut many = b"e".to_vec();
        for _ in 0..40 {
            many.extend_from_slice("\u{301}".as_bytes());
        }
        let t = text(&many);
        let n = next_char(&t, 0);
        assert!(n > 1 && n <= 1 + MARK_SCAN + 4, "{n}");
        let p = prev_char(&t, t.len());
        assert!(p < t.len() && p >= t.len() - MARK_SCAN - 4, "{p}");
    }

    #[test]
    fn tabs_columns() {
        let t = text(b"\tx\nab\tc");
        assert_eq!(col_of(&t, 1), 4);
        assert_eq!(col_of(&t, 2), 5);
        assert_eq!(offset_at_col(&t, 0, 2), 0); // inside the tab → the tab
        assert_eq!(offset_at_col(&t, 0, 4), 1);
        assert_eq!(col_of(&t, 5), 2);
        assert_eq!(col_of(&t, 6), 4);
        assert_eq!(col_of(&t, 7), 5);
        assert_eq!(move_lines(&t, 1, 1, 4), 6); // col 4 → after the tab
        assert_eq!(move_lines(&t, 1, 1, 3), 5); // inside the tab → the tab
    }

    #[test]
    fn vertical_preferred_col() {
        let t = text(b"abcdef\nab\nabcdef");
        let start = 5;
        let pref = col_of(&t, start);
        assert_eq!(pref, 5);
        let a = move_lines(&t, start, 1, pref);
        assert_eq!(a, 9);
        let b = move_lines(&t, a, 1, pref);
        assert_eq!(b, 15);
        let c = move_lines(&t, b, -1, pref);
        assert_eq!(c, 9);
        let d = move_lines(&t, c, -1, pref);
        assert_eq!(d, start);
        assert_eq!(move_lines(&t, start, 2, pref), 15);
        assert_eq!(move_lines(&t, 15, -2, pref), 5);
        // Past the ends.
        assert_eq!(move_lines(&t, 3, -1, pref), 0);
        assert_eq!(move_lines(&t, 12, 1, pref), t.len());
        assert_eq!(move_lines(&t, 3, 0, 1), 1);
    }

    #[test]
    fn last_line_no_newline() {
        let t = text(b"ab\ncd");
        assert_eq!(line_end(&t, 3), 5);
        assert_eq!(line_end(&t, 5), 5);
        assert_eq!(next_char(&t, 5), 5);
        assert_eq!(next_char(&t, 4), 5);
        assert_eq!(prev_char(&t, 3), 2);
        assert_eq!(col_of(&t, 5), 2);
        assert_eq!(offset_at_col(&t, 3, 10), 5);
        assert_eq!(move_lines(&t, 1, 1, 1), 4);
        assert_eq!(move_lines(&t, 4, 1, 1), 5);
        assert_eq!(word_bounds(&t, 4), 3..5);
        assert_eq!(word_bounds(&t, 5), 3..5);
        // Trailing newline: last line is empty.
        let t = text(b"ab\n");
        assert_eq!(line_end(&t, 3), 3);
        assert_eq!(col_of(&t, 3), 0);
        assert_eq!(move_lines(&t, 1, 1, 1), 3);
        assert_eq!(move_lines(&t, 3, -1, 1), 1);
        assert_eq!(next_char(&t, 2), 3);
        assert_eq!(prev_char(&t, 3), 2);
        let t = text(b"ab\r\n");
        assert_eq!(prev_char(&t, 4), 2);
        assert_eq!(move_lines(&t, 4, -1, 9), 2);
        assert_eq!(word_bounds(&t, 4), 4..4);
    }

    #[test]
    fn empty_text() {
        let t = text(b"");
        assert_eq!(prev_char(&t, 0), 0);
        assert_eq!(next_char(&t, 0), 0);
        assert_eq!(line_end(&t, 0), 0);
        assert_eq!(col_of(&t, 0), 0);
        assert_eq!(offset_at_col(&t, 0, 5), 0);
        assert_eq!(move_lines(&t, 0, 1, 3), 0);
        assert_eq!(move_lines(&t, 0, -1, 3), 0);
        assert_eq!(word_bounds(&t, 0), 0..0);
        // Out-of-range offsets clamp.
        assert_eq!(prev_char(&t, 9), 0);
        assert_eq!(col_of(&t, 9), 0);
    }

    #[test]
    fn word_bounds_runs() {
        let t = text("foo_bar1 baz, héllo".as_bytes());
        assert_eq!(word_bounds(&t, 0), 0..8);
        assert_eq!(word_bounds(&t, 4), 0..8);
        assert_eq!(word_bounds(&t, 8), 0..8); // just after a word
        assert_eq!(word_bounds(&t, 9), 9..12);
        assert_eq!(word_bounds(&t, 12), 9..12);
        assert_eq!(word_bounds(&t, 13), 13..14); // space: single unit
        assert_eq!(word_bounds(&t, 15), 14..20); // "héllo"
                                                 // Bounded to 4 KiB each side.
        let big = vec![b'a'; 100_000];
        let t = text(&big);
        assert_eq!(word_bounds(&t, 50_000), 50_000 - 4096..50_000 + 4096);
    }

    #[test]
    fn giant_line_bounded() {
        let n = 50 << 20;
        let mut big = vec![b'a'; n];
        big[1000] = b'\t';
        big[3 << 20] = b'\t';
        let t = text(&big);
        let len = t.len();

        reset_scanned();
        assert_eq!(line_end(&t, 0), len);
        assert!(scanned() <= 16);

        reset_scanned();
        let c = col_of(&t, len - 10);
        assert!(scanned() <= MAX_LINE_SCAN);
        assert_eq!(offset_at_col(&t, 0, c), len - 10);
        assert_eq!(col_of(&t, len), len as usize);

        // Exact in the first block.
        assert_eq!(col_of(&t, 1001), 1004);
        assert_eq!(offset_at_col(&t, 0, 1004), 1001);
        assert_eq!(offset_at_col(&t, 0, 1002), 1000);

        for (off, delta) in [
            (len - 5, -1),
            (len - 5, 1),
            (12_345_678, -3),
            (12_345_678, 2),
        ] {
            reset_scanned();
            let col = col_of(&t, off);
            let r = move_lines(&t, off, delta, col);
            assert!(scanned() <= 2 * MAX_LINE_SCAN + 16, "scanned {}", scanned());
            assert_eq!(r, if delta < 0 { 0 } else { len });
            reset_scanned();
            assert_eq!(move_lines(&t, off, 0, col), off);
            assert!(scanned() <= MAX_LINE_SCAN + 16, "scanned {}", scanned());
        }
        reset_scanned();
        assert_eq!(offset_at_col(&t, 0, usize::MAX / 2), len);
        assert!(scanned() <= MAX_LINE_SCAN + 16);
    }

    #[test]
    fn giant_multibyte_line_never_mid_char() {
        // 3-byte chars: block boundaries fall inside characters.
        let big = "€".repeat(1 << 20).into_bytes();
        let t = text(&big);
        let m = MAX_LINE_SCAN as usize;
        for col in [
            0,
            m / 3,
            m / 2,
            m - 1,
            m,
            m + 1,
            m + m / 3,
            2 * m + 7,
            usize::MAX / 2,
        ] {
            let o = offset_at_col(&t, 0, col);
            assert_eq!(o % 3, 0, "col {col} -> {o}");
            assert!(o <= t.len());
        }
        for off in [
            0,
            3,
            (MAX_LINE_SCAN / 3) * 3,
            (MAX_LINE_SCAN / 3 + 1) * 3,
            t.len(),
        ] {
            let c = col_of(&t, off);
            assert_eq!(offset_at_col(&t, 0, c), off, "off {off} col {c}");
            if off < t.len() {
                assert_eq!(prev_char(&t, next_char(&t, off)), off);
            }
        }
    }

    #[test]
    fn short_line_many_tabs_exact() {
        // < MAX_LINE_SCAN bytes but > MAX_LINE_SCAN columns: must stay exact.
        let mut b = vec![b'\t'; 300_000];
        b.extend_from_slice(b"xyz\nnext");
        let t = text(&b);
        for off in [0u64, 1, 262_144, 299_999, 300_000, 300_001, 300_003] {
            let c = col_of(&t, off);
            assert_eq!(offset_at_col(&t, 0, c), off, "off {off} col {c}");
        }
        assert_eq!(col_of(&t, 300_003), 1_200_003);
        assert_eq!(offset_at_col(&t, 0, usize::MAX / 2), 300_003);
        assert_eq!(move_lines(&t, 300_002, 1, 1_200_002), 300_004 + 4);
        assert_eq!(move_lines(&t, 300_006, -1, 1_200_002), 300_002);
        // Last block of a long line may also overflow its column range.
        let mut b = vec![b'a'; MAX_LINE_SCAN as usize + 10];
        b.extend(std::iter::repeat_n(b'\t', 300_000));
        b.push(b'z');
        let t = text(&b);
        let len = t.len();
        for off in [
            len,
            len - 1,
            len - 1000,
            MAX_LINE_SCAN + 10,
            MAX_LINE_SCAN + 3,
        ] {
            let c = col_of(&t, off);
            assert_eq!(offset_at_col(&t, 0, c), off, "off {off} col {c}");
        }
    }

    #[test]
    fn giant_line_tabs_never_jump_blocks() {
        // Tab overflow in a non-last block must not send the caret into a
        // later block: the round trip stays inside the same block.
        let m = MAX_LINE_SCAN;
        let mut b = vec![b'a'; 3 * m as usize];
        for x in &mut b[(m as usize - 1000)..m as usize] {
            *x = b'\t';
        }
        let t = text(&b);
        for off in [m - 500, m - 1, m - 1000, m, m + 1, 2 * m + 5] {
            let c = col_of(&t, off);
            let back = offset_at_col(&t, 0, c);
            assert_eq!(back / m, off / m, "off {off} col {c} back {back}");
            assert!(back.abs_diff(off) <= 1000, "off {off} back {back}");
        }
        // Columns never decrease as the offset grows.
        let mut prev = 0;
        for off in (m - 2000..m + 2000).step_by(7) {
            let c = col_of(&t, off);
            assert!(c >= prev, "off {off}");
            prev = c;
        }
    }

    #[test]
    fn giant_line_invalid_bytes_at_block_boundary() {
        let m = MAX_LINE_SCAN as usize;
        // Stray continuation bytes and a truncated sequence around the
        // block boundary: each invalid byte is its own cursor stop.
        for (at, pat) in [
            (m, &b"\x80\x80\x80"[..]),
            (m - 2, &b"\xE2\x82a"[..]),
            (m - 1, &b"\xE2\x82\xAC"[..]), // valid char straddling
            (m - 1, &b"\xE2a\x82"[..]),
        ] {
            let mut b = vec![b'a'; 2 * m + 100];
            b[at..at + pat.len()].copy_from_slice(pat);
            let t = text(&b);
            let mut o = (m - 8) as u64;
            while o < (m + 8) as u64 {
                let c = col_of(&t, o);
                assert_eq!(offset_at_col(&t, 0, c), o, "pat {pat:?} off {o} col {c}");
                o = next_char(&t, o);
            }
        }
    }

    /// Release-only timing; run in Task 8:
    /// `cargo test --release --lib giant_line_perf -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn giant_line_perf() {
        let t = text(&vec![b'x'; 50 << 20]);
        let len = t.len();
        let s = Instant::now();
        let c = col_of(&t, len - 3);
        let e = line_end(&t, 0);
        let m = move_lines(&t, len - 3, 0, c);
        let el = s.elapsed();
        println!("giant line: col_of+line_end+move_lines = {el:?}");
        assert_eq!(e, len);
        assert_eq!(m, len - 3);
        assert!(el.as_millis() < 50, "{el:?}");
    }
}
