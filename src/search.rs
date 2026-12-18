//! Find next/prev and match counting over a [`Text`] snapshot.
//!
//! Work is split into 4 MiB chunks scanned in parallel with rayon. `find`
//! scans batches of chunks ordered by distance from the start offset, so
//! nearby hits come back after one batch; `count` scans every chunk at once.
//! Everything is cancellable through an `AtomicBool` checked per chunk.

use std::cell::RefCell;
use std::ops::{ControlFlow, Range};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};

use memchr::memmem::{Finder, FinderRev};
use rayon::prelude::*;

use crate::text::text::Text;

/// Match starts per chunk; each chunk also reads `needle.len() - 1` bytes
/// past its end so matches straddling chunk boundaries are found.
const CHUNK: u64 = 4 << 20;

#[derive(Clone, Debug)]
pub struct Query {
    pub needle: Vec<u8>,
    pub case_sensitive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dir {
    Forward,
    Backward,
}

/// Forward: first match starting at `>= from`, wrapping to the start.
/// Backward: last match starting `< from`, wrapping to the end.
/// `None` if there is no match, the needle is empty, or `cancel` is set.
pub fn find(
    text: &Text,
    q: &Query,
    from: u64,
    dir: Dir,
    cancel: &AtomicBool,
) -> Option<Range<u64>> {
    find_chunked(text, q, from, dir, cancel, CHUNK)
}

/// Non-overlapping match count; `None` if cancelled.
pub fn count(text: &Text, q: &Query, cancel: &AtomicBool) -> Option<u64> {
    count_chunked(text, q, cancel, CHUNK)
}

/// A query compiled once and shared by all worker threads.
struct Matcher {
    fold: bool,
    n: u64,
    fwd: Finder<'static>,
    rev: FinderRev<'static>,
}

impl Matcher {
    fn new(q: &Query) -> Matcher {
        let fold = !q.case_sensitive;
        let mut needle = q.needle.clone();
        if fold {
            needle.make_ascii_lowercase();
        }
        Matcher {
            fold,
            n: needle.len() as u64,
            fwd: Finder::new(&needle).into_owned(),
            rev: FinderRev::new(&needle).into_owned(),
        }
    }

    /// Calls `f` with the bytes of `starts.start .. starts.end + n - 1`
    /// (clamped to the text), ASCII-lowercased when folding. Zero-copy when
    /// the range lies inside one piece and no folding is needed.
    fn with_bytes<R>(&self, text: &Text, starts: Range<u64>, f: impl FnOnce(&[u8]) -> R) -> R {
        let end = (starts.end + self.n - 1).min(text.len());
        let range = starts.start..end;
        let mut f = Some(f);
        if !self.fold {
            let mut out = None;
            text.for_each_chunk(range.clone(), |off, c| {
                if off == range.start && c.len() as u64 == range.end - range.start {
                    out = Some((f.take().unwrap())(c));
                }
                ControlFlow::Break(())
            });
            if let Some(r) = out {
                return r;
            }
        }
        thread_local! {
            static BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
        }
        BUF.with(|b| {
            let mut buf = b.borrow_mut();
            buf.clear();
            text.read(range, &mut buf);
            if self.fold {
                buf.make_ascii_lowercase();
            }
            (f.take().unwrap())(&buf)
        })
    }

    /// First match starting in `starts` (forward) or last one (backward).
    fn find_in(&self, text: &Text, starts: Range<u64>, dir: Dir) -> Option<u64> {
        let s = starts.start;
        let span = starts.end - s;
        self.with_bytes(text, starts, |b| match dir {
            Dir::Forward => self.fwd.find(b).map(|p| p as u64).filter(|&p| p < span),
            // The buffer ends `n - 1` bytes past the chunk, so any match
            // found starts inside the chunk.
            Dir::Backward => self.rev.rfind(b).map(|p| p as u64),
        })
        .map(|p| s + p)
    }

