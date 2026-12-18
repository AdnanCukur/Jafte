//! Sparse line index over the original (unedited) bytes.
//!
//! Stores one checkpoint per [`CHECKPOINT_EVERY`] lines: `cps[k]` is the byte
//! offset of the start of line `k * CHECKPOINT_EVERY` (`cps[0] == 0`). Exact
//! queries binary-search the checkpoints and then scan at most
//! `CHECKPOINT_EVERY` lines with SIMD-friendly counting and `memchr`.
//!
//! Line checkpoints alone leave scans unbounded in bytes when lines are long
//! (a 1 GB single-line file would be scanned in full on every query), so the
//! index also records the newline count at every [`BLOCK`]-byte boundary.
//! Each query starts from whichever of the two checkpoints is nearer, so it
//! scans at most `min(CHECKPOINT_EVERY lines, BLOCK bytes)`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;

use super::OrigBytes;

/// Lines between two checkpoints.
pub const CHECKPOINT_EVERY: u64 = 1024;

/// Bytes per build segment (small under test so multi-segment stitching is
/// exercised).
#[cfg(not(test))]
const SEGMENT: usize = 64 << 20;
#[cfg(test)]
const SEGMENT: usize = 1 << 20;

/// Byte granularity of the per-block newline counts. Divides `SEGMENT`.
const BLOCK: usize = 64 << 10;
const _: () = assert!(SEGMENT.is_multiple_of(BLOCK));

pub struct LineIndex {
    len: u64,
    complete: AtomicBool,
    state: RwLock<State>,
}

struct State {
    /// `cps[k]` = start offset of line `k * CHECKPOINT_EVERY`.
    cps: Vec<u64>,
    /// `blk[j]` = newlines in `[0, j * BLOCK)`, for every block start below
    /// `scanned`.
    blk: Vec<u64>,
    /// Bytes `[0, scanned)` are indexed.
    scanned: u64,
    /// Newlines in `[0, scanned)`.
    newlines: u64,
}

/// Count `\n` bytes; written so LLVM vectorizes it (byte accumulators,
/// flushed every 255 rounds).
#[inline]
pub(crate) fn count_newlines(data: &[u8]) -> u64 {
    const W: usize = 64;
    let mut total = 0u64;
    let mut blocks = data.chunks_exact(W * 255);
    for block in &mut blocks {
        let mut acc = [0u8; W];
        for c in block.chunks_exact(W) {
            for i in 0..W {
                acc[i] += (c[i] == b'\n') as u8;
            }
        }
        total += acc.iter().map(|&x| x as u64).sum::<u64>();
    }
    let rest = blocks.remainder();
    let mut acc = [0u8; W];
    let mut chunks = rest.chunks_exact(W);
    for c in &mut chunks {
        for i in 0..W {
            acc[i] += (c[i] == b'\n') as u8;
        }
    }
    total += acc.iter().map(|&x| x as u64).sum::<u64>();
    total + chunks.remainder().iter().filter(|&&b| b == b'\n').count() as u64
}

/// Position of the `n`-th (0-based) `\n` in `data`. Skips whole blocks by
/// counting, then pinpoints with `memchr`.
#[inline]
pub(crate) fn nth_newline(data: &[u8], mut n: u64) -> Option<usize> {
    const BLOCK: usize = 4096;
    let mut base = 0usize;
    for block in data.chunks(BLOCK) {
        let c = count_newlines(block);
        if n < c {
            return memchr::memchr_iter(b'\n', block)
                .nth(n as usize)
                .map(|p| base + p);
        }
        n -= c;
        base += block.len();
    }
    None
}

/// Checkpoints that fall inside `seg` (which starts at global offset `base`
/// and is preceded by `nl_before` newlines).
fn segment_checkpoints(seg: &[u8], base: u64, nl_before: u64) -> Vec<u64> {
    let mut out = Vec::new();
    // Local newline j closes global newline nl_before + j; a checkpoint
    // follows global newline k*E - 1.
    let first = CHECKPOINT_EVERY - 1 - nl_before % CHECKPOINT_EVERY;
    let mut from = 0usize;
    let mut skip = first;
    while let Some(p) = nth_newline(&seg[from..], skip) {
        let at = from + p + 1;
        out.push(base + at as u64);
        from = at;
        skip = CHECKPOINT_EVERY - 1;
    }
    out
}

