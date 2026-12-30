//! The space's files as a file system (FUSE, Linux): every file is listed
//! whether or not its bytes are here; reading fetches them; writing keeps
//! the new bytes in a scratch file and, on close, commits them to this
//! device's cache (crate::writing; the node gets them in the background:
//! write-back). Each file's
//! sync state is its `user.drive.state` extended attribute, and who holds
//! its bytes is `user.drive.holders`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use drive_files::tree::{self, Entry};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    OpenAccMode, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, ReplyXattr, Request, TimeOrNow,
    WriteFlags,
};
use loro::TreeID;
use tokio::runtime::Handle;

use crate::agent::Agent;
use crate::deadline::{Deadlines, within};
use crate::writing::{self, Scratch, Start, Writing, process};

/// Attributes are re-read often: others change the tree.
const TTL: Duration = Duration::from_secs(1);

const STATE: &str = "user.drive.state";
const HOLDERS: &str = "user.drive.holders";
/// Why a saved file's bytes have not reached the node yet (present only
/// while they have not).
const UPLOAD: &str = "user.drive.upload";

/// An open file.
struct Open {
    id: TreeID,
    /// Open for writing.
    write: bool,
    /// The scratch file it is written to: everybody's who has it open for
    /// writing, and read by who opens it meanwhile. Shared so reads and
    /// writes use it after letting go of the open table's lock: one slow
    /// disk never stalls every other file (drive#63).
    scratch: Option<Arc<Scratch>>,
    /// Reading: the blob's file in the cache, opened once (on open or the
    /// first read) and read by offset from then on; with the version it is.
    cached: Option<(String, Arc<File>)>,
}

pub struct DriveFs {
    agent: Arc<Agent>,
    rt: Handle,
    /// How long a request waits on the node or a storage (drive#217).
    deadlines: Deadlines,
    inodes: Mutex<Inodes>,
    open: Mutex<HashMap<u64, Open>>,
    next_fh: AtomicU64,
    /// What is being written ([`crate::writing`]).
    writing: Arc<Writing>,
    uid: u32,
    gid: u32,
}

/// Inode numbers for tree entries. The kernel counts the lookups it
/// holds and gives them back with `forget`; an inode it holds none of is
/// let go (on its last forget, or when unheld ones pile up from listings),
/// so browsing millions of files does not keep a number for each forever.
#[derive(Default)]
struct Inodes {
    by_ino: HashMap<u64, TreeID>,
    by_id: HashMap<TreeID, u64>,
    /// The kernel's lookup count per inode (absent: none).
    held: HashMap<u64, u64>,
    next: u64,
}

/// Unheld inodes (from directory listings) kept before they are pruned.
const UNHELD_MAX: usize = 100_000;

impl Inodes {
    fn ino(&mut self, id: TreeID) -> u64 {
        if let Some(i) = self.by_id.get(&id) {
            return *i;
        }
        if self.by_ino.len() - self.held.len() >= UNHELD_MAX {
            self.prune();
        }
        self.next = self.next.max(1) + 1;
        let i = self.next;
        self.by_ino.insert(i, id);
        self.by_id.insert(id, i);
        i
    }

    /// The inode for `id`, handed to the kernel in an entry reply (which
    /// it counts as one lookup).
    fn looked_up(&mut self, id: TreeID) -> u64 {
        let i = self.ino(id);
        *self.held.entry(i).or_default() += 1;
        i
    }

    fn forget(&mut self, ino: u64, n: u64) {
        let Some(c) = self.held.get_mut(&ino) else {
            return;
        };
        *c = c.saturating_sub(n);
        if *c == 0 {
            self.held.remove(&ino);
            if let Some(id) = self.by_ino.remove(&ino) {
                self.by_id.remove(&id);
            }
        }
    }

    /// `a` and `b` changed places by a rename of one over the other: the
    /// kernel goes on using the number of the one that was renamed for the
    /// name it has now.
    fn swap(&mut self, a: TreeID, b: TreeID) {
        let (ia, ib) = (self.by_id.remove(&a), self.by_id.remove(&b));
        for (ino, id) in [(ia, b), (ib, a)] {
            if let Some(ino) = ino {
                self.by_ino.insert(ino, id);
                self.by_id.insert(id, ino);
            }
        }
    }

    /// Let go of every inode the kernel holds no lookup of.
    fn prune(&mut self) {
        let held = &self.held;
        self.by_ino.retain(|i, _| held.contains_key(i));
        let by_ino = &self.by_ino;
        self.by_id.retain(|_, i| by_ino.contains_key(i));
    }
}

impl DriveFs {
    pub fn new(agent: Arc<Agent>, rt: Handle) -> DriveFs {
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let writing = Writing::new(agent.clone());
        // What a crash left of files being written, then every so often what
        // could not be kept; until the mount goes.
        let (left, mine) = (writing.left(), Arc::downgrade(&writing));
        rt.spawn(async move {
            if let Some(w) = mine.upgrade() {
                w.recover(left).await;
            }
            loop {
                tokio::time::sleep(writing::AGAIN).await;
                let Some(w) = mine.upgrade() else { return };
                w.try_late().await;
            }
        });
        DriveFs {
            agent,
            rt,
            deadlines: Deadlines::default(),
            inodes: Mutex::new(Inodes::default()),
            open: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            writing,
            uid,
            gid,
        }
    }

    /// The same, waiting on the node and storages at most `deadlines`.
    #[cfg(test)]
    pub(crate) fn with_deadlines(mut self, deadlines: Deadlines) -> DriveFs {
        self.deadlines = deadlines;
        self
    }

    /// A blob's bytes on this disk, brought here if they are not: within
    /// the data deadline. A file whose bytes are here already never waits
    /// on the network ([`Agent::fetch`] finds them first).
    fn fetch(&self, hash: &str) -> Result<PathBuf, Errno> {
        within(
            &self.rt,
            self.deadlines.data,
            "fetch",
            self.agent.fetch_once(hash),
        )?
        .map_err(|err| {
            tracing::warn!(error = %err, "a download failed");
            Errno::EIO
        })
    }

