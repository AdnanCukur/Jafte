//! Column/tab math and render slices (pure).
//!
//! A unit is a valid UTF-8 char or one invalid byte (rendered as U+FFFD,
//! one column). A char takes [`char_cols`] columns: 2 for East Asian Wide /
//! Fullwidth chars (CJK ideographs, kana, Hangul syllables, fullwidth forms,
//! emoji presentation), 0 for zero-width chars (combining marks, ZWJ,
//! variation selectors; they attach to the char before them), else 1. A tab
//! advances to the next multiple of [`TAB_WIDTH`]. Every unit is at most 4
//! bytes and at most 2 columns, and a 2-column char is at least 3 bytes, so a
//! run of bytes never has more columns than bytes (tabs aside). Callers pass
//! line content without its line ending.

use unicode_width::UnicodeWidthChar;

pub const TAB_WIDTH: usize = 4;

/// Display columns of a char (not a tab): 0, 1 or 2. Chars below U+0300
/// (ASCII, Latin-1, Latin Extended, IPA) are always 1 column, control chars
/// included; above that, per Unicode East Asian Width (`unicode-width`),
/// with unassigned/control chars as 1.
#[inline]
pub fn char_cols(c: char) -> usize {
    let u = c as u32;
    if u < 0x300 {
        1
    } else if (0x4E00..=0x9FFF).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0x3041..=0x3096).contains(&u)
        || (0x30A1..=0x30FA).contains(&u)
    {
        // Common wide blocks (CJK ideographs, Hangul syllables, kana)
        // without the table lookup.
        2
    } else {
        c.width().unwrap_or(1)
    }
}

/// Columns of a string of chars without tabs (sum of [`char_cols`]).
pub fn str_cols(s: &str) -> usize {
    s.chars().map(char_cols).sum()
}

/// Byte length of the unit starting at `bytes[i]` (`bytes[i]` must be
/// non-ASCII): the full char if it is valid UTF-8, else 1 (an invalid byte).
/// Same verdict as `std::str::from_utf8` on the sequence, without the call.
#[inline(always)]
pub(crate) fn non_ascii_len(bytes: &[u8], i: usize) -> (usize, bool) {
    let cont = |k: usize, lo: u8, hi: u8| bytes.get(i + k).is_some_and(|b| (lo..=hi).contains(b));
    let tail = |k: usize| cont(k, 0x80, 0xBF);
    let n = match bytes[i] {
        0xC2..=0xDF => 2 * usize::from(tail(1)),
        0xE0 => 3 * usize::from(cont(1, 0xA0, 0xBF) && tail(2)),
        0xE1..=0xEC | 0xEE..=0xEF => 3 * usize::from(tail(1) && tail(2)),
        0xED => 3 * usize::from(cont(1, 0x80, 0x9F) && tail(2)),
        0xF0 => 4 * usize::from(cont(1, 0x90, 0xBF) && tail(2) && tail(3)),
        0xF1..=0xF3 => 4 * usize::from(tail(1) && tail(2) && tail(3)),
        0xF4 => 4 * usize::from(cont(1, 0x80, 0x8F) && tail(2) && tail(3)),
        _ => 0,
    };
    if n == 0 {
        (1, false)
    } else {
        (n, true)
    }
}

/// The char of the valid `n`-byte UTF-8 sequence at `b[i]`.
#[inline]
fn decode(b: &[u8], i: usize, n: usize) -> char {
    let c = |k: usize| (b[i + k] as u32) & 0x3F;
    let u = match n {
        2 => ((b[i] as u32 & 0x1F) << 6) | c(1),
        3 => ((b[i] as u32 & 0x0F) << 12) | (c(1) << 6) | c(2),
        _ => ((b[i] as u32 & 0x07) << 18) | (c(1) << 12) | (c(2) << 6) | c(3),
    };
    char::from_u32(u).unwrap_or('\u{FFFD}')
}

