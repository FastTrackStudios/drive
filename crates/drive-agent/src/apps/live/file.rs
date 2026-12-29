//! A file that is read while it arrives: of its full size from the start,
//! holes where nothing came yet, and beside it a map with a byte per chunk
//! that says what is here. Both are plain files in the app cache's `live`
//! folder, so an app sees what is here without asking.
//!
//! A chunk's byte is written after its bytes are, so a chunk said to be
//! here is. In the map 1 is "here", and 2 "here, and synced to the disk":
//! after a crash only the 2s are believed ([`believe_synced`]).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use drive_local::{CHUNK, chunks};

use super::plan::chunk_len;

const MISSING: u8 = 0;
const HERE: u8 = 1;
const SYNCED: u8 = 2;

pub struct LiveFile {
    pub path: PathBuf,
    pub map_path: PathBuf,
    pub size: u64,
    data: File,
    map: File,
    /// What the file's time stays at while it is written to: a reader that
    /// looks at it must not think it is another file.
    time: SystemTime,
    here: Vec<AtomicU8>,
    asked: Vec<AtomicBool>,
    missing: AtomicU64,
    came: tokio::sync::Notify,
    /// Checked whole and kept under its hash elsewhere: this name of it
    /// goes with the last reader.
    kept: AtomicBool,
}

/// The name of a live file: of what it is a copy (a content's hash, or a
/// file of a computer at a size and time).
pub fn id_of(what: &str) -> String {
    blake3::hash(what.as_bytes()).to_hex()[..40].to_string()
}

