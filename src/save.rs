//! Atomic save and change detection.
//!
//! A save streams a `Text` snapshot into a temp file next to the target,
//! fsyncs it and renames it over the target. The document's pieces keep
//! pointing at the old mapping, which stays readable after the rename, so
//! undo history survives the save.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::SystemTime;

use crate::text::document::Document;
use crate::text::text::Text;

/// Size of the write buffer; small chunks (add pieces) are batched up to this.
const BUF: usize = 1 << 20;
/// Large zero-copy writes are split into slices this big so `written`
/// advances smoothly (one 1 GB original piece is otherwise one write call).
const WRITE_SLICE: usize = 8 << 20;
/// Symlink hops followed before giving up (like the kernel's ELOOP limit).
const MAX_LINKS: usize = 40;

/// Size and modification time of a file, used to detect outside changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: SystemTime,
}

pub fn stamp_of(path: &Path) -> io::Result<FileStamp> {
    let m = std::fs::metadata(path)?;
    Ok(FileStamp {
        len: m.len(),
        modified: m.modified()?,
    })
}

/// Follows symlinks (also dangling ones, so the link's target gets created)
/// and returns the real file to replace; a non-link path is returned as is.
pub fn resolve_target(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => match std::fs::read_link(&cur) {
                Ok(dest) => {
                    cur = match cur.parent() {
                        Some(dir) if dest.is_relative() => dir.join(dest),
                        _ => dest,
                    };
                }
                Err(_) => break,
            },
            _ => break,
        }
    }
    cur
}

/// True if the file is missing or its size or mtime differ from `expected`.
pub fn changed_on_disk(path: &Path, expected: FileStamp) -> bool {
    stamp_of(path).map_or(true, |s| s != expected)
}

/// Temp file path `.<name>.jafte-<pid>.tmp` in `target`'s directory; `n > 0`
/// adds `-<n>` (used when that name is taken, e.g. by a concurrent save).
fn temp_path(target: &Path, n: u32) -> PathBuf {
    let name = target
        .file_name()
        .map_or_else(|| "untitled".into(), |n| n.to_string_lossy().into_owned());
    let pid = std::process::id();
    let tmp = if n == 0 {
        format!(".{name}.jafte-{pid}.tmp")
    } else {
        format!(".{name}.jafte-{pid}-{n}.tmp")
    };
    match target.parent() {
        Some(dir) => dir.join(tmp),
        None => PathBuf::from(tmp),
    }
}

/// Creates a fresh temp file with `O_EXCL`: never reuses (or follows a
/// symlink at) an existing path, so two saves can't share one temp file.
fn create_temp(target: &Path) -> io::Result<(PathBuf, File)> {
    for n in 0..1000 {
        let tmp = temp_path(target, n);
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free temp file name",
    ))
}