/// Columns of the valid `n`-byte char at `b[i]`.
#[inline(always)]
fn cols_at(b: &[u8], i: usize, n: usize) -> usize {
    match (n, b[i]) {
        // Two-byte chars below U+0300 are always 1 column.
        (2, ..0xCC) => 1,
        // U+5000..=U+9FFF (CJK ideographs) and U+B000..=U+CFFF (Hangul
        // syllables) are all wide.
        (3, 0xE5..=0xE9 | 0xEB | 0xEC) => 2,
        _ => char_cols(decode(b, i, n)),
    }
}

/// (byte length, columns) of the unit at `bytes[i]` when it starts at
/// display column `col` (`col` only matters for a tab).
#[inline(always)]
pub(crate) fn unit_at(bytes: &[u8], i: usize, col: usize) -> (usize, usize) {
    let b = bytes[i];
    if b == b'\t' {
        (1, TAB_WIDTH - col % TAB_WIDTH)
    } else if b < 0x80 {
        (1, 1)
    } else {
        match non_ascii_len(bytes, i) {
            (n, true) => (n, cols_at(bytes, i, n)),
            _ => (1, 1),
        }
    }
}

/// The unit at `bytes[i]` is a valid zero-width char.
#[inline]
pub(crate) fn is_zero_width_at(bytes: &[u8], i: usize) -> bool {
    bytes[i] >= 0xCC && unit_at(bytes, i, 0).1 == 0
}

/// Display columns of a line prefix.
pub fn cols_of(bytes: &[u8]) -> usize {
    cols_from(0, bytes)
}

/// Column reached after `bytes` when they start at column `col` (tabs
/// expand relative to the absolute column). ASCII without tabs is one
/// vectorized check; otherwise ASCII runs are skipped 8 bytes at a time and
/// only non-ASCII units are decoded.
pub fn cols_from(col: usize, bytes: &[u8]) -> usize {
    if bytes.is_ascii() && memchr::memchr(b'\t', bytes).is_none() {
        return col + bytes.len();
    }
    const HI: u64 = 0x8080_8080_8080_8080;
    const ONES: u64 = 0x0101_0101_0101_0101;
    let mut c = col;
    let mut i = 0;
    let n = bytes.len();
    while i < n {
        while i + 8 <= n {
            let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
            let t = w ^ (ONES * b'\t' as u64);
            // Stop at a non-ASCII byte or a tab (a zero byte of `t`).
            if (w | (t.wrapping_sub(ONES) & !t)) & HI != 0 {
                break;
            }
            i += 8;
            c += 8;
        }
        if i >= n {
            break;
        }
        let (len, w) = unit_at(bytes, i, c);
        c += w;
        i += len;
    }
    c
}

/// Largest `i <= bytes.len()` that doesn't split a valid UTF-8 sequence
/// which may continue past the end of `bytes` (cuts before the last lead
/// byte when it is within the final 4 bytes).
pub fn safe_cut(bytes: &[u8]) -> usize {
    let n = bytes.len();
    for i in (n.saturating_sub(4)..n).rev() {
        match bytes[i] {
            0x00..=0x7F => return n,
            0xC0..=0xFF => return i,
            _ => {}
        }
    }
    n
}

/// Skips units from column `col` until column `stop` (`stop` must be a
/// multiple of [`TAB_WIDTH`]). Returns (bytes consumed, column reached). The
/// column is below `stop` only if `bytes` ran out first, or if a 2-column
/// char straddles `stop` (then it is `stop - 1` and the char is next).
/// Zero-width chars at the column reached are consumed. Vectorized: counts
/// 4 KiB at a time and walks units only in the block holding `stop`.
/// `bytes` should end at a unit boundary (see [`safe_cut`]).
pub fn advance_to_col(bytes: &[u8], col: usize, stop: usize) -> (usize, usize) {
    debug_assert!(stop.is_multiple_of(TAB_WIDTH));
    skip_to(bytes, col, stop)
}

