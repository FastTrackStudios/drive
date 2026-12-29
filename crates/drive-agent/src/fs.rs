//! The space's files as a file system (FUSE, Linux): every file is listed
//! whether or not its bytes are here; reading fetches them; writing keeps
//! the new bytes in a scratch file and, on close, commits them to this
//! device's cache (the node gets them in the background: write-back). Each file's
//! sync state is its `user.drive.state` extended attribute, and who holds
//! its bytes is `user.drive.holders`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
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

/// Attributes are re-read often: others change the tree.
const TTL: Duration = Duration::from_secs(1);

const STATE: &str = "user.drive.state";
const HOLDERS: &str = "user.drive.holders";
/// Why a saved file's bytes have not reached the node yet (present only
/// while they have not).
const UPLOAD: &str = "user.drive.upload";

/// An open file: a scratch copy when written to.
struct Open {
    id: TreeID,
    /// Shared so reads and writes use it after letting go of the open
    /// table's lock: one slow disk never stalls every other file
    /// (drive#63).
    scratch: Option<(PathBuf, Arc<File>)>,
    /// Reading: the blob's file in the cache, opened once (on open or the
    /// first read) and read by offset from then on.
    cached: Option<Arc<File>>,
    dirty: bool,
}

pub struct DriveFs {
    agent: Arc<Agent>,
    rt: Handle,
    /// How long a request waits on the node or a storage (drive#217).
    deadlines: Deadlines,
    inodes: Mutex<Inodes>,
    open: Mutex<HashMap<u64, Open>>,
    next_fh: AtomicU64,
    /// Each scratch file's own number (never shared by two writers).
    next_scratch: AtomicU64,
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
        DriveFs {
            agent,
            rt,
            deadlines: Deadlines::default(),
            inodes: Mutex::new(Inodes::default()),
            open: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            next_scratch: AtomicU64::new(1),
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

    /// A written file's bytes kept: committed to this device's cache (on
    /// the disk) and queued for the node, never waiting on the network
    /// (write-back, crate::pending); within the keep deadline all the same
    /// (a disk can hang too).
    fn keep(&self, id: TreeID, path: &std::path::Path) -> Result<(String, u64), Errno> {
        within(
            &self.rt,
            self.deadlines.keep,
            "keep",
            self.agent.write_back(id, path),
        )?
        .map_err(|e| {
            tracing::warn!(error = %e, "a saved file could not be kept");
            Errno::EIO
        })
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
                // A file being written shows its scratch size.
                let file = self
                    .open
                    .lock()
                    .expect("open")
                    .values()
                    .find(|o| o.id == e.id && o.scratch.is_some())
                    .and_then(|o| o.scratch.as_ref().map(|(_, f)| f.clone()));
                let scratch = file.and_then(|f| f.metadata().ok()).map(|m| m.len());
                (e.dir, scratch.unwrap_or(e.size), e.mtime)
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

    /// A new scratch file's path, for `id`: never one another writer has.
    fn scratch_path(&self, id: TreeID) -> Result<PathBuf, Errno> {
        let dir = self.agent.dir.join("scratch");
        std::fs::create_dir_all(&dir).map_err(|_| Errno::EIO)?;
        Ok(dir.join(format!(
            "{}-{}",
            tree::id_string(id).replace('@', "_"),
            self.next_scratch.fetch_add(1, Ordering::Relaxed)
        )))
    }

    /// A scratch copy of a file, holding its current bytes, for writing.
    fn scratch_for(&self, e: &Entry, truncate: bool) -> Result<(PathBuf, File), Errno> {
        let path = self.scratch_path(e.id)?;
        if !truncate && !e.hash.is_empty() {
            let src = self.fetch(&e.hash)?;
            std::fs::copy(src, &path).map_err(|_| Errno::EIO)?;
        }
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(truncate)
            .open(&path)
            .map_err(|_| Errno::EIO)?;
        Ok((path, f))
    }

    /// Upload a written file and record its new content.
    fn commit_scratch(&self, o: &Open) -> Result<(), Errno> {
        let Some((path, f)) = &o.scratch else {
            return Ok(());
        };
        self.upload_scratch(o.id, path, f)?;
        let _ = std::fs::remove_file(path);
        Ok(())
    }

    /// The scratch copy's bytes, as the file's content (the copy stays).
    fn upload_scratch(&self, id: TreeID, path: &std::path::Path, f: &File) -> Result<(), Errno> {
        let _ = f.sync_all();
        let (hash, size) = self.keep(id, path)?;
        tree::set_content(&self.agent.files, id, size, &hash).map_err(|_| Errno::EIO)?;
        self.agent.commit_files();
        Ok(())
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
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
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
                let mut open = self.open.lock().expect("open");
                // A truncate from open(O_TRUNC) comes without its handle
                // (the kernel sends it after the open, as a plain truncate):
                // then it truncates every handle writing this file.
                let writers: Vec<u64> = match fh.map(|f| f.0) {
                    Some(f) if open.get(&f).is_some_and(|o| o.scratch.is_some()) => vec![f],
                    _ => open
                        .iter()
                        .filter(|(_, o)| o.id == e.id && o.scratch.is_some())
                        .map(|(k, _)| *k)
                        .collect(),
                };
                if !writers.is_empty() {
                    for k in writers {
                        if let Some(o) = open.get_mut(&k) {
                            if let Some((_, f)) = &o.scratch {
                                f.set_len(size).map_err(|_| Errno::EIO)?;
                            }
                            o.dirty = true;
                        }
                    }
                } else if size == 0 {
                    drop(open);
                    let tmp = self.scratch_path(e.id)?;
                    std::fs::write(&tmp, b"").map_err(|_| Errno::EIO)?;
                    let uploaded = self.keep(e.id, &tmp);
                    let _ = std::fs::remove_file(&tmp);
                    let (hash, _) = uploaded?;
                    tree::set_content(&self.agent.files, e.id, 0, &hash).map_err(|_| Errno::EIO)?;
                    self.agent.commit_files();
                } else {
                    return Err(Errno::ENOTSUP);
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
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        let r = (|| {
            let from = self.id_of(parent)?;
            let to = self.id_of(newparent)?;
            let e =
                tree::lookup(&self.agent.files, from, Self::name(name)?).ok_or(Errno::ENOENT)?;
            let newname = Self::name(newname)?;
            // Replacing an existing file (editors save this way).
            if let Some(old) = tree::lookup(&self.agent.files, to, newname)
                && old.id != e.id
            {
                // The replaced file goes to the Trash (its bytes stay).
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

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let r = (|| {
            let e = self.entry_of(ino)?.ok_or(Errno::EISDIR)?;
            let write = !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY);
            let truncate = flags.0 & libc::O_TRUNC != 0;
            let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let (scratch, cached) = if write {
                let (path, f) = self.scratch_for(&e, truncate)?;
                (Some((path, Arc::new(f))), None)
            } else if e.hash.is_empty() {
                (None, None)
            } else {
                // Reading fetches the bytes now, once (a placeholder
                // becomes local), and keeps the cached file open.
                (None, Some(self.cached_file(&e.hash)?))
            };
            self.open.lock().expect("open").insert(
                fh,
                Open {
                    id: e.id,
                    scratch,
                    cached,
                    dirty: write && truncate,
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
            let n = {
                let file = self.open.lock().expect("open").get(&fh.0).and_then(|o| {
                    o.scratch
                        .as_ref()
                        .map(|(_, f)| f.clone())
                        .or_else(|| o.cached.clone())
                });
                let file = match file {
                    Some(f) => Some(f),
                    None => {
                        let e = self.entry_of(ino)?.ok_or(Errno::EISDIR)?;
                        if e.hash.is_empty() {
                            None
                        } else {
                            // Opened before its bytes came: fetched once,
                            // kept for the handle's next reads.
                            let f = self.cached_file(&e.hash)?;
                            if let Some(o) = self.open.lock().expect("open").get_mut(&fh.0) {
                                o.cached.get_or_insert_with(|| f.clone());
                            }
                            Some(f)
                        }
                    }
                };
                match file {
                    Some(f) => f.read_at(&mut buf, offset).map_err(|_| Errno::EIO)?,
                    None => 0,
                }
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
        // Marked dirty before the write, under the lock: a flush racing it
        // uploads again rather than missing it.
        let file = {
            let mut open = self.open.lock().expect("open");
            match open.get_mut(&fh.0) {
                Some(o) => match &o.scratch {
                    Some((_, f)) => {
                        o.dirty = true;
                        Ok(f.clone())
                    }
                    None => Err(Errno::EBADF),
                },
                None => Err(Errno::EBADF),
            }
        };
        match file.and_then(|f| f.write_at(data, offset).map_err(|_| Errno::EIO)) {
            Ok(n) => reply.written(n as u32),
            Err(e) => reply.error(e),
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
        let job = {
            let mut open = self.open.lock().expect("open");
            match open.get_mut(&fh.0) {
                Some(o) if o.dirty => match &o.scratch {
                    Some((path, f)) => {
                        o.dirty = false;
                        Some((o.id, path.clone(), f.clone()))
                    }
                    None => None,
                },
                _ => None,
            }
        };
        let Some((id, path, f)) = job else {
            return reply.ok();
        };
        match self.upload_scratch(id, &path, &f) {
            Ok(()) => reply.ok(),
            Err(e) => {
                if let Some(o) = self.open.lock().expect("open").get_mut(&fh.0) {
                    o.dirty = true;
                }
                reply.error(e)
            }
        }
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
        let o = self.open.lock().expect("open").remove(&fh.0);
        match o {
            Some(o) if o.dirty => match self.commit_scratch(&o) {
                Ok(()) => reply.ok(),
                Err(e) => reply.error(e),
            },
            Some(o) => {
                if let Some((path, _)) = o.scratch {
                    let _ = std::fs::remove_file(path);
                }
                reply.ok();
            }
            None => reply.ok(),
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
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill: bool,
        _owner: Owner,
        reply: ReplyCreate,
    ) {
        let r = (|| {
            let parent = self.id_of(parent)?;
            let name = Self::name(name)?;
            let id = match tree::lookup(&self.agent.files, parent, name) {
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
            let (path, f) = self.scratch_for(&e, true)?;
            let scratch = (path, Arc::new(f));
            self.open.lock().expect("open").insert(
                fh,
                Open {
                    id,
                    scratch: Some(scratch),
                    cached: None,
                    dirty: true,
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
        }
    }

    #[test]
    fn writers_of_one_file_get_scratch_files_of_their_own() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let cfg = config();
        let a = rt.block_on(Agent::start_with(
            dir.path(),
            cfg,
            "Voyager",
            dir.path().join("state"),
        ));
        let id = tree::create_file(&a.files, None, "take.wav").unwrap();
        let e = tree::entry(&a.files, id).unwrap();
        let fs = DriveFs::new(Arc::new(a), rt.handle().clone());
        // Two opens take their handles before either makes its scratch copy.
        fs.next_fh.fetch_add(1, Ordering::Relaxed);
        fs.next_fh.fetch_add(1, Ordering::Relaxed);
        let (one, mut f1) = fs.scratch_for(&e, true).unwrap();
        let (two, _) = fs.scratch_for(&e, true).unwrap();
        assert_ne!(one, two, "each writer has its own scratch file");
        use std::io::Write;
        f1.write_all(b"first writer").unwrap();
        assert_eq!(std::fs::read(&one).unwrap(), b"first writer");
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
}