/// Whether a file in the `live` folder is one of ours.
fn is_ours(name: &str) -> bool {
    name.split('.').next().is_some_and(|id| {
        id.len() == 40
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

impl LiveFile {
    /// The live file `id` in `dir`, going on from what is here of it.
    /// `ext`: its extension, which some decoders look at.
    pub fn open(
        dir: &Path,
        id: &str,
        ext: &str,
        size: u64,
        mtime_ms: Option<i64>,
    ) -> io::Result<LiveFile> {
        std::fs::create_dir_all(dir)?;
        let ext: String = ext
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(12)
            .collect();
        let path = dir.join(if ext.is_empty() {
            id.to_string()
        } else {
            format!("{id}.{ext}")
        });
        let map_path = dir.join(format!("{id}.have"));
        let n = chunks(size) as usize;
        let open = |p: &Path| {
            File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(p)
        };
        let (data, map) = (open(&path)?, open(&map_path)?);
        let goes_on = data.metadata()?.len() == size && map.metadata()?.len() == n as u64;
        let mut had = vec![MISSING; n];
        if goes_on {
            read_at(&map, &mut had, 0)?;
        } else {
            // (The map first: a map must never speak of another file.)
            map.set_len(0)?;
            map.set_len(n as u64)?;
            data.set_len(0)?;
            data.set_len(size)?;
        }
        let time = mtime_ms
            .and_then(|ms| UNIX_EPOCH.checked_add(Duration::from_millis(u64::try_from(ms).ok()?)))
            .or_else(|| data.metadata().ok()?.modified().ok())
            .unwrap_or_else(SystemTime::now);
        let _ = data.set_modified(time);
        let missing = had.iter().filter(|b| **b == MISSING).count() as u64;
        Ok(LiveFile {
            path,
            map_path,
            size,
            data,
            map,
            time,
            here: had.into_iter().map(AtomicU8::new).collect(),
            asked: (0..n).map(|_| AtomicBool::new(false)).collect(),
            missing: AtomicU64::new(missing),
            came: tokio::sync::Notify::new(),
            kept: AtomicBool::new(false),
        })
    }

    pub fn has(&self, chunk: u32) -> bool {
        self.here
            .get(chunk as usize)
            .is_none_or(|b| b.load(Ordering::Acquire) != MISSING)
    }

    pub fn has_all(&self, a: u32, b: u32) -> bool {
        (a..b).all(|c| self.has(c))
    }

    pub fn whole(&self) -> bool {
        self.missing.load(Ordering::Acquire) == 0
    }

    /// Whether any of it is here.
    pub fn begun(&self) -> bool {
        self.missing.load(Ordering::Acquire) < self.here.len() as u64
    }

    /// Bytes not here yet.
    pub fn left(&self) -> u64 {
        (0..self.here.len() as u32)
            .filter(|c| !self.has(*c))
            .map(|c| chunk_len(self.size, c))
            .sum()
    }

    /// Neither here nor on its way.
    pub fn open_to_ask(&self, chunk: u32) -> bool {
        !self.has(chunk) && !self.asked[chunk as usize].load(Ordering::Acquire)
    }

    /// Chunks `a..b` are on their way until the answer is dropped.
    pub fn ask(self: &Arc<Self>, a: u32, b: u32) -> Asked {
        for c in a..b {
            self.asked[c as usize].store(true, Ordering::Release);
        }
        Asked {
            of: self.clone(),
            chunks: a..b,
        }
    }

    /// Write whole chunks from chunk `first` on (the file's last may be
    /// short). Returns the bytes that were not here before.
    pub fn put(&self, first: u32, bytes: &[u8]) -> io::Result<u64> {
        // (What is here already is never written again: it may be a file
        // of the cache by now, which this is another name of.)
        let fresh: Vec<(u32, &[u8])> = (first..)
            .zip(bytes.chunks(CHUNK as usize))
            .filter(|(c, _)| !self.has(*c))
            .collect();
        for (c, piece) in &fresh {
            if piece.len() as u64 != chunk_len(self.size, *c) {
                return Err(io::Error::other("a chunk of the wrong length"));
            }
            write_at(&self.data, piece, u64::from(*c) * CHUNK)?;
        }
        if !fresh.is_empty() {
            let _ = self.data.set_modified(self.time);
        }
        let mut new = 0;
        for (c, piece) in fresh {
            write_at(&self.map, &[HERE], u64::from(c))?;
            if self.here[c as usize].swap(HERE, Ordering::AcqRel) == MISSING {
                self.missing.fetch_sub(1, Ordering::AcqRel);
                new += piece.len() as u64;
            }
        }
        self.came.notify_waiters();
        Ok(new)
    }

    /// Wait until chunks `a..b` are here.
    pub async fn wait_for(&self, a: u32, b: u32) {
        loop {
            let more = self.came.notified();
            tokio::pin!(more);
            more.as_mut().enable();
            if self.has_all(a, b) {
                return;
            }
            more.await;
        }
    }

    /// Bring what came to the disk for good, so that it is believed after
    /// a crash.
    pub fn sync(&self) -> io::Result<()> {
        let fresh: Vec<usize> = (0..self.here.len())
            .filter(|c| self.here[*c].load(Ordering::Acquire) == HERE)
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        self.data.sync_data()?;
        for c in fresh {
            write_at(&self.map, &[SYNCED], c as u64)?;
            self.here[c].store(SYNCED, Ordering::Release);
        }
        Ok(())
    }

    /// What came is not the file it should be: none of it is here any more.
    pub fn forget(&self) -> io::Result<()> {
        for (c, b) in self.here.iter().enumerate() {
            write_at(&self.map, &[MISSING], c as u64)?;
            if b.swap(MISSING, Ordering::AcqRel) != MISSING {
                self.missing.fetch_add(1, Ordering::AcqRel);
            }
        }
        Ok(())
    }

    /// It is kept under its hash now.
    pub fn is_kept(&self) -> bool {
        self.kept.load(Ordering::Acquire)
    }

    pub fn set_kept(&self, kept: bool) {
        self.kept.store(kept, Ordering::Release);
    }
}

impl Drop for LiveFile {
    fn drop(&mut self) {
        if !self.is_kept() {
            return;
        }
        // Its bytes stay under their hash: only this name of them goes.
        for p in [&self.map_path, &self.path] {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// See [`LiveFile::ask`].
pub struct Asked {
    of: Arc<LiveFile>,
    chunks: std::ops::Range<u32>,
}

impl Drop for Asked {
    fn drop(&mut self) {
        for c in self.chunks.clone() {
            self.of.asked[c as usize].store(false, Ordering::Release);
        }
    }
}

/// When the agent starts: believe only what was synced, and let go of what
/// nobody read for `keep`.
pub fn believe_synced(dir: &Path, keep: Duration) {
    let Ok(all) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut old = std::collections::HashSet::new();
    let mut files = Vec::new();
    for f in all.flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if !is_ours(&name) || !f.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let id = name[..40].to_string();
        if name.ends_with(".have") {
            // (The map's time: the file's own is its source's.)
            let age = f
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok());
            if age.is_some_and(|a| a > keep) || only_synced(&f.path()).is_err() {
                old.insert(id.clone());
            }
        }
        files.push((id, f.path()));
    }
    let with_map: std::collections::HashSet<String> = files
        .iter()
        .filter(|(_, p)| p.extension().is_some_and(|e| e == "have"))
        .map(|(id, _)| id.clone())
        .collect();
    for (id, path) in files {
        if old.contains(&id) || !with_map.contains(&id) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Let go of the oldest unfinished files past `most` bytes, never one that
/// is `open`.
pub fn trim(dir: &Path, most: u64, open: &std::collections::HashSet<String>) {
    let mut all: Vec<(SystemTime, u64, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|f| {
            let name = f.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".have").filter(|id| is_ours(id))?;
            let map = std::fs::read(f.path()).ok()?;
            let here = map.iter().filter(|b| **b != MISSING).count() as u64;
            Some((
                f.metadata().ok()?.modified().ok()?,
                here * CHUNK,
                id.to_string(),
            ))
        })
        .collect();
    all.sort();
    let mut total: u64 = all.iter().map(|(_, n, _)| n).sum();
    for (_, n, id) in all {
        if total <= most {
            return;
        }
        if open.contains(&id) {
            continue;
        }
        remove(dir, &id);
        total -= n;
    }
}

/// Remove live file `id`: its map, then its bytes.
fn remove(dir: &Path, id: &str) {
    let _ = std::fs::remove_file(dir.join(format!("{id}.have")));
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        if name.split('.').next() == Some(id) && f.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// (files, bytes) that stand in the `live` folder.
pub fn stats(dir: &Path) -> (u64, u64) {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|f| f.path().extension().is_some_and(|e| e == "have"))
        .filter_map(|f| std::fs::read(f.path()).ok())
        .fold((0, 0), |(n, bytes), map| {
            let here = map.iter().filter(|b| **b != MISSING).count() as u64;
            (n + 1, bytes + here * CHUNK)
        })
}

fn only_synced(map: &Path) -> io::Result<()> {
    let bytes = std::fs::read(map)?;
    if !bytes.contains(&HERE) {
        return Ok(());
    }
    let f = File::options().write(true).open(map)?;
    let sure: Vec<u8> = bytes
        .iter()
        .map(|b| if *b == SYNCED { SYNCED } else { MISSING })
        .collect();
    write_at(&f, &sure, 0)
}

#[cfg(unix)]
fn write_at(f: &File, buf: &[u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, at)
}

#[cfg(unix)]
pub fn read_at(f: &File, buf: &mut [u8], at: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, at)
}

#[cfg(windows)]
fn write_at(f: &File, mut buf: &[u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, at)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        at += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub fn read_at(f: &File, mut buf: &mut [u8], mut at: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, at)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        at += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(dir: &Path, size: u64) -> LiveFile {
        LiveFile::open(dir, &id_of("a file"), "wav", size, Some(1_000_000)).unwrap()
    }

    #[test]
    fn chunks_come_in_any_order_and_the_map_says_which() {
        let d = tempfile::tempdir().unwrap();
        let size = 2 * CHUNK + 100;
        let f = open(d.path(), size);
        assert_eq!(std::fs::metadata(&f.path).unwrap().len(), size);
        assert!(f.path.extension().is_some_and(|e| e == "wav"));
        assert!(!f.begun() && !f.whole());
        assert_eq!(f.left(), size);

        assert_eq!(f.put(2, &[7; 100]).unwrap(), 100);
        assert_eq!(f.put(0, &vec![1; CHUNK as usize]).unwrap(), CHUNK);
        assert_eq!(
            f.put(0, &vec![1; CHUNK as usize]).unwrap(),
            0,
            "it was here"
        );
        assert_eq!(std::fs::read(&f.map_path).unwrap(), [1, 0, 1]);
        assert_eq!(f.left(), CHUNK);
        assert!(f.put(1, &[1; 10]).is_err(), "a short chunk in the middle");
        // Its time stays its source's.
        let t = std::fs::metadata(&f.path).unwrap().modified().unwrap();
        assert_eq!(t.duration_since(UNIX_EPOCH).unwrap().as_millis(), 1_000_000);

        f.put(1, &vec![2; CHUNK as usize]).unwrap();
        assert!(f.whole());
        let mut last = [0u8; 100];
        read_at(&f.data, &mut last, 2 * CHUNK).unwrap();
        assert_eq!(last, [7; 100]);
    }

    #[test]
    fn it_goes_on_from_what_was_synced() {
        let d = tempfile::tempdir().unwrap();
        let size = 3 * CHUNK;
        let piece = vec![5; CHUNK as usize];
        {
            let f = open(d.path(), size);
            f.put(0, &piece).unwrap();
            f.sync().unwrap();
            f.put(1, &piece).unwrap();
        }
        // The same agent: all that came is here.
        assert_eq!(open(d.path(), size).left(), CHUNK);
        // One that starts after a crash believes what was synced.
        believe_synced(d.path(), Duration::from_secs(3600));
        let f = open(d.path(), size);
        assert!(f.has(0) && !f.has(1) && !f.has(2));
        drop(f);
        // Another size under the same name: nothing of it is here.
        assert_eq!(open(d.path(), size + 1).left(), size + 1);
    }

    #[test]
    fn old_and_foreign_files() {
        let d = tempfile::tempdir().unwrap();
        let f = open(d.path(), CHUNK);
        let (path, map) = (f.path.clone(), f.map_path.clone());
        drop(f);
        let other = d.path().join("notes.txt");
        std::fs::write(&other, "not ours").unwrap();
        believe_synced(d.path(), Duration::from_secs(3600));
        assert!(path.exists() && map.exists());
        std::thread::sleep(Duration::from_millis(20));
        believe_synced(d.path(), Duration::ZERO);
        assert!(!path.exists() && !map.exists());
        assert!(other.exists(), "what is not ours stays");
    }

    #[test]
    fn past_its_share_the_oldest_goes_but_never_an_open_one() {
        let d = tempfile::tempdir().unwrap();
        let piece = vec![5; CHUNK as usize];
        let mut ids = Vec::new();
        for i in 0..3 {
            let id = id_of(&format!("file {i}"));
            let f = LiveFile::open(d.path(), &id, "wav", 2 * CHUNK, None).unwrap();
            f.put(0, &piece).unwrap();
            ids.push((id, f.path.clone()));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(stats(d.path()), (3, 3 * CHUNK));
        let open = [ids[0].0.clone()].into();
        trim(d.path(), 2 * CHUNK, &open);
        let there: Vec<bool> = ids.iter().map(|(_, p)| p.exists()).collect();
        assert_eq!(there, [true, false, true]);
        trim(d.path(), 2 * CHUNK, &open);
        assert_eq!(stats(d.path()), (2, 2 * CHUNK), "within its share now");
    }

    #[test]
    fn what_is_asked_for_is_free_again_when_it_does_not_come() {
        let d = tempfile::tempdir().unwrap();
        let f = Arc::new(open(d.path(), 2 * CHUNK));
        let asked = f.ask(0, 2);
        assert!(!f.open_to_ask(0) && !f.open_to_ask(1));
        drop(asked);
        assert!(f.open_to_ask(0));
        f.put(0, &vec![0; CHUNK as usize]).unwrap();
        assert!(!f.open_to_ask(0));
    }
}