/// Newline count of each `BLOCK`-sized block of `seg`.
fn block_counts(seg: &[u8]) -> Vec<u64> {
    seg.chunks(BLOCK).map(count_newlines).collect()
}

/// Turn per-segment block counts into the global prefix values pushed onto
/// `State::blk`.
fn block_prefix(counts: &[u64], nl_before: u64) -> impl Iterator<Item = u64> + '_ {
    counts.iter().scan(nl_before, |acc, &c| {
        let v = *acc;
        *acc += c;
        Some(v)
    })
}

fn segments(len: usize) -> Vec<(usize, usize)> {
    (0..len.div_ceil(SEGMENT))
        .map(|i| (i * SEGMENT, ((i + 1) * SEGMENT).min(len)))
        .collect()
}

impl LineIndex {
    fn empty(len: u64) -> LineIndex {
        LineIndex {
            len,
            complete: AtomicBool::new(len == 0),
            state: RwLock::new(State {
                cps: vec![0],
                blk: Vec::new(),
                scanned: 0,
                newlines: 0,
            }),
        }
    }

    /// Start building the index on background threads. Segments are counted
    /// in parallel, then checkpointed in parallel in file order, and each
    /// segment is published as soon as its whole prefix is done.
    pub fn spawn(data: OrigBytes) -> Arc<LineIndex> {
        let len = (*data).as_ref().len();
        let idx = Arc::new(LineIndex::empty(len as u64));
        if len == 0 {
            return idx;
        }
        let out = idx.clone();
        std::thread::Builder::new()
            .name("line-index".into())
            .spawn(move || idx.build_background(data))
            .expect("spawn line-index thread");
        out
    }