    /// A blob's cached file, opened for reading (fetched first, once, if
    /// it is not here).
    fn cached_file(&self, hash: &str) -> Result<Arc<File>, Errno> {
        let path = self.fetch(hash)?;
        File::open(path).map(Arc::new).map_err(|_| Errno::EIO)
    }

    /// What was written to `s` becomes the file's content: committed to this
    /// device's cache (on the disk) and queued for the node, never waiting on
    /// the network (write-back, crate::pending). Waited for up to the keep
    /// deadline (a disk can hang too, a copy of a big file take long): after
    /// that it goes on without the program, which has nothing left to do for
    /// it: its bytes are in the scratch file, and tried again if it fails.
    fn publish(&self, s: Arc<Scratch>) -> Result<(), Errno> {
        if !s.is_ahead() {
            return Ok(());
        }
        let task = self.rt.spawn(self.writing.clone().publish(s));
        match within(&self.rt, self.deadlines.keep, "keep", task) {
            Ok(Ok(done)) => done.map_err(Errno::from_i32),
            Ok(Err(_)) => Err(Errno::EIO),
            Err(_) => Ok(()),
        }
    }

    /// The scratch file to write `e` in, made from its current bytes unless
    /// it is about to be written whole. Pages are text documents people edit
    /// together, not bytes: a file written over one would hide it.
    fn scratch_for(
        &self,
        e: &Entry,
        truncate: bool,
        who: Option<u32>,
    ) -> Result<Arc<Scratch>, Errno> {
        if e.dir {
            return Err(Errno::EISDIR);
        }
        if !e.page.is_empty() {
            return Err(Errno::EACCES);
        }
        let s = match self.being_written(e) {
            Some(s) => s,
            None => {
                let here = if truncate || e.hash.is_empty() {
                    None
                } else {
                    Some(self.fetch(&e.hash)?)
                };
                let from = match &here {
                    Some(path) => Start::Copy(path),
                    None if truncate => Start::Whole,
                    None => Start::Nothing,
                };
                let written = self.has_writer(e.id);
                self.writing
                    .open(e, from, who, written)
                    .map_err(Errno::from_i32)?
            }
        };
        if truncate && s.len() != Some(0) {
            s.set_len(0).map_err(Errno::from_i32)?;
        }
        Ok(s)
    }

    /// Whether a program here has `id` open for writing.
    fn has_writer(&self, id: TreeID) -> bool {
        let open = self.open.lock().expect("open");
        open.values().any(|o| o.write && o.id == id)
    }

    /// The scratch file everybody here sees as file `e`: while it is being
    /// written, and until the tree has another version than what was. One
    /// rule for its size, for reading it and for writing on in it: a size of
    /// one version with the bytes of another puts the next write in the
    /// wrong place.
    fn being_written(&self, e: &Entry) -> Option<Arc<Scratch>> {
        let s = self.writing.of(e.id)?;
        (s.shows(e) || self.has_writer(e.id)).then_some(s)
    }

    /// The tree id behind an inode; `Ok(None)` is the top folder.
    fn id_of(&self, ino: INodeNo) -> Result<Option<TreeID>, Errno> {
        if ino == INodeNo::ROOT {
            return Ok(None);
        }
        self.inodes
            .lock()
            .expect("inodes")
            .by_ino
            .get(&ino.0)
            .copied()
            .map(Some)
            .ok_or(Errno::ENOENT)
    }

    fn ino_of(&self, id: TreeID) -> INodeNo {
        INodeNo(self.inodes.lock().expect("inodes").ino(id))
    }

    /// [`Self::ino_of`] for an entry reply: the kernel holds it until it
    /// forgets it.
    fn ino_for_entry(&self, id: TreeID) -> INodeNo {
        INodeNo(self.inodes.lock().expect("inodes").looked_up(id))
    }

    /// The kernel gives back `n` lookups of `ino`.
    pub(crate) fn forget_inode(&self, ino: INodeNo, n: u64) {
        self.inodes.lock().expect("inodes").forget(ino.0, n);
    }

    /// Whether the tree's top folder has an entry named `name`.
    pub(crate) fn has_top(&self, name: &str) -> bool {
        tree::lookup(&self.agent.files, None, name).is_some()
    }

    /// A folder's rows (`.`, `..`, then its entries): (inode, kind, name).
    pub(crate) fn rows(&self, ino: INodeNo) -> Result<Vec<(INodeNo, FileType, String)>, Errno> {
        let id = self.id_of(ino)?;
        let parent_ino = match id.and_then(|i| tree::parent_of(&self.agent.files, i)) {
            Some(p) => self.ino_of(p),
            None => INodeNo::ROOT,
        };
        let mut rows: Vec<(INodeNo, FileType, String)> = vec![
            (ino, FileType::Directory, ".".into()),
            (parent_ino, FileType::Directory, "..".into()),
        ];
        for e in tree::children(&self.agent.files, id) {
            let kind = if e.dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            rows.push((self.ino_of(e.id), kind, e.name));
        }
        Ok(rows)
    }

    /// A folder's path in the tree (`""`: the top); `None` for a file or
    /// an unknown inode.
    pub(crate) fn folder_path(&self, ino: INodeNo) -> Option<String> {
        match self.id_of(ino).ok()? {
            None => Some(String::new()),
            Some(id) => tree::entry(&self.agent.files, id)
                .filter(|e| e.dir)
                .map(|_| tree::path_of(&self.agent.files, id)),
        }
    }