    /// Greedy non-overlapping count of matches starting in `starts`,
    /// beginning at `starts.start`. Returns (count, offset where greedy
    /// scanning resumes: end of the last match, or `starts.end`).
    fn count_in(&self, text: &Text, starts: Range<u64>) -> (u64, u64) {
        let s = starts.start;
        let span = (starts.end - s) as usize;
        let n = self.n as usize;
        let (c, resume) = self.with_bytes(text, starts, |b| {
            let (mut c, mut pos) = (0u64, 0usize);
            while pos < span {
                match self.fwd.find(&b[pos..]) {
                    Some(i) if pos + i < span => {
                        c += 1;
                        pos += i + n;
                    }
                    _ => return (c, span.max(pos)),
                }
            }
            (c, pos)
        });
        (c, s + resume as u64)
    }

    /// Greedy count of chunk `r` when scanning resumes at `resume` (inside
    /// `r`, past `r.start`) instead of `r.start`. `part` is `count_in(r)`.
    /// Walks both greedy scans in lockstep until they land on the same match,
    /// after which they agree, so the cost is usually a few matches rather
    /// than a serial rescan of the whole chunk.
    fn recount(&self, text: &Text, r: Range<u64>, resume: u64, part: (u64, u64)) -> (u64, u64) {
        let s = r.start;
        let span = (r.end - s) as usize;
        let n = self.n as usize;
        let off = (resume - s) as usize;
        let (c, end) = self.with_bytes(text, r, |b| {
            let next = |from: usize| -> Option<usize> {
                if from >= span {
                    return None;
                }
                self.fwd
                    .find(&b[from..])
                    .map(|i| from + i)
                    .filter(|&p| p < span)
            };
            let (mut p1, mut p2) = (next(0), next(off));
            let (mut c1, mut c2, mut end2) = (0u64, 0u64, off);
            loop {
                match (p1, p2) {
                    (Some(a), Some(b)) if a == b => {
                        return (part.0 - c1 + c2, None);
                    }
                    (Some(a), Some(b)) if a < b => {
                        c1 += 1;
                        p1 = next(a + n);
                    }
                    (_, Some(b)) => {
                        c2 += 1;
                        end2 = b + n;
                        p2 = next(end2);
                    }
                    (_, None) => return (c2, Some(span.max(end2))),
                }
            }
        });
        match end {
            None => (c, part.1),
            Some(e) => (c, s + e as u64),
        }
    }
}

/// Split `r` into chunks of at most `chunk` bytes, ascending or descending.
fn push_chunks(out: &mut Vec<Range<u64>>, r: Range<u64>, chunk: u64, ascending: bool) {
    let mut v: Vec<Range<u64>> = (r.start..r.end)
        .step_by(chunk as usize)
        .map(|s| s..(s + chunk).min(r.end))
        .collect();
    if !ascending {
        v.reverse();
    }
    out.extend(v);
}

fn find_chunked(
    text: &Text,
    q: &Query,
    from: u64,
    dir: Dir,
    cancel: &AtomicBool,
    chunk: u64,
) -> Option<Range<u64>> {
    let len = text.len();
    let n = q.needle.len() as u64;
    if n == 0 || n > len || cancel.load(Ordering::Relaxed) {
        return None;
    }
    let m = Matcher::new(q);
    let from = from.min(len);
    let last_start = len - n + 1; // match starts lie in [0, last_start)
    let a = from.min(last_start);
    // Chunks in search order: nearest to `from` first, then the wrap.
    let mut chunks = Vec::new();
    match dir {
        Dir::Forward => {
            push_chunks(&mut chunks, a..last_start, chunk, true);
            push_chunks(&mut chunks, 0..a, chunk, true);
        }
        Dir::Backward => {
            push_chunks(&mut chunks, 0..a, chunk, false);
            push_chunks(&mut chunks, a..last_start, chunk, false);
        }
    }
    let threads = rayon::current_num_threads().max(1);
    let mut batch = threads;
    let mut i = 0;
    while i < chunks.len() {
        let end = (i + batch).min(chunks.len());
        let hit = chunks[i..end].par_iter().find_map_first(|r| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            m.find_in(text, r.clone(), dir)
        });
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(s) = hit {
            return Some(s..s + n);
        }
        i = end;
        batch = (batch * 2).min(threads * 4);
    }
    None
}

