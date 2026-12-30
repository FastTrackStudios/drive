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
//!
//! Several processes keep copies in one folder (the agent, and every
//! `drive` command run beside it). Each write takes `x.loro.lock` and looks
//! whether the copy is still as this writer left it ([`Stamp`]). When
//! another process wrote it since, a snapshot is merged with what is there,
//! never put over it, and an update is refused (its log is not the one the
//! update follows): the caller saves a snapshot instead. Without that, a
//! command run while the node could not be reached left the agent's later
//! edits unreadable, and they were gone at its next start.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use loro::{LoroDoc, VersionVector};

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

/// What tells one state of a copy on disk from another: its snapshot's and
/// its log's identity, size and time (`None`: no such file).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stamp {
    snapshot: Option<FileStamp>,
    log: Option<FileStamp>,
}

type FileStamp = (u64, u64, Option<std::time::SystemTime>);

impl Stamp {
    /// The copy at `path` as it is now. Taken before the copy is read, a
    /// change made while it is being read shows as one made after.
    pub fn of(path: &Path) -> Stamp {
        Stamp {
            snapshot: file_stamp(path),
            log: file_stamp(&log_path(path)),
        }
    }

    /// Whether there was a copy.
    pub fn is_there(&self) -> bool {
        self.snapshot.is_some()
    }
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let id = std::os::unix::fs::MetadataExt::ino(&md);
    #[cfg(not(unix))]
    let id = 0;
    Some((id, md.len(), md.modified().ok()))
}

/// Writes one copy: snapshots and the updates between them, in the order
/// asked. One writer per copy at a time in a process; other processes'
/// writers are kept apart by a lock (see the module).
pub struct Writer {
    path: PathBuf,
    /// The copy as this writer last read or wrote it.
    base: Stamp,
    /// The log's length after its last whole frame; `None` until this
    /// writer has written a snapshot (what it appends must follow one it
    /// knows), and again after an append failed.
    log_len: Option<u64>,
    snapshot_len: u64,
    appended: u64,
    updates: u64,
    /// The version the copy on disk has, while it has another process's
    /// changes that the caller's document may not.
    ahead: Option<VersionVector>,
}

impl Writer {
    /// A writer that knows nothing of what is at `path`: its first
    /// snapshot is merged with any copy there.
    pub fn new(path: PathBuf) -> Writer {
        Writer::after(path, Stamp::default())
    }

    /// A writer for a document that already holds the copy at `path` as it
    /// was at `base` ([`Stamp::of`], taken before that copy was read).
    pub fn after(path: PathBuf, base: Stamp) -> Writer {
        Writer {
            path,
            base,
            log_len: None,
            snapshot_len: 0,
            appended: 0,
            updates: 0,
            ahead: None,
        }
    }

    /// The copy this writes.
    pub fn path(&self) -> &Path {
        &self.path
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

    /// The version of the copy on disk, when it has changes of another
    /// process that the caller's document may lack: for it to [`import`],
    /// then say so with [`Writer::caught_up`]. Until then every snapshot is
    /// merged with the copy, so nothing there is ever written over.
    pub fn ahead(&self) -> Option<&VersionVector> {
        self.ahead.as_ref()
    }

    /// The caller's document has everything the copy on disk has.
    pub fn caught_up(&mut self) {
        self.ahead = None;
    }

    /// Replace the copy with a snapshot, whole or not at all, then empty
    /// the log. A copy another process wrote meanwhile is merged with it
    /// ([`Writer::ahead`]). One that cannot be read just now (too many open
    /// files, a failing disk) is an error, and stays: it may be the only
    /// place that has what is in it.
    pub fn snapshot(&mut self, bytes: &[u8]) -> io::Result<()> {
        let written = self.merge_or_replace(bytes);
        // Not written: the copy lacks what this snapshot held, so nothing
        // may be appended to it until a snapshot is.
        if written.is_err() {
            self.log_len = None;
        }
        written
    }

    fn merge_or_replace(&mut self, bytes: &[u8]) -> io::Result<()> {
        let _held = lock(&self.path)?;
        if self.ahead.is_some() || Stamp::of(&self.path) != self.base {
            if let Some((all, version)) = merge(&self.path, bytes)? {
                self.ahead = Some(version);
                return self.replace(&all);
            }
            set_aside(&self.path)?;
        }
        self.replace(bytes)
    }

    fn replace(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_whole(&self.path, bytes)?;
        match std::fs::remove_file(log_path(&self.path)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                // An old log stays: its updates are in the snapshot, but
                // what is appended now must not follow them. Truncate it.
                let f = OpenOptions::new().write(true).open(log_path(&self.path));
                if f.and_then(|f| f.set_len(0)).is_err() {
                    return Err(e);
                }
            }
        }
        self.log_len = Some(0);
        self.snapshot_len = bytes.len() as u64;
        self.appended = 0;
        self.updates = 0;
        self.base = Stamp::of(&self.path);
        Ok(())
    }