    fn time(ms: i64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64)
    }

    fn attr(&self, ino: INodeNo, e: Option<&Entry>) -> FileAttr {
        let (dir, size, mtime) = match e {
            None => (true, 0, drive_files::now_ms()),
            Some(e) => {
                // A file being written shows what is written so far.
                let being = self.being_written(e);
                let ahead = being.as_ref().is_some_and(|s| s.is_ahead());
                let mtime = if ahead {
                    drive_files::now_ms()
                } else {
                    e.mtime
                };
                let size = being.and_then(|s| s.len()).unwrap_or(e.size);
                (e.dir, size, mtime)
            }
        };
        let t = Self::time(mtime);
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o755 } else { 0o644 },
            nlink: if dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn entry_of(&self, ino: INodeNo) -> Result<Option<Entry>, Errno> {
        match self.id_of(ino)? {
            None => Ok(None),
            Some(id) => tree::entry(&self.agent.files, id)
                .map(Some)
                .ok_or(Errno::ENOENT),
        }
    }

    fn name(name: &OsStr) -> Result<&str, Errno> {
        name.to_str()
            .filter(|n| !n.contains('/'))
            .ok_or(Errno::EINVAL)
    }

    /// Editors save by writing a new file (`e`) and renaming it over the old
    /// one: that one stays the file it is and gets the new bytes. Whether
    /// that was so (no: the new one takes the name, whatever it is).
    fn save_by_rename(&self, e: &Entry, old: &Entry, who: Option<u32>) -> Result<bool, Errno> {
        let has_bytes = !e.hash.is_empty() || self.writing.of(e.id).is_some();
        if e.dir || !e.page.is_empty() || !has_bytes || tree::in_trash(&self.agent.files, old.id) {
            return Ok(false);
        }
        // Over the version a program here read last: a newer one that came
        // since is kept beside the file, not only in the Trash.
        let read = self.writing.opened(old.id, who, &e.hash);
        self.writing
            .replace(old.id, e.id, || {
                self.agent
                    .replace_file(old.id, e.id, read.as_deref())
                    .map_err(|_| libc::EIO)?;
                self.agent.commit_files();
                Ok(())
            })
            .map_err(Errno::from_i32)?;
        self.inodes.lock().expect("inodes").swap(old.id, e.id);
        for o in self.open.lock().expect("open").values_mut() {
            if o.id == old.id {
                o.id = e.id;
            } else if o.id == e.id {
                o.id = old.id;
            }
        }
        Ok(true)
    }

    /// The scratch file behind a handle open for writing.
    fn written_by(&self, fh: FileHandle) -> Option<Arc<Scratch>> {
        let open = self.open.lock().expect("open");
        open.get(&fh.0)
            .filter(|o| o.write)
            .and_then(|o| o.scratch.clone())
    }

    fn xattr_value(&self, ino: INodeNo, name: &str) -> Result<Vec<u8>, Errno> {
        let e = self.entry_of(ino)?;
        match (name, e) {
            (STATE, None) => Ok(b"folder".to_vec()),
            (STATE, Some(e)) => Ok(self.agent.state(&e).as_str().as_bytes().to_vec()),
            (HOLDERS, Some(e)) if !e.hash.is_empty() => {
                Ok(self.agent.holders(&e.hash).join(", ").into_bytes())
            }
            (HOLDERS, _) => Ok(Vec::new()),
            (UPLOAD, Some(e)) => self
                .agent
                .pending
                .get(&e.hash)
                .map(|i| i.describe().into_bytes())
                .ok_or(Errno::ENODATA),
            _ => Err(Errno::ENODATA),
        }
    }
}

fn reply_xattr(reply: ReplyXattr, size: u32, data: &[u8]) {
    if size == 0 {
        reply.size(data.len() as u32);
    } else if (size as usize) < data.len() {
        reply.error(Errno::ERANGE);
    } else {
        reply.data(data);
    }
}

