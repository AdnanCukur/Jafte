//! Document: edits, undo/redo, dirty state.

use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use super::text::{Piece, Text};
use super::{LineIndex, OrigBytes};
use crate::save::FileStamp;

/// One undo step: at `at`, `removed` pieces were replaced by `inserted`.
struct Step {
    id: u64,
    at: u64,
    removed: Vec<Piece>,
    removed_len: u64,
    inserted: Vec<Piece>,
    ins_len: u64,
}

pub struct Document {
    text: Text,
    undo: Vec<Step>,
    redo: Vec<Step>,
    version: u64,
    next_id: u64,
    /// Undo-step id of the saved (or opened) state; 0 = no steps.
    saved_id: u64,
    /// The last edit was a typed character that later typing may extend.
    coalesce: bool,
    path: Option<PathBuf>,
    stamp: Option<FileStamp>,
    /// The file whose mapping backs the original bytes, with its size and
    /// mtime at open. Kept open so an in-place rewrite of that file (same
    /// inode) is detected even after it was renamed, replaced or saved
    /// elsewhere.
    mapped: Option<(File, FileStamp)>,
    eol: OnceLock<&'static [u8]>,
}

fn is_single_char(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.chars().count() == 1,
        Err(_) => bytes.len() == 1,
    }
}

impl Document {
    fn with(orig: OrigBytes, index: Arc<LineIndex>) -> Document {
        Document {
            text: Text::new(orig, index),
            undo: Vec::new(),
            redo: Vec::new(),
            version: 0,
            next_id: 1,
            saved_id: 0,
            coalesce: false,
            path: None,
            stamp: None,
            mapped: None,
            eol: OnceLock::new(),
        }
    }

    /// Memory-map `path` and start indexing it in the background.
    pub fn open(path: &Path) -> io::Result<Document> {
        let file = File::open(path)?;
        let meta = file.metadata()?;
        let stamp = FileStamp {
            len: meta.len(),
            modified: meta.modified()?,
        };
        let (orig, mapped): (OrigBytes, _) = if meta.len() == 0 {
            (Arc::new(Vec::<u8>::new()), None)
        } else {
            // SAFETY: the mapping is read-only; jafte never writes the file in
            // place (saves go through a temp file + rename). Another program
            // can; `orig_changed` detects that.
            let map = unsafe { memmap2::Mmap::map(&file)? };
            (Arc::new(map) as OrigBytes, Some((file, stamp)))
        };
        let index = LineIndex::spawn(orig.clone());
        let mut doc = Document::with(orig, index);
        doc.path = Some(path.to_path_buf());
        doc.stamp = Some(stamp);
        doc.mapped = mapped;
        Ok(doc)
    }

    /// In-memory document (index built synchronously).
    pub fn from_bytes(bytes: Vec<u8>) -> Document {
        let index = Arc::new(LineIndex::build_sync(&bytes));
        Document::with(Arc::new(bytes), index)
    }

    pub fn empty() -> Document {
        Document::from_bytes(Vec::new())
    }

    pub fn text(&self) -> &Text {
        &self.text
    }

    pub fn insert(&mut self, at: u64, bytes: &[u8]) {
        self.replace(at..at, bytes);
    }

    pub fn delete(&mut self, range: Range<u64>) {
        self.replace(range, &[]);
    }

    /// Replace `range` (clamped to the text) with `bytes`, as one undo step.
    pub fn replace(&mut self, range: Range<u64>, bytes: &[u8]) {
        let len = self.text.len();
        let a = range.start.min(len);
        let b = range.end.clamp(a, len);
        if a == b && bytes.is_empty() {
            return;
        }
        let typing = a == b && !bytes.contains(&b'\n') && is_single_char(bytes);
        let ins: Vec<Piece> = if bytes.is_empty() {
            Vec::new()
        } else {
            vec![self.text.append_add(bytes)]
        };
        let removed = self.text.splice(a..b, &ins);
        self.redo.clear();
        self.version += 1;
        let ins_len = bytes.len() as u64;
        let merged = typing
            && self.coalesce
            && match self.undo.last_mut() {
                Some(top) if top.id != self.saved_id && top.at + top.ins_len == a => {
                    top.ins_len += ins_len;
                    push_merged(&mut top.inserted, ins[0]);
                    true
                }
                _ => false,
            };
        if !merged {
            let id = self.next_id;
            self.next_id += 1;
            self.undo.push(Step {
                id,
                at: a,
                removed_len: b - a,
                removed,
                inserted: ins,
                ins_len,
            });
        }
        self.coalesce = typing;
    }