    /// Append one update after the last whole one. Refused before this
    /// writer's first snapshot, after a failed append until the next one
    /// (what a failed append half wrote is written over then), and when
    /// another process wrote the copy since.
    pub fn append(&mut self, update: &[u8]) -> io::Result<()> {
        let Some(at) = self.log_len else {
            return Err(io::Error::other("no snapshot written yet"));
        };
        let framed = frame(update)?;
        let _held = lock(&self.path)?;
        if Stamp::of(&self.path) != self.base {
            self.log_len = None;
            return Err(io::Error::other("another process wrote this copy"));
        }
        let written = (|| {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(log_path(&self.path))?;
            f.set_len(at)?;
            f.seek(SeekFrom::Start(at))?;
            f.write_all(&framed)?;
            f.sync_data()?;
            if at == 0 {
                sync_folder(&self.path)?;
            }
            Ok(())
        })();
        match written {
            Ok(()) => {
                self.log_len = Some(at + framed.len() as u64);
                self.appended += framed.len() as u64;
                self.updates += 1;
                self.base = Stamp::of(&self.path);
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

/// `ours` (a snapshot) with everything the copy at `path` has, as one
/// snapshot, and its version. `None`: there is no copy, or what it holds is
/// not a document, so `ours` is all there is.
fn merge(path: &Path, ours: &[u8]) -> io::Result<Option<(Vec<u8>, VersionVector)>> {
    let pieces = match read(path) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let doc = LoroDoc::new();
    if !import_pieces(&doc, &pieces) {
        return Ok(None);
    }
    doc.import(ours).map_err(io::Error::other)?;
    let all = doc
        .export(loro::ExportMode::Snapshot)
        .map_err(io::Error::other)?;
    Ok(Some((all, doc.oplog_vv())))
}

/// Take a copy that is not this document's out of the way, for a person to
/// look at.
pub fn put_aside(copy: &Path) -> io::Result<()> {
    let _held = lock(copy)?;
    set_aside(copy)
}

/// A copy that does not read, out of the way of the one that replaces it:
/// `x.loro.unreadable`, with the edits made since (its log), for a person
/// to look at. Never over an earlier one.
fn set_aside(copy: &Path) -> io::Result<()> {
    let log = log_path(copy);
    if !copy.exists() && !log.exists() {
        return Ok(());
    }
    let name = |n: u32| {
        let mut name = copy.file_name().unwrap_or_default().to_os_string();
        name.push(".unreadable");
        if n > 1 {
            name.push(format!(".{n}"));
        }
        copy.with_file_name(name)
    };
    let to = (1..)
        .map(name)
        .find(|to| !to.exists() && !log_path(to).exists())
        .unwrap_or_else(|| name(1));
    // The log first: when only that worked, the copy is still found here.
    for (from, to) in [(&log, log_path(&to)), (&copy.to_path_buf(), to.clone())] {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    tracing::warn!(copy = %copy.display(), to = %to.display(), "a document's copy did not read; it was set aside");
    Ok(())
}

/// An exclusive lock on a copy, across processes, held until dropped.
fn lock(copy: &Path) -> io::Result<std::fs::File> {
    let mut name = copy.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let path = copy.with_file_name(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match f.lock() {
        Ok(()) => Ok(f),
        // A file system without locks: as before there were any.
        Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(f),
        Err(e) => Err(e),
    }
}

/// The folder holding `path`, synced: a rename or a new file in it
/// survives a power cut.
fn sync_folder(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::File::open(d)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Write `path` whole or not at all: a temporary file of this write's own
/// (other apps on this machine may keep copies in the same folder),
/// synced, then renamed over it, on the disk before this returns.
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
        std::fs::rename(&tmp, path)?;
        sync_folder(path)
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

    /// What a half-done write left after the last whole update is not told
    /// from another process's: nothing follows it, and the next snapshot
    /// has everything.
    #[test]
    fn nothing_is_appended_after_a_half_written_update() {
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
        assert!(
            w.append(&doc.export(ExportMode::updates(&vv)).unwrap())
                .is_err()
        );
        assert!(w.wants_snapshot());
        w.snapshot(&doc.export(ExportMode::Snapshot).unwrap())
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

    /// The agent keeps a copy open; a `drive` command beside it reads the
    /// same copy, changes something and writes it back whole. Neither the
    /// agent's edits before nor those after are lost at its next start.
    #[test]
    fn two_processes_writing_one_copy_lose_nothing() {
        let t = tempfile::tempdir().unwrap();
        let (agent, path, mut agents) = saved(t.path(), 3);

        // The command starts: it reads the copy, and is told nothing of
        // what the agent saves next.
        let base = Stamp::of(&path);
        let command = LoroDoc::new();
        assert!(import(&command, &path));
        let vv = agent.oplog_vv();
        agent.get_map("held").insert("agent before", "x").unwrap();
        agent.commit();
        agents
            .append(&agent.export(ExportMode::updates(&vv)).unwrap())
            .unwrap();

        // It saves its own change.
        command.get_map("held").insert("command", "x").unwrap();
        command.commit();
        let mut commands = Writer::after(path.clone(), base);
        commands
            .snapshot(&command.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        assert!(
            commands.ahead().is_some(),
            "the copy had more than the command"
        );

        // The agent goes on: an update cannot follow another's snapshot, so
        // it is refused, and a snapshot is merged with what is there.
        let vv = agent.oplog_vv();
        agent.get_map("held").insert("agent after", "x").unwrap();
        agent.commit();
        assert!(
            agents
                .append(&agent.export(ExportMode::updates(&vv)).unwrap())
                .is_err()
        );
        assert!(agents.wants_snapshot());
        agents
            .snapshot(&agent.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        let vv = agent.oplog_vv();
        agent.get_map("held").insert("agent last", "x").unwrap();
        agent.commit();
        agents
            .append(&agent.export(ExportMode::updates(&vv)).unwrap())
            .unwrap();
        // Not told of the command's change yet, a compaction still keeps it.
        agents
            .snapshot(&agent.export(ExportMode::Snapshot).unwrap())
            .unwrap();

        let back = LoroDoc::new();
        assert!(import(&back, &path));
        for k in ["agent before", "command", "agent after", "agent last"] {
            assert!(back.get_map("held").get(k).is_some(), "{k} is gone");
        }
    }

    /// A copy that does not read is not the end of what it held: it is set
    /// aside, not written over.
    #[test]
    fn a_copy_that_does_not_read_is_set_aside() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("x.loro");
        let doc = LoroDoc::new();
        edit(&doc, 1);
        for n in 1..=2 {
            std::fs::write(&path, b"garbled").unwrap();
            std::fs::write(log_path(&path), b"its edits").unwrap();
            Writer::new(path.clone())
                .snapshot(&doc.export(ExportMode::Snapshot).unwrap())
                .unwrap();
            let aside = ["x.loro.unreadable", "x.loro.unreadable.2"][n - 1];
            let log = std::fs::read(log_path(&t.path().join(aside)));
            assert_eq!(log.unwrap(), b"its edits");
        }
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        same(&doc, &back);
        assert_eq!(
            std::fs::read(t.path().join("x.loro.unreadable")).unwrap(),
            b"garbled"
        );
    }

    /// A copy that cannot be read just now (a failing disk, too many open
    /// files) is not one that is damaged: it stays, with the edits only it
    /// has, and the save is tried again.
    #[test]
    fn a_copy_that_cannot_be_read_just_now_is_not_replaced() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("x.loro");
        let offline = LoroDoc::new();
        edit(&offline, 1);
        Writer::new(path.clone())
            .snapshot(&offline.export(ExportMode::Snapshot).unwrap())
            .unwrap();
        // Its log does not read: a folder is in its place.
        std::fs::create_dir(log_path(&path)).unwrap();
        let doc = LoroDoc::new();
        doc.get_map("held").insert("agent", 1).unwrap();
        doc.commit();
        let mut w = Writer::new(path.clone());
        let bytes = doc.export(ExportMode::Snapshot).unwrap();
        assert!(w.snapshot(&bytes).is_err());
        assert!(w.wants_snapshot());
        std::fs::remove_dir(log_path(&path)).unwrap();
        w.snapshot(&bytes).unwrap();
        let back = LoroDoc::new();
        assert!(import(&back, &path));
        assert!(back.get_map("held").get("agent").is_some());
        assert!(back.oplog_vv().includes_vv(&offline.oplog_vv()));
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