fn count_chunked(text: &Text, q: &Query, cancel: &AtomicBool, chunk: u64) -> Option<u64> {
    let len = text.len();
    let n = q.needle.len() as u64;
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    if n == 0 || n > len {
        return Some(0);
    }
    let m = Matcher::new(q);
    let mut chunks = Vec::new();
    push_chunks(&mut chunks, 0..len - n + 1, chunk, true);
    let parts: Vec<Option<(u64, u64)>> = chunks
        .par_iter()
        .map(|r| (!cancel.load(Ordering::Relaxed)).then(|| m.count_in(text, r.clone())))
        .collect();
    // Stitch: a match ending past a chunk boundary shifts where greedy
    // counting resumes in the next chunk; recount only those (rare) chunks.
    let (mut total, mut resume) = (0u64, 0u64);
    for (r, part) in chunks.iter().zip(parts) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let (c, next) = if resume <= r.start {
            part?
        } else if resume < r.end {
            m.recount(text, r.clone(), resume, part?)
        } else {
            (0, resume)
        };
        total += c;
        resume = next;
    }
    Some(total)
}

/// Receives the worker's result once and keeps it, so every later poll
/// returns the same value (not a spurious "no match").
fn wait_poll<T: Clone>(
    rx: &mpsc::Receiver<Option<T>>,
    done: &OnceLock<Option<T>>,
) -> Option<Option<T>> {
    if let Some(v) = done.get() {
        return Some(v.clone());
    }
    let v = match rx.try_recv() {
        Ok(v) => v,
        Err(mpsc::TryRecvError::Empty) => return None,
        // Worker panicked without sending: report "no result".
        Err(mpsc::TryRecvError::Disconnected) => None,
    };
    Some(done.get_or_init(|| v).clone())
}

/// `find` on a background thread. Dropping the job cancels it.
pub struct SearchJob {
    pub cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Option<Range<u64>>>,
    done: OnceLock<Option<Range<u64>>>,
}

impl SearchJob {
    pub fn spawn(text: Text, q: Query, from: u64, dir: Dir) -> SearchJob {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let c = cancel.clone();
        std::thread::spawn(move || {
            let _ = tx.send(find(&text, &q, from, dir, &c));
        });
        SearchJob {
            cancel,
            rx,
            done: OnceLock::new(),
        }
    }

    /// `None` while running; then `Some(result)` on every call.
    pub fn poll(&self) -> Option<Option<Range<u64>>> {
        wait_poll(&self.rx, &self.done)
    }
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// `count` on a background thread. Dropping the job cancels it.
pub struct CountJob {
    pub cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<Option<u64>>,
    done: OnceLock<Option<u64>>,
}

impl CountJob {
    pub fn spawn(text: Text, q: Query) -> CountJob {
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let c = cancel.clone();
        std::thread::spawn(move || {
            let _ = tx.send(count(&text, &q, &c));
        });
        CountJob {
            cancel,
            rx,
            done: OnceLock::new(),
        }
    }

    /// `None` while running; then `Some(result)` on every call.
    pub fn poll(&self) -> Option<Option<u64>> {
        wait_poll(&self.rx, &self.done)
    }
}

impl Drop for CountJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::document::Document;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn q(needle: &[u8], case_sensitive: bool) -> Query {
        Query {
            needle: needle.to_vec(),
            case_sensitive,
        }
    }

    fn content(t: &Text) -> Vec<u8> {
        let mut v = Vec::new();
        t.read(0..t.len(), &mut v);
        v
    }

    fn no_cancel() -> AtomicBool {
        AtomicBool::new(false)
    }

    /// Naive reference: all match starts (overlapping), then pick with wrap.
    fn naive(hay: &[u8], q: &Query, from: u64, dir: Dir) -> Option<Range<u64>> {
        let n = q.needle.len();
        if n == 0 || n > hay.len() {
            return None;
        }
        let eq = |a: &[u8], b: &[u8]| {
            if q.case_sensitive {
                a == b
            } else {
                a.eq_ignore_ascii_case(b)
            }
        };
        let starts: Vec<u64> = (0..=hay.len() - n)
            .filter(|&i| eq(&hay[i..i + n], &q.needle))
            .map(|i| i as u64)
            .collect();
        let s = match dir {
            Dir::Forward => starts
                .iter()
                .find(|&&s| s >= from)
                .or_else(|| starts.first())
                .copied(),
            Dir::Backward => starts
                .iter()
                .rev()
                .find(|&&s| s < from)
                .or_else(|| starts.last())
                .copied(),
        }?;
        Some(s..s + n as u64)
    }