    /// Undo one step; returns the cursor offset to place.
    pub fn undo(&mut self) -> Option<u64> {
        let step = self.undo.pop()?;
        self.text
            .splice(step.at..step.at + step.ins_len, &step.removed);
        let cursor = step.at + step.removed_len;
        self.redo.push(step);
        self.version += 1;
        self.coalesce = false;
        Some(cursor)
    }

    /// Redo one step; returns the cursor offset to place.
    pub fn redo(&mut self) -> Option<u64> {
        let step = self.redo.pop()?;
        self.text
            .splice(step.at..step.at + step.removed_len, &step.inserted);
        let cursor = step.at + step.ins_len;
        self.undo.push(step);
        self.version += 1;
        self.coalesce = false;
        Some(cursor)
    }

    /// Bumps on every content change, including undo/redo.
    pub fn version(&self) -> u64 {
        self.version
    }

    fn state_id(&self) -> u64 {
        self.undo.last().map_or(0, |s| s.id)
    }

    pub fn is_dirty(&self) -> bool {
        self.state_id() != self.saved_id
    }

    /// Record a finished save of `saved_version`. The document becomes clean
    /// only if nothing changed since that version was snapshotted.
    pub fn mark_saved(&mut self, saved_version: u64, path: PathBuf, stamp: FileStamp) {
        if saved_version == self.version {
            self.saved_id = self.state_id();
            self.coalesce = false;
        }
        self.path = Some(path);
        self.stamp = Some(stamp);
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn stamp(&self) -> Option<FileStamp> {
        self.stamp
    }

    /// True if the file mapped at open was modified in place since (its size
    /// or mtime changed), e.g. truncated and rewritten by another program.
    /// The unedited parts of the buffer then show that program's bytes, so
    /// the buffer can no longer be saved faithfully. A file replaced by
    /// rename (how jafte and most editors save) leaves the mapping intact.
    pub fn orig_changed(&self) -> bool {
        let Some((file, at_open)) = &self.mapped else {
            return false;
        };
        match file.metadata() {
            Ok(m) => m.len() != at_open.len || m.modified().ok() != Some(at_open.modified),
            Err(_) => true,
        }
    }

    /// `b"\r\n"` if the first `\n` of the original is preceded by `\r`,
    /// else `b"\n"`. Computed on first use.
    pub fn eol(&self) -> &'static [u8] {
        self.eol.get_or_init(|| {
            let data = self.text.orig_bytes();
            let index = self.text.line_index();
            // Sample `scanned` before asking, so a miss means "no newline in
            // the first `scanned` bytes"; scan only the rest (nothing at all
            // once the index is complete, e.g. a giant single-line file).
            let scanned = index.scanned() as usize;
            let first = index
                .newline_pos(data, 0)
                .map(|p| p as usize)
                .or_else(|| memchr::memchr(b'\n', &data[scanned..]).map(|p| scanned + p));
            match first {
                Some(p) if p > 0 && data[p - 1] == b'\r' => b"\r\n",
                _ => b"\n",
            }
        })
    }
}

