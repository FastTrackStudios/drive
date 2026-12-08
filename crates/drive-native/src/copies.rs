//! This device's copy of a document, kept as changes (drive#218): a full
//! snapshot now and then, and between them the Loro updates made since,
//! appended to a log beside it. A save after a change writes the change,
//! not the whole document again (the space registry is tens of MB; a full
//! snapshot every 600 ms cost that much on disk and about twice it in
//! memory, each time).
//!
//! On disk, for a copy `x.loro`:
//! - `x.loro`: a Loro snapshot, always written whole (a temporary file of
//!   its own, synced, renamed over it), so it is never half there;
//! - `x.loro.log`: updates since that snapshot, each framed as
//!   `len: u32 LE | fnv1a64(bytes): u64 LE | bytes`. A frame cut short by
//!   a crash, or one whose checksum fails, ends the log: what is before it
//!   is read, it and anything after are ignored (and written over).
//!
//! The log is emptied after each snapshot is in place. A crash between the
//! two leaves a log whose updates the snapshot already has: importing them
//! again changes nothing.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use loro::LoroDoc;

/// The log of updates beside a copy.
pub fn log_path(copy: &Path) -> PathBuf {
    let mut name = copy.file_name().unwrap_or_default().to_os_string();
    name.push(".log");
    copy.with_file_name(name)
}

const HEADER: usize = 12;

/// FNV-1a, 64 bits: enough to tell a torn or garbled frame (nothing here
/// defends against anyone writing the file on purpose).
fn checksum(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn frame(update: &[u8]) -> io::Result<Vec<u8>> {
    let len = u32::try_from(update.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "an update over 4 GB"))?;
    let mut out = Vec::with_capacity(HEADER + update.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&checksum(update).to_le_bytes());
    out.extend_from_slice(update);
    Ok(out)
}

/// The whole frames at the start of `log`, and how many bytes they take.
pub fn frames(log: &[u8]) -> (Vec<&[u8]>, usize) {
    let mut out = Vec::new();
    let mut at = 0;
    while log.len() - at >= HEADER {
        let len = u32::from_le_bytes(log[at..at + 4].try_into().expect("4 bytes")) as usize;
        let sum = u64::from_le_bytes(log[at + 4..at + HEADER].try_into().expect("8 bytes"));
        let Some(body) = log.get(at + HEADER..at + HEADER + len) else {
            break;
        };
        if checksum(body) != sum {
            break;
        }
        out.push(body);
        at += HEADER + len;
    }
    (out, at)
}

