//! Files being written through the mount (docs/mount.md).
//!
//! A program's writes go to a scratch file on this disk. What it wrote
//! becomes the file's content when it closes the file: the bytes into this
//! device's cache, then the tree ([`Writing::publish`]). Until then the
//! scratch file is the only place that has them, so:
//!
//! - every program with a file open for writing has the *same* scratch file,
//!   as on any disk: two of them never undo one another's work;
//! - it is removed only when the tree that says so is on this disk;
//! - when it cannot be published (a full disk, a close nobody waited for)
//!   it stays and is tried again;
//! - what is left of one after a crash is found at the next start and put in
//!   the tree ([`Writing::recover`]).
//!
//! It knows which version of the file the writes were made from, and a
//! newer one that arrived meanwhile is kept beside
//! ([`drive_files::conflicts`]).

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use drive_files::tree::{self, Entry};
use drive_files::{conflicts, rescue};
use loro::TreeID;

use crate::agent::Agent;

/// An error number, as the system gives them to programs.
type Errno = i32;

/// How long after a file was published its scratch file stays, for the
/// saves of the tree that follow one another in a big copy to be one.
const TREE_SAVED_AFTER: Duration = Duration::from_secs(2);

/// How long until something that could not be published is tried again.
pub(crate) const AGAIN: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Every file being written.
pub(crate) struct Writing {
    agent: Arc<Agent>,
    dir: PathBuf,
    /// By file. A slot is locked while its scratch file is made, so making a
    /// copy of a big file holds up only who wants that file.
    slots: Mutex<HashMap<TreeID, Arc<Slot>>>,
    /// The version of each file each program here last opened: what it knows
    /// of when it writes the file whole later.
    read: Mutex<HashMap<TreeID, Read>>,
    /// Those that could not be published yet.
    late: Mutex<Vec<Arc<Scratch>>>,
    /// Held while this run is: another one's scratch files are not "left".
    only: Option<File>,
    /// Numbers the scratch files of this run.
    next: AtomicU64,
}

/// Which version of a file was opened last, by whom.
#[derive(Default)]
struct Read {
    last: String,
    /// By process: that a backup read a newer version does not mean the
    /// editor that saves next knows it.
    by: HashMap<u32, String>,
}

/// The process of a request's thread; `None` when the system does not say.
pub(crate) fn process(thread: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{thread}/status")).ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("Tgid:"))?;
    line.trim().parse().ok().filter(|p| *p != 0)
}

#[derive(Default)]
struct Slot(Mutex<Weak<Scratch>>);

/// What a scratch file starts with.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Start<'a> {
    /// The file's bytes, which are at this path.
    Copy(&'a Path),
    /// Nothing: the file has no content yet, and gets none until something
    /// is written (another computer may be writing it).
    Nothing,
    /// Nothing: the file is about to be written whole.
    Whole,
}

/// One file being written.
pub(crate) struct Scratch {
    path: PathBuf,
    file: File,
    now: Mutex<Now>,
    /// One publish at a time: an older one ending last would win.
    publishing: tokio::sync::Mutex<()>,
}

/// Where a scratch file stands.
#[derive(Debug, Default)]
struct Now {
    id: Option<TreeID>,
    /// The version of the file it was made from, then each one published
    /// from it (its hash; empty: none).
    base: String,
    /// Whether the file had content before anybody here wrote to it.
    had: bool,
    /// The version last opened here before this, for a program that reads a
    /// file, closes it, and later writes it whole.
    read: Option<String>,
    /// The program that has it open for writing (the last one of them).
    who: Option<u32>,
    /// Changes so far, how many of them are in the tree, and how many in the
    /// tree as it is on this disk.
    writes: u64,
    published: u64,
    on_disk: u64,
    /// A write that did not fit: the program was told, and what is here is
    /// not a whole version of the file until it writes that part again.
    failed: Option<Failed>,
    /// Removed or replaced here, by its name, while it was open.
    unlinked: bool,
}

#[derive(Clone, Copy, Debug)]
struct Failed {
    why: Errno,
    from: u64,
    to: u64,
}

impl Failed {
    /// What is still missing after `from..to` was written. (A hole in the
    /// middle of it: all of it, as before.)
    fn without(self, from: u64, to: u64) -> Option<Failed> {
        let mut f = self;
        if from <= f.from {
            f.from = f.from.max(to);
        }
        if to >= f.to {
            f.to = f.to.min(from);
        }
        (f.from < f.to).then_some(f)
    }
}