/// [`advance_to_col`] for any `stop`.
fn skip_to(bytes: &[u8], mut col: usize, stop: usize) -> (usize, usize) {
    const SUB: usize = 4096;
    let mut i = 0;
    while i < bytes.len() && col < stop {
        let mut e = (i + SUB).min(bytes.len());
        if e < bytes.len() {
            let cut = i + safe_cut(&bytes[i..e]);
            if cut > i {
                e = cut;
            }
        }
        let chunk = &bytes[i..e];
        if chunk.is_ascii() && memchr::memchr(b'\t', chunk).is_none() {
            // One column per byte.
            let take = (stop - col).min(chunk.len());
            col += take;
            i += take;
            continue;
        }
        let c2 = cols_from(col, chunk);
        if c2 <= stop {
            col = c2;
            i = e;
            continue;
        }
        while i < e {
            let (n, w) = unit_at(bytes, i, col);
            if col + w > stop {
                break;
            }
            col += w;
            i += n;
        }
        break;
    }
    // Zero-width chars at the column reached go with the char before them.
    while i < bytes.len() && is_zero_width_at(bytes, i) {
        i += non_ascii_len(bytes, i).0;
    }
    (i, col)
}

/// Byte index of the unit covering display column `col` (inside a tab or a
/// wide char → its index), clamped to `bytes.len()`. Never inside a UTF-8
/// sequence, never before a zero-width char (it goes with the char before).
pub fn byte_at_col(bytes: &[u8], col: usize) -> usize {
    byte_at_col_from(bytes, 0, col)
}

/// [`byte_at_col`] for `bytes` starting at display column `start`; `col`
/// is absolute (tabs expand relative to absolute columns).
pub fn byte_at_col_from(bytes: &[u8], start: usize, col: usize) -> usize {
    if col < start {
        return 0;
    }
    // Every unit ending at or before `col` (vectorized skip).
    skip_to(bytes, start, col).0
}

/// Renders at most `max_cols` columns starting exactly at `first_col`: tabs
/// become spaces (a partially visible tab → its remaining spaces), a wide
/// char cut by the left edge becomes a space, invalid bytes become U+FFFD,
/// a lone `\r` becomes `␍` (U+240D).
/// Each char of the result takes [`char_cols`] columns. Never panics on
/// slices cut mid-character.
pub fn render_slice(bytes: &[u8], first_col: usize, max_cols: usize) -> String {
    render_slice_from(bytes, 0, first_col, max_cols)
}