/// A copy as it is kept: its snapshot, then each whole update after it.
/// `Err(NotFound)` when there is no snapshot.
pub fn read(copy: &Path) -> io::Result<Vec<Vec<u8>>> {
    let snapshot = std::fs::read(copy)?;
    let log = match std::fs::read(log_path(copy)) {
        Ok(l) => l,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut out = vec![snapshot];
    out.extend(frames(&log).0.into_iter().map(<[u8]>::to_vec));
    Ok(out)
}

/// Import a copy into `doc`: the snapshot, then each update. `false` when
/// there is none, or its snapshot does not read.
pub fn import(doc: &LoroDoc, copy: &Path) -> bool {
    let Ok(pieces) = read(copy) else { return false };
    import_pieces(doc, &pieces)
}

/// [`import`] of pieces already read ([`read`]).
pub fn import_pieces(doc: &LoroDoc, pieces: &[Vec<u8>]) -> bool {
    let mut pieces = pieces.iter();
    let Some(snapshot) = pieces.next() else {
        return false;
    };
    if doc.import(snapshot).is_err() {
        return false;
    }
    for update in pieces {
        // One that does not read is skipped; the rest still are.
        let _ = doc.import(update);
    }
    true
}

/// Whether the updates appended since the last snapshot are enough that
/// the next save should be a fresh snapshot (which also empties the log):
/// a quarter of the snapshot's size, at least 1 MiB, or 2,000 updates, so
/// loading never reads more than a little past the snapshot.
pub fn compaction_due(snapshot_len: u64, appended: u64, updates: u64) -> bool {
    appended > (snapshot_len / 4).max(1 << 20) || updates >= 2_000
}

/// Writes one copy: snapshots and the updates between them, in the order
/// asked. One writer per copy at a time.
pub struct Writer {
    path: PathBuf,
    /// The log's length after its last whole frame; `None` until this
    /// writer has written a snapshot (what it appends must follow one it
    /// knows), and again after an append failed.
    log_len: Option<u64>,
    snapshot_len: u64,
    appended: u64,
    updates: u64,
}

impl Writer {
    pub fn new(path: PathBuf) -> Writer {
        Writer {
            path,
            log_len: None,
            snapshot_len: 0,
            appended: 0,
            updates: 0,
        }
    }

    /// Whether the next save should be a snapshot: none written yet by
    /// this writer, an append failed since, or a compaction is due.
    pub fn wants_snapshot(&self) -> bool {
        self.log_len.is_none() || compaction_due(self.snapshot_len, self.appended, self.updates)
    }

    /// Bytes written to the log since the last snapshot.
    pub fn appended(&self) -> u64 {
        self.appended
    }

    /// Replace the copy with a snapshot, whole or not at all, then empty
    /// the log.
    pub fn snapshot(&mut self, bytes: &[u8]) -> io::Result<()> {
        // Not written: the copy lacks what this snapshot held, so nothing
        // may be appended to it until a snapshot is.
        if let Err(e) = write_whole(&self.path, bytes) {
            self.log_len = None;
            return Err(e);
        }
        match std::fs::remove_file(log_path(&self.path)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                // An old log stays: its updates are in the snapshot, but
                // what is appended now must not follow them. Truncate it.
                let f = OpenOptions::new().write(true).open(log_path(&self.path));
                if f.and_then(|f| f.set_len(0)).is_err() {
                    self.log_len = None;
                    return Err(e);
                }
            }
        }
        self.log_len = Some(0);
        self.snapshot_len = bytes.len() as u64;
        self.appended = 0;
        self.updates = 0;
        Ok(())
    }

    /// Append one update after the last whole one. Refused before this
    /// writer's first snapshot, and after a failed append until the next
    /// one (what a failed append half wrote is written over then).
    pub fn append(&mut self, update: &[u8]) -> io::Result<()> {
        let Some(at) = self.log_len else {
            return Err(io::Error::other("no snapshot written yet"));
        };
        let framed = frame(update)?;
        let written = (|| {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(log_path(&self.path))?;
            f.set_len(at)?;
            f.seek(SeekFrom::Start(at))?;
            f.write_all(&framed)?;
            f.sync_data()
        })();
        match written {
            Ok(()) => {
                self.log_len = Some(at + framed.len() as u64);
                self.appended += framed.len() as u64;
                self.updates += 1;
                Ok(())
            }
            // What follows must not be appended after a missing update:
            // the next save is a snapshot.
            Err(e) => {
                self.log_len = None;
                Err(e)
            }
        }
    }
}