/// Append `p` to `v`, extending the last piece when contiguous.
fn push_merged(v: &mut Vec<Piece>, p: Piece) {
    if let Some(last) = v.last_mut() {
        if last.src == p.src && last.start + last.len == p.start {
            last.len += p.len;
            return;
        }
    }
    v.push(p);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::text::LineLookup;
    use std::time::{Duration, Instant};

    fn line_starts(naive: &[u8]) -> Vec<u64> {
        let mut v = vec![0u64];
        v.extend(
            naive
                .iter()
                .enumerate()
                .filter(|(_, &b)| b == b'\n')
                .map(|(i, _)| i as u64 + 1),
        );
        v
    }

    /// Full equality of bytes and line queries against the naive buffer.
    fn check(doc: &Document, naive: &[u8]) {
        let t = doc.text();
        assert_eq!(t.len(), naive.len() as u64);
        assert_eq!(t.is_empty(), naive.is_empty());
        let mut out = Vec::new();
        t.read(0..t.len(), &mut out);
        assert_eq!(out, naive);
        let starts = line_starts(naive);
        assert_eq!(t.line_count(), Some(starts.len() as u64));
        for (l, &s) in starts.iter().enumerate() {
            assert_eq!(t.offset_of_line(l as u64), LineLookup::Found(s), "line {l}");
            assert_eq!(t.line_of_offset(s), Some(l as u64), "off {s}");
        }
        assert_eq!(t.offset_of_line(starts.len() as u64), LineLookup::PastEnd);
        assert_eq!(t.line_of_offset(t.len()), Some(starts.len() as u64 - 1));
    }

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn below(&mut self, n: u64) -> u64 {
            if n == 0 {
                0
            } else {
                self.next() % n
            }
        }
    }

    fn start_text(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut i = 0usize;
        while out.len() < len {
            let n = (i * 31) % 57;
            out.extend((0..n).map(|j| b'a' + ((i + j) % 26) as u8));
            if i.is_multiple_of(4) {
                out.push(b'\r');
            }
            out.push(b'\n');
            i += 1;
        }
        out.truncate(len);
        out
    }

    #[test]
    fn random_edits_match_naive() {
        let orig = start_text(10 * 1024);
        let mut doc = Document::from_bytes(orig.clone());
        let mut naive = orig.clone();
        // Model of the undo stack: content before each step.
        let mut undo: Vec<Vec<u8>> = Vec::new();
        let mut redo: Vec<Vec<u8>> = Vec::new();
        let mut typing_end: Option<u64> = None;
        let mut rng = Lcg(12345);
        let alphabet = b"ab xyz\n\r\xc3\xa9";
        for _ in 0..2000 {
            let len = naive.len() as u64;
            match rng.below(10) {
                0..=2 => {
                    // Typing at the end of the previous insert sometimes.
                    let at = match typing_end {
                        Some(e) if rng.below(2) == 0 => e,
                        _ => rng.below(len + 1),
                    };
                    let n = if rng.below(2) == 0 {
                        1
                    } else {
                        1 + rng.below(20)
                    };
                    let bytes: Vec<u8> = (0..n)
                        .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
                        .collect();
                    let typing = bytes.len() == 1 && bytes[0] != b'\n';
                    if !(typing && typing_end == Some(at)) {
                        undo.push(naive.clone());
                    }
                    redo.clear();
                    doc.insert(at, &bytes);
                    naive.splice(at as usize..at as usize, bytes.iter().copied());
                    typing_end = typing.then_some(at + 1);
                }
                3..=4 => {
                    let a = rng.below(len + 1);
                    let b = (a + rng.below(30)).min(len);
                    if a < b {
                        undo.push(naive.clone());
                        redo.clear();
                        typing_end = None;
                    }
                    doc.delete(a..b);
                    naive.drain(a as usize..b as usize);
                }
                5 => {
                    let a = rng.below(len + 1);
                    let b = (a + rng.below(30)).min(len);
                    let n = rng.below(10);
                    let bytes: Vec<u8> = (0..n)
                        .map(|_| alphabet[rng.below(alphabet.len() as u64) as usize])
                        .collect();
                    if a < b || !bytes.is_empty() {
                        undo.push(naive.clone());
                        redo.clear();
                        typing_end = None;
                    }
                    doc.replace(a..b, &bytes);
                    naive.splice(a as usize..b as usize, bytes.iter().copied());
                }
                6..=7 => {
                    let r = doc.undo();
                    assert_eq!(r.is_some(), !undo.is_empty());
                    if let Some(prev) = undo.pop() {
                        redo.push(std::mem::replace(&mut naive, prev));
                    }
                    typing_end = None;
                }
                _ => {
                    let r = doc.redo();
                    assert_eq!(r.is_some(), !redo.is_empty());
                    if let Some(next) = redo.pop() {
                        undo.push(std::mem::replace(&mut naive, next));
                    }
                    typing_end = None;
                }
            }
            check(&doc, &naive);
        }
        while doc.undo().is_some() {}
        check(&doc, &orig);
        assert!(!doc.is_dirty());
    }

    #[test]
    fn coalesces_typing() {
        let mut doc = Document::empty();
        for (i, c) in b"hello".iter().enumerate() {
            doc.insert(i as u64, &[*c]);
        }
        check(&doc, b"hello");
        assert_eq!(doc.undo(), Some(0));
        check(&doc, b"");
        assert_eq!(doc.undo(), None);
        assert_eq!(doc.redo(), Some(5));
        check(&doc, b"hello");

        let mut doc = Document::empty();
        for (i, c) in b"a\nb".iter().enumerate() {
            doc.insert(i as u64, &[*c]);
        }
        check(&doc, b"a\nb");
        doc.undo();
        check(&doc, b"a\n");
        doc.undo();
        check(&doc, b"a");
        doc.undo();
        check(&doc, b"");
    }

    #[test]
    fn dirty_tracking() {
        let mut doc = Document::from_bytes(b"abc".to_vec());
        assert!(!doc.is_dirty());
        doc.insert(3, b"d");
        assert!(doc.is_dirty());
        doc.undo();
        assert!(!doc.is_dirty());

        doc.insert(0, b"x");
        let v = doc.version();
        let stamp = FileStamp {
            len: 4,
            modified: std::time::SystemTime::now(),
        };
        doc.mark_saved(v, PathBuf::from("/tmp/x"), stamp);
        assert!(!doc.is_dirty());
        assert_eq!(doc.path(), Some(Path::new("/tmp/x")));
        assert_eq!(doc.stamp(), Some(stamp));
        doc.insert(1, b"y");
        assert!(doc.is_dirty());
        doc.undo();
        assert!(!doc.is_dirty());

        // Saved version is stale: an edit happened during the save.
        let v = doc.version();
        doc.insert(0, b"z");
        doc.mark_saved(v, PathBuf::from("/tmp/x"), stamp);
        assert!(doc.is_dirty());
        assert!(doc.version() > v);
    }

    #[test]
    fn empty_file() {
        let mut doc = Document::from_bytes(vec![]);
        let t = doc.text();
        assert_eq!(t.len(), 0);
        assert!(t.is_empty());
        assert_eq!(t.line_count(), Some(1));
        assert_eq!(t.offset_of_line(0), LineLookup::Found(0));
        assert_eq!(t.offset_of_line(1), LineLookup::PastEnd);
        assert_eq!(t.line_of_offset(0), Some(0));
        doc.insert(0, b"hi\n");
        check(&doc, b"hi\n");
        assert_eq!(doc.eol(), b"\n");
    }

    #[test]
    fn trailing_newline() {
        let doc = Document::from_bytes(b"a\nb\n".to_vec());
        assert_eq!(doc.text().line_count(), Some(3));
        assert_eq!(doc.text().offset_of_line(2), LineLookup::Found(4));
        check(&doc, b"a\nb\n");
        let doc = Document::from_bytes(b"a\nb".to_vec());
        assert_eq!(doc.text().line_count(), Some(2));
        check(&doc, b"a\nb");
    }

    #[test]
    fn crlf_eol() {
        assert_eq!(Document::from_bytes(b"a\r\nb".to_vec()).eol(), b"\r\n");
        assert_eq!(Document::from_bytes(b"a\nb\r\n".to_vec()).eol(), b"\n");
        assert_eq!(Document::from_bytes(b"\r\n".to_vec()).eol(), b"\r\n");
        assert_eq!(Document::from_bytes(b"\n".to_vec()).eol(), b"\n");
    }

    #[test]
    fn eol_without_newline_and_typed_crlf() {
        assert_eq!(Document::from_bytes(b"abc".to_vec()).eol(), b"\n");
        assert_eq!(Document::empty().eol(), b"\n");
        // Only the original decides.
        let mut d = Document::from_bytes(b"x".to_vec());
        d.insert(1, b"\r\n");
        assert_eq!(d.eol(), b"\n");
    }

    #[test]
    fn snapshot_read_on_other_thread_while_editing() {
        let orig = start_text(64 * 1024);
        let mut doc = Document::from_bytes(orig.clone());
        doc.insert(100, &vec![b'q'; 3 << 20]);
        let snap = doc.text().clone();
        let mut expect = orig.clone();
        expect.splice(100..100, std::iter::repeat_n(b'q', 3 << 20));
        let h = std::thread::spawn(move || {
            for _ in 0..20 {
                let mut out = Vec::new();
                snap.read(0..snap.len(), &mut out);
                assert!(out == expect);
            }
        });
        for i in 0..2000u64 {
            doc.insert(i % 500, b"k");
        }
        h.join().unwrap();
    }

    #[test]
    fn snapshot_survives_edits() {
        let orig = start_text(4096);
        let mut doc = Document::from_bytes(orig.clone());
        let snap = doc.text().clone();
        let mut rng = Lcg(7);
        for i in 0..100 {
            let len = doc.text().len();
            if i % 3 == 0 {
                let a = rng.below(len);
                doc.delete(a..(a + 5).min(len));
            } else {
                doc.insert(rng.below(len + 1), b"new\nstuff");
            }
        }
        let mut out = Vec::new();
        snap.read(0..snap.len(), &mut out);
        assert_eq!(out, orig);
        let starts = line_starts(&orig);
        assert_eq!(snap.line_count(), Some(starts.len() as u64));
        assert_eq!(snap.offset_of_line(10), LineLookup::Found(starts[10]));
    }

    fn big_text(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 128);
        let mut i = 0usize;
        while out.len() < len {
            let n = (i * 7919) % 120;
            out.extend((0..n).map(|j| b'a' + ((i + j) % 26) as u8));
            out.push(b'\n');
            i += 1;
        }
        out.truncate(len);
        out
    }

    fn wait_indexed(doc: &Document) {
        let t0 = Instant::now();
        while doc.text().index_progress() < 1.0 {
            assert!(t0.elapsed() < Duration::from_secs(120), "index timeout");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn pending_while_indexing() {
        let data = big_text(50 << 20);
        let mut f = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut f, &data).unwrap();
        let mut doc = Document::open(f.path()).unwrap();
        assert_eq!(doc.path(), Some(f.path()));
        assert_eq!(doc.stamp().unwrap().len, data.len() as u64);
        let mut out = Vec::new();
        doc.text().read(0..100, &mut out);
        assert_eq!(out, &data[..100]);
        let starts = line_starts(&data);
        let total = starts.len() as u64 - 1;
        match doc.text().line_of_offset(data.len() as u64) {
            None => {}
            Some(n) => assert_eq!(n, total),
        }
        // Edit while the index may still be building.
        doc.insert(0, b"x\ny\n");
        let mut naive_starts: Vec<u64> = vec![0, 2, 4];
        naive_starts.extend(starts[1..].iter().map(|s| s + 4));
        wait_indexed(&doc);
        let t = doc.text();
        assert_eq!(t.line_of_offset(t.len()), Some(total + 2));
        assert_eq!(t.line_count(), Some(naive_starts.len() as u64));
        for l in (0..naive_starts.len()).step_by(997) {
            let s = naive_starts[l];
            assert_eq!(t.offset_of_line(l as u64), LineLookup::Found(s));
            assert_eq!(t.line_of_offset(s), Some(l as u64));
        }
        let last = naive_starts.len() - 1;
        assert_eq!(
            t.offset_of_line(last as u64),
            LineLookup::Found(naive_starts[last])
        );
        assert_eq!(t.offset_of_line(last as u64 + 1), LineLookup::PastEnd);
    }

    #[test]
    fn orig_changed_detects_in_place_rewrite_only() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        std::fs::write(&a, b"AAAA\nBBBB\n").unwrap();
        let mut doc = Document::open(&a).unwrap();
        doc.insert(0, b"mine:");
        assert!(!doc.orig_changed());
        // Replaced by rename (new inode): the mapping is intact.
        let tmp = dir.path().join("t");
        std::fs::write(&tmp, b"other\n").unwrap();
        std::fs::rename(&tmp, &a).unwrap();
        assert!(!doc.orig_changed());

        // Rewritten in place (truncate + write, same inode).
        let b = dir.path().join("b.txt");
        std::fs::write(&b, b"AAAA\nBBBB\n").unwrap();
        let doc = Document::open(&b).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&b, b"xxxx\nyyyy\n").unwrap();
        assert!(doc.orig_changed());
        // Even once moved away (e.g. after Save As elsewhere).
        std::fs::rename(&b, dir.path().join("moved")).unwrap();
        assert!(doc.orig_changed());
        assert!(!Document::from_bytes(b"x".to_vec()).orig_changed());
    }

    #[test]
    fn open_zero_byte_file() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let mut doc = Document::open(f.path()).unwrap();
        assert_eq!(doc.text().len(), 0);
        assert_eq!(doc.text().line_count(), Some(1));
        assert_eq!(doc.stamp().unwrap().len, 0);
        doc.insert(0, b"a");
        check(&doc, b"a");
    }
}