    #[test]
    fn matches_naive_both_dirs() {
        let mut rng = Lcg(7);
        let start: Vec<u8> = (0..20_000)
            .map(|_| b"abcA\n"[(rng.next() % 5) as usize])
            .collect();
        let mut doc = Document::from_bytes(start);
        for _ in 0..200 {
            let len = doc.text().len();
            let at = rng.next() % (len + 1);
            if rng.next().is_multiple_of(3) && len > 0 {
                let e = (at + rng.next() % 20).min(len);
                doc.delete(at..e);
            } else {
                let ins: Vec<u8> = (0..rng.next() % 12)
                    .map(|_| b"abcB"[(rng.next() % 4) as usize])
                    .collect();
                doc.insert(at, &ins);
            }
        }
        let text = doc.text().clone();
        let hay = content(&text);
        let len = text.len();
        let needles: [&[u8]; 6] = [b"a", b"ab", b"abc", b"cab", b"aaaa", b"bcabca"];
        for needle in needles {
            for cs in [true, false] {
                let qq = q(needle, cs);
                for from in [0, 1, len / 3, len / 2, len - 1, len, len + 5] {
                    for dir in [Dir::Forward, Dir::Backward] {
                        let want = naive(&hay, &qq, from.min(len), dir);
                        assert_eq!(
                            find(&text, &qq, from, dir, &no_cancel()),
                            want,
                            "{needle:?} cs={cs} from={from} {dir:?}"
                        );
                        for chunk in [1, 3, 64, 1000] {
                            assert_eq!(
                                find_chunked(&text, &qq, from, dir, &no_cancel(), chunk),
                                want,
                                "{needle:?} cs={cs} from={from} {dir:?} chunk={chunk}"
                            );
                        }
                    }
                }
            }
        }
        assert_eq!(
            find(&text, &q(b"zzz", true), 0, Dir::Forward, &no_cancel()),
            None
        );
        assert_eq!(
            find(&text, &q(b"", true), 0, Dir::Forward, &no_cancel()),
            None
        );
    }

    #[test]
    fn across_chunk_boundary() {
        let size = 4 << 20;
        let mut bytes = vec![b'x'; 2 * size + 1000];
        let at = size - 3;
        bytes[at..at + 6].copy_from_slice(b"needle");
        let mut doc = Document::from_bytes(bytes);
        let qq = q(b"needle", true);
        let t = doc.text().clone();
        let want = Some(at as u64..at as u64 + 6);
        assert_eq!(find(&t, &qq, 0, Dir::Forward, &no_cancel()), want);
        assert_eq!(find(&t, &qq, t.len(), Dir::Backward, &no_cancel()), want);
        assert_eq!(
            find(&t, &qq, at as u64 + 1, Dir::Forward, &no_cancel()),
            want
        );
        assert_eq!(find(&t, &qq, at as u64, Dir::Backward, &no_cancel()), want);
        assert_eq!(count(&t, &qq, &no_cancel()), Some(1));

        // Straddle a piece boundary: "pie" in the original, "ce!" typed.
        let b = 6 * size / 4;
        doc.replace(b as u64 - 3..b as u64, b"pie");
        doc.replace(b as u64..b as u64 + 3, b"ce!");
        let t = doc.text().clone();
        let qq = q(b"piece!", true);
        let want = Some(b as u64 - 3..b as u64 + 3);
        assert_eq!(find(&t, &qq, 0, Dir::Forward, &no_cancel()), want);
        assert_eq!(find(&t, &qq, 0, Dir::Backward, &no_cancel()), want);
        assert_eq!(find(&t, &qq, t.len(), Dir::Backward, &no_cancel()), want);
        assert_eq!(count(&t, &qq, &no_cancel()), Some(1));
    }

    #[test]
    fn case_insensitive_ascii() {
        let doc = Document::from_bytes("say hello and äb".as_bytes().to_vec());
        let t = doc.text();
        assert_eq!(
            find(t, &q(b"HeLLo", false), 0, Dir::Forward, &no_cancel()),
            Some(4..9)
        );
        assert_eq!(
            find(t, &q("ÄB".as_bytes(), false), 0, Dir::Forward, &no_cancel()),
            None
        );
        assert_eq!(
            find(t, &q("äB".as_bytes(), false), 0, Dir::Forward, &no_cancel()),
            Some(14..17)
        );
        assert_eq!(
            find(t, &q(b"HeLLo", true), 0, Dir::Forward, &no_cancel()),
            None
        );
        assert_eq!(
            find(t, &q(b"hello", true), 0, Dir::Forward, &no_cancel()),
            Some(4..9)
        );
        assert_eq!(count(t, &q(b"A", false), &no_cancel()), Some(2));
    }