impl Filesystem for DriveFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let r = (|| {
            let parent = self.id_of(parent)?;
            let name = Self::name(name)?;
            let e = tree::lookup(&self.agent.files, parent, name).ok_or(Errno::ENOENT)?;
            let ino = self.ino_for_entry(e.id);
            Ok::<_, Errno>(self.attr(ino, Some(&e)))
        })();
        match r {
            Ok(a) => reply.entry(&TTL, &a, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.entry_of(ino) {
            Ok(e) => reply.attr(&TTL, &self.attr(ino, e.as_ref())),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let r = (|| {
            let e = self.entry_of(ino)?;
            if let (Some(size), Some(e)) = (size, e.as_ref()) {
                // (A truncate from open(O_TRUNC) comes without its handle: the
                // kernel sends it after the open, as a plain truncate. Every
                // writer of the file has the same scratch file, so it is the
                // same thing.)
                let who = process(req.pid());
                let s = self.scratch_for(e, size == 0, who)?;
                s.set_len(size).map_err(Errno::from_i32)?;
                // Nobody is writing it, so nobody's close follows.
                if !self.has_writer(e.id) {
                    self.publish(s)?;
                }
            }
            let e = self.entry_of(ino)?;
            Ok::<_, Errno>(self.attr(ino, e.as_ref()))
        })();
        match r {
            Ok(a) => reply.attr(&TTL, &a),
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: Owner,
        reply: ReplyEntry,
    ) {
        let r = (|| {
            let parent = self.id_of(parent)?;
            let name = Self::name(name)?;
            if tree::lookup(&self.agent.files, parent, name).is_some() {
                return Err(Errno::EEXIST);
            }
            let id = tree::mkdir(&self.agent.files, parent, name).map_err(|_| Errno::EIO)?;
            self.agent.commit_files();
            let e = tree::entry(&self.agent.files, id).ok_or(Errno::EIO)?;
            Ok(self.attr(self.ino_for_entry(id), Some(&e)))
        })();
        match r {
            Ok(a) => reply.entry(&TTL, &a, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let r = (|| {
            let parent = self.id_of(parent)?;
            let e =
                tree::lookup(&self.agent.files, parent, Self::name(name)?).ok_or(Errno::ENOENT)?;
            if e.dir {
                return Err(Errno::EISDIR);
            }
            if let Some(s) = self.writing.of(e.id) {
                s.unlinked();
            }
            // Into the Trash, never deleted; removing from the Trash is refused.
            if !tree::trash(&self.agent.files, e.id).map_err(|_| Errno::EIO)? {
                return Err(Errno::EPERM);
            }
            self.agent.commit_files();
            Ok(())
        })();
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let r = (|| {
            let parent = self.id_of(parent)?;
            let e =
                tree::lookup(&self.agent.files, parent, Self::name(name)?).ok_or(Errno::ENOENT)?;
            if !tree::children(&self.agent.files, Some(e.id)).is_empty() {
                return Err(Errno::ENOTEMPTY);
            }
            // Into the Trash, never deleted; removing from the Trash is refused.
            if !tree::trash(&self.agent.files, e.id).map_err(|_| Errno::EIO)? {
                return Err(Errno::EPERM);
            }
            self.agent.commit_files();
            Ok(())
        })();
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let r = (|| {
            let from = self.id_of(parent)?;
            let to = self.id_of(newparent)?;
            let e =
                tree::lookup(&self.agent.files, from, Self::name(name)?).ok_or(Errno::ENOENT)?;
            let newname = Self::name(newname)?;
            if flags.contains(RenameFlags::RENAME_EXCHANGE) {
                return Err(Errno::EINVAL);
            }
            let old = tree::lookup(&self.agent.files, to, newname).filter(|old| old.id != e.id);
            if let Some(old) = old {
                if flags.contains(RenameFlags::RENAME_NOREPLACE) {
                    return Err(Errno::EEXIST);
                }
                match (e.dir, old.dir) {
                    (false, true) => return Err(Errno::EISDIR),
                    (true, false) => return Err(Errno::ENOTDIR),
                    (true, true) if !tree::children(&self.agent.files, Some(old.id)).is_empty() => {
                        return Err(Errno::ENOTEMPTY);
                    }
                    _ => {}
                }
                if !old.page.is_empty() {
                    return Err(Errno::EACCES);
                }
                if self.save_by_rename(&e, &old, process(req.pid()))? {
                    return Ok(());
                }
                // The replaced one goes to the Trash (its bytes stay).
                if !tree::trash(&self.agent.files, old.id).map_err(|_| Errno::EIO)? {
                    return Err(Errno::EPERM);
                }
            }
            tree::rename(&self.agent.files, e.id, to, newname).map_err(|_| Errno::EIO)?;
            self.agent.commit_files();
            Ok(())
        })();
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let r = (|| {
            let e = self.entry_of(ino)?.ok_or(Errno::EISDIR)?;
            let who = process(req.pid());
            let write = !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY);
            let truncate = flags.0 & libc::O_TRUNC != 0;
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let (scratch, cached) = if write {
                (Some(self.scratch_for(&e, truncate, who)?), None)
            } else if let Some(s) = self.being_written(&e) {
                // As far as it is written: what everybody else sees too
                // (looked at again with each read).
                if s.shows(&e) {
                    self.writing.opened(e.id, who, &e.hash);
                }
                (None, None)
            } else if e.hash.is_empty() {
                (None, None)
            } else {
                // Reading fetches the bytes now, once (a placeholder
                // becomes local), and keeps the cached file open.
                let file = self.cached_file(&e.hash)?;
                self.writing.opened(e.id, who, &e.hash);
                (None, Some((e.hash.clone(), file)))
            };
            self.open.lock().expect("open").insert(
                fh,
                Open {
                    id: e.id,
                    write,
                    scratch,
                    cached,
                },
            );
            Ok(fh)
        })();
        match r {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let r = (|| {
            let mut buf = vec![0u8; size as usize];
            let (id, own, kept) = {
                let open = self.open.lock().expect("open");
                match open.get(&fh.0) {
                    Some(o) => (Some(o.id), o.scratch.clone(), o.cached.clone()),
                    None => (None, None, None),
                }
            };
            let e = match id {
                Some(id) => tree::entry(&self.agent.files, id),
                None => self.entry_of(ino)?,
            };
            // Every program with the file open reads the same bytes, those
            // its size is of: a writer may have come, or gone, since this
            // one opened it.
            if let Some(s) = &own {
                s.was_read();
            }
            let being = own.or_else(|| e.as_ref().and_then(|e| self.being_written(e)));
            if let Some(s) = being {
                let n = s.file().read_at(&mut buf, offset).map_err(Errno::from)?;
                buf.truncate(n);
                return Ok(buf);
            }
            let hash = e.map(|e| e.hash).unwrap_or_default();
            let file = match kept {
                Some((of, f)) if of == hash || hash.is_empty() => Some(f),
                kept if !hash.is_empty() => match (self.cached_file(&hash), kept) {
                    (Ok(f), _) => {
                        if let Some(o) = self.open.lock().expect("open").get_mut(&fh.0) {
                            o.cached = Some((hash, f.clone()));
                        }
                        Some(f)
                    }
                    // The newer version cannot be had now: on with this one.
                    (Err(_), Some((_, f))) => Some(f),
                    (Err(e), None) => return Err(e),
                },
                _ => None,
            };
            let n = match file {
                Some(f) => f.read_at(&mut buf, offset).map_err(|_| Errno::EIO)?,
                None => 0,
            };
            buf.truncate(n);
            Ok::<_, Errno>(buf)
        })();
        match r {
            Ok(b) => reply.data(&b),
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _wf: WriteFlags,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let s = self
            .open
            .lock()
            .expect("open")
            .get(&fh.0)
            .filter(|o| o.write)
            .and_then(|o| o.scratch.clone());
        match s.map(|s| s.write_at(data, offset)) {
            Some(Ok(())) => reply.written(data.len() as u32),
            // The real reason: "no space left" is one a person can act on.
            Some(Err(e)) => reply.error(Errno::from_i32(e)),
            None => reply.error(Errno::EBADF),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        // close() waits for this, not for release: what was written is the
        // file's content before close returns, so the next open (on any of
        // the mount's threads) reads it.
        let s = self.written_by(fh);
        match s.map_or(Ok(()), |s| self.publish(s)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        // Not published: a recorder asks this every second of an hour long
        // file. On this disk, where the next start finds it.
        match self.written_by(fh).map_or(Ok(()), |s| s.sync()) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(Errno::from_i32(e)),
        }
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        // The names are in the tree.
        let save = self.agent.drive.clone();
        let saved = within(&self.rt, self.deadlines.keep, "save the tree", async move {
            save.save_now().await
        });
        match saved {
            Ok(Ok(())) => reply.ok(),
            Ok(Err(_)) => reply.error(Errno::EIO),
            Err(e) => reply.error(e),
        }
    }

    fn destroy(&mut self) {
        let writing = self.writing.clone();
        let _ = within(&self.rt, self.deadlines.keep, "unmount", async move {
            writing.publish_all().await;
        });
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        // (A write after the last flush: a mapped file's.)
        let s = self.written_by(fh);
        self.open.lock().expect("open").remove(&fh.0);
        match s.map_or(Ok(()), |s| self.publish(s)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.forget_inode(ino, nlookup);
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let rows = match self.rows(ino) {
            Ok(r) => r,
            Err(e) => return reply.error(e),
        };
        for (i, (ino, kind, name)) in rows.into_iter().enumerate().skip(offset as usize) {
            if reply.add(ino, (i + 1) as u64, kind, &name) {
                break;
            }
        }
        reply.ok();
    }

    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        _kill: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let r = (|| {
            let parent = self.id_of(parent)?;
            let name = Self::name(name)?;
            let id = match tree::lookup(&self.agent.files, parent, name) {
                Some(_) if flags & libc::O_EXCL != 0 => return Err(Errno::EEXIST),
                Some(e) => e.id,
                None => {
                    let id = tree::create_file(&self.agent.files, parent, name)
                        .map_err(|_| Errno::EIO)?;
                    self.agent.commit_files();
                    id
                }
            };
            let e = tree::entry(&self.agent.files, id).ok_or(Errno::EIO)?;
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let scratch = self
                .scratch_for(&e, true, process(req.pid()))
                .inspect_err(|_| {
                    // (Made just now, for nothing.)
                    if e.hash.is_empty() && e.page.is_empty() && !e.dir {
                        let _ = tree::trash(&self.agent.files, id);
                        self.agent.commit_files();
                    }
                })?;
            self.open.lock().expect("open").insert(
                fh,
                Open {
                    id,
                    write: true,
                    scratch: Some(scratch),
                    cached: None,
                },
            );
            Ok((self.attr(self.ino_for_entry(id), Some(&e)), fh))
        })();
        match r {
            Ok((a, fh)) => {
                reply.created(&TTL, &a, Generation(0), FileHandle(fh), FopenFlags::empty())
            }
            Err(e) => reply.error(e),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        match self.xattr_value(ino, &name.to_string_lossy()) {
            Ok(v) => reply_xattr(reply, size, &v),
            Err(e) => reply.error(e),
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let pending = matches!(self.entry_of(ino), Ok(Some(e)) if self.agent.pending.has(&e.hash));
        let names = if pending {
            format!("{STATE}\0{HOLDERS}\0{UPLOAD}\0")
        } else {
            format!("{STATE}\0{HOLDERS}\0")
        };
        reply_xattr(reply, size, names.as_bytes());
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // Generous numbers: the space is as big as its storage.
        reply.statfs(1 << 30, 1 << 29, 1 << 29, 1 << 20, 1 << 19, 4096, 255, 4096);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Config;

    /// A device of the space `home` whose node refuses every connection.
    fn config() -> Config {
        Config {
            node: "ws://127.0.0.1:1/sync".into(),
            space: "home".into(),
            device_id: "dev-1".into(),
            device_name: "Voyager".into(),
            storages: Vec::new(),
            pins: Vec::new(),
            token: None,
            token_expires: None,
            token_since: None,
            signed_in_as: None,
            allow_evict: false,
            relay: None,
            allow_rule_moves: false,
            issuer: None,
            peers: Vec::new(),
            kache: Default::default(),
            apps: Default::default(),
            server: Default::default(),
            search: Default::default(),
            stay_home: None,
        }
    }

    #[test]
    fn a_file_renamed_over_another_keeps_the_kernels_number_for_the_name() {
        let id = |n| TreeID::new(1, n);
        let mut t = Inodes::default();
        let (old, new) = (t.looked_up(id(1)), t.looked_up(id(2)));
        // 2 is renamed over 1: the name's number is 2's now, the file is 1.
        t.swap(id(1), id(2));
        assert_eq!(t.by_ino[&new], id(1));
        assert_eq!(t.by_ino[&old], id(2));
        assert_eq!(t.looked_up(id(1)), new);
        // One the kernel never asked about has no number to swap.
        t.swap(id(1), id(3));
        assert_eq!(t.by_ino[&new], id(3));
        assert!(!t.by_id.contains_key(&id(1)));
    }

    #[test]
    fn inodes_the_kernel_forgets_are_let_go() {
        let id = |n| TreeID::new(1, n);
        let mut t = Inodes::default();
        let a = t.looked_up(id(1));
        assert_eq!(t.looked_up(id(1)), a, "one number per entry");
        t.forget(a, 1);
        assert!(t.by_ino.contains_key(&a), "still held once");
        t.forget(a, 1);
        assert!(t.by_ino.is_empty() && t.by_id.is_empty() && t.held.is_empty());

        // Listed but never looked up: pruned once enough pile up, while a
        // held one stays.
        let kept = t.looked_up(id(0));
        for n in 1..=(UNHELD_MAX as i32 + 10) {
            t.ino(id(n));
        }
        assert!(t.by_ino.len() <= UNHELD_MAX + 1);
        assert_eq!(t.by_ino.get(&kept), Some(&id(0)));
        assert_eq!(t.by_id.len(), t.by_ino.len());
    }

    /// drive#217: with a node that takes connections and never answers,
    /// the mount still answers. Listings and stats never ask the network,
    /// a file whose bytes are here reads at once, and a file whose bytes
    /// would come from the node is answered `ETIMEDOUT` at its deadline,
    /// while the other worker keeps answering.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_node_that_never_answers_does_not_hold_the_mount() {
        use std::time::Instant;
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, mnt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let a = Arc::new(rt.block_on(Agent::start_with(
            dir.path(),
            config(),
            "Voyager",
            dir.path().join("state"),
        )));
        // Kept while the node refuses: its bytes are in this device's cache.
        let here = tree::create_file(&a.files, None, "here.txt").unwrap();
        let src = dir.path().join("src.txt");
        std::fs::write(&src, b"kept here").unwrap();
        let (h, size) = rt.block_on(a.upload(here, &src)).unwrap();
        tree::set_content(&a.files, here, size, &h).unwrap();
        // Known to the tree, its bytes only on the node.
        let far = tree::create_file(&a.files, None, "far.wav").unwrap();
        tree::set_content(&a.files, far, 4, &drive_files::hash::of_bytes(b"far away")).unwrap();

        // From now on the node takes connections and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        a.cfg.lock().unwrap().node = format!("ws://{}/sync", silent.local_addr().unwrap());

        let wait = Duration::from_secs(1);
        let fs = DriveFs::new(a.clone(), rt.handle().clone()).with_deadlines(Deadlines {
            look: wait,
            data: wait,
            keep: wait,
        });
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-217-test".into())];
        config.n_threads = Some(2);
        let session = match fuser::spawn_mount(fs, mnt.path(), &config) {
            Ok(s) => s,
            Err(_) => return, // no FUSE here (a CI container)
        };

        let m = mnt.path().to_path_buf();
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut names: Vec<String> = std::fs::read_dir(&m)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            let far_len = std::fs::metadata(m.join("far.wav")).unwrap().len();

            // A read of the far file waits on one worker...
            let far_path = m.join("far.wav");
            let far_read = std::thread::spawn(move || {
                let t = Instant::now();
                let r = std::fs::read(far_path).map_err(|e| e.raw_os_error());
                (r, t.elapsed())
            });
            // ...while the other answers a file that is here.
            let t = Instant::now();
            let here = std::fs::read(m.join("here.txt")).unwrap();
            let here_took = t.elapsed();
            let (far, far_took) = far_read.join().unwrap();

            // Writing: the upload's wait on the node is bounded too.
            let t = Instant::now();
            let _ = std::fs::write(m.join("new.txt"), b"written");
            let write_took = t.elapsed();
            let _ = done.send((names, far_len, here, here_took, far, far_took, write_took));
        });
        let got = outcome.recv_timeout(Duration::from_secs(30));
        drop(session);
        drop(silent);
        let (names, far_len, here, here_took, far, far_took, write_took) =
            got.expect("the mount was still waiting after 30 s");
        assert_eq!(names, ["far.wav", "here.txt"]);
        assert_eq!(far_len, 4, "a stat never asks the node");
        assert_eq!(here, b"kept here");
        assert!(
            here_took < Duration::from_secs(1),
            "a local read waited {here_took:?}"
        );
        assert_eq!(far, Err(Some(libc::ETIMEDOUT)));
        assert!(
            far_took < Duration::from_secs(5),
            "the far read took {far_took:?}"
        );
        assert!(
            write_took < Duration::from_secs(10),
            "the write took {write_took:?}"
        );
    }

    /// Write-back: with a node that takes connections and never answers,
    /// saving a file (a new one, and over an old one) returns at once and
    /// succeeds, well inside the keep deadline; reading it back gives the
    /// new bytes; its state is `uploading`. Once the node answers, the
    /// queued blobs reach it.
    #[cfg(target_os = "linux")]
    #[test]
    fn saving_a_file_never_waits_on_the_node() {
        use std::time::Instant;
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, mnt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let a = Arc::new(rt.block_on(Agent::start_with(
            dir.path(),
            config(),
            "Voyager",
            dir.path().join("state"),
        )));
        let old = tree::create_file(&a.files, None, "song.txt").unwrap();
        let src = dir.path().join("src.txt");
        std::fs::write(&src, b"first take").unwrap();
        let (h, size) = rt.block_on(a.upload(old, &src)).unwrap();
        tree::set_content(&a.files, old, size, &h).unwrap();

        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        a.cfg.lock().unwrap().node = format!("ws://{}/sync", silent.local_addr().unwrap());

        let fs = DriveFs::new(a.clone(), rt.handle().clone()).with_deadlines(Deadlines {
            look: Duration::from_secs(1),
            data: Duration::from_secs(1),
            keep: Duration::from_secs(30),
        });
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-write-back-test".into())];
        config.n_threads = Some(2);
        let session = match fuser::spawn_mount(fs, mnt.path(), &config) {
            Ok(s) => s,
            Err(_) => return, // no FUSE here (a CI container)
        };

        let m = mnt.path().to_path_buf();
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let t = Instant::now();
            let new = std::fs::write(m.join("new.txt"), b"brand new").map_err(|e| e.raw_os_error());
            let over =
                std::fs::write(m.join("song.txt"), b"second take").map_err(|e| e.raw_os_error());
            let took = t.elapsed();
            let back = (
                std::fs::read(m.join("new.txt")).ok(),
                std::fs::read(m.join("song.txt")).ok(),
            );
            let state = xattr(&m.join("new.txt"), STATE);
            let upload = xattr(&m.join("new.txt"), UPLOAD);
            let _ = done.send((new, over, took, back, state, upload));
        });
        let got = outcome.recv_timeout(Duration::from_secs(30));
        drop(session);
        drop(silent);
        let (new, over, took, back, state, upload) =
            got.expect("the mount was still waiting after 30 s");
        assert_eq!(new, Ok(()));
        assert_eq!(over, Ok(()));
        assert!(took < Duration::from_secs(3), "two saves took {took:?}");
        assert_eq!(back.0.as_deref(), Some(&b"brand new"[..]));
        assert_eq!(back.1.as_deref(), Some(&b"second take"[..]));
        assert_eq!(state.as_deref(), Some("uploading"));
        assert_eq!(upload.as_deref(), Some("uploading"), "not tried yet");

        let new_h = drive_files::hash::of_bytes(b"brand new");
        let over_h = drive_files::hash::of_bytes(b"second take");
        let song = tree::lookup(&a.files, None, "song.txt").unwrap();
        assert_eq!(song.hash, over_h, "the tree points at the new bytes");
        assert!(a.pending.has(&new_h) && a.pending.has(&over_h));

        // The node answers again: the queued blobs go to it.
        let (url, node) = rt.block_on(crate::pending::agent_tests::fake_node(0, 200));
        a.cfg.lock().unwrap().node = url;
        rt.block_on(a.drain_pending(true));
        assert!(a.pending.list().is_empty(), "{:?}", a.pending.list());
        let blobs = rt.block_on(node.blobs.lock());
        assert_eq!(
            blobs.get(&new_h).map(Vec::as_slice),
            Some(&b"brand new"[..])
        );
        assert_eq!(
            blobs.get(&over_h).map(Vec::as_slice),
            Some(&b"second take"[..])
        );
    }

    /// An extended attribute of a file, as text.
    #[cfg(target_os = "linux")]
    fn xattr(path: &std::path::Path, name: &str) -> Option<String> {
        use std::os::unix::ffi::OsStrExt;
        let p = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let n = std::ffi::CString::new(name).unwrap();
        let mut buf = vec![0u8; 4096];
        // SAFETY: both names are NUL-terminated; the buffer is as long as said.
        let len =
            unsafe { libc::getxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if len < 0 {
            return None;
        }
        buf.truncate(len as usize);
        String::from_utf8(buf).ok()
    }

    /// A file only the node has, read through the mount by eight readers
    /// at once (and by one before, who gave up at its deadline): the node
    /// is asked for it once, and every reader gets its bytes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_only_the_node_has_is_fetched_once() {
        use std::sync::atomic::Ordering as O;
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, mnt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (url, node) = rt.block_on(crate::agent::fetch_tests::counting_node(
            Duration::from_millis(1500),
        ));
        // Big enough to take many reads.
        let bytes: Vec<u8> = (0..(3u32 << 20)).map(|i| (i % 251) as u8).collect();
        let h = drive_files::hash::of_bytes(&bytes);
        node.blobs.lock().unwrap().insert(h.clone(), bytes.clone());
        let a = Arc::new(rt.block_on(Agent::start_with(
            dir.path(),
            crate::agent::fetch_tests::config(&url),
            "Voyager",
            dir.path().join("state"),
        )));
        let far = tree::create_file(&a.files, None, "far.wav").unwrap();
        tree::set_content(&a.files, far, bytes.len() as u64, &h).unwrap();

        let fs = DriveFs::new(a.clone(), rt.handle().clone()).with_deadlines(Deadlines {
            look: Duration::from_secs(1),
            data: Duration::from_millis(1000),
            keep: Duration::from_secs(1),
        });
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-read-once-test".into())];
        config.n_threads = Some(4);
        let session = match fuser::spawn_mount(fs, mnt.path(), &config) {
            Ok(s) => s,
            Err(_) => return, // no FUSE here (a CI container)
        };

        let m = mnt.path().to_path_buf();
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = m.join("far.wav");
            // Past its deadline (1 s of the node's 1.5 s): the download goes on
            // without it, and the eight that come next wait on that one.
            let first = std::fs::read(&path).map_err(|e| e.raw_os_error());
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    let p = path.clone();
                    std::thread::spawn(move || std::fs::read(p).map_err(|e| e.raw_os_error()))
                })
                .collect();
            let got: Vec<_> = readers.into_iter().map(|t| t.join().unwrap()).collect();
            let _ = done.send((first, got));
        });
        let res = outcome.recv_timeout(Duration::from_secs(30));
        drop(session);
        let (first, got) = res.expect("the mount was still waiting after 30 s");
        assert_eq!(first, Err(Some(libc::ETIMEDOUT)));
        for g in got {
            assert!(
                g.as_ref().is_ok_and(|b| *b == bytes),
                "a reader got {:?}",
                g.map(|b| b.len())
            );
        }
        assert_eq!(node.gets.load(O::SeqCst), 1, "the node was asked once");
    }

    /// The ways programs save, through a real mount: in place, whole, by
    /// renaming a new file over the old one, with another program at the same
    /// file. After each the tree has one file with the new bytes, the same
    /// one as before; and what cannot be done says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn programs_save_the_ways_they_do() {
        use std::io::{Read, Seek, SeekFrom, Write};
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, mnt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let a = Arc::new(rt.block_on(Agent::start_with(
            dir.path(),
            config(),
            "Voyager",
            dir.path().join("state"),
        )));
        tree::create_page(&a.files, None, "Ideas.md", "p1").unwrap();
        let fs = DriveFs::new(a.clone(), rt.handle().clone());
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-saves-test".into())];
        config.n_threads = Some(4);
        let session = match fuser::spawn_mount(fs, mnt.path(), &config) {
            Ok(s) => s,
            Err(_) => return, // no FUSE here (a CI container)
        };
        let m = mnt.path().to_path_buf();
        let files = a.files.clone();
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let song = m.join("song.txt");
            let has = |text: &str| {
                assert_eq!(std::fs::read_to_string(m.join("song.txt")).unwrap(), text);
                let e = tree::lookup(&files, None, "song.txt").unwrap();
                assert_eq!(e.hash, drive_files::hash::of_bytes(text.as_bytes()));
                assert_eq!(e.size, text.len() as u64);
                e.id
            };
            std::fs::write(&song, "first").unwrap();
            let id = has("first");

            // In place, then the end cut off, with no handle and with one.
            let open = || File::options().read(true).write(true).open(&song).unwrap();
            let mut f = open();
            f.seek(SeekFrom::End(0)).unwrap();
            f.write_all(b" take").unwrap();
            f.sync_all().unwrap();
            drop(f);
            assert_eq!(has("first take"), id);
            assert_eq!(unsafe { truncate(&song, 5) }, 0);
            assert_eq!(has("first"), id);
            let f = open();
            f.set_len(3).unwrap();
            drop(f);
            assert_eq!(has("fir"), id);

            // Two programs at once: each sees the other's, neither undoes it.
            let (mut one, mut two) = (open(), open());
            one.write_all(b"F").unwrap();
            let mut seen = String::new();
            two.read_to_string(&mut seen).unwrap();
            assert_eq!(seen, "Fir");
            two.write_all(b"st").unwrap();
            drop(one);
            drop(two);
            assert_eq!(has("First"), id);

            // One that reads on (`tail -f`) while another adds line after
            // line: no line is written over the one before.
            let mut tail = File::open(&song).unwrap();
            let mut log = File::options().append(true).open(&song).unwrap();
            let mut text = String::from("First");
            for line in ["a\n", "bc\n", "def\n"] {
                log.write_all(line.as_bytes()).unwrap();
                text.push_str(line);
                let mut so_far = String::new();
                tail.seek(SeekFrom::Start(0)).unwrap();
                tail.read_to_string(&mut so_far).unwrap();
                assert_eq!(so_far, text);
            }
            drop(log);
            assert_eq!(has(&text), id);
            drop(tail);

            // As an editor does; the file stays the file it was.
            for text in ["second", "third"] {
                std::fs::write(m.join(".song.txt.tmp"), text).unwrap();
                std::fs::rename(m.join(".song.txt.tmp"), &song).unwrap();
                assert_eq!(has(text), id);
            }
            // The new file still open while it is renamed.
            let mut f = File::create(m.join("tmp2")).unwrap();
            f.write_all(b"four").unwrap();
            std::fs::rename(m.join("tmp2"), &song).unwrap();
            f.write_all(b"th").unwrap();
            drop(f);
            assert_eq!(has("fourth"), id);
            let live: Vec<String> = tree::files(&files)
                .into_iter()
                .map(|(p, _)| p)
                .filter(|p| !p.starts_with("Trash/"))
                .collect();
            assert_eq!(live.len(), 2, "{live:?}");

            // What cannot be done.
            let no = |r: std::io::Result<()>| r.unwrap_err().raw_os_error().unwrap();
            let folder = m.join("Folder");
            std::fs::create_dir_all(folder.join("inside")).unwrap();
            assert_eq!(no(std::fs::rename(&song, &folder)), libc::EISDIR);
            assert_eq!(no(std::fs::rename(&folder, &song)), libc::ENOTDIR);
            std::fs::create_dir(m.join("Other")).unwrap();
            let over = std::fs::rename(m.join("Other"), &folder);
            assert_eq!(no(over), libc::ENOTEMPTY);
            assert_eq!(no(std::fs::write(m.join("Ideas.md"), "x")), libc::EACCES);
            assert_eq!(no(std::fs::rename(&song, m.join("Ideas.md"))), libc::EACCES);
            assert_eq!(has("fourth"), id);
            let _ = done.send(());
        });
        let got = outcome.recv_timeout(Duration::from_secs(60));
        drop(session);
        got.expect("a save did not do what it should (see above), or never ended");
    }

    #[cfg(target_os = "linux")]
    unsafe fn truncate(path: &std::path::Path, len: i64) -> i32 {
        use std::os::unix::ffi::OsStrExt;
        let p = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the name is NUL-terminated.
        unsafe { libc::truncate(p.as_ptr(), len) }
    }

    /// A newer version arrives from another computer while a program has the
    /// file open to add to it: what it adds goes to the end of what it has,
    /// and both versions are there afterwards, whole.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_added_while_a_newer_version_arrives_goes_to_the_end() {
        use std::io::Write;
        if !std::path::Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, mnt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let a = Arc::new(rt.block_on(Agent::start_with(
            dir.path(),
            config(),
            "Voyager",
            dir.path().join("state"),
        )));
        let fs = DriveFs::new(a.clone(), rt.handle().clone());
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-append-test".into())];
        config.n_threads = Some(4);
        let session = match fuser::spawn_mount(fs, mnt.path(), &config) {
            Ok(s) => s,
            Err(_) => return, // no FUSE here (a CI container)
        };
        let (m, src) = (mnt.path().to_path_buf(), dir.path().join("newer"));
        let (b, handle) = (a.clone(), rt.handle().clone());
        let (done, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = m.join("log.txt");
            std::fs::write(&path, "one two three\n").unwrap();
            let id = tree::lookup(&b.files, None, "log.txt").unwrap().id;
            let mut log = File::options().append(true).open(&path).unwrap();
            log.write_all(b"four\n").unwrap();
            log.sync_all().unwrap();
            // Shorter than what the program has.
            std::fs::write(&src, "newer\n").unwrap();
            let (h, size) = handle.block_on(b.write_back(id, &src)).unwrap();
            tree::set_content(&b.files, id, size, &h).unwrap();
            b.commit_files();
            // (The system asks for the size again after a second.)
            std::thread::sleep(Duration::from_millis(1200));
            assert_eq!(std::fs::metadata(&path).unwrap().len(), 19);
            log.write_all(b"five\n").unwrap();
            drop(log);
            let _ = done.send(());
        });
        let got = outcome.recv_timeout(Duration::from_secs(60));
        drop(session);
        got.expect("the program could not write (see above), or never ended");
        let mut texts: Vec<String> = tree::files(&a.files)
            .into_iter()
            .map(|(_, e)| std::fs::read_to_string(a.cache_path(&e.hash).unwrap()).unwrap())
            .collect();
        texts.sort();
        assert_eq!(texts, ["newer\n", "one two three\nfour\nfive\n"]);
    }
}