    fn build_background(&self, data: OrigBytes) {
        use rayon::prelude::*;
        use std::sync::atomic::AtomicUsize;

        let bytes: &[u8] = (*data).as_ref();
        let segs = segments(bytes.len());
        let blocks: Vec<Vec<u64>> = segs
            .par_iter()
            .map(|&(a, b)| block_counts(&bytes[a..b]))
            .collect();
        let counts: Vec<u64> = blocks.iter().map(|v| v.iter().sum()).collect();
        let mut prefix = Vec::with_capacity(segs.len());
        let mut acc = 0u64;
        for c in &counts {
            prefix.push(acc);
            acc += c;
        }

        // Workers pull segments in file order; results publish in order.
        let next = AtomicUsize::new(0);
        let pending: parking_lot::Mutex<(usize, Vec<Option<Vec<u64>>>)> =
            parking_lot::Mutex::new((0, vec![None; segs.len()]));
        let workers = rayon::current_num_threads().min(segs.len()).max(1);
        rayon::scope(|s| {
            for _ in 0..workers {
                s.spawn(|_| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= segs.len() {
                        break;
                    }
                    let (a, b) = segs[i];
                    let cps = segment_checkpoints(&bytes[a..b], a as u64, prefix[i]);
                    let mut p = pending.lock();
                    p.1[i] = Some(cps);
                    while p.0 < segs.len() {
                        let j = p.0;
                        let Some(cps) = p.1[j].take() else { break };
                        let mut st = self.state.write();
                        st.cps.extend_from_slice(&cps);
                        st.blk.extend(block_prefix(&blocks[j], prefix[j]));
                        st.scanned = segs[j].1 as u64;
                        st.newlines = prefix[j] + counts[j];
                        drop(st);
                        p.0 += 1;
                    }
                });
            }
        });
        self.complete.store(true, Ordering::Release);
    }

    /// Build the whole index on the calling thread (using rayon internally).
    pub fn build_sync(data: &[u8]) -> LineIndex {
        Self::build_upto(data, data.len())
    }

    fn build_upto(data: &[u8], upto: usize) -> LineIndex {
        use rayon::prelude::*;

        let idx = LineIndex::empty(data.len() as u64);
        let part = &data[..upto];
        let segs = segments(part.len());
        let blocks: Vec<Vec<u64>> = segs
            .par_iter()
            .map(|&(a, b)| block_counts(&part[a..b]))
            .collect();
        let counts: Vec<u64> = blocks.iter().map(|v| v.iter().sum()).collect();
        let mut prefix = Vec::with_capacity(segs.len());
        let mut acc = 0u64;
        for c in &counts {
            prefix.push(acc);
            acc += c;
        }
        let per_seg: Vec<Vec<u64>> = segs
            .par_iter()
            .zip(prefix.par_iter())
            .map(|(&(a, b), &nl)| segment_checkpoints(&part[a..b], a as u64, nl))
            .collect();
        {
            let mut st = idx.state.write();
            st.cps.reserve(per_seg.iter().map(Vec::len).sum());
            for v in &per_seg {
                st.cps.extend_from_slice(v);
            }
            st.blk.reserve(blocks.iter().map(Vec::len).sum());
            for (v, &nl) in blocks.iter().zip(&prefix) {
                st.blk.extend(block_prefix(v, nl));
            }
            st.scanned = upto as u64;
            st.newlines = acc;
        }
        idx.complete.store(upto == data.len(), Ordering::Release);
        idx
    }

    pub fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    /// Bytes indexed so far.
    pub fn scanned(&self) -> u64 {
        if self.is_complete() {
            return self.len;
        }
        self.state.read().scanned
    }

    /// Fraction indexed, 0.0..=1.0 (1.0 for empty data).
    pub fn progress(&self) -> f32 {
        if self.len == 0 || self.is_complete() {
            return 1.0;
        }
        (self.scanned() as f64 / self.len as f64) as f32
    }

    /// Count of `\n` in `data[..off]`; `None` if `off > scanned()`.
    pub fn newlines_before(&self, data: &[u8], off: u64) -> Option<u64> {
        let (nl, base) = {
            let st = self.state.read();
            if off > st.scanned {
                return None;
            }
            let k = st.cps.partition_point(|&c| c <= off) - 1;
            let (mut nl, mut base) = (k as u64 * CHECKPOINT_EVERY, st.cps[k]);
            if !st.blk.is_empty() {
                let j = ((off / BLOCK as u64) as usize).min(st.blk.len() - 1);
                let b = (j * BLOCK) as u64;
                if b > base {
                    (nl, base) = (st.blk[j], b);
                }
            }
            (nl, base)
        };
        Some(nl + count_newlines(&data[base as usize..off as usize]))
    }

    /// Offset of the `n`-th (0-based) `\n`; `None` if not indexed yet or it
    /// doesn't exist (`is_complete()` disambiguates).
    pub fn newline_pos(&self, data: &[u8], n: u64) -> Option<u64> {
        let (nl, base, end) = {
            let st = self.state.read();
            if n >= st.newlines {
                return None;
            }
            let k = ((n / CHECKPOINT_EVERY) as usize).min(st.cps.len() - 1);
            let (mut nl, mut base) = (k as u64 * CHECKPOINT_EVERY, st.cps[k]);
            // Last block whose start has at most `n` newlines before it: the
            // target lies in that block (`blk[0] == 0 <= n`, so `j` exists).
            let j = st.blk.partition_point(|&c| c <= n) - 1;
            let b = (j * BLOCK) as u64;
            if b > base {
                (nl, base) = (st.blk[j], b);
            }
            let end = ((j + 1) * BLOCK).min(st.scanned as usize);
            (nl, base, end as u64)
        };
        // `base <= pos(n) < end` (cps[k] follows newline kE-1 < n), so the
        // window always contains the target.
        let window = &data[base as usize..end as usize];
        nth_newline(window, n - nl).map(|p| base + p as u64)
    }

    /// Total `\n` count, once indexing is complete.
    pub fn total_newlines(&self) -> Option<u64> {
        if self.is_complete() {
            Some(self.state.read().newlines)
        } else {
            None
        }
    }

    /// Test helper: an index that has scanned only `data[..upto]`.
    #[cfg(test)]
    pub(crate) fn build_prefix(data: &[u8], upto: usize) -> LineIndex {
        Self::build_upto(data, upto)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn naive_positions(data: &[u8]) -> Vec<u64> {
        data.iter()
            .enumerate()
            .filter(|(_, &b)| b == b'\n')
            .map(|(i, _)| i as u64)
            .collect()
    }

    fn gen_text(lines: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..lines {
            let len = (i * 7919) % 97;
            out.extend((0..len).map(|j| b'a' + ((i + j) % 26) as u8));
            if i % 5 == 0 {
                out.push(b'\r');
            }
            out.push(b'\n');
        }
        out
    }

    fn check_all(data: &[u8], idx: &LineIndex, off_step: usize) {
        let pos = naive_positions(data);
        let mut off = 0usize;
        while off <= data.len() {
            let naive = pos.partition_point(|&p| (p as usize) < off) as u64;
            assert_eq!(
                idx.newlines_before(data, off as u64),
                Some(naive),
                "off {off}"
            );
            off += off_step;
        }
        assert_eq!(
            idx.newlines_before(data, data.len() as u64),
            Some(pos.len() as u64)
        );
        for (n, &p) in pos.iter().enumerate() {
            assert_eq!(idx.newline_pos(data, n as u64), Some(p), "n {n}");
        }
        assert_eq!(idx.newline_pos(data, pos.len() as u64), None);
        assert_eq!(idx.total_newlines(), Some(pos.len() as u64));
    }

    #[test]
    fn counts_match_naive() {
        for s in ["", "a", "\n", "a\nb", "a\nb\n", "\n\n\n"] {
            let idx = LineIndex::build_sync(s.as_bytes());
            assert!(idx.is_complete());
            assert_eq!(idx.progress(), 1.0);
            check_all(s.as_bytes(), &idx, 1);
        }
        let big = gen_text(5000);
        let idx = LineIndex::build_sync(&big);
        check_all(&big, &idx, 7);
    }

    #[test]
    fn checkpoint_boundaries() {
        for lines in [1024usize, 1025, 2048] {
            // `lines` lines separated by '\n' (no trailing newline).
            let mut data = Vec::new();
            for i in 0..lines {
                if i > 0 {
                    data.push(b'\n');
                }
                data.extend_from_slice(format!("l{i}").as_bytes());
            }
            let idx = LineIndex::build_sync(&data);
            let pos = naive_positions(&data);
            assert_eq!(pos.len(), lines - 1);
            for n in [1022u64, 1023, 1024, 1025] {
                let want = pos.get(n as usize).copied();
                assert_eq!(idx.newline_pos(&data, n), want, "lines {lines} n {n}");
                if let Some(p) = want {
                    assert_eq!(idx.newlines_before(&data, p), Some(n));
                    assert_eq!(idx.newlines_before(&data, p + 1), Some(n + 1));
                }
            }
            check_all(&data, &idx, 3);
        }
    }

    #[test]
    fn spawn_completes() {
        let mut data = Vec::with_capacity(20 << 20);
        let line = gen_text(300);
        while data.len() < 20 << 20 {
            data.extend_from_slice(&line);
        }
        let data: Arc<Vec<u8>> = Arc::new(data);
        let idx = LineIndex::spawn(data.clone() as OrigBytes);
        let start = Instant::now();
        while !idx.is_complete() {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "index never completed"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(idx.scanned(), data.len() as u64);
        assert_eq!(idx.progress(), 1.0);
        let sync = LineIndex::build_sync(&data);
        assert_eq!(idx.total_newlines(), sync.total_newlines());
        let total = sync.total_newlines().unwrap();
        let mut n = 0;
        while n < total {
            assert_eq!(idx.newline_pos(&data, n), sync.newline_pos(&data, n));
            n += 997;
        }
        let mut off = 0u64;
        while off <= data.len() as u64 {
            assert_eq!(
                idx.newlines_before(&data, off),
                sync.newlines_before(&data, off)
            );
            off += 65_537;
        }
        assert_eq!(idx.newline_pos(&data, total), None);
    }

    #[test]
    fn partial_returns_none() {
        let data = gen_text(5000);
        let upto = data.len() / 2;
        let idx = LineIndex::build_prefix(&data, upto);
        assert!(!idx.is_complete());
        assert_eq!(idx.scanned(), upto as u64);
        assert!(idx.progress() < 1.0);
        assert_eq!(idx.total_newlines(), None);
        let pos = naive_positions(&data);
        let before = pos.partition_point(|&p| (p as usize) < upto);
        assert_eq!(idx.newlines_before(&data, upto as u64), Some(before as u64));
        assert_eq!(idx.newlines_before(&data, upto as u64 + 1), None);
        assert_eq!(idx.newlines_before(&data, data.len() as u64), None);
        if before > 0 {
            assert_eq!(
                idx.newline_pos(&data, before as u64 - 1),
                Some(pos[before - 1])
            );
        }
        assert_eq!(idx.newline_pos(&data, before as u64), None);
        assert_eq!(idx.newline_pos(&data, pos.len() as u64 - 1), None);
    }
    /// Queries must be bounded even when lines are huge: one 32 MB line
    /// must not make `newlines_before`/`newline_pos` scan the whole file.
    #[test]
    fn long_lines_bounded() {
        let mut data = vec![b'x'; 32 << 20];
        data.push(b'\n');
        data.extend_from_slice(b"tail\n");
        let idx = LineIndex::build_sync(&data);
        let off = (data.len() - 10) as u64;
        let start = Instant::now();
        for _ in 0..50 {
            assert_eq!(idx.newlines_before(&data, off), Some(0));
            assert_eq!(idx.newline_pos(&data, 1), Some(data.len() as u64 - 1));
        }
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "queries scale with line length: {:?}",
            start.elapsed()
        );
        check_sampled(&data, &idx);
    }

    fn check_sampled(data: &[u8], idx: &LineIndex) {
        let pos = naive_positions(data);
        for (n, &p) in pos.iter().enumerate() {
            assert_eq!(idx.newline_pos(data, n as u64), Some(p));
            assert_eq!(idx.newlines_before(data, p), Some(n as u64));
            assert_eq!(idx.newlines_before(data, p + 1), Some(n as u64 + 1));
        }
        let mut off = 0u64;
        while off <= data.len() as u64 {
            let naive = pos.partition_point(|&p| p < off) as u64;
            assert_eq!(idx.newlines_before(data, off), Some(naive), "off {off}");
            off += 65_531;
        }
    }
    /// Mix of huge and tiny lines so both line and block checkpoints are
    /// chosen; checked on sync, spawned and prefix-only indexes.
    #[test]
    fn mixed_long_short_lines() {
        let mut data = Vec::new();
        for i in 0..4000usize {
            let len = if i % 97 == 0 { 70_000 + i * 13 } else { i % 11 };
            data.extend(std::iter::repeat_n(b'a' + (i % 26) as u8, len));
            data.push(b'\n');
        }
        data.extend_from_slice(b"no trailing newline");
        let sync = LineIndex::build_sync(&data);
        check_sampled(&data, &sync);
        assert_eq!(sync.newline_pos(&data, 4000), None);

        let shared: Arc<Vec<u8>> = Arc::new(data.clone());
        let idx = LineIndex::spawn(shared as OrigBytes);
        let start = Instant::now();
        while !idx.is_complete() {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(2));
        }
        check_sampled(&data, &idx);

        let upto = data.len() / 2 + 12_345;
        let part = LineIndex::build_prefix(&data, upto);
        let pos = naive_positions(&data);
        let before = pos.partition_point(|&p| (p as usize) < upto);
        for off in (upto - 200_000..=upto).step_by(997).chain([upto]) {
            let naive = pos.partition_point(|&p| (p as usize) < off) as u64;
            assert_eq!(part.newlines_before(&data, off as u64), Some(naive));
        }
        for (n, &p) in pos.iter().enumerate().take(before) {
            assert_eq!(part.newline_pos(&data, n as u64), Some(p));
        }
        assert_eq!(part.newline_pos(&data, before as u64), None);
    }
}