    #[test]
    fn utf8_needle() {
        let mut bytes = b"abc\xFF".to_vec();
        bytes.extend_from_slice("日本".as_bytes());
        bytes.extend_from_slice(b"\xFF\xFEx");
        let doc = Document::from_bytes(bytes);
        let t = doc.text();
        let qq = q("日本".as_bytes(), false);
        assert_eq!(find(t, &qq, 0, Dir::Forward, &no_cancel()), Some(4..10));
        assert_eq!(find(t, &qq, 0, Dir::Backward, &no_cancel()), Some(4..10));
    }

    #[test]
    fn count_works() {
        let doc = Document::from_bytes(b"aaaaa".to_vec());
        assert_eq!(count(doc.text(), &q(b"aa", true), &no_cancel()), Some(2));
        assert_eq!(count(doc.text(), &q(b"b", true), &no_cancel()), Some(0));
        // Non-overlapping counting stays exact when matches straddle chunks.
        let mut rng = Lcg(3);
        let bytes: Vec<u8> = (0..5000)
            .map(|_| b"aab"[(rng.next() % 3) as usize])
            .collect();
        let doc = Document::from_bytes(bytes.clone());
        for needle in [&b"aa"[..], b"aaa", b"aba", b"ab"] {
            let mut want = 0;
            let mut i = 0;
            while i + needle.len() <= bytes.len() {
                if &bytes[i..i + needle.len()] == needle {
                    want += 1;
                    i += needle.len();
                } else {
                    i += 1;
                }
            }
            for chunk in [1, 2, 7, 100, 1 << 22] {
                assert_eq!(
                    count_chunked(doc.text(), &q(needle, true), &no_cancel(), chunk),
                    Some(want),
                    "{needle:?} chunk={chunk}"
                );
            }
        }
    }