/// [`render_slice`] for `bytes` starting at display column `start`;
/// `first_col` is absolute. Columns before `start` render as nothing.
pub fn render_slice_from(bytes: &[u8], start: usize, first_col: usize, max_cols: usize) -> String {
    let mut out = String::with_capacity(max_cols.min(bytes.len() * 4).min(1 << 16));
    let end_col = first_col.saturating_add(max_cols);
    let mut c = start;
    let mut i = 0;
    // Skip to the first visible unit (zero-width chars at `first_col` go
    // with the hidden char before them).
    if first_col > c {
        while i < bytes.len() {
            let (n, w) = unit_at(bytes, i, c);
            if c + w > first_col {
                break;
            }
            c += w;
            i += n;
        }
    }
    while i < bytes.len() && c < end_col {
        let b = bytes[i];
        if b == b'\t' {
            let next = (c / TAB_WIDTH + 1) * TAB_WIDTH;
            let from = c.max(first_col);
            let to = next.min(end_col);
            for _ in from..to {
                out.push(' ');
            }
            c = next;
            i += 1;
        } else if b < 0x80 {
            // egui draws a `\r` as nothing (zero width), which would shift
            // the rest of the row a column left: show a lone one as `␍`.
            out.push(if b == b'\r' { '\u{240D}' } else { b as char });
            c += 1;
            i += 1;
        } else {
            let (n, ok) = non_ascii_len(bytes, i);
            let w = if ok { cols_at(bytes, i, n) } else { 1 };
            if c < first_col {
                // A wide char cut by the left edge: its visible half, and
                // none of the zero-width chars attached to it.
                for _ in first_col..c + w {
                    out.push(' ');
                }
                i += n;
                while i < bytes.len() && is_zero_width_at(bytes, i) {
                    i += non_ascii_len(bytes, i).0;
                }
            } else {
                if ok {
                    out.push(decode(bytes, i, n));
                } else {
                    out.push('\u{FFFD}');
                }
                i += n;
            }
            c += w;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cols_and_tabs() {
        assert_eq!(cols_of(b"a\tb"), 5);
        assert_eq!(byte_at_col(b"a\tb", 2), 1);
        assert_eq!(render_slice(b"a\tb", 2, 10), "  b");
        // More tab/column checks.
        assert_eq!(cols_of(b""), 0);
        assert_eq!(cols_of(b"\t"), 4);
        assert_eq!(cols_of(b"abcd\t"), 8);
        assert_eq!(byte_at_col(b"a\tb", 0), 0);
        assert_eq!(byte_at_col(b"a\tb", 3), 1);
        assert_eq!(byte_at_col(b"a\tb", 4), 2);
        assert_eq!(byte_at_col(b"a\tb", 5), 3);
        assert_eq!(byte_at_col(b"a\tb", 99), 3);
        assert_eq!(render_slice(b"a\tb", 0, 10), "a   b");
        assert_eq!(render_slice(b"a\tb", 0, 3), "a  ");
        assert_eq!(render_slice(b"a\tb", 4, 10), "b");
        assert_eq!(render_slice(b"a\tb", 9, 10), "");
        assert_eq!(render_slice(b"", 0, 10), "");
        // A lone `\r` is one visible column.
        assert_eq!(render_slice(b"a\rb", 0, 10), "a\u{240D}b");
        assert_eq!(str_cols(&render_slice(b"a\rb", 0, 10)), cols_of(b"a\rb"));
    }

    /// Reference: walk units one by one while they end at or before `stop`.
    fn advance_naive(bytes: &[u8], mut col: usize, stop: usize) -> (usize, usize) {
        let mut i = 0;
        while i < bytes.len() {
            let (n, w) = unit_at(bytes, i, col);
            if col + w > stop {
                break;
            }
            col += w;
            i += n;
        }
        (i, col)
    }

    #[test]
    fn advance_matches_naive_walk() {
        let mut seed = 7u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let units: [&[u8]; 14] = [
            b"a",
            b"\t",
            "é".as_bytes(),
            "✓".as_bytes(),
            "😀".as_bytes(),
            b"\xFF",
            b"\xE2\x82",
            b"\x80",
            b"xyz",
            "李".as_bytes(),
            "한".as_bytes(),
            "\u{301}".as_bytes(),
            "\u{200D}".as_bytes(),
            "Ａ".as_bytes(),
        ];
        for round in 0..60 {
            let mut v = Vec::new();
            let n = if round < 30 { 200 } else { 6000 };
            for _ in 0..n {
                let pick = rnd() as usize % if round % 3 == 0 { 2 } else { units.len() };
                v.extend_from_slice(units[pick]);
            }
            let total = cols_of(&v);
            assert_eq!(cols_from(3, &v), {
                let mut pre = b"abc".to_vec();
                pre.extend_from_slice(&v);
                cols_of(&pre)
            });
            for stop in (0..total + 8)
                .step_by(4)
                .filter(|s| s % 52 == 0 || *s + 8 > total)
            {
                let want = advance_naive(&v, 0, stop);
                assert_eq!(
                    advance_to_col(&v, 0, stop),
                    want,
                    "round {round} stop {stop}"
                );
                if want.1 == stop {
                    assert_eq!(cols_of(&v[..want.0]), stop);
                } else if want.0 < v.len() {
                    // Only a wide char straddling `stop` stops short.
                    assert_eq!(want.1 + 1, stop);
                    assert_eq!(unit_at(&v, want.0, want.1).1, 2);
                }
                // Rendering from any column matches the column math.
                let r = render_slice(&v, stop, 40);
                let want_cols = cols_of(&v).saturating_sub(stop).min(40);
                let got = str_cols(&r);
                assert!(
                    got >= want_cols && got <= want_cols + 1,
                    "round {round} stop {stop}: {got} vs {want_cols}"
                );
            }
        }
    }

    /// Reference for `byte_at_col_from`: a plain unit walk.
    fn byte_at_col_naive(bytes: &[u8], start: usize, col: usize) -> usize {
        let mut c = start;
        let mut i = 0;
        while i < bytes.len() {
            let (n, w) = unit_at(bytes, i, c);
            if c + w > col {
                return i;
            }
            c += w;
            i += n;
        }
        bytes.len()
    }

    #[test]
    fn byte_at_col_matches_naive_walk() {
        let mut seed = 99u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let units: [&[u8]; 9] = [
            b"a",
            b"\t",
            "é".as_bytes(),
            "李".as_bytes(),
            "\u{301}".as_bytes(),
            "😀".as_bytes(),
            b"\xFF",
            b"\xE2\x82",
            b"xyzw",
        ];
        for round in 0..20 {
            let mut v = Vec::new();
            for _ in 0..if round < 10 { 300 } else { 9000 } {
                let k = rnd() as usize % if round % 2 == 0 { 3 } else { units.len() };
                v.extend_from_slice(units[k]);
            }
            let total = cols_of(&v);
            for start in [0usize, 1, 2, 3, 4] {
                for col in (start..total + start + 6).filter(|c| c % 37 < 3 || *c + 9 > total) {
                    assert_eq!(
                        byte_at_col_from(&v, start, col),
                        byte_at_col_naive(&v, start, col),
                        "round {round} start {start} col {col}"
                    );
                }
            }
        }
    }

    #[test]
    fn safe_cut_never_splits_a_char() {
        assert_eq!(safe_cut(b"abc"), 3);
        assert_eq!(safe_cut("abé".as_bytes()), 2);
        assert_eq!(safe_cut("a😀".as_bytes()), 1);
        assert_eq!(safe_cut(&"a😀".as_bytes()[..3]), 1);
        assert_eq!(safe_cut(b"a\x80\x80\x80\x80"), 5);
        assert_eq!(safe_cut(b""), 0);
    }

    #[test]
    fn utf8_and_invalid() {
        assert_eq!(cols_of("é".as_bytes()), 1);
        assert_eq!(cols_of("aé\tb".as_bytes()), 5);
        assert_eq!(cols_of("😀".as_bytes()), 2);
        assert_eq!(render_slice(b"a\xFFb", 0, 10), "a\u{FFFD}b");
        assert_eq!(cols_of(b"a\xFFb"), 3);
        // Truncated sequence: each invalid byte is a column.
        assert_eq!(cols_of(b"\xE2\x82a"), 3);
        assert_eq!(render_slice(b"\xE2\x82a", 0, 10), "\u{FFFD}\u{FFFD}a");
        // Slices cut mid-sequence never panic.
        let s = "héllo wörld 😀 ✓".as_bytes();
        for a in 0..=s.len() {
            for b in a..=s.len() {
                let r = render_slice(&s[a..b], 0, 100);
                assert_eq!(str_cols(&r), cols_of(&s[a..b]));
                for c in 0..20 {
                    let _ = render_slice(&s[a..b], c, 3);
                    let i = byte_at_col(&s[a..b], c);
                    assert!(i <= b - a);
                }
            }
        }
        // byte_at_col never lands inside a valid sequence.
        let s = "aé😀b".as_bytes();
        assert_eq!(byte_at_col(s, 1), 1);
        assert_eq!(byte_at_col(s, 2), 3);
        assert_eq!(byte_at_col(s, 3), 3); // inside the wide 😀 → the 😀
        assert_eq!(byte_at_col(s, 4), 7);
        assert_eq!(render_slice(s, 1, 2), "é😀");
    }

    #[test]
    fn char_widths() {
        let w = |s: &str| cols_of(s.as_bytes());
        assert_eq!(w("abc"), 3);
        assert_eq!(w("é"), 1); // precomposed U+00E9
        assert_eq!(w("e\u{301}"), 1); // e + combining acute: 0-width mark
        assert_eq!(w("李"), 2);
        assert_eq!(w("李四"), 4);
        assert_eq!(w("日本語"), 6);
        assert_eq!(w("ひらがなカタカナ"), 16);
        assert_eq!(w("한"), 2);
        assert_eq!(w("한국어"), 6);
        assert_eq!(w("Ａ"), 2); // fullwidth A
        assert_eq!(w("😀"), 2);
        assert_eq!(w("✓"), 1); // no emoji presentation
        assert_eq!(w("Ольга Łukasz"), 12);
        assert_eq!(w("\u{200D}"), 0); // ZWJ
        assert_eq!(w("\u{FE0F}"), 0); // variation selector
        assert_eq!(w("👨\u{200D}👩"), 4); // per char: 2 + 0 + 2
        assert_eq!(w("\u{85}"), 1); // C1 control
                                    // Tabs after wide chars expand from the real column.
        assert_eq!(w("李\t"), 4);
        assert_eq!(w("李四五\tx"), 9);
        assert_eq!(w("a李\tx"), 5);
        assert_eq!(w("e\u{301}\tx"), 5);
        assert_eq!(cols_from(1, "李\t".as_bytes()), 4);
        assert_eq!(cols_from(3, "李\t".as_bytes()), 8);
        // The fast path and the per-char path agree.
        for s in ["李", "é", "e\u{301}", "한", "Ａ", "😀", "\u{200D}", "ж"] {
            let c: usize = s.chars().map(char_cols).sum();
            assert_eq!(w(s), c, "{s}");
            assert_eq!(str_cols(s), c, "{s}");
        }
    }

    #[test]
    fn non_ascii_len_matches_std() {
        let std_len = |v: &[u8]| -> (usize, bool) {
            for n in 2..=4 {
                if v.len() >= n && std::str::from_utf8(&v[..n]).is_ok() {
                    return (n, true);
                }
            }
            (1, false)
        };
        let mut v = [0u8; 4];
        for b0 in 0x80..=0xFFu8 {
            for b1 in 0..=0xFFu8 {
                for b2 in [
                    0x00, 0x41, 0x7F, 0x80, 0x8F, 0x90, 0x9F, 0xA0, 0xBF, 0xC0, 0xFF,
                ] {
                    for b3 in [0x41, 0x80, 0xBF, 0xC0] {
                        v = [b0, b1, b2, b3];
                        for len in 1..=4 {
                            assert_eq!(
                                non_ascii_len(&v[..len], 0),
                                std_len(&v[..len]),
                                "{:02X?}",
                                &v[..len]
                            );
                        }
                    }
                }
            }
        }
        let _ = v;
    }

    #[test]
    fn wide_block_fast_path_matches_table() {
        for r in [
            0x4E00..=0x9FFF,
            0xAC00..=0xD7A3,
            0x3041..=0x3096,
            0x30A1..=0x30FA,
        ] {
            for u in r {
                let c = char::from_u32(u).unwrap();
                assert_eq!(c.width(), Some(2), "U+{u:04X}");
            }
        }
        for u in (0x5000..=0x9FFF).chain(0xB000..=0xCFFF) {
            assert_eq!(char::from_u32(u).unwrap().width(), Some(2), "U+{u:04X}");
        }
        for u in 0x300..0x11_0000u32 {
            if let Some(c) = char::from_u32(u) {
                assert_eq!(char_cols(c), c.width().unwrap_or(1), "U+{u:04X}");
            }
        }
    }

    /// Release-only timing of the column math on 1 MiB of CJK / Latin:
    /// `cargo test --release --lib wide_cols_perf -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn wide_cols_perf() {
        use std::time::Instant;
        for (name, unit) in [
            ("CJK", "李雷日本語한국어,"),
            ("Latin", "Montréal,Kraków,Zürich,"),
            ("ASCII", "Stockholm,Paris,Lagos,"),
        ] {
            let big = unit.repeat((1 << 20) / unit.len() + 1).into_bytes();
            let v = &big[..safe_cut(&big[..1 << 20])];
            let c = cols_of(v);
            let n = 20;
            let s = Instant::now();
            for _ in 0..n {
                std::hint::black_box(cols_of(std::hint::black_box(v)));
            }
            let a = s.elapsed() / n;
            let s = Instant::now();
            for _ in 0..n {
                std::hint::black_box(byte_at_col(std::hint::black_box(v), c - 3));
            }
            let b = s.elapsed() / n;
            println!("1 MiB {name}: cols_of {a:?}, byte_at_col {b:?}");
        }
    }

    #[test]
    fn wide_byte_at_col_and_render() {
        let s = "a李四b".as_bytes(); // cols: a 0, 李 1-2, 四 3-4, b 5
        assert_eq!(byte_at_col(s, 0), 0);
        assert_eq!(byte_at_col(s, 1), 1);
        assert_eq!(byte_at_col(s, 2), 1); // second half of 李
        assert_eq!(byte_at_col(s, 3), 4);
        assert_eq!(byte_at_col(s, 4), 4);
        assert_eq!(byte_at_col(s, 5), 7);
        assert_eq!(byte_at_col(s, 6), 8);
        assert_eq!(render_slice(s, 0, 10), "a李四b");
        // Left edge cuts 李: its visible half is a space.
        assert_eq!(render_slice(s, 2, 10), " 四b");
        assert_eq!(render_slice(s, 3, 10), "四b");
        assert_eq!(render_slice(s, 4, 10), " b");
        // A wide char at the right edge is kept whole.
        assert_eq!(render_slice(s, 0, 2), "a李");
        assert_eq!(render_slice(s, 0, 3), "a李");
        assert_eq!(render_slice(s, 0, 4), "a李四");
        // Combining marks stay with their base char.
        let e = "xe\u{301}y".as_bytes();
        assert_eq!(byte_at_col(e, 1), 1);
        assert_eq!(byte_at_col(e, 2), 4); // after the mark, before y
        assert_eq!(render_slice(e, 0, 10), "xe\u{301}y");
        assert_eq!(render_slice(e, 2, 10), "y");
        assert_eq!(render_slice(e, 1, 10), "e\u{301}y");
        // A cut wide char drops its attached zero-width chars.
        let v = "😀\u{FE0F}z".as_bytes();
        assert_eq!(render_slice(v, 1, 10), " z");
        // Start column offsets.
        assert_eq!(byte_at_col_from("李\tx".as_bytes(), 2, 4), 3);
        assert_eq!(byte_at_col_from("李\tx".as_bytes(), 2, 3), 0);
        assert_eq!(render_slice_from("李\tx".as_bytes(), 2, 4, 9), "    x");
        assert_eq!(render_slice_from("李\tx".as_bytes(), 2, 2, 9), "李    x");
        assert_eq!(render_slice_from("李\tx".as_bytes(), 1, 1, 9), "李 x");
        // advance_to_col stops before a wide char straddling the stop.
        assert_eq!(advance_to_col("abc李d".as_bytes(), 0, 4), (3, 3));
        assert_eq!(advance_to_col("ab李d".as_bytes(), 0, 4), (5, 4));
        assert_eq!(advance_to_col("abce\u{301}x".as_bytes(), 0, 4), (6, 4));
    }
}