/// Writes `text` into a temp file next to the (symlink-resolved) target,
/// fsyncs and renames it over the target. On error the temp file is removed
/// and the target is untouched. `written` counts bytes written so far.
pub fn write_atomically(text: &Text, path: &Path, written: &AtomicU64) -> io::Result<FileStamp> {
    let target = resolve_target(path);
    refuse_read_only(&target)?;
    let (tmp, file) = create_temp(&target)?;
    match write_and_rename(text, &target, &tmp, file, written) {
        Ok(stamp) => Ok(stamp),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// The rename would replace an existing file the user can't write (e.g.
/// `chmod 444`), silently bypassing its write protection: refuse instead.
/// Opening for writing (no truncation, nothing written) asks the kernel, so
/// ownership, ACLs and the immutable flag all count.
fn refuse_read_only(target: &Path) -> io::Result<()> {
    match std::fs::metadata(target) {
        Ok(m) if m.is_file() => match OpenOptions::new().write(true).open(target) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the file is read-only (use Save As to write a copy)",
            )),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

fn write_and_rename(
    text: &Text,
    target: &Path,
    tmp: &Path,
    file: File,
    written: &AtomicU64,
) -> io::Result<FileStamp> {
    if let Ok(meta) = std::fs::metadata(target) {
        file.set_permissions(meta.permissions())?;
    }
    let len = text.len();
    let mut buf: Vec<u8> = Vec::with_capacity(BUF);
    let mut out = &file;
    let mut done = 0u64;
    let flush = |buf: &mut Vec<u8>, done: &mut u64| -> io::Result<()> {
        if !buf.is_empty() {
            (&file).write_all(buf)?;
            *done += buf.len() as u64;
            written.store(*done, Ordering::Relaxed);
            buf.clear();
        }
        Ok(())
    };
    // Add-buffer chunks arrive with the add lock held (typing needs it), so
    // they are only copied into `buf`; when `buf` fills, the scan stops,
    // `buf` is written with no lock held, and the scan resumes. Original
    // (mmap) chunks hold no lock and big ones are written straight through.
    // The callback must not call back into `text`.
    let orig = text.orig_bytes().as_ptr_range();
    let mut pos = 0u64;
    while pos < len {
        let mut res: io::Result<()> = Ok(());
        text.for_each_chunk(pos..len, |off, chunk| {
            if !orig.contains(&chunk.as_ptr()) {
                let take = chunk.len().min(BUF - buf.len());
                buf.extend_from_slice(&chunk[..take]);
                pos = off + take as u64;
                return if buf.len() >= BUF {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                };
            }
            let r = (|| {
                if buf.len() + chunk.len() <= BUF {
                    buf.extend_from_slice(chunk);
                    return Ok(());
                }
                flush(&mut buf, &mut done)?;
                if chunk.len() < BUF {
                    buf.extend_from_slice(chunk);
                    return Ok(());
                }
                for part in chunk.chunks(WRITE_SLICE) {
                    out.write_all(part)?;
                    done += part.len() as u64;
                    written.store(done, Ordering::Relaxed);
                }
                Ok(())
            })();
            match r {
                Ok(()) => {
                    pos = off + chunk.len() as u64;
                    ControlFlow::Continue(())
                }
                Err(e) => {
                    res = Err(e);
                    ControlFlow::Break(())
                }
            }
        });
        res?;
        if buf.len() >= BUF {
            flush(&mut buf, &mut done)?;
        } else if pos < len {
            // The scan ended early without filling `buf`: the text is
            // shorter than it claims. Bail out instead of looping.
            break;
        }
    }
    flush(&mut buf, &mut done)?;
    if done != len {
        return Err(io::Error::other("text changed size while saving"));
    }
    file.sync_all()?;
    let meta = file.metadata()?;
    drop(file);
    std::fs::rename(tmp, target)?;
    // Persist the rename itself (best effort: the data is already synced).
    if let Some(dir) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
    }
    written.store(done, Ordering::Relaxed);
    Ok(FileStamp {
        len: meta.len(),
        modified: meta.modified()?,
    })
}

type Outcome = Result<FileStamp, (io::ErrorKind, String)>;

/// A save running on a background thread over a snapshot of the document.
pub struct SaveJob {
    pub written: Arc<AtomicU64>,
    pub total: u64,
    pub version: u64,
    pub path: PathBuf,
    rx: mpsc::Receiver<io::Result<FileStamp>>,
    done: OnceLock<Outcome>,
}

impl SaveJob {
    pub fn spawn(doc: &Document, path: PathBuf) -> SaveJob {
        let text = doc.text().clone();
        let written = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel();
        let (w, p) = (written.clone(), path.clone());
        std::thread::Builder::new()
            .name("jafte-save".into())
            .spawn(move || {
                let _ = tx.send(write_atomically(&text, &p, &w));
            })
            .expect("spawn save thread");
        SaveJob {
            written,
            total: doc.text().len(),
            version: doc.version(),
            path,
            rx,
            done: OnceLock::new(),
        }
    }

    /// `None` while running; afterwards the result on every call.
    pub fn poll(&self) -> Option<io::Result<FileStamp>> {
        if self.done.get().is_none() {
            let out = match self.rx.try_recv() {
                Ok(r) => r.map_err(|e| (e.kind(), e.to_string())),
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err((io::ErrorKind::Other, "save thread panicked".into()))
                }
            };
            let _ = self.done.set(out);
        }
        Some(match self.done.get()? {
            Ok(s) => Ok(*s),
            Err((kind, msg)) => Err(io::Error::new(*kind, msg.clone())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::document::Document;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    fn save_doc(doc: &Document, path: &Path) -> io::Result<FileStamp> {
        write_atomically(doc.text(), path, &AtomicU64::new(0))
    }

    fn wait(job: &SaveJob) -> io::Result<FileStamp> {
        let t = Instant::now();
        loop {
            if let Some(r) = job.poll() {
                return r;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "save timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn no_temp_files(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".tmp"))
    }

    #[test]
    fn roundtrip_exact() {
        let dir = tempfile::tempdir().unwrap();
        let cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"a".to_vec(),
            b"a\n".to_vec(),
            b"a\r\nb\r\n".to_vec(),
            [&[0xEF, 0xBB, 0xBF][..], b"bom\n", &[0xFF, 0xFE], b"x\xFF\n"].concat(),
        ];
        for (i, bytes) in cases.iter().enumerate() {
            let p = dir.path().join(format!("f{i}"));
            std::fs::write(&p, bytes).unwrap();
            let doc = Document::open(&p).unwrap();
            let st = save_doc(&doc, &p).unwrap();
            assert_eq!(&std::fs::read(&p).unwrap(), bytes, "case {i}");
            assert_eq!(st, stamp_of(&p).unwrap());
            assert_eq!(st.len, bytes.len() as u64);
        }
        assert!(no_temp_files(dir.path()));
    }

    #[test]
    fn edit_then_save() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("big.csv");
        let mut naive = Vec::new();
        let mut i = 0u64;
        while naive.len() < 5 << 20 {
            naive.extend_from_slice(format!("{i},name{i},{}\n", i * 7919 % 1000).as_bytes());
            i += 1;
        }
        std::fs::write(&p, &naive).unwrap();
        let original = naive.clone();
        let mut doc = Document::open(&p).unwrap();
        let before = doc.text().clone();
        // Replace one row in the middle.
        let mid = naive.len() / 2;
        let a = mid + memchr::memchr(b'\n', &naive[mid..]).unwrap() + 1;
        let b = a + memchr::memchr(b'\n', &naive[a..]).unwrap() + 1;
        let row = b"EDITED,row,\xC3\xA9\n";
        doc.replace(a as u64..b as u64, row);
        naive.splice(a..b, row.iter().copied());
        let written = AtomicU64::new(0);
        let st = write_atomically(doc.text(), &p, &written).unwrap();
        assert_eq!(written.load(Ordering::Relaxed), naive.len() as u64);
        assert_eq!(st.len, naive.len() as u64);
        assert_eq!(std::fs::read(&p).unwrap(), naive);
        let mut old = Vec::new();
        before.read(0..before.len(), &mut old);
        assert_eq!(old, original);
        // The current text (pieces into the old mapping) is still intact too.
        let mut cur = Vec::new();
        doc.text().read(0..doc.text().len(), &mut cur);
        assert_eq!(cur, naive);
    }

    #[test]
    fn undo_after_save() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("u.txt");
        let original = b"line one\nline two\nline three\n".to_vec();
        std::fs::write(&p, &original).unwrap();
        let mut doc = Document::open(&p).unwrap();
        doc.replace(5..8, b"ONE!");
        let st = save_doc(&doc, &p).unwrap();
        doc.mark_saved(doc.version(), p.clone(), st);
        assert!(!doc.is_dirty());
        assert_eq!(
            std::fs::read(&p).unwrap(),
            b"line ONE!\nline two\nline three\n"
        );
        doc.undo();
        assert!(doc.is_dirty());
        let st = save_doc(&doc, &p).unwrap();
        doc.mark_saved(doc.version(), p.clone(), st);
        assert_eq!(std::fs::read(&p).unwrap(), original);
        assert!(!doc.is_dirty());
    }

    #[test]
    fn keeps_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("perm.txt");
        std::fs::write(&p, b"hello\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mut doc = Document::open(&p).unwrap();
        doc.insert(0, b"x");
        save_doc(&doc, &p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o640);
        assert_eq!(std::fs::read(&p).unwrap(), b"xhello\n");
    }

    #[test]
    fn refuses_read_only_target() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ro.txt");
        std::fs::write(&p, b"protected\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
        let mut doc = Document::open(&p).unwrap();
        doc.insert(0, b"x");
        let e = save_doc(&doc, &p).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("read-only"), "{e}");
        assert_eq!(std::fs::read(&p).unwrap(), b"protected\n");
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o444);
        assert!(no_temp_files(dir.path()));
        // Save As to a new path still works.
        let q = dir.path().join("copy.txt");
        save_doc(&doc, &q).unwrap();
        assert_eq!(std::fs::read(&q).unwrap(), b"xprotected\n");
    }

    #[test]
    fn follows_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("real");
        std::fs::create_dir(&sub).unwrap();
        let target = sub.join("target.txt");
        std::fs::write(&target, b"abc\n").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink("real/target.txt", &link).unwrap();
        assert_eq!(resolve_target(&link), target);
        let missing = dir.path().join("nope.txt");
        assert_eq!(resolve_target(&missing), missing);

        let mut doc = Document::open(&link).unwrap();
        doc.insert(3, b"d");
        save_doc(&doc, &link).unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"abcd\n");
        assert!(no_temp_files(dir.path()) && no_temp_files(&sub));
    }

    #[test]
    fn failure_leaves_original() {
        let dir = tempfile::tempdir().unwrap();
        let ro = dir.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        let p = ro.join("f.txt");
        std::fs::write(&p, b"original\n").unwrap();
        let mut doc = Document::open(&p).unwrap();
        doc.insert(0, b"changed ");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = save_doc(&doc, &p);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"original\n");
        assert!(no_temp_files(&ro));
    }

    #[test]
    fn detects_external_change() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.txt");
        std::fs::write(&p, b"one\n").unwrap();
        let doc = Document::open(&p).unwrap();
        let st = doc.stamp().unwrap();
        assert!(!changed_on_disk(&p, st));
        // Replace via rename: truncating the mapped file in place could
        // SIGBUS the line-index thread still scanning it (accepted mmap limit).
        let other = dir.path().join("c.new");
        std::fs::write(&other, b"one two\n").unwrap();
        std::fs::rename(&other, &p).unwrap();
        assert!(changed_on_disk(&p, st));
        // Same length, different mtime.
        let st2 = stamp_of(&p).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(st2.modified + Duration::from_secs(5))
            .unwrap();
        assert!(changed_on_disk(&p, st2));
        std::fs::remove_file(&p).unwrap();
        assert!(changed_on_disk(&p, st2));
    }

    #[test]
    fn edits_during_save_stay_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("d.txt");
        let original = vec![b'x'; 8 << 20];
        std::fs::write(&p, &original).unwrap();
        let mut doc = Document::open(&p).unwrap();
        doc.insert(0, b"a");
        let job = SaveJob::spawn(&doc, p.clone());
        assert_eq!(job.total, original.len() as u64 + 1);
        assert_eq!(job.version, doc.version());
        assert_eq!(job.path, p);
        doc.insert(1, b"b");
        let st = wait(&job).unwrap();
        assert!(job.poll().is_some(), "result stays available");
        assert_eq!(job.written.load(Ordering::Relaxed), job.total);
        doc.mark_saved(job.version, job.path.clone(), st);
        assert!(doc.is_dirty());
        let on_disk = std::fs::read(&p).unwrap();
        assert_eq!(on_disk.len() as u64, job.total);
        assert_eq!(&on_disk[..2], b"ax");
        // A save of the current version cleans it.
        let job = SaveJob::spawn(&doc, p.clone());
        let st = wait(&job).unwrap();
        doc.mark_saved(job.version, job.path.clone(), st);
        assert!(!doc.is_dirty());
        assert_eq!(&std::fs::read(&p).unwrap()[..3], b"abx");
    }

    #[test]
    fn concurrent_saves_same_path_not_mixed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.txt");
        std::fs::write(&p, b"").unwrap();
        let a = Document::from_bytes(vec![b'a'; 16 << 20]);
        let b = Document::from_bytes(vec![b'b'; 4 << 20]);
        for _ in 0..5 {
            let ja = SaveJob::spawn(&a, p.clone());
            let jb = SaveJob::spawn(&b, p.clone());
            wait(&ja).unwrap();
            wait(&jb).unwrap();
            let got = std::fs::read(&p).unwrap();
            let all_a = got.len() == 16 << 20 && got.iter().all(|&c| c == b'a');
            let all_b = got.len() == 4 << 20 && got.iter().all(|&c| c == b'b');
            assert!(all_a || all_b, "mixed file of len {}", got.len());
        }
        assert!(no_temp_files(dir.path()));
    }

    #[test]
    fn stale_temp_symlink_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.txt");
        std::fs::write(&p, b"old\n").unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"keep me\n").unwrap();
        std::os::unix::fs::symlink(&victim, temp_path(&p, 0)).unwrap();
        let mut doc = Document::open(&p).unwrap();
        doc.insert(0, b"new ");
        save_doc(&doc, &p).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"new old\n");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me\n");
    }

    /// Mixed orig/add pieces of many sizes around the 1 MiB buffer and the
    /// 1 MiB add-piece cap, including multi-MiB pastes, saved byte-exact.
    #[test]
    fn mixed_pieces_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("mix.bin");
        let mut naive: Vec<u8> = (0..(6u32 << 20)).map(|i| (i * 31 + i / 7) as u8).collect();
        std::fs::write(&p, &naive).unwrap();
        let mut doc = Document::open(&p).unwrap();
        let mut seed = 12345u64;
        let mut rnd = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n.max(1)
        };
        let sizes = [
            1u64,
            7,
            4096,
            (1 << 20) - 1,
            1 << 20,
            (1 << 20) + 1,
            3 << 20,
        ];
        for k in 0..40u64 {
            let len = naive.len() as u64;
            let at = rnd(len + 1);
            if k % 3 == 2 && len > 0 {
                let end = (at + rnd(2 << 20)).min(len);
                doc.delete(at..end);
                naive.drain(at as usize..end as usize);
            } else {
                let n = sizes[rnd(sizes.len() as u64) as usize] as usize;
                let ins: Vec<u8> = (0..n).map(|i| (i as u8) ^ (k as u8)).collect();
                doc.insert(at, &ins);
                naive.splice(at as usize..at as usize, ins);
            }
            if k % 8 == 7 {
                let w = AtomicU64::new(0);
                let st = write_atomically(doc.text(), &p, &w).unwrap();
                assert_eq!(w.load(Ordering::Relaxed), naive.len() as u64);
                assert_eq!(st.len, naive.len() as u64);
                assert!(std::fs::read(&p).unwrap() == naive, "mismatch at step {k}");
            }
        }
        assert!(no_temp_files(dir.path()));
    }
}