impl Now {
    fn is_ahead(&self) -> bool {
        self.writes != self.published
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // What is not in the tree on this disk is left for the next start.
        let now = lock(&self.now);
        if now.writes == now.on_disk {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Scratch {
    /// Whether it has bytes that are not in the tree yet.
    pub(crate) fn is_ahead(&self) -> bool {
        lock(&self.now).is_ahead()
    }

    /// Whether this is what file `e` has in it now: not once a newer
    /// version arrived from elsewhere and nothing was written here.
    pub(crate) fn shows(&self, e: &Entry) -> bool {
        let now = lock(&self.now);
        now.is_ahead() || now.base == e.hash
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn len(&self) -> Option<u64> {
        self.file.metadata().ok().map(|m| m.len())
    }

    /// Something is about to change, or just did. Counted on both sides of
    /// the change: a publish that copies the bytes while they are being
    /// written must not take them for published.
    fn touch(&self) {
        lock(&self.now).writes += 1;
    }

    /// All of `data` at `offset`, or an error: never a part without a word.
    pub(crate) fn write_at(&self, data: &[u8], offset: u64) -> Result<(), Errno> {
        self.touch();
        let done = self.file.write_all_at(data, offset);
        self.touch();
        self.wrote(offset, offset + data.len() as u64, done)
    }

    /// How a write from `from` to `to` went.
    fn wrote(&self, from: u64, to: u64, done: std::io::Result<()>) -> Result<(), Errno> {
        let mut now = lock(&self.now);
        match done {
            Ok(()) => {
                now.failed = now.failed.and_then(|f| f.without(from, to));
                Ok(())
            }
            Err(e) => {
                let why = errno(&e);
                let f = now.failed.unwrap_or(Failed { why, from, to });
                now.failed = Some(Failed {
                    why,
                    from: f.from.min(from),
                    to: f.to.max(to),
                });
                Err(why)
            }
        }
    }

    pub(crate) fn set_len(&self, len: u64) -> Result<(), Errno> {
        if len == 0 {
            // Written whole from here on. The program may have read it
            // before; it does not know of a version that came after that.
            let mut now = lock(&self.now);
            if now.writes == 0
                && let Some(read) = now.read.take()
            {
                now.base = read;
            }
        }
        self.touch();
        let done = self.file.set_len(len);
        self.touch();
        done.map_err(|e| errno(&e))?;
        // What did not fit is not in it any more.
        let mut now = lock(&self.now);
        now.failed = now.failed.filter(|f| f.from < len);
        Ok(())
    }

    /// A program read from it: it knows this version.
    pub(crate) fn was_read(&self) {
        lock(&self.now).read = None;
    }

    /// The bytes on this disk before this returns; the next start finds them
    /// there whatever happens.
    pub(crate) fn sync(&self) -> Result<(), Errno> {
        crate::pending::sync_file(&self.file)
            .and_then(|()| crate::pending::sync_dir(&self.path))
            .map_err(|e| errno(&e))
    }

    /// The file was removed by its name here.
    pub(crate) fn unlinked(&self) {
        lock(&self.now).unlinked = true;
    }

    /// The tree on this disk has the first `upto` changes.
    fn is_on_disk(&self, upto: u64) {
        let mut now = lock(&self.now);
        now.on_disk = now.on_disk.max(upto);
    }

    fn published(&self) -> u64 {
        lock(&self.now).published
    }
}

/// The number of an error; `EIO` for one the system did not number.
pub(crate) fn errno(e: &std::io::Error) -> Errno {
    e.raw_os_error().unwrap_or(libc::EIO)
}

/// The number behind the agent's words for an error.
fn errno_of(said: &str) -> Errno {
    for no in [libc::ENOSPC, libc::EDQUOT, libc::EROFS] {
        if said.contains(&format!("(os error {no})")) {
            return no;
        }
    }
    libc::EIO
}

impl Writing {
    pub(crate) fn new(agent: Arc<Agent>) -> Arc<Writing> {
        let dir = agent.dir.join("scratch");
        let only = std::fs::create_dir_all(&dir)
            .and_then(|()| File::create(dir.join("lock")))
            .ok()
            .filter(|f| f.try_lock().is_ok());
        Arc::new(Writing {
            dir,
            agent,
            slots: Mutex::new(HashMap::new()),
            read: Mutex::new(HashMap::new()),
            late: Mutex::new(Vec::new()),
            only,
            next: AtomicU64::new(1),
        })
    }

    /// Program `who` here has version `hash` of `id` open now; the one it
    /// opened before (or any here did, when it did not or is not known).
    pub(crate) fn opened(&self, id: TreeID, who: Option<u32>, hash: &str) -> Option<String> {
        let mut read = lock(&self.read);
        if read.len() > 100_000 {
            read.clear();
        }
        let r = read.entry(id).or_default();
        let last = std::mem::replace(&mut r.last, hash.to_string());
        if r.by.len() > 100 {
            r.by.clear();
        }
        let own = who.and_then(|who| r.by.insert(who, hash.to_string()));
        own.or(Some(last).filter(|l| !l.is_empty()))
    }

    /// The scratch file of `id`, if it is being written.
    pub(crate) fn of(&self, id: TreeID) -> Option<Arc<Scratch>> {
        let slot = lock(&self.slots).get(&id).cloned()?;
        // (One being made just now is not there yet.)
        slot.0.try_lock().ok()?.upgrade()
    }

    /// [`Writing::of`] for program `who` to write in, started from the
    /// version `e` when nobody writes it (`written`) and the one there is
    /// does not show that version any more.
    pub(crate) fn open(
        &self,
        e: &Entry,
        from: Start<'_>,
        who: Option<u32>,
        written: bool,
    ) -> Result<Arc<Scratch>, Errno> {
        let slot = {
            let mut slots = lock(&self.slots);
            if slots.len() > 1000 {
                slots.retain(|_, s| {
                    Arc::strong_count(s) > 1 || s.0.try_lock().is_ok_and(|w| w.strong_count() > 0)
                });
            }
            slots.entry(e.id).or_default().clone()
        };
        let mut there = lock(&slot.0);
        if let Some(s) = there.upgrade().filter(|s| written || s.shows(e)) {
            lock(&s.now).who = who;
            return Ok(s);
        }
        let read = self.opened(e.id, who, &e.hash);
        let s = Arc::new(self.start(e, from, read).map_err(|e| errno(&e))?);
        lock(&s.now).who = who;
        *there = Arc::downgrade(&s);
        Ok(s)
    }

    fn start(&self, e: &Entry, from: Start<'_>, read: Option<String>) -> std::io::Result<Scratch> {
        std::fs::create_dir_all(&self.dir)?;
        let left = Left {
            id: e.id,
            base: e.hash.chars().take(BASE).collect(),
            folder: tree::parent_of(&self.agent.files, e.id),
            name: e.name.clone(),
        };
        let path = self.dir.join(left.file_name(
            drive_files::now_ms(),
            self.next.fetch_add(1, Ordering::Relaxed),
        ));
        if let Start::Copy(from) = from
            && let Err(err) = std::fs::copy(from, &path)
        {
            let _ = std::fs::remove_file(&path);
            return Err(err);
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(!matches!(from, Start::Copy(_)))
            .open(&path)?;
        // Written whole by a program that read an earlier version: it does
        // not know of this one.
        let whole = matches!(from, Start::Whole);
        let base = read.clone().filter(|_| whole);
        let now = Now {
            id: Some(e.id),
            base: base.unwrap_or_else(|| e.hash.clone()),
            had: !e.hash.is_empty(),
            read,
            // An empty file is one too, once somebody makes it so.
            writes: u64::from(whole),
            ..Now::default()
        };
        Ok(Scratch {
            path,
            file,
            now: Mutex::new(now),
            publishing: tokio::sync::Mutex::new(()),
        })
    }

    /// A program renames file `new` over file `old`: `change` does that in
    /// the tree (`old` stays the file and gets the content of `new`, which
    /// goes to the Trash with the old one). From here on who has `new` open
    /// for writing writes the file, and who has the replaced one open goes
    /// on with that. One step: a publish that ends meanwhile waits, and
    /// then goes to the right one.
    pub(crate) fn replace(
        &self,
        old: TreeID,
        new: TreeID,
        change: impl FnOnce() -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let (so, sn) = (self.of(old), self.of(new));
        // Always in the same order: another rename may want both too.
        let (mut o, mut n) = if old < new {
            let o = so.as_ref().map(|s| lock(&s.now));
            (o, sn.as_ref().map(|s| lock(&s.now)))
        } else {
            let n = sn.as_ref().map(|s| lock(&s.now));
            (so.as_ref().map(|s| lock(&s.now)), n)
        };
        let entry = |id| tree::entry(&self.agent.files, id);
        let was = entry(old).map_or(String::new(), |e| e.hash);
        let empty = entry(new).is_none_or(|e| e.hash.is_empty());
        change()?;
        if let Some(o) = &mut o {
            o.id = Some(new);
            o.unlinked = true;
        }
        if let Some(n) = &mut n {
            n.id = Some(old);
            if empty {
                // Nothing of it is published yet: it is made from (and its
                // publish replaces) what the file had.
                n.had = !was.is_empty();
                n.base = was;
            }
        }
        drop((o, n));
        let mut slots = lock(&self.slots);
        let (a, b) = (slots.remove(&old), slots.remove(&new));
        for (slot, id) in [(a, new), (b, old)] {
            let Some(slot) = slot else { continue };
            slots.insert(id, slot.clone());
            // (One that was being made just then.)
            if let Ok(there) = slot.0.try_lock()
                && let Some(s) = there.upgrade()
            {
                lock(&s.now).id = Some(id);
            }
        }
        Ok(())
    }

    /// What was written up to now becomes the file's content. One that
    /// cannot be is kept and tried again ([`Writing::try_late`]).
    pub(crate) async fn publish(self: Arc<Self>, s: Arc<Scratch>) -> Result<(), Errno> {
        let done = self.publish_once(&s).await;
        match done {
            Ok(true) => self.clone().remove_later(s),
            Ok(false) => {}
            Err(_) => {
                let mut late = lock(&self.late);
                if !late.iter().any(|l| Arc::ptr_eq(l, &s)) {
                    late.push(s);
                }
            }
        }
        done.map(|_| ())
    }

    /// Whether anything was new.
    async fn publish_once(&self, s: &Scratch) -> Result<bool, Errno> {
        let _one = s.publishing.lock().await;
        let (id, upto) = {
            let now = lock(&s.now);
            if !now.is_ahead() {
                return Ok(false);
            }
            // Not a whole version, and there is one: that one stays.
            if let Some(f) = now.failed.filter(|_| now.had) {
                return Err(f.why);
            }
            (now.id.ok_or(libc::EIO)?, now.writes)
        };
        let (hash, size) = self.keep(id, &s.path).await?;
        self.record(s, &hash, size, upto)?;
        Ok(true)
    }

    /// The bytes at `path` into this device's cache.
    async fn keep(&self, id: TreeID, path: &Path) -> Result<(String, u64), Errno> {
        self.agent.write_back(id, path).await.map_err(|e| {
            tracing::warn!(file.id = %tree::id_string(id), error = %e, "a saved file could not be kept");
            errno_of(&e)
        })
    }

    /// The tree says `hash` is what the file has in it.
    fn record(&self, s: &Scratch, hash: &str, size: u64, upto: u64) -> Result<(), Errno> {
        // Held to the end: the file may not change places meanwhile.
        let mut now = lock(&s.now);
        let id = now.id.ok_or(libc::EIO)?;
        let files = &self.agent.files;
        // Thrown away on another computer while it was open here: whoever
        // did that did not see this.
        if !now.unlinked && tree::in_trash(files, id) {
            rescue::put_back(files, &[id]).map_err(|_| libc::EIO)?;
        }
        self.agent
            .save_content(id, size, hash, Some(&now.base))
            .map_err(|e| {
                tracing::warn!(file.id = %tree::id_string(id), error = %e, "a saved file could not be recorded");
                libc::EIO
            })?;
        self.agent.commit_files();
        now.base = hash.to_string();
        now.had = true;
        now.published = upto;
        now.read = None;
        self.opened(id, now.who, hash);
        Ok(())
    }

    /// Let go of `s` (its scratch file goes with the last one who has it)
    /// once the tree is on this disk.
    fn remove_later(self: Arc<Self>, s: Arc<Scratch>) {
        tokio::spawn(async move {
            tokio::time::sleep(TREE_SAVED_AFTER).await;
            let mut upto = s.published();
            while let Err(e) = self.agent.drive.save_now().await {
                tracing::warn!(error = %e, "the tree could not be saved: a file's bytes stay in the scratch folder");
                tokio::time::sleep(AGAIN).await;
                upto = s.published();
            }
            s.is_on_disk(upto);
            drop(s);
        });
    }

    /// Try again what could not be published; how many are left.
    pub(crate) async fn try_late(self: &Arc<Self>) -> usize {
        let late = std::mem::take(&mut *lock(&self.late));
        for s in late {
            let half = {
                let now = lock(&s.now);
                now.failed.is_some() && now.had
            };
            // Nobody has it open any more, and it is not the whole file:
            // beside the version that is.
            // (From here on nobody opens this one: who opens the file gets
            // the whole version.)
            if half && self.let_go(&s) {
                let left = Left::of(&s.path);
                let upto = lock(&s.now).writes;
                match self.put_beside(&s.path, left.as_ref()).await {
                    Ok(()) => lock(&s.now).published = upto,
                    Err(_) => {
                        lock(&self.late).push(s);
                        continue;
                    }
                }
                self.clone().remove_later(s);
            } else {
                // (It puts itself back when it fails.)
                let _ = self.clone().publish(s).await;
            }
        }
        lock(&self.late).len()
    }

    /// Take `s` out of its slot when nobody else has it. Whether that was so.
    fn let_go(&self, s: &Arc<Scratch>) -> bool {
        // (Not both locks at once: a rename takes them the other way round.)
        let id = lock(&s.now).id;
        let slot = id.and_then(|id| lock(&self.slots).get(&id).cloned());
        let Some(slot) = slot else {
            return Arc::strong_count(s) == 1;
        };
        // Held: whoever wants it now waits here, and finds it gone.
        let mut there = lock(&slot.0);
        let alone = Arc::strong_count(s) == 1;
        if alone && std::ptr::eq(there.as_ptr(), Arc::as_ptr(s)) {
            *there = Weak::new();
        }
        alone
    }

    /// Publish everything that is not in the tree yet (the mount goes).
    pub(crate) async fn publish_all(self: &Arc<Self>) {
        let slots: Vec<Arc<Slot>> = lock(&self.slots).values().cloned().collect();
        let all: Vec<Arc<Scratch>> = slots
            .iter()
            .filter_map(|slot| lock(&slot.0).upgrade())
            .collect();
        for s in all.iter().filter(|s| s.is_ahead()) {
            let _ = self.clone().publish(s.clone()).await;
        }
        let upto: Vec<u64> = all.iter().map(|s| s.published()).collect();
        match self.agent.drive.save_now().await {
            Ok(()) => {
                for (s, upto) in all.iter().zip(upto) {
                    s.is_on_disk(upto);
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "the tree could not be saved as the mount went: what was written stays in the scratch folder");
            }
        }
    }

    // ── After a crash ───────────────────────────────────────────────────

    /// The scratch files an earlier run left. To be asked before this one
    /// makes its first.
    pub(crate) fn left(&self) -> Vec<PathBuf> {
        let Ok(dir) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        if self.only.is_none() {
            return Vec::new();
        }
        dir.flatten()
            .map(|f| f.path())
            .filter(|p| Left::of(p).is_some())
            .collect()
    }

    /// Put what `left` holds in the tree. How many files came back.
    pub(crate) async fn recover(&self, left: Vec<PathBuf>) -> usize {
        let mut back = 0;
        for path in left {
            match self.recover_one(&path).await {
                Ok(new) => {
                    if self.agent.drive.save_now().await.is_ok() {
                        let _ = std::fs::remove_file(&path);
                    }
                    back += usize::from(new);
                }
                // It stays, for the next start.
                Err(e) => tracing::warn!(
                    file.path = %path.display(),
                    error.number = e,
                    "a file being written when Drive stopped could not be read back"
                ),
            }
        }
        if back > 0 {
            tracing::info!(
                files = back,
                "files being written when Drive stopped are back"
            );
        }
        back
    }

    /// Whether there was anything in it the tree does not have.
    async fn recover_one(&self, path: &Path) -> Result<bool, Errno> {
        let Some(left) = Left::of(path) else {
            return Ok(false);
        };
        if std::fs::metadata(path).map_err(|e| errno(&e))?.len() == 0 {
            return Ok(false);
        }
        let hash = crate::stream::hash_file(path)
            .await
            .map_err(|_| libc::EIO)?;
        let files = &self.agent.files;
        let e = tree::entry(files, left.id);
        let had = !left.base.is_empty() && hash.starts_with(&left.base);
        // (Under another name too: it was renamed over that file.)
        let there = |(_, e): &(String, Entry)| e.hash == hash && !tree::in_trash(files, e.id);
        if had || e.as_ref().is_some_and(|e| e.hash == hash) || tree::files(files).iter().any(there)
        {
            return Ok(false);
        }
        // Made just before the crash, and nothing in it yet: this is as far
        // as it got.
        let empty = e.filter(|e| e.hash.is_empty() && e.page.is_empty() && !e.dir);
        if let Some(e) = empty
            && self.of(e.id).is_none()
            && !tree::in_trash(files, e.id)
        {
            let (hash, size) = self.keep(e.id, path).await?;
            self.agent
                .save_content(e.id, size, &hash, Some(""))
                .map_err(|_| libc::EIO)?;
            self.agent.commit_files();
            return Ok(true);
        }
        self.put_beside(path, Some(&left)).await?;
        Ok(true)
    }

    /// The bytes at `path` as a file of their own beside the one they were
    /// written for: `name (recovered DATE).ext`.
    async fn put_beside(&self, path: &Path, left: Option<&Left>) -> Result<(), Errno> {
        let files = &self.agent.files;
        // (In the Trash since, or renamed over another: where it was.)
        let e = left
            .and_then(|l| tree::entry(files, l.id))
            .filter(|e| !tree::in_trash(files, e.id));
        let name = match (&e, left) {
            (Some(e), _) => e.name.clone(),
            (None, Some(l)) if !l.name.is_empty() => l.name.clone(),
            _ => "file".to_string(),
        };
        let folder = e
            .and_then(|e| tree::parent_of(files, e.id))
            .or_else(|| left.and_then(|l| l.folder))
            .filter(|f| tree::entry(files, *f).is_some_and(|f| f.dir))
            .filter(|f| !tree::in_trash(files, *f));
        let id_for_state = left.map_or(TreeID::new(0, 0), |l| l.id);
        let (hash, size) = self.keep(id_for_state, path).await?;
        let there = tree::children(files, folder);
        let date = conflicts::date(drive_files::now_ms());
        let name = tree::unused_name(&recovered(&name, &date), |n| {
            there.iter().any(|e| e.name == n && e.hash != hash)
        });
        // (There already when Drive stopped again just after.)
        if there.iter().any(|e| e.name == name) {
            return Ok(());
        }
        let id = tree::create_file(files, folder, &name).map_err(|_| libc::EIO)?;
        tree::set_content(files, id, size, &hash).map_err(|_| libc::EIO)?;
        self.agent.commit_files();
        Ok(())
    }
}

/// `name.ext` → `name (recovered DATE).ext`.
fn recovered(name: &str, date: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} (recovered {date}).{ext}"),
        _ => format!("{name} (recovered {date})"),
    }
}

// ── A scratch file's name ───────────────────────────────────────────────

/// How much of the hash of the version it was made from is in the name.
const BASE: usize = 16;

/// What a scratch file's name says about it: all that is left after a crash,
/// which may have taken the newest changes to the tree with it too.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Left {
    id: TreeID,
    /// The start of the hash of the version it was made from.
    base: String,
    folder: Option<TreeID>,
    /// The file's name, or as much of it as fits.
    name: String,
}

impl Left {
    fn file_name(&self, at: i64, nth: u64) -> String {
        let id = |id: Option<TreeID>| {
            id.map_or("0".to_string(), |i| tree::id_string(i).replace('@', "_"))
        };
        let base = if self.base.is_empty() {
            "0"
        } else {
            &self.base
        };
        let head = format!(
            "w-{}-{base}-{at}-{nth}-{}-",
            id(Some(self.id)),
            id(self.folder)
        );
        let room = 255 - head.len();
        // The end of a long name has its kind.
        let mut from = self.name.len().saturating_sub(room);
        while !self.name.is_char_boundary(from) {
            from += 1;
        }
        format!("{head}{}", &self.name[from..])
    }

    /// `None` for what is not named by this version of Drive.
    fn of(path: &Path) -> Option<Left> {
        let name = path.file_name()?.to_str()?.strip_prefix("w-")?;
        let mut parts = name.splitn(6, '-');
        let id = |s: &str| tree::parse_id(&s.replace('_', "@"));
        let file = id(parts.next()?)?;
        let base = parts.next()?;
        let _at: i64 = parts.next()?.parse().ok()?;
        let _nth: u64 = parts.next()?.parse().ok()?;
        let folder = id(parts.next()?);
        Some(Left {
            id: file,
            base: if base == "0" {
                String::new()
            } else {
                base.to_string()
            },
            folder,
            name: parts.next()?.to_string(),
        })
    }
}

#[cfg(test)]
mod tests;
