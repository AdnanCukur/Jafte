//! Immutable text snapshot over a piece table.
//!
//! A [`Text`] is a list of pieces over two buffers: the original bytes (an
//! mmap) and an append-only add buffer. Because the add buffer only grows and
//! the piece list is copy-on-write, a cloned `Text` stays valid forever, so
//! worker threads (search, save) can hold snapshots while editing continues.
//!
//! Per-piece newline counts are cached (shared between clones of the same
//! snapshot) so line queries are a binary search over a prefix-sum table plus
//! one bounded scan, independent of the number of pieces.

use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::RwLock;

use super::line_index::{count_newlines, nth_newline};
use super::{LineIndex, OrigBytes};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Src {
    Orig,
    Add,
}

#[derive(Clone, Copy, Debug)]
pub struct Piece {
    pub src: Src,
    pub start: u64,
    pub len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineLookup {
    Found(u64),
    /// The line index hasn't reached the needed part of the original yet.
    Pending,
    PastEnd,
}

/// Newline count not known yet (an original region not indexed yet).
const UNKNOWN: u64 = u64::MAX;

/// Bytes scanned directly before falling back to the line index when looking
/// for a newline (keeps short-line lookups cheap and long lines bounded).
const SCAN_WINDOW: u64 = 64 << 10;

/// Largest add piece. Big pastes are split (and neighbours merged only up to
/// this size) so per-piece work - newline counting inside a piece, holding
/// the add-buffer lock for one chunk - stays bounded however much is pasted.
const MAX_ADD_PIECE: u64 = 1 << 20;

/// Derived per-piece data, kept in step with `Text::pieces`.
#[derive(Default)]
struct Meta {
    /// Document offset of each piece's first byte.
    starts: Vec<u64>,
    /// Newline count of each piece, or `UNKNOWN`. Filled lazily; shared by
    /// clones of the same snapshot (values never change once known).
    nls: Vec<AtomicU64>,
    /// `prefix[k]` = newlines in pieces `0..k` (len = pieces + 1), built once
    /// every piece count is known.
    prefix: OnceLock<Vec<u64>>,
}

impl Clone for Meta {
    fn clone(&self) -> Meta {
        Meta {
            starts: self.starts.clone(),
            nls: self
                .nls
                .iter()
                .map(|a| AtomicU64::new(a.load(Ordering::Relaxed)))
                .collect(),
            prefix: self.prefix.clone(),
        }
    }
}

#[derive(Clone)]
pub struct Text {
    orig: OrigBytes,
    index: Arc<LineIndex>,
    add: Arc<RwLock<Vec<u8>>>,
    pieces: Arc<Vec<Piece>>,
    len: u64,
    meta: Arc<Meta>,
}

impl Text {
    /// A snapshot of the whole original, with a fresh add buffer.
    pub(crate) fn new(orig: OrigBytes, index: Arc<LineIndex>) -> Text {
        let len = (*orig).as_ref().len() as u64;
        let mut t = Text {
            orig,
            index,
            add: Arc::new(RwLock::new(Vec::new())),
            pieces: Arc::new(Vec::new()),
            len,
            meta: Arc::new(Meta::default()),
        };
        if len > 0 {
            let p = Piece {
                src: Src::Orig,
                start: 0,
                len,
            };
            let nl = t.count_piece(&p);
            t.pieces = Arc::new(vec![p]);
            t.meta = Arc::new(Meta {
                starts: vec![0],
                nls: vec![AtomicU64::new(nl)],
                prefix: OnceLock::new(),
            });
        }
        t
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn orig_bytes(&self) -> &[u8] {
        (*self.orig).as_ref()
    }

    pub(crate) fn line_index(&self) -> &LineIndex {
        &self.index
    }

    /// Appends the bytes of `range` (clamped to the text) to `out`.
    pub fn read(&self, range: Range<u64>, out: &mut Vec<u8>) {
        let end = range.end.min(self.len);
        if range.start < end {
            out.reserve((end - range.start) as usize);
        }
        self.for_each_chunk(range, |_, c| {
            out.extend_from_slice(c);
            ControlFlow::Continue(())
        });
    }

    /// Calls `f(doc_offset, bytes)` for each piece-sized chunk of `range`,
    /// zero-copy, until it breaks.
    pub fn for_each_chunk(
        &self,
        range: Range<u64>,
        mut f: impl FnMut(u64, &[u8]) -> ControlFlow<()>,
    ) {
        let end = range.end.min(self.len);
        let mut off = range.start;
        if off >= end {
            return;
        }
        let mut i = self.piece_index(off);
        while off < end {
            let p = self.pieces[i];
            let ps = self.meta.starts[i];
            let a = off - ps;
            let b = (end - ps).min(p.len);
            let flow = match p.src {
                Src::Orig => {
                    let s = p.start as usize;
                    f(off, &self.orig_bytes()[s + a as usize..s + b as usize])
                }
                Src::Add => {
                    // Lock only per add chunk so writers aren't held up by
                    // long scans over the original.
                    let add = self.add.read();
                    let s = p.start as usize;
                    f(off, &add[s + a as usize..s + b as usize])
                }
            };
            if flow.is_break() {
                return;
            }
            off = ps + b;
            i += 1;
        }
    }

    /// First `byte` in `[from, limit)`.
    pub fn find_forward(&self, from: u64, limit: u64, byte: u8) -> Option<u64> {
        let limit = limit.min(self.len);
        if from >= limit {
            return None;
        }
        let mut i = self.piece_index(from);
        while i < self.pieces.len() {
            let p = self.pieces[i];
            let ps = self.meta.starts[i];
            if ps >= limit {
                break;
            }
            if !(byte == b'\n' && self.meta.nls[i].load(Ordering::Relaxed) == 0) {
                let lo = from.max(ps) - ps + p.start;
                let hi = (limit - ps).min(p.len) + p.start;
                let hit = match p.src {
                    Src::Orig => self.orig_find_forward(lo, hi, byte),
                    Src::Add => {
                        let add = self.add.read();
                        memchr::memchr(byte, &add[lo as usize..hi as usize]).map(|q| lo + q as u64)
                    }
                };
                if let Some(q) = hit {
                    return Some(ps + q - p.start);
                }
            }
            i += 1;
        }
        None
    }

    /// Last `byte` in `[0, before)`.
    pub fn find_backward(&self, before: u64, byte: u8) -> Option<u64> {
        let before = before.min(self.len);
        if before == 0 {
            return None;
        }
        let mut i = self.piece_index(before - 1) + 1;
        while i > 0 {
            i -= 1;
            let p = self.pieces[i];
            let ps = self.meta.starts[i];
            if byte == b'\n' && self.meta.nls[i].load(Ordering::Relaxed) == 0 {
                continue;
            }
            let lo = p.start;
            let hi = (before - ps).min(p.len) + p.start;
            let hit = match p.src {
                Src::Orig => self.orig_find_backward(lo, hi, byte),
                Src::Add => {
                    let add = self.add.read();
                    memchr::memrchr(byte, &add[lo as usize..hi as usize]).map(|q| lo + q as u64)
                }
            };
            if let Some(q) = hit {
                return Some(ps + q - p.start);
            }
        }
        None
    }

    /// Start of the line containing `off`.
    pub fn line_start(&self, off: u64) -> u64 {
        self.find_backward(off.min(self.len), b'\n')
            .map_or(0, |p| p + 1)
    }

    /// Offset just after the next `\n` at or after `off`.
    pub fn next_line_start(&self, off: u64) -> Option<u64> {
        self.find_forward(off, self.len, b'\n').map(|p| p + 1)
    }

    /// 0-based line of `off` (clamped to the text); `None` while the index
    /// hasn't reached a needed original region.
    pub fn line_of_offset(&self, off: u64) -> Option<u64> {
        let off = off.min(self.len);
        let n = self.pieces.len();
        let i = if off == self.len {
            n
        } else {
            self.piece_index(off)
        };
        let mut nl = match self.prefix() {
            Some(pre) => pre[i],
            None => {
                let mut s = 0;
                for k in 0..i {
                    s += self.piece_nl(k)?;
                }
                s
            }
        };
        if i < n {
            let rel = off - self.meta.starts[i];
            if rel > 0 {
                nl += self.piece_prefix_nl(i, rel)?;
            }
        }
        Some(nl)
    }

    /// Offset of the start of `line` (0-based).
    pub fn offset_of_line(&self, line: u64) -> LineLookup {
        if line == 0 {
            return LineLookup::Found(0);
        }
        // Looking for newline number `line - 1` (0-based).
        let target = line - 1;
        if let Some(pre) = self.prefix() {
            if target >= pre[pre.len() - 1] {
                return LineLookup::PastEnd;
            }
            let k = pre.partition_point(|&c| c <= target) - 1;
            return match self.locate_newline(k, target - pre[k]) {
                Some(p) => LineLookup::Found(p + 1),
                None => LineLookup::Pending,
            };
        }
        let mut n = target;
        for k in 0..self.pieces.len() {
            // An unknown count is a partially indexed original piece: the
            // target may still lie in its indexed prefix.
            match self.piece_nl(k) {
                Some(c) if n >= c => n -= c,
                _ => {
                    return match self.locate_newline(k, n) {
                        Some(p) => LineLookup::Found(p + 1),
                        None => LineLookup::Pending,
                    }
                }
            }
        }
        LineLookup::PastEnd
    }

    /// Number of lines (`\n` count + 1), once known.
    pub fn line_count(&self) -> Option<u64> {
        self.prefix().map(|p| p[p.len() - 1] + 1)
    }

    pub fn index_progress(&self) -> f32 {
        self.index.progress()
    }

    // ---- internals -------------------------------------------------------

    /// Index of the piece containing `off` (`off < len`).
    #[inline]
    fn piece_index(&self, off: u64) -> usize {
        debug_assert!(off < self.len);
        self.meta.starts.partition_point(|&s| s <= off) - 1
    }

    /// Newline prefix sums over pieces, once every piece count is known.
    fn prefix(&self) -> Option<&Vec<u64>> {
        if let Some(p) = self.meta.prefix.get() {
            return Some(p);
        }
        let mut pre = Vec::with_capacity(self.pieces.len() + 1);
        let mut acc = 0u64;
        pre.push(0);
        for k in 0..self.pieces.len() {
            acc += self.piece_nl(k)?;
            pre.push(acc);
        }
        Some(self.meta.prefix.get_or_init(|| pre))
    }

    /// Newline count of piece `k`, computing (and caching) it if the index
    /// now covers it.
    fn piece_nl(&self, k: usize) -> Option<u64> {
        let v = self.meta.nls[k].load(Ordering::Relaxed);
        if v != UNKNOWN {
            return Some(v);
        }
        let c = self.count_piece(&self.pieces[k]);
        if c == UNKNOWN {
            return None;
        }
        self.meta.nls[k].store(c, Ordering::Relaxed);
        Some(c)
    }

    /// Newline count of `p`, or `UNKNOWN` if its original region isn't
    /// indexed yet.
    fn count_piece(&self, p: &Piece) -> u64 {
        match p.src {
            Src::Add => {
                let add = self.add.read();
                count_newlines(&add[p.start as usize..(p.start + p.len) as usize])
            }
            Src::Orig => {
                let data = self.orig_bytes();
                match (
                    self.index.newlines_before(data, p.start),
                    self.index.newlines_before(data, p.start + p.len),
                ) {
                    (Some(a), Some(b)) => b - a,
                    _ => UNKNOWN,
                }
            }
        }
    }

    /// Newlines in the first `rel` bytes of piece `k`.
    fn piece_prefix_nl(&self, k: usize, rel: u64) -> Option<u64> {
        let p = self.pieces[k];
        match p.src {
            Src::Add => {
                let add = self.add.read();
                let s = p.start as usize;
                let e = (p.start + p.len) as usize;
                let m = s + rel as usize;
                // Count whichever side is shorter.
                let known = self.meta.nls[k].load(Ordering::Relaxed);
                if known != UNKNOWN && rel > p.len / 2 {
                    Some(known - count_newlines(&add[m..e]))
                } else {
                    Some(count_newlines(&add[s..m]))
                }
            }
            Src::Orig => {
                let data = self.orig_bytes();
                let a = self.index.newlines_before(data, p.start)?;
                let b = self.index.newlines_before(data, p.start + rel)?;
                Some(b - a)
            }
        }
    }

    /// Document offset of the `n`-th newline inside piece `k`; `None` if it
    /// isn't indexed yet (or doesn't exist).
    fn locate_newline(&self, k: usize, n: u64) -> Option<u64> {
        let p = self.pieces[k];
        let ps = self.meta.starts[k];
        match p.src {
            Src::Add => {
                let add = self.add.read();
                let s = p.start as usize;
                nth_newline(&add[s..s + p.len as usize], n).map(|q| ps + q as u64)
            }
            Src::Orig => {
                let data = self.orig_bytes();
                let base = self.index.newlines_before(data, p.start)?;
                let q = self.index.newline_pos(data, base + n)?;
                (q < p.start + p.len).then(|| ps + q - p.start)
            }
        }
    }

    /// First `byte` in original `[lo, hi)`.
    fn orig_find_forward(&self, lo: u64, hi: u64, byte: u8) -> Option<u64> {
        let data = self.orig_bytes();
        let w = hi.min(lo + SCAN_WINDOW);
        if let Some(q) = memchr::memchr(byte, &data[lo as usize..w as usize]) {
            return Some(lo + q as u64);
        }
        if w == hi {
            return None;
        }
        if byte == b'\n' {
            // Read `scanned` first: if the index advances between the two
            // calls, a `None` from `newline_pos` must not be misread as "no
            // newline before `hi`".
            let scanned = self.index.scanned();
            if let Some(c) = self.index.newlines_before(data, w) {
                match self.index.newline_pos(data, c) {
                    Some(q) => return (q < hi).then_some(q),
                    None if scanned >= hi => return None,
                    None => {}
                }
            }
        }
        memchr::memchr(byte, &data[w as usize..hi as usize]).map(|q| w + q as u64)
    }

    /// Last `byte` in original `[lo, hi)`.
    fn orig_find_backward(&self, lo: u64, hi: u64, byte: u8) -> Option<u64> {
        let data = self.orig_bytes();
        let w = lo.max(hi.saturating_sub(SCAN_WINDOW));
        if let Some(q) = memchr::memrchr(byte, &data[w as usize..hi as usize]) {
            return Some(w + q as u64);
        }
        if w == lo {
            return None;
        }
        if byte == b'\n' {
            if let Some(c) = self.index.newlines_before(data, w) {
                if c == 0 {
                    return None;
                }
                if let Some(q) = self.index.newline_pos(data, c - 1) {
                    return (q >= lo).then_some(q);
                }
            }
        }
        memchr::memrchr(byte, &data[lo as usize..w as usize]).map(|q| lo + q as u64)
    }

    // ---- editing (used by Document) --------------------------------------

    /// Append `bytes` to the add buffer and return a piece covering them.
    pub(crate) fn append_add(&self, bytes: &[u8]) -> Piece {
        let mut add = self.add.write();
        let start = add.len() as u64;
        add.extend_from_slice(bytes);
        Piece {
            src: Src::Add,
            start,
            len: bytes.len() as u64,
        }
    }

    /// Replace `range` with `ins` pieces; returns the removed pieces.
    pub(crate) fn splice(&mut self, range: Range<u64>, ins: &[Piece]) -> Vec<Piece> {
        let (a, b) = (range.start, range.end);
        assert!(a <= b && b <= self.len, "splice out of range");
        if a == b && ins.len() == 1 && self.try_extend(a, ins[0]) {
            return Vec::new();
        }
        let n = self.pieces.len();
        let i = if a >= self.len {
            n
        } else {
            self.piece_index(a)
        };
        let mut out: Vec<Piece> = Vec::with_capacity(n + ins.len() + 2);
        let mut nls: Vec<u64> = Vec::with_capacity(n + ins.len() + 2);
        for k in 0..i {
            out.push(self.pieces[k]);
            nls.push(self.meta.nls[k].load(Ordering::Relaxed));
        }
        let mut removed = Vec::new();
        let mut tail: Option<Piece> = None;
        let mut k = i;
        while k < n {
            let p = self.pieces[k];
            let ps = self.meta.starts[k];
            let pe = ps + p.len;
            if k > i && ps >= b {
                break;
            }
            let cut_a = a.max(ps) - ps;
            let cut_b = b.min(pe).max(ps) - ps;
            if cut_a > 0 {
                let left = Piece { len: cut_a, ..p };
                out.push(left);
                nls.push(self.count_piece(&left));
            }
            if cut_b > cut_a {
                removed.push(Piece {
                    start: p.start + cut_a,
                    len: cut_b - cut_a,
                    ..p
                });
            }
            if cut_b < p.len {
                tail = Some(Piece {
                    start: p.start + cut_b,
                    len: p.len - cut_b,
                    ..p
                });
            }
            k += 1;
            if tail.is_some() {
                break;
            }
        }
        for p in ins.iter().filter(|p| p.len > 0) {
            out.push(*p);
            // `install` splits (and counts) oversized add pieces itself.
            let big = p.src == Src::Add && p.len > MAX_ADD_PIECE;
            nls.push(if big { UNKNOWN } else { self.count_piece(p) });
        }
        if let Some(t) = tail {
            out.push(t);
            nls.push(self.count_piece(&t));
        }
        for k in k..n {
            out.push(self.pieces[k]);
            nls.push(self.meta.nls[k].load(Ordering::Relaxed));
        }
        self.len = self.len - (b - a) + ins.iter().map(|p| p.len).sum::<u64>();
        self.install(out, nls);
        removed
    }

    /// Fast path for typing: grow the add piece ending exactly at `at` when
    /// `p` continues it in the add buffer.
    fn try_extend(&mut self, at: u64, p: Piece) -> bool {
        if p.src != Src::Add || at == 0 || p.len == 0 {
            return false;
        }
        let k = self.piece_index(at - 1);
        let q = self.pieces[k];
        if q.src != Src::Add
            || self.meta.starts[k] + q.len != at
            || q.start + q.len != p.start
            || q.len + p.len > MAX_ADD_PIECE
        {
            return false;
        }
        let added = self.count_piece(&p);
        Arc::make_mut(&mut self.pieces)[k].len += p.len;
        let meta = Arc::make_mut(&mut self.meta);
        let old = *meta.nls[k].get_mut();
        *meta.nls[k].get_mut() = old + added; // add pieces are always known
        for s in &mut meta.starts[k + 1..] {
            *s += p.len;
        }
        meta.prefix = OnceLock::new();
        self.len += p.len;
        true
    }

    /// Install a new piece list, merging neighbours that are contiguous in
    /// the same buffer, and rebuild offsets.
    fn install(&mut self, pieces: Vec<Piece>, nls: Vec<u64>) {
        let mut out: Vec<Piece> = Vec::with_capacity(pieces.len());
        let mut cnt: Vec<AtomicU64> = Vec::with_capacity(pieces.len());
        for (p, c) in pieces.into_iter().zip(nls) {
            if p.src == Src::Add && p.len > MAX_ADD_PIECE {
                let mut s = 0;
                while s < p.len {
                    let q = Piece {
                        start: p.start + s,
                        len: (p.len - s).min(MAX_ADD_PIECE),
                        ..p
                    };
                    let qc = self.count_piece(&q);
                    push_piece(&mut out, &mut cnt, q, qc);
                    s += q.len;
                }
            } else {
                push_piece(&mut out, &mut cnt, p, c);
            }
        }
        let mut starts = Vec::with_capacity(out.len());
        let mut acc = 0u64;
        for p in &out {
            starts.push(acc);
            acc += p.len;
        }
        debug_assert_eq!(acc, self.len);
        self.pieces = Arc::new(out);
        self.meta = Arc::new(Meta {
            starts,
            nls: cnt,
            prefix: OnceLock::new(),
        });
    }
}

/// Push `p` (newline count `c`), merging it into the previous piece when
/// contiguous in the same buffer (add pieces only up to `MAX_ADD_PIECE`).
fn push_piece(out: &mut Vec<Piece>, cnt: &mut Vec<AtomicU64>, p: Piece, c: u64) {
    if let Some(last) = out.last_mut() {
        if last.src == p.src
            && last.start + last.len == p.start
            && (p.src == Src::Orig || last.len + p.len <= MAX_ADD_PIECE)
        {
            last.len += p.len;
            let lc = cnt.last_mut().unwrap().get_mut();
            *lc = if *lc == UNKNOWN || c == UNKNOWN {
                UNKNOWN
            } else {
                *lc + c
            };
            return;
        }
    }
    out.push(p);
    cnt.push(AtomicU64::new(c));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(bytes: &[u8]) -> Text {
        let idx = Arc::new(LineIndex::build_sync(bytes));
        Text::new(Arc::new(bytes.to_vec()), idx)
    }

    fn content(t: &Text) -> Vec<u8> {
        let mut v = Vec::new();
        t.read(0..t.len(), &mut v);
        v
    }

    #[test]
    fn splice_and_chunks() {
        let mut t = text_of(b"hello world");
        let p = t.append_add(b"big ");
        let removed = t.splice(6..6, &[p]);
        assert!(removed.is_empty());
        assert_eq!(content(&t), b"hello big world");
        let removed = t.splice(0..6, &[]);
        assert_eq!(removed.len(), 1);
        assert_eq!(content(&t), b"big world");
        let mut chunks = Vec::new();
        t.for_each_chunk(1..8, |off, c| {
            chunks.push((off, c.to_vec()));
            ControlFlow::Continue(())
        });
        assert_eq!(chunks, vec![(1, b"ig ".to_vec()), (4, b"worl".to_vec())]);
        // Re-inserting the removed piece merges back with its neighbour.
        t.splice(0..4, &removed);
        assert_eq!(content(&t), b"hello world");
        assert_eq!(t.pieces.len(), 1);
    }

    #[test]
    fn find_and_line_starts() {
        let mut t = text_of(b"ab\ncd\r\nef");
        let p = t.append_add(b"X\nY");
        t.splice(4..4, &[p]);
        let s = content(&t);
        assert_eq!(s, b"ab\ncX\nYd\r\nef");
        for off in 0..=t.len() {
            let naive_f = s[off as usize..].iter().position(|&b| b == b'\n');
            assert_eq!(
                t.find_forward(off, t.len(), b'\n'),
                naive_f.map(|q| off + q as u64)
            );
            let naive_b = s[..off as usize].iter().rposition(|&b| b == b'\n');
            assert_eq!(t.find_backward(off, b'\n'), naive_b.map(|q| q as u64));
            assert_eq!(t.line_start(off), naive_b.map_or(0, |q| q as u64 + 1));
            assert_eq!(t.next_line_start(off), naive_f.map(|q| off + q as u64 + 1));
        }
        assert_eq!(t.find_forward(0, 2, b'\n'), None);
        assert_eq!(t.find_forward(0, t.len(), b'Y'), Some(6));
        assert_eq!(t.find_backward(t.len(), b'X'), Some(4));
    }

    #[test]
    fn long_line_uses_index() {
        // Newlines far apart: forces the index path past SCAN_WINDOW.
        let mut data = vec![b'a'; 300_000];
        data[10] = b'\n';
        data[290_000] = b'\n';
        let t = text_of(&data);
        assert_eq!(t.find_forward(11, t.len(), b'\n'), Some(290_000));
        assert_eq!(t.find_forward(290_001, t.len(), b'\n'), None);
        assert_eq!(t.find_backward(289_999, b'\n'), Some(10));
        assert_eq!(t.find_backward(10, b'\n'), None);
        assert_eq!(t.line_start(200_000), 11);
        assert_eq!(t.line_of_offset(200_000), Some(1));
        assert_eq!(t.offset_of_line(2), LineLookup::Found(290_001));
    }

    #[test]
    fn big_add_pieces_are_bounded() {
        // A huge paste must not become one huge add piece: line queries and
        // add-buffer lock hold times would then scale with the paste size.
        let mut t = text_of(b"head\ntail");
        let big: Vec<u8> = (0..5_000_000u32)
            .map(|i| {
                if i % 77 == 76 {
                    b'\n'
                } else {
                    b'a' + (i % 26) as u8
                }
            })
            .collect();
        let p = t.append_add(&big);
        t.splice(5..5, &[p]);
        // Typing right after the paste must not grow it past the cap either.
        for i in 0..10u64 {
            let q = t.append_add(b"z");
            t.splice(5 + big.len() as u64 + i..5 + big.len() as u64 + i, &[q]);
        }
        for p in t.pieces.iter() {
            assert!(p.src == Src::Orig || p.len <= MAX_ADD_PIECE, "{p:?}");
        }
        let mut naive = b"head\n".to_vec();
        naive.extend_from_slice(&big);
        naive.extend_from_slice(b"zzzzzzzzzz");
        naive.extend_from_slice(b"tail");
        assert_eq!(content(&t), naive);
        let mut max_chunk = 0;
        t.for_each_chunk(0..t.len(), |_, c| {
            max_chunk = max_chunk.max(c.len() as u64);
            ControlFlow::Continue(())
        });
        assert!(max_chunk <= MAX_ADD_PIECE);
        let starts: Vec<u64> = std::iter::once(0)
            .chain(
                naive
                    .iter()
                    .enumerate()
                    .filter(|(_, &b)| b == b'\n')
                    .map(|(i, _)| i as u64 + 1),
            )
            .collect();
        assert_eq!(t.line_count(), Some(starts.len() as u64));
        for l in (0..starts.len()).step_by(101) {
            assert_eq!(t.offset_of_line(l as u64), LineLookup::Found(starts[l]));
            assert_eq!(t.line_of_offset(starts[l]), Some(l as u64));
        }
    }

    #[test]
    fn many_pieces_line_query_fast() {
        let base: Vec<u8> = (0..200_000u32)
            .map(|i| if i % 50 == 49 { b'\n' } else { b'a' })
            .collect();
        let mut t = text_of(&base);
        for i in 0..1000u64 {
            let p = t.append_add(b"z\n");
            t.splice(i * 150..i * 150, &[p]);
        }
        assert!(t.pieces.len() >= 1000);
        let _ = t.line_of_offset(0); // build caches
        let start = std::time::Instant::now();
        for i in 0..1000u64 {
            assert!(t.line_of_offset(i * 197).is_some());
        }
        let per = start.elapsed() / 1000;
        assert!(per < std::time::Duration::from_millis(1), "{per:?}");
    }
}