    #[test]
    fn cancel_stops() {
        let doc = Document::from_bytes(b"hello hello".to_vec());
        let c = AtomicBool::new(true);
        assert_eq!(
            find(doc.text(), &q(b"hello", true), 0, Dir::Forward, &c),
            None
        );
        assert_eq!(count(doc.text(), &q(b"hello", true), &c), None);
        let job = SearchJob::spawn(doc.text().clone(), q(b"hello", true), 0, Dir::Forward);
        job.cancel.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(10);
        while job.poll().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn search_while_editing() {
        let size = 50 << 20;
        let mut bytes = vec![b'.'; size];
        let at = size - 100;
        bytes[at..at + 5].copy_from_slice(b"FOUND");
        let mut doc = Document::from_bytes(bytes);
        let snap = doc.text().clone();
        let job = SearchJob::spawn(snap.clone(), q(b"found", false), 1, Dir::Forward);
        let cjob = CountJob::spawn(snap.clone(), q(b"found", false));
        // Mutate the live document while the search runs.
        for i in 0..200u64 {
            doc.insert(i * 1000, b"found");
            doc.delete(i * 7..i * 7 + 3);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        let r = loop {
            if let Some(r) = job.poll() {
                break r;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        };
        let c = loop {
            if let Some(c) = cjob.poll() {
                break c;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(r, Some(at as u64..at as u64 + 5));
        assert_eq!(c, Some(1));
        // Polling again keeps returning the result.
        assert_eq!(job.poll(), Some(Some(at as u64..at as u64 + 5)));
        assert_eq!(cjob.poll(), Some(Some(1)));
        let mut got = Vec::new();
        snap.read(at as u64..at as u64 + 5, &mut got);
        assert_eq!(got, b"FOUND");
        // The live document has new matches the snapshot never saw.
        let live = content(doc.text());
        let want = live
            .windows(5)
            .filter(|w| w.eq_ignore_ascii_case(b"found"))
            .count() as u64;
        assert!(want > 1);
        assert_eq!(
            count(doc.text(), &q(b"found", false), &no_cancel()),
            Some(want)
        );
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::text::document::Document;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
    }

    fn greedy(hay: &[u8], needle: &[u8], cs: bool) -> u64 {
        let n = needle.len();
        let (mut c, mut i) = (0, 0);
        while n > 0 && i + n <= hay.len() {
            let w = &hay[i..i + n];
            if if cs {
                w == needle
            } else {
                w.eq_ignore_ascii_case(needle)
            } {
                c += 1;
                i += n;
            } else {
                i += 1;
            }
        }
        c
    }

    #[test]
    fn random_fuzz_vs_naive() {
        let alpha = b"aAbB\xFF\xC3\xA4\r\n";
        for seed in 0..40u64 {
            let mut rng = Lcg(seed);
            let n0 = (rng.next() % 300) as usize;
            let start: Vec<u8> = (0..n0).map(|_| alpha[(rng.next() % 9) as usize]).collect();
            let mut doc = Document::from_bytes(start);
            for _ in 0..(rng.next() % 30) {
                let len = doc.text().len();
                let at = rng.next() % (len + 1);
                if rng.next().is_multiple_of(3) {
                    let e = (at + rng.next() % 10).min(len);
                    doc.delete(at..e);
                } else {
                    let ins: Vec<u8> = (0..rng.next() % 8)
                        .map(|_| alpha[(rng.next() % 9) as usize])
                        .collect();
                    doc.insert(at, &ins);
                }
            }
            let t = doc.text().clone();
            let mut hay = Vec::new();
            t.read(0..t.len(), &mut hay);
            let len = t.len();
            for _ in 0..20 {
                let nl = 1 + (rng.next() % 4) as usize;
                let needle: Vec<u8> = (0..nl).map(|_| alpha[(rng.next() % 9) as usize]).collect();
                for cs in [true, false] {
                    let qq = Query {
                        needle: needle.clone(),
                        case_sensitive: cs,
                    };
                    let want = greedy(&hay, &needle, cs);
                    for chunk in [1, 2, 3, 5, 17, 1 << 22] {
                        assert_eq!(
                            count_chunked(&t, &qq, &AtomicBool::new(false), chunk),
                            Some(want),
                            "seed={seed} {needle:?} cs={cs} chunk={chunk}"
                        );
                        for from in [0, 1, len / 2, len.saturating_sub(1), len, len + 3] {
                            for dir in [Dir::Forward, Dir::Backward] {
                                let eq = |w: &[u8]| {
                                    if cs {
                                        w == &needle[..]
                                    } else {
                                        w.eq_ignore_ascii_case(&needle)
                                    }
                                };
                                let starts: Vec<u64> = if nl > hay.len() {
                                    vec![]
                                } else {
                                    (0..=hay.len() - nl)
                                        .filter(|&i| eq(&hay[i..i + nl]))
                                        .map(|i| i as u64)
                                        .collect()
                                };
                                let f = from.min(len);
                                let s = match dir {
                                    Dir::Forward => {
                                        starts.iter().find(|&&s| s >= f).or(starts.first())
                                    }
                                    Dir::Backward => {
                                        starts.iter().rev().find(|&&s| s < f).or(starts.last())
                                    }
                                };
                                let want = s.map(|&s| s..s + nl as u64);
                                assert_eq!(
                                    find_chunked(&t, &qq, from, dir, &AtomicBool::new(false), chunk),
                                    want,
                                    "seed={seed} {needle:?} cs={cs} chunk={chunk} from={from} {dir:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod review_perf {
    use super::*;
    use crate::text::document::Document;
    use std::time::Instant;

    #[test]
    #[ignore]
    fn perf_count_dense() {
        let size = 1usize << 30;
        let mut v = vec![b'a'; size];
        for (i, b) in v.iter_mut().enumerate() {
            if i % 1000 == 999 {
                *b = b'\n';
            }
        }
        let doc = Document::from_bytes(v);
        for needle in [&b"aaa"[..], b"aa", b"\na", b"zz"] {
            let t0 = Instant::now();
            let c = count(
                doc.text(),
                &Query {
                    needle: needle.to_vec(),
                    case_sensitive: true,
                },
                &AtomicBool::new(false),
            );
            eprintln!(
                "{:?}: {:?} in {:?}",
                std::str::from_utf8(needle),
                c,
                t0.elapsed()
            );
        }
    }
}