/// Write `path` whole or not at all: a temporary file of this write's own
/// (other apps on this machine may keep copies in the same folder),
/// synced, then renamed over it.
pub fn write_whole(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(name);
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The log's bytes as they are (for tests and the measuring example).
pub fn read_log(copy: &Path) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    match std::fs::File::open(log_path(copy)) {
        Ok(mut f) => {
            f.read_to_end(&mut out)?;
            Ok(out)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(out),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro::{ExportMode, ToJson};

    fn edit(doc: &LoroDoc, i: u32) {
        doc.get_map("held")
            .insert(&format!("blob{i}"), format!("device{}", i % 7))
            .unwrap();
        doc.commit();
    }

    /// A doc saved as a snapshot and then `n` updates, as a saver does.
    fn saved(dir: &Path, n: u32) -> (LoroDoc, PathBuf, Writer) {
        let path = dir.join("home%2fx%3aspace.loro");
        let doc = LoroDoc::new();
        edit(&doc, 0);
        let mut w = Writer::new(path.clone());
        assert!(w.wants_snapshot());
        assert!(w.append(b"x").is_err(), "no append before a snapshot");
        w.snapshot(&doc.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        let mut vv = doc.oplog_vv();
        for i in 1..=n {
            edit(&doc, i);
            let update = doc.export(ExportMode::updates(&vv)).unwrap();
            vv = doc.oplog_vv();
            w.append(&update).unwrap();
        }
        (doc, path, w)
    }

    fn same(a: &LoroDoc, b: &LoroDoc) {
        assert_eq!(
            a.get_deep_value().to_json_value(),
            b.get_deep_value().to_json_value()
        );
        assert_eq!(a.oplog_vv(), b.oplog_vv());
    }

    #[test]
    fn a_reload_after_many_saves_is_the_document() {
        let t = tempfile::tempdir().unwrap();
        let (doc, path, w) = saved(t.path(), 50);
        assert!(w.appended() > 0);
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        same(&doc, &back);
        assert_eq!(read(&path).unwrap().len(), 51, "a snapshot and 50 updates");
    }

    #[test]
    fn a_torn_tail_is_ignored_and_written_over() {
        let t = tempfile::tempdir().unwrap();
        let (doc, path, _) = saved(t.path(), 10);
        let whole = read_log(&path).unwrap();
        // The process died part way through an eleventh append.
        let before = doc.oplog_vv();
        edit(&doc, 11);
        let eleventh = frame(&doc.export(ExportMode::updates(&before)).unwrap()).unwrap();
        for cut in [1, HEADER - 1, HEADER, HEADER + 3, eleventh.len() - 1] {
            let mut torn = whole.clone();
            torn.extend_from_slice(&eleventh[..cut]);
            std::fs::write(log_path(&path), &torn).unwrap();
            let back = LoroDoc::new();
            assert!(import(&back, &path), "cut at {cut}");
            assert_eq!(read(&path).unwrap().len(), 11, "cut at {cut}");
            assert!(back.get_map("held").get("blob10").is_some());
            assert!(back.get_map("held").get("blob11").is_none());
        }
        // A garbled frame ends the log too.
        let mut garbled = whole.clone();
        let n = garbled.len();
        garbled[n - 1] ^= 0xff;
        std::fs::write(log_path(&path), &garbled).unwrap();
        assert_eq!(read(&path).unwrap().len(), 10);

        // A writer after a crash starts with a snapshot, and its appends
        // are not lost behind the old torn tail.
        let mut torn = whole.clone();
        torn.extend_from_slice(&eleventh[..5]);
        std::fs::write(log_path(&path), &torn).unwrap();
        let reloaded = LoroDoc::new();
        assert!(import(&reloaded, &path));
        let mut w = Writer::new(path.clone());
        assert!(w.wants_snapshot());
        w.snapshot(&reloaded.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        let vv = reloaded.oplog_vv();
        edit(&reloaded, 12);
        w.append(&reloaded.export(ExportMode::updates(&vv)).unwrap())
            .unwrap();
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        same(&reloaded, &back);
    }

    #[test]
    fn an_append_that_fails_part_way_is_written_over() {
        let t = tempfile::tempdir().unwrap();
        let (doc, path, mut w) = saved(t.path(), 3);
        // Garbage after the last whole frame, as a half-done write leaves.
        let mut f = OpenOptions::new()
            .append(true)
            .open(log_path(&path))
            .unwrap();
        f.write_all(&[7; 40]).unwrap();
        drop(f);
        let vv = doc.oplog_vv();
        edit(&doc, 4);
        w.append(&doc.export(ExportMode::updates(&vv)).unwrap())
            .unwrap();
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        same(&doc, &back);
    }

    /// A snapshot that was not written leaves a copy without what it
    /// held: nothing is appended after that copy until a snapshot is
    /// (drive#273).
    #[test]
    fn nothing_is_appended_after_a_snapshot_that_failed() {
        let t = tempfile::tempdir().unwrap();
        let (doc, path, mut w) = saved(t.path(), 3);
        assert!(!w.wants_snapshot());
        // Something in the copy's place that a file cannot replace.
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("in the way"), b"x").unwrap();
        assert!(
            w.snapshot(&doc.export(ExportMode::Snapshot).unwrap())
                .is_err()
        );
        assert!(w.wants_snapshot());
        let vv = doc.oplog_vv();
        edit(&doc, 4);
        assert!(
            w.append(&doc.export(ExportMode::updates(&vv)).unwrap())
                .is_err(),
            "an append after the failed snapshot is refused"
        );
    }

    #[test]
    fn compaction_keeps_the_content_and_empties_the_log() {
        let t = tempfile::tempdir().unwrap();
        let (doc, path, mut w) = saved(t.path(), 30);
        assert!(!w.wants_snapshot());
        assert!(!read_log(&path).unwrap().is_empty());
        w.snapshot(&doc.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        assert!(!log_path(&path).exists(), "the log is emptied");
        assert_eq!(w.appended(), 0);
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        same(&doc, &back);
        // A snapshot left with an old log beside it (a crash between the
        // rename and the log's removal): the same document.
        let (doc, path, _) = saved(t.path(), 5);
        let log = read_log(&path).unwrap();
        write_whole(&path, &doc.export(ExportMode::Snapshot).unwrap()).unwrap();
        std::fs::write(log_path(&path), &log).unwrap();
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        same(&doc, &back);
    }

    #[test]
    fn compaction_comes_when_the_log_grows() {
        assert!(!compaction_due(100 << 20, 1 << 20, 10));
        assert!(compaction_due(100 << 20, 26 << 20, 10));
        assert!(!compaction_due(10, 1 << 19, 10), "at least 1 MiB");
        assert!(compaction_due(10, (1 << 20) + 1, 10));
        assert!(compaction_due(100 << 20, 10, 2_000));
    }
}
