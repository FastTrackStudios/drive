//! Every device, as a read-only folder (`Devices/` at the top of the
//! mount):
//!
//! ```text
//! Devices/<device>/Locations/<location>/…   the folders it indexes
//! Devices/<device>/Disks/<disk>/…           every disk it has, live
//! ```
//!
//! **Locations** are built from the location indexes this device keeps a
//! copy of, so they list every file even while their computer is off.
//! Reading a file of this device's reads it in place; another computer's
//! is read a piece at a time straight from that computer over iroh when it
//! speaks protocol 4 with `provide` (drive#37), else brought whole through
//! the node, if it is on.
//!
//! **Disks** are the device's disks as browsing sees them
//! (docs/browse.md): its home folder, its system disk and every disk
//! mounted on it. This device's are read here, through the same confined,
//! read-only rules the node's browsing uses; another device's through the
//! node's `/browse` routes, with short timeouts, so an off or slow device
//! answers at once (its folders seen before, or "host is down") and never
//! holds the mount. A file's bytes come straight from that device over
//! iroh-blobs, verified, when it can be reached that way (drive#37), and
//! through the node's `/browse/.../file` otherwise. The mount points of
//! Drive itself are never entered.
//!
//! A symbolic link on one of this device's disks is one here too, leading
//! to its target's place under `Disks/`. Shown as the folder it leads to
//! (as it once was), a folder of links (`/nix/store`, a Wine prefix) is a
//! tree without an end to any program that walks the mount.
//!
//! `Devices/` holds an empty `.trackerignore`, which tells GNOME's file
//! indexer to leave the folder alone: under it is every disk of every
//! computer, this one's included.
//!
//! Extended attributes: `user.drive.state` (`here`, `cached`, `remote`,
//! `offline`) and, in locations, `user.drive.copies` (every location
//! holding the same content).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use drive_files::index::IndexEntry;
use drive_files::space::{self, Location};
use drive_proto::{DirEntry, LIST_MAX, Root};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry,
    ReplyOpen, ReplyStatfs, ReplyXattr, Request,
};
use tokio::runtime::Handle;

mod here;

use here::read_from;

use crate::agent::Agent;
use crate::browse::Rules;
use crate::deadline::{Deadlines, within};
use crate::inodes::PathInodes;
use crate::places::confined;
pub use crate::view::View;

const TTL: Duration = Duration::from_secs(5);
/// How long a disk folder's listing, and a device's disks, stand.
const LIST_KEEP: Duration = Duration::from_secs(10);
const ROOTS_KEEP: Duration = Duration::from_secs(30);
/// How long to wait for an online device's answer, and for the node's
/// memory of an offline one.
const QUICK: Duration = Duration::from_secs(4);
const OFF_QUICK: Duration = Duration::from_millis(1500);
/// A file of another device's disk is read this much at a time.
const CHUNK: u64 = 4 << 20;
const CHUNK_WAIT: Duration = Duration::from_secs(30);
const CHUNKS_KEPT: usize = 8;
/// A device that did not answer in time is not asked again for this long:
/// its disks answer "host is down" at once meanwhile.
const SLOW_REST: Duration = Duration::from_secs(60);
/// Beyond a browse request's own timeout, for whatever reqwest's does not
/// count (drive#217): the request is never waited on longer than both.
const ASK_SLACK: Duration = Duration::from_secs(2);
/// How long a piece straight from a device (over iroh) is waited on before
/// the node's path is taken instead (drive#37).
const DIRECT_WAIT: Duration = Duration::from_secs(10);
/// The most files whose iroh source (endpoint, hash, size) is kept.
const SOURCES_KEPT: usize = 256;

pub const LOCATIONS: &str = "Locations";
pub const DISKS: &str = "Disks";
/// The file that keeps GNOME's indexer out of a folder (localsearch's
/// `ignored-directories-with-content`).
const NO_INDEXING: &str = ".trackerignore";

/// A folder's rows as a program opened it: name and kind.
type Rows = Arc<Vec<(String, FileType)>>;

#[derive(Clone, Debug)]
enum Node {
    Root,
    /// [`NO_INDEXING`], empty.
    NoIndexing,
    /// A link on this device's disk: where it leads, from the folder it is
    /// in.
    Link(String),
    Device,
    Locations(String),
    Location(Location),
    Entry(Location, IndexEntry),
    Disks(String),
    Disk(String, Root),
    DiskEntry {
        device: String,
        root: Root,
        rel: String,
        entry: DirEntry,
    },
}

type Disks = Arc<Vec<(String, Root)>>;
type Listed = Arc<Vec<DirEntry>>;
/// A disk folder's listing is kept by (device, disk mount, folder).
type ListKey = (String, String, String);

/// A piece of another device's file: (file key, start, bytes).
type Piece = (String, u64, Arc<Vec<u8>>);

/// The last pieces read of other devices' files. Its lock is held only to
/// look a piece up or put one in, never while one is fetched: `read_disk`
/// once matched on the guard (which a `match` keeps for the whole
/// `match`), fetched on a miss and locked again to keep the piece. That
/// hung the FUSE worker, then every read of another device's disk behind
/// it, until the whole mount stopped answering.
#[derive(Default)]
struct Pieces(Mutex<Vec<Piece>>);

impl Pieces {
    /// Bytes `offset..end` of the file `key`: in a kept piece, or in the
    /// one `fetch` brings (`None`: nothing there), which is then kept (the
    /// oldest goes once [`CHUNKS_KEPT`] are).
    fn get_or_fetch<E>(
        &self,
        key: &str,
        offset: u64,
        end: u64,
        fetch: impl FnOnce() -> Result<Option<(u64, Vec<u8>)>, E>,
    ) -> Result<Option<Piece>, E> {
        let hit = |p: &Piece| p.0 == key && p.1 <= offset && p.1 + p.2.len() as u64 >= end;
        let kept = self
            .0
            .lock()
            .expect("pieces")
            .iter()
            .find(|p| hit(p))
            .cloned();
        if let Some(p) = kept {
            return Ok(Some(p));
        }
        let Some((start, body)) = fetch()? else {
            return Ok(None);
        };
        let p = (key.to_string(), start, Arc::new(body));
        let mut pieces = self.0.lock().expect("pieces");
        if pieces.len() >= CHUNKS_KEPT {
            pieces.remove(0);
        }
        pieces.push(p.clone());
        Ok(Some(p))
    }
}

pub struct DevicesFs {
    agent: Arc<Agent>,
    view: Arc<RwLock<View>>,
    rt: Handle,
    /// How long a request waits on the index database or the node.
    deadlines: Deadlines,
    /// Added to every inode this hands out (its root is `base + 1`), so it
    /// can share one mount's inode space with the Drive tree.
    base: u64,
    /// Every path the kernel holds (and those just listed), by inode: let
    /// go as the kernel forgets them, so a walk of every device's disks
    /// does not stay in memory for good.
    paths: Mutex<PathInodes>,
    /// Never entered: the mount points of Drive itself.
    guard: Vec<PathBuf>,
    disks: Mutex<HashMap<String, (Instant, Disks)>>,
    lists: Mutex<HashMap<ListKey, (Instant, Listed)>>,
    pieces: Pieces,
    /// Devices that last timed out, and when.
    slow: Mutex<HashMap<String, Instant>>,
    /// Where each file read straight from its device is served (by the
    /// same key as its pieces), so its device is asked once, not per piece.
    sources: Mutex<HashMap<String, drive_transfer::Source>>,
    /// Devices whose direct path last failed, and when: the node's path is
    /// taken for them until [`SLOW_REST`] has passed.
    no_direct: Mutex<HashMap<String, Instant>>,
    direct_wait: Duration,
    /// Folders being read, each as it was when it was opened: a program
    /// reads one a piece at a time, and it is listed once, not once a piece.
    reading: Mutex<HashMap<u64, Rows>>,
    /// This device's files being read, open on its disk.
    open: Mutex<HashMap<u64, Arc<File>>>,
    /// The next handle of either (0 is none).
    next_fh: AtomicU64,
    uid: u32,
    gid: u32,
}

impl DevicesFs {
    pub fn new(
        agent: Arc<Agent>,
        view: Arc<RwLock<View>>,
        rt: Handle,
        base: u64,
        guard: Vec<PathBuf>,
    ) -> DevicesFs {
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        DevicesFs {
            agent,
            view,
            rt,
            deadlines: Deadlines::default(),
            base,
            paths: Mutex::new(PathInodes::with_root(base + 1, "")),
            guard,
            disks: Mutex::new(HashMap::new()),
            lists: Mutex::new(HashMap::new()),
            pieces: Pieces::default(),
            slow: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            no_direct: Mutex::new(HashMap::new()),
            direct_wait: DIRECT_WAIT,
            reading: Mutex::new(HashMap::new()),
            open: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            uid,
            gid,
        }
    }

    /// Wait at most `wait` on a device's direct path before the node's.
    #[cfg(test)]
    pub(crate) fn with_direct_wait(mut self, wait: Duration) -> DevicesFs {
        self.direct_wait = wait;
        self
    }

    /// The top folder's inode.
    pub fn root_ino(&self) -> INodeNo {
        INodeNo(self.base + 1)
    }

    /// The top folder's attributes.
    pub fn root_attr(&self) -> FileAttr {
        self.attr(self.root_ino(), &Node::Root)
    }

    /// The inode of `path`, for a listing (the kernel does not hold it).
    fn ino(&self, path: &str) -> INodeNo {
        INodeNo(self.paths.lock().expect("paths").ino(path))
    }

    fn path(&self, ino: INodeNo) -> Result<String, Errno> {
        self.paths
            .lock()
            .expect("paths")
            .path(ino.0)
            .map(str::to_string)
            .ok_or(Errno::ENOENT)
    }

    /// `name` in folder `parent`, as a lookup answers it: its attributes,
    /// with an inode the kernel holds until it forgets it.
    pub(crate) fn entry(&self, parent: INodeNo, name: &OsStr) -> Result<FileAttr, Errno> {
        let path = join(&self.path(parent)?, name.to_str().ok_or(Errno::ENOENT)?);
        let node = self.resolve(&path)?;
        let ino = INodeNo(self.paths.lock().expect("paths").looked_up(&path));
        Ok(self.attr(ino, &node))
    }

    /// The kernel gives back `n` lookups of `ino`.
    pub(crate) fn forget_inode(&self, ino: INodeNo, n: u64) {
        self.paths.lock().expect("paths").forget(ino.0, n);
    }

    /// How many paths this keeps an inode for.
    #[cfg(test)]
    pub(crate) fn inodes_kept(&self) -> usize {
        self.paths.lock().expect("paths").len()
    }

    fn me(&self) -> String {
        self.view.read().expect("view").me.clone()
    }

    fn online(&self, device: &str) -> bool {
        self.view.read().expect("view").online.contains(device)
    }

    fn resolve(&self, path: &str) -> Result<Node, Errno> {
        if path.is_empty() {
            return Ok(Node::Root);
        }
        if path == NO_INDEXING {
            return Ok(Node::NoIndexing);
        }
        let mut parts = path.splitn(4, '/');
        let dev = self
            .view
            .read()
            .expect("view")
            .device_by_name(parts.next().unwrap_or_default())
            .ok_or(Errno::ENOENT)?
            .to_string();
        match parts.next() {
            None => Ok(Node::Device),
            Some(LOCATIONS) => {
                let Some(lname) = parts.next() else {
                    return Ok(Node::Locations(dev));
                };
                let loc = self
                    .view
                    .read()
                    .expect("view")
                    .locations
                    .iter()
                    .find(|l| l.device == dev && l.name == lname)
                    .cloned()
                    .ok_or(Errno::ENOENT)?;
                let Some(rel) = parts.next() else {
                    return Ok(Node::Location(loc));
                };
                let e = within(
                    &self.rt,
                    self.deadlines.look,
                    "index entry",
                    self.agent.index_entry(&loc.id, rel),
                )?
                .ok_or(Errno::ENOENT)?;
                Ok(Node::Entry(loc, e))
            }
            Some(DISKS) => {
                let Some(name) = parts.next() else {
                    return Ok(Node::Disks(dev));
                };
                let root = self
                    .disks(&dev)?
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, r)| r.clone())
                    .ok_or(Errno::ENOENT)?;
                let Some(rel) = parts.next() else {
                    return Ok(Node::Disk(dev, root));
                };
                if dev == self.me() {
                    return self.here(dev, root, rel);
                }
                let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
                let entry = self
                    .listing(&dev, &root, dir)?
                    .iter()
                    .find(|e| e.name == name)
                    .cloned()
                    .ok_or(Errno::ENOENT)?;
                Ok(Node::DiskEntry {
                    device: dev,
                    root,
                    rel: rel.to_string(),
                    entry,
                })
            }
            Some(_) => Err(Errno::ENOENT),
        }
    }

    fn children(&self, node: &Node) -> Result<Vec<(String, FileType)>, Errno> {
        const FOLDER: FileType = FileType::Directory;
        let tree_list = |loc: &Location, at: &str| -> Result<Vec<(String, FileType)>, Errno> {
            let list = within(
                &self.rt,
                self.deadlines.look,
                "index listing",
                self.agent.index_list(&loc.id, at),
            )?;
            Ok(list
                .iter()
                .map(|e| (e.name().to_string(), kind_of(e.dir)))
                .collect())
        };
        let disk_list = |device: &str, root: &Root, rel: &str| {
            if device == self.me() {
                self.list_here(root, rel)
            } else {
                Ok(kinds(&self.listing(device, root, rel)?))
            }
        };
        Ok(match node {
            Node::Root => {
                let v = self.view.read().expect("view");
                let devices = v.devices.iter().map(|(_, n)| (n.clone(), FOLDER));
                std::iter::once((NO_INDEXING.into(), FileType::RegularFile))
                    .chain(devices)
                    .collect()
            }
            Node::Device => vec![(LOCATIONS.into(), FOLDER), (DISKS.into(), FOLDER)],
            Node::Locations(d) => {
                let v = self.view.read().expect("view");
                v.locations
                    .iter()
                    .filter(|l| &l.device == d)
                    .map(|l| (l.name.clone(), FOLDER))
                    .collect()
            }
            Node::Location(l) => tree_list(l, "")?,
            Node::Entry(l, e) if e.dir => tree_list(l, &e.path)?,
            Node::Disks(d) => self
                .disks(d)?
                .iter()
                .map(|(n, _)| (n.clone(), FOLDER))
                .collect(),
            Node::Disk(d, r) => disk_list(d, r, "")?,
            Node::DiskEntry {
                device,
                root,
                rel,
                entry,
            } if entry.dir => disk_list(device, root, rel)?,
            Node::Entry(..) | Node::DiskEntry { .. } | Node::NoIndexing | Node::Link(_) => {
                return Err(Errno::ENOTDIR);
            }
        })
    }

    /// A folder's rows, `.` and `..` first.
    fn rows(&self, ino: INodeNo) -> Result<Rows, Errno> {
        let node = self.resolve(&self.path(ino)?)?;
        let dots = [".", ".."].map(|n| (n.to_string(), FileType::Directory));
        let mut rows = Vec::from(dots);
        rows.extend(self.children(&node)?);
        Ok(Arc::new(rows))
    }

    fn handle(&self) -> FileHandle {
        FileHandle(self.next_fh.fetch_add(1, Ordering::Relaxed))
    }

    fn attr(&self, ino: INodeNo, node: &Node) -> FileAttr {
        let (dir, size, mtime) = match node {
            Node::Entry(_, e) => (e.dir, e.size, e.mtime),
            Node::Location(l) => (true, 0, l.built),
            Node::DiskEntry { entry, .. } => (entry.dir, entry.size, entry.mtime),
            Node::NoIndexing => (false, 0, 0),
            Node::Link(to) => (false, to.len() as u64, 0),
            _ => (true, 0, 0),
        };
        let link = matches!(node, Node::Link(_));
        let t = UNIX_EPOCH + Duration::from_millis(mtime.max(0) as u64);
        FileAttr {
            ino,
            size,
            blocks: size.div_ceil(512),
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if link {
                FileType::Symlink
            } else {
                kind_of(dir)
            },
            perm: match (link, dir) {
                (true, _) => 0o777,
                (_, true) => 0o555,
                _ => 0o444,
            },
            nlink: if dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    // ── disks ───────────────────────────────────────────────────────────

    /// A device's disks, each with the folder name it is shown by.
    fn disks(&self, device: &str) -> Result<Disks, Errno> {
        if let Some((at, d)) = self.disks.lock().expect("disks").get(device)
            && at.elapsed() < ROOTS_KEEP
        {
            return Ok(d.clone());
        }
        let roots = if device == self.me() {
            self.agent.browse_roots()
        } else {
            let wait = if self.online(device) {
                QUICK
            } else {
                OFF_QUICK
            };
            #[derive(serde::Deserialize)]
            struct Answer {
                roots: Vec<Root>,
            }
            match self.ask(device, "roots", &[], None, wait) {
                Ok((200, body)) => serde_json::from_slice::<Answer>(&body)
                    .map(|a| a.roots)
                    .unwrap_or_else(|_| self.registry_roots(device)),
                _ => self.registry_roots(device),
            }
        };
        let d = Arc::new(folder_names(roots));
        self.disks
            .lock()
            .expect("disks")
            .insert(device.to_string(), (Instant::now(), d.clone()));
        Ok(d)
    }

    /// What the registry says a device's disks are (when its node cannot).
    fn registry_roots(&self, device: &str) -> Vec<Root> {
        space::volumes(&self.agent.space)
            .into_iter()
            .filter(|v| v.device == device)
            .map(|v| Root {
                mount: v.mount,
                name: v.name,
                fs: v.fs,
                total: v.total.max(0) as u64,
                free: v.free.max(0) as u64,
                removable: v.removable,
                home: false,
            })
            .collect()
    }

    /// The rules this device's disks are read by: the node's own, and
    /// never Drive's mount points.
    fn rules(&self) -> Result<Rules, Errno> {
        let me = self.me();
        let roots: Vec<Root> = self.disks(&me)?.iter().map(|(_, r)| r.clone()).collect();
        let mut rules = Rules::new(&roots, &self.agent.dir);
        rules.deny.extend(self.guard.iter().cloned());
        Ok(rules)
    }

    /// `rel` on this device's disk `root`, on disk, inside the rules.
    fn local_path(&self, root: &Root, rel: &str) -> Result<PathBuf, Errno> {
        // Before anything on disk is looked at: resolving a path inside
        // this very mount would ask the mount itself.
        if guarded(&self.guard, Path::new(&root.mount), rel) {
            return Err(Errno::EACCES);
        }
        self.rules()?
            .resolve(&root.mount, rel)
            .map_err(|why| errno_of_refusal(&why))
    }

    /// A folder of another device's disk, every page of it.
    fn listing(&self, device: &str, root: &Root, rel: &str) -> Result<Listed, Errno> {
        let key = (device.to_string(), root.mount.clone(), rel.to_string());
        if let Some((at, l)) = self.lists.lock().expect("lists").get(&key)
            && at.elapsed() < LIST_KEEP
        {
            return Ok(l.clone());
        }
        let mut all: Vec<DirEntry> = Vec::new();
        let wait = if self.online(device) {
            QUICK
        } else {
            OFF_QUICK
        };
        #[derive(serde::Deserialize)]
        struct Page {
            entries: Vec<DirEntry>,
            total: u32,
        }
        loop {
            let (offset, limit) = (all.len().to_string(), LIST_MAX.to_string());
            let q = [
                ("root", root.mount.as_str()),
                ("path", rel),
                ("offset", offset.as_str()),
                ("limit", limit.as_str()),
                ("hidden", "1"),
            ];
            let page: Page = match self.ask(device, "list", &q, None, wait)? {
                (200, body) => serde_json::from_slice(&body).map_err(|_| Errno::EIO)?,
                (code, _) => return Err(errno_of_status(code)),
            };
            let done =
                page.entries.is_empty() || all.len() + page.entries.len() >= page.total as usize;
            all.extend(page.entries);
            if done {
                break;
            }
        }
        // Drive's own mount points are never shown (nor entered).
        let base = Path::new(&root.mount).join(rel);
        all.retain(|e| !self.guard.iter().any(|g| base.join(&e.name) == *g));
        let l = Arc::new(all);
        let mut lists = self.lists.lock().expect("lists");
        lists.retain(|_, (at, _)| at.elapsed() < LIST_KEEP);
        lists.insert(key, (Instant::now(), l.clone()));
        Ok(l)
    }

    /// Up to `size` bytes of a disk's file from `offset`.
    pub(crate) fn read_disk(
        &self,
        device: &str,
        root: &Root,
        rel: &str,
        entry: &DirEntry,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>, Errno> {
        if device == self.me() {
            return read_from(&self.open_here(root, rel)?, offset, size);
        }
        if !self.online(device) {
            return Err(Errno::EHOSTDOWN);
        }
        if offset >= entry.size {
            return Ok(Vec::new());
        }
        let key = format!(
            "{device}\n{}\n{rel}\n{}\n{}",
            root.mount, entry.size, entry.mtime
        );
        let end = (offset + u64::from(size)).min(entry.size);
        let fetched = self.pieces.get_or_fetch(&key, offset, end, || {
            let start = offset - offset % CHUNK;
            let file = Path::new(&root.mount).join(rel);
            let ask = || crate::apps::peer::Ask::ProvidePath {
                path: file.to_string_lossy().into_owned(),
            };
            if let Some(body) = self.direct_piece(device, &key, ask, start) {
                return Ok(Some((start, body)));
            }
            let range = format!("bytes={start}-{}", start + CHUNK - 1);
            let q = [("root", root.mount.as_str()), ("path", rel)];
            match self.ask(device, "file", &q, Some(range), CHUNK_WAIT)? {
                (206, b) => Ok(Some((start, b))),
                (200, b) => Ok(Some((0, b))),
                (416, _) => Ok(None),
                (code, _) => Err(errno_of_status(code)),
            }
        })?;
        let Some(piece) = fetched else {
            return Ok(Vec::new());
        };
        let from = (offset - piece.1) as usize;
        let to = ((end - piece.1) as usize).min(piece.2.len());
        Ok(piece.2.get(from..to).unwrap_or_default().to_vec())
    }

    /// Bytes `start..start + CHUNK` of another device's file straight from
    /// it over iroh-blobs, verified (drive#37). `None` when it may not be
    /// read that way (an agent of version 3 or without `provide`, no
    /// endpoint, this device not serving over iroh) or it failed or took
    /// longer than its wait: the caller takes the node's path, and the
    /// device is not tried directly again for a while.
    fn direct_piece(
        &self,
        device: &str,
        key: &str,
        ask: impl FnOnce() -> crate::apps::peer::Ask,
        start: u64,
    ) -> Option<Vec<u8>> {
        if self
            .no_direct
            .lock()
            .expect("no direct")
            .get(device)
            .is_some_and(|t| t.elapsed() < SLOW_REST)
        {
            return None;
        }
        let apps = self.agent.direct_to(device)?;
        let span = tracing::info_span!(
            "drive.devices.direct",
            transfer.at = start,
            transfer.bytes = tracing::field::Empty,
            transfer.outcome = tracing::field::Empty,
            transfer.why = tracing::field::Empty,
        );
        let _in = span.enter();
        let known = self.sources.lock().expect("sources").get(key).cloned();
        let wait = self.direct_wait;
        let got = self.rt.block_on(async {
            tokio::time::timeout(wait, async {
                let src = match known {
                    Some(s) => s,
                    None => apps.source_of(device, &ask()).await?,
                };
                let body = apps.read_range(src.clone(), start, start + CHUNK).await?;
                Ok::<_, String>((src, body))
            })
            .await
            .unwrap_or_else(|_| Err("no answer in time".into()))
        });
        match got {
            Ok((src, body)) => {
                let mut sources = self.sources.lock().expect("sources");
                if sources.len() >= SOURCES_KEPT {
                    sources.clear();
                }
                sources.insert(key.to_string(), src);
                span.record("transfer.bytes", body.len() as u64);
                span.record("transfer.outcome", "direct");
                Some(body)
            }
            Err(why) => {
                self.sources.lock().expect("sources").remove(key);
                self.no_direct
                    .lock()
                    .expect("no direct")
                    .insert(device.to_string(), Instant::now());
                span.record("transfer.outcome", "fell_back");
                span.record("transfer.why", why.as_str());
                None
            }
        }
    }

    /// Whether `device`'s files are read straight from it now.
    fn direct(&self, device: &str) -> bool {
        !self
            .no_direct
            .lock()
            .expect("no direct")
            .get(device)
            .is_some_and(|t| t.elapsed() < SLOW_REST)
            && self.agent.direct_to(device).is_some()
    }

    /// Ask the node about another device's disks: `GET /browse/{space}/
    /// {device}/{route}`, waiting at most `wait`.
    fn ask(
        &self,
        device: &str,
        route: &str,
        query: &[(&str, &str)],
        range: Option<String>,
        wait: Duration,
    ) -> Result<(u16, Vec<u8>), Errno> {
        if self
            .slow
            .lock()
            .expect("slow")
            .get(device)
            .is_some_and(|t| t.elapsed() < SLOW_REST)
        {
            return Err(Errno::EHOSTDOWN);
        }
        let (node, space) = {
            let c = self.agent.cfg.lock().expect("cfg");
            (c.node_http(), c.space.clone())
        };
        let mut url = reqwest::Url::parse(&node).map_err(|_| Errno::EIO)?;
        url.path_segments_mut()
            .map_err(|()| Errno::EIO)?
            .pop_if_empty()
            .extend(["browse", space.as_str(), device, route]);
        let span = tracing::info_span!(
            "drive.devices.ask",
            browse.route = route,
            browse.status = tracing::field::Empty,
            browse.bytes = tracing::field::Empty,
            browse.outcome = tracing::field::Empty,
        );
        let _in = span.enter();
        let asked = within(&self.rt, wait + ASK_SLACK, "browse", async {
            let mut req = self.agent.http().get(url).query(query).timeout(wait);
            if let Some(r) = range {
                req = req.header(reqwest::header::RANGE, r);
            }
            let res = req.send().await?;
            let status = res.status().as_u16();
            let body = res.bytes().await?;
            Ok::<_, reqwest::Error>((status, body.to_vec()))
        });
        let r = match asked {
            Ok(r) => r,
            Err(_) => {
                self.slow
                    .lock()
                    .expect("slow")
                    .insert(device.to_string(), Instant::now());
                span.record("browse.outcome", "timeout");
                return Err(if self.online(device) {
                    Errno::ETIMEDOUT
                } else {
                    Errno::EHOSTDOWN
                });
            }
        };
        match r {
            Ok((status, body)) => {
                if status == 504 {
                    self.slow
                        .lock()
                        .expect("slow")
                        .insert(device.to_string(), Instant::now());
                } else {
                    self.slow.lock().expect("slow").remove(device);
                }
                span.record("browse.status", status);
                span.record("browse.bytes", body.len() as u64);
                span.record(
                    "browse.outcome",
                    if status < 400 { "ok" } else { "refused" },
                );
                Ok((status, body))
            }
            Err(e) => {
                let timed_out = e.is_timeout();
                if timed_out {
                    self.slow
                        .lock()
                        .expect("slow")
                        .insert(device.to_string(), Instant::now());
                }
                span.record(
                    "browse.outcome",
                    if timed_out { "timeout" } else { "failed" },
                );
                Err(if !self.online(device) {
                    Errno::EHOSTDOWN
                } else if timed_out {
                    Errno::ETIMEDOUT
                } else {
                    Errno::EIO
                })
            }
        }
    }

    // ── locations ───────────────────────────────────────────────────────

    fn state(&self, loc: &Location, e: &IndexEntry) -> &'static str {
        let v = self.view.read().expect("view");
        if loc.device == v.me {
            "here"
        } else if self.agent.remote_copy(loc, e).is_ok_and(|p| p.exists()) {
            "cached"
        } else if v.online.contains(&loc.device) {
            "remote"
        } else {
            "offline"
        }
    }

    /// Up to `size` bytes of a location's file from `offset`: here, in the
    /// copy kept from before, a piece at a time straight from its device
    /// over iroh (drive#37), else from the copy brought whole through the
    /// node.
    pub(crate) fn read_entry(
        &self,
        loc: &Location,
        e: &IndexEntry,
        offset: u64,
        size: u32,
    ) -> Result<Vec<u8>, Errno> {
        let read_file = |path: PathBuf| {
            let mut buf = vec![0u8; size as usize];
            let n = File::open(path)
                .and_then(|f| f.read_at(&mut buf, offset))
                .map_err(|_| Errno::EIO)?;
            buf.truncate(n);
            Ok(buf)
        };
        let theirs = loc.device != self.me() && loc.storage.is_empty();
        if theirs
            && self.online(&loc.device)
            && !self.agent.remote_copy(loc, e).is_ok_and(|p| p.exists())
            && self.direct(&loc.device)
        {
            if offset >= e.size {
                return Ok(Vec::new());
            }
            let key = format!("{}\n{}\n{}\n{}", loc.id, e.path, e.size, e.mtime);
            let end = (offset + u64::from(size)).min(e.size);
            let got = self.pieces.get_or_fetch(&key, offset, end, || {
                let start = offset - offset % CHUNK;
                let ask = || crate::apps::peer::Ask::ProvideLocation {
                    location: loc.id.clone(),
                    path: e.path.clone(),
                };
                self.direct_piece(&loc.device, &key, ask, start)
                    .map(|body| Some((start, body)))
                    .ok_or(())
            });
            if let Ok(Some(piece)) = got {
                let from = (offset - piece.1) as usize;
                let to = ((end - piece.1) as usize).min(piece.2.len());
                return Ok(piece.2.get(from..to).unwrap_or_default().to_vec());
            }
            if let Ok(None) = got {
                return Ok(Vec::new());
            }
        }
        read_file(self.local_file(loc, e)?)
    }

    /// The file's bytes on this disk: in place, or brought from its device.
    fn local_file(&self, loc: &Location, e: &IndexEntry) -> Result<PathBuf, Errno> {
        let me = self.me();
        if loc.device == me && loc.storage.is_empty() {
            return confined(Path::new(&loc.path), &e.path, &self.agent.dir).ok_or(Errno::EACCES);
        }
        let cached = self.agent.remote_copy(loc, e).map_err(|_| Errno::EACCES)?;
        if cached.exists() {
            return Ok(cached);
        }
        if !self.online(&loc.device) && loc.storage.is_empty() {
            return Err(Errno::EHOSTDOWN);
        }
        let (node, space) = {
            let c = self.agent.cfg.lock().expect("cfg");
            (c.node_http(), c.space.clone())
        };
        let url = format!("{node}/fetch/{space}/{}", loc.id);
        let wait = self.deadlines.data;
        let bytes = within(&self.rt, wait, "fetch from a location", async {
            let r = self
                .agent
                .http()
                .get(&url)
                .query(&[("path", e.path.as_str())])
                .timeout(wait)
                .send()
                .await
                .map_err(|x| x.to_string())?;
            if !r.status().is_success() {
                return Err(format!("{}: {}", r.status(), r.text().await.unwrap_or_default()));
            }
            r.bytes().await.map_err(|x| x.to_string())
        })?
        .map_err(|why| {
                tracing::warn!(fetch.location = %loc.name, fetch.why = %why, "a file could not be brought here");
                Errno::EIO
            })?;
        let _ = std::fs::create_dir_all(cached.parent().expect("a parent"));
        crate::agent::write_atomic(&cached, &bytes).map_err(|_| Errno::EIO)?;
        Ok(cached)
    }

    fn xattr(&self, node: &Node, name: &str) -> Result<Vec<u8>, Errno> {
        match (node, name) {
            (Node::Entry(loc, e), "user.drive.state") if !e.dir => {
                Ok(self.state(loc, e).as_bytes().to_vec())
            }
            (Node::Entry(_, e), "user.drive.copies") if !e.dir => {
                let copies = within(
                    &self.rt,
                    self.deadlines.look,
                    "copies",
                    self.agent.index_db.copies(&e.sampled, Some(e.size)),
                )?
                .unwrap_or_default();
                let v = self.view.read().expect("view");
                let list: Vec<String> = copies
                    .iter()
                    .filter_map(|(lid, c)| {
                        let l = v.locations.iter().find(|l| &l.id == lid)?;
                        Some(format!(
                            "{}/{}/{}",
                            v.device_name(&l.device),
                            l.name,
                            c.path
                        ))
                    })
                    .collect();
                Ok(list.join("\n").into_bytes())
            }
            (Node::DiskEntry { device, entry, .. }, "user.drive.state") if !entry.dir => {
                let state = if *device == self.me() {
                    "here"
                } else if self.online(device) {
                    "remote"
                } else {
                    "offline"
                };
                Ok(state.as_bytes().to_vec())
            }
            _ => Err(Errno::ENODATA),
        }
    }
}

fn kind_of(dir: bool) -> FileType {
    if dir {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}

/// A listing's entries, each with its kind.
fn kinds(l: &[DirEntry]) -> Vec<(String, FileType)> {
    l.iter().map(|e| (e.name.clone(), kind_of(e.dir))).collect()
}

/// A folder name for each disk: its own name, made unique (` (2)`, …) and
/// without slashes.
fn folder_names(roots: Vec<Root>) -> Vec<(String, Root)> {
    let mut out: Vec<(String, Root)> = Vec::new();
    for r in roots {
        let base = match r.name.replace('/', "-") {
            n if n.trim().is_empty() => "Disk".to_string(),
            n => n,
        };
        let mut name = base.clone();
        let mut n = 2;
        while out.iter().any(|(x, _)| *x == name) {
            name = format!("{base} ({n})");
            n += 1;
        }
        out.push((name, r));
    }
    out
}

/// Whether `rel` under `root` is (or is inside) one of the guarded paths,
/// judged by name alone: nothing on disk is looked at.
fn guarded(guard: &[PathBuf], root: &Path, rel: &str) -> bool {
    let full = root.join(rel.trim_matches('/'));
    guard.iter().any(|g| full.starts_with(g))
}

/// The error a browsing refusal (docs/browse.md) is to a program.
fn errno_of_refusal(why: &str) -> Errno {
    if why.contains("no such") || why.contains("No such") {
        Errno::ENOENT
    } else if why.contains("not a folder") || why.contains("Not a directory") {
        Errno::ENOTDIR
    } else {
        Errno::EACCES
    }
}

/// The error a node's answer is to a program.
fn errno_of_status(code: u16) -> Errno {
    match code {
        404 => Errno::ENOENT,
        401 | 403 => Errno::EACCES,
        503 => Errno::EHOSTDOWN,
        504 => Errno::ETIMEDOUT,
        _ => Errno::EIO,
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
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

impl Filesystem for DevicesFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.entry(parent, name) {
            Ok(a) => reply.entry(&TTL, &a, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.forget_inode(ino, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.path(ino).and_then(|p| self.resolve(&p)) {
            Ok(n) => reply.attr(&TTL, &self.attr(ino, &n)),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let opened = self.reading.lock().expect("reading").get(&fh.0).cloned();
        let rows = opened.map_or_else(|| self.rows(ino), Ok);
        let (path, rows) = match (self.path(ino), rows) {
            (Ok(path), Ok(rows)) => (path, rows),
            (Err(e), _) | (_, Err(e)) => return reply.error(e),
        };
        for (i, (name, kind)) in rows.iter().enumerate().skip(offset as usize) {
            let at = match i {
                0 | 1 => ino,
                _ => self.ino(&join(&path, name)),
            };
            if reply.add(at, (i + 1) as u64, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.rows(ino) {
            Ok(rows) => {
                let fh = self.handle();
                self.reading.lock().expect("reading").insert(fh.0, rows);
                reply.opened(fh, FopenFlags::empty());
            }
            Err(e) => reply.error(e),
        }
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        self.reading.lock().expect("reading").remove(&fh.0);
        reply.ok();
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.path(ino).and_then(|p| self.resolve(&p)) {
            Ok(Node::Link(to)) => reply.data(to.as_bytes()),
            Ok(_) => reply.error(Errno::EINVAL),
            Err(e) => reply.error(e),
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
        self.open.lock().expect("open").remove(&fh.0);
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        if !matches!(flags.acc_mode(), OpenAccMode::O_RDONLY) {
            return reply.error(Errno::EROFS);
        }
        match self.path(ino).and_then(|p| self.resolve(&p)) {
            // Read a piece at a time straight from its device (drive#37):
            // nothing to bring here first.
            Ok(Node::Entry(loc, e))
                if !e.dir
                    && loc.device != self.me()
                    && loc.storage.is_empty()
                    && self.online(&loc.device)
                    && self.direct(&loc.device) =>
            {
                reply.opened(FileHandle(0), FopenFlags::empty())
            }
            Ok(Node::Entry(loc, e)) if !e.dir => match self.local_file(&loc, &e) {
                Ok(_) => reply.opened(FileHandle(0), FopenFlags::empty()),
                Err(err) => reply.error(err),
            },
            Ok(Node::NoIndexing) => reply.opened(FileHandle(0), FopenFlags::empty()),
            Ok(Node::DiskEntry {
                device,
                root,
                rel,
                entry,
            }) if !entry.dir && device == self.me() => match self.open_here(&root, &rel) {
                Ok(f) => {
                    let fh = self.handle();
                    self.open.lock().expect("open").insert(fh.0, Arc::new(f));
                    reply.opened(fh, FopenFlags::empty())
                }
                Err(e) => reply.error(e),
            },
            Ok(Node::DiskEntry { device, entry, .. }) if !entry.dir => {
                if self.online(&device) {
                    reply.opened(FileHandle(0), FopenFlags::empty())
                } else {
                    reply.error(Errno::EHOSTDOWN)
                }
            }
            Ok(_) => reply.error(Errno::EISDIR),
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
        let opened = self.open.lock().expect("open").get(&fh.0).cloned();
        if let Some(f) = opened {
            return match read_from(&f, offset, size) {
                Ok(b) => reply.data(&b),
                Err(e) => reply.error(e),
            };
        }
        let r = (|| match self.resolve(&self.path(ino)?)? {
            Node::NoIndexing => Ok(Vec::new()),
            Node::Entry(loc, e) if !e.dir => self.read_entry(&loc, &e, offset, size),
            Node::DiskEntry {
                device,
                root,
                rel,
                entry,
            } if !entry.dir => self.read_disk(&device, &root, &rel, &entry, offset, size),
            _ => Err(Errno::EISDIR),
        })();
        match r {
            Ok(b) => reply.data(&b),
            Err(e) => reply.error(e),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        match self
            .path(ino)
            .and_then(|p| self.resolve(&p))
            .and_then(|n| self.xattr(&n, &name.to_string_lossy()))
        {
            Ok(v) => reply_xattr(reply, size, &v),
            Err(e) => reply.error(e),
        }
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        reply_xattr(reply, size, b"user.drive.state\0user.drive.copies\0");
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        reply.statfs(1 << 30, 0, 0, 1 << 20, 0, 4096, 255, 4096);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str, mount: &str) -> Root {
        Root {
            mount: mount.into(),
            name: name.into(),
            fs: String::new(),
            total: 0,
            free: 0,
            removable: false,
            home: false,
        }
    }

    #[test]
    fn disks_get_unique_folder_names() {
        let named = folder_names(vec![
            root("Home", "/home/x"),
            root("sda1", "/a"),
            root("sda1", "/b"),
            root("a/b", "/c"),
            root(" ", "/d"),
        ]);
        let names: Vec<&str> = named.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["Home", "sda1", "sda1 (2)", "a-b", "Disk"]);
        assert_eq!(named[2].1.mount, "/b");
    }

    #[test]
    fn the_mount_itself_is_never_entered() {
        let guard = vec![PathBuf::from("/home/x/Drive")];
        assert!(guarded(&guard, Path::new("/home/x"), "Drive"));
        assert!(guarded(&guard, Path::new("/home/x"), "Drive/Devices/a"));
        assert!(guarded(&guard, Path::new("/"), "home/x/Drive"));
        assert!(!guarded(&guard, Path::new("/home/x"), "Drives"));
        assert!(!guarded(&guard, Path::new("/home/x"), "Music"));
    }

    /// `f` on its own thread, finished within a few seconds (a deadlock
    /// fails the test instead of hanging it).
    fn finishes<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("still waiting after 5 s: the piece cache deadlocked")
    }

    #[test]
    fn a_piece_fetched_on_a_miss_is_kept_without_deadlocking() {
        let pieces = Arc::new(Pieces::default());
        let p = pieces.clone();
        let got =
            finishes(move || p.get_or_fetch::<()>("f", 10, 20, || Ok(Some((0, vec![7; 100])))));
        let piece = got.unwrap().expect("fetched");
        assert_eq!((piece.1, piece.2.len()), (0, 100));
        let p = pieces.clone();
        let again = finishes(move || {
            p.get_or_fetch::<()>("f", 50, 60, || panic!("kept: not fetched again"))
        });
        assert!(again.unwrap().is_some());
    }

    #[test]
    fn a_slow_fetch_does_not_hold_up_another_read() {
        let pieces = Arc::new(Pieces::default());
        pieces
            .get_or_fetch::<()>("kept", 0, 1, || Ok(Some((0, vec![1; 8]))))
            .unwrap();
        let (started, wait) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let p = pieces.clone();
        let slow = std::thread::spawn(move || {
            p.get_or_fetch::<()>("slow", 0, 1, || {
                started.send(()).unwrap();
                held.recv().unwrap();
                Ok(Some((0, vec![2; 8])))
            })
        });
        wait.recv().unwrap();
        // While the other device is still answering, a kept piece reads,
        // and so does a miss that is fetched meanwhile.
        let p = pieces.clone();
        let (kept, other) = finishes(move || {
            (
                p.get_or_fetch::<()>("kept", 0, 4, || panic!("kept"))
                    .unwrap(),
                p.get_or_fetch::<()>("other", 0, 4, || Ok(Some((0, vec![3; 8]))))
                    .unwrap(),
            )
        });
        assert!(kept.is_some() && other.is_some());
        release.send(()).unwrap();
        assert!(slow.join().unwrap().unwrap().is_some());
    }

    #[test]
    fn nothing_there_and_a_refusal_keep_nothing() {
        let pieces = Pieces::default();
        assert_eq!(pieces.get_or_fetch::<()>("f", 0, 1, || Ok(None)), Ok(None));
        assert_eq!(
            pieces.get_or_fetch("f", 0, 1, || Err(Errno::ENOENT)),
            Err(Errno::ENOENT)
        );
        assert!(pieces.0.lock().unwrap().is_empty());
    }

    #[test]
    fn only_the_last_pieces_are_kept() {
        let pieces = Pieces::default();
        for i in 0..CHUNKS_KEPT + 2 {
            let key = format!("f{i}");
            pieces
                .get_or_fetch::<()>(&key, 0, 1, || Ok(Some((0, vec![0; 4]))))
                .unwrap();
        }
        let kept: Vec<String> = pieces
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.0.clone())
            .collect();
        assert_eq!(kept.len(), CHUNKS_KEPT);
        assert_eq!(kept[0], "f2", "the oldest went first");
    }

    /// A device whose Devices folder is `Studio PC`, and the mount's
    /// path to `folder` under its disks (`Disks/<disk>/<rel>`), as the
    /// mount names this device's disks.
    async fn studio(
        dir: &Path,
        folder: &Path,
    ) -> (
        Arc<Agent>,
        Arc<RwLock<View>>,
        Vec<String>,
        tempfile::TempDir,
    ) {
        let (url, node_dir) = crate::adopt::tests::node().await;
        let a = crate::adopt::tests::device(&url, dir, "studio", "Studio PC").await;
        let me = a.device_id();
        let view = Arc::new(RwLock::new(View {
            me: me.clone(),
            devices: vec![(me.clone(), "Studio PC".into())],
            online: [me].into_iter().collect(),
            ..View::default()
        }));
        let folder = std::fs::canonicalize(folder).unwrap();
        let (name, root) = folder_names(a.browse_roots())
            .into_iter()
            .filter(|(_, r)| folder.starts_with(&r.mount))
            .max_by_key(|(_, r)| r.mount.len())
            .expect("a disk over the temp folder");
        let rel = folder.strip_prefix(&root.mount).unwrap();
        let path = ["Studio PC", DISKS, &name]
            .into_iter()
            .map(str::to_string)
            .chain(rel.iter().map(|c| c.to_string_lossy().into_owned()))
            .collect();
        (a, view, path, node_dir)
    }

    /// A folder with a link back to it (as a Wine prefix's `z: -> /`) and
    /// two folders linked to each other.
    fn loops(disk: &Path) {
        std::fs::write(disk.join("take.wav"), b"RIFF").unwrap();
        std::fs::create_dir_all(disk.join("wine/dosdevices")).unwrap();
        std::os::unix::fs::symlink("../..", disk.join("wine/dosdevices/z:")).unwrap();
        std::fs::create_dir_all(disk.join("x")).unwrap();
        std::fs::create_dir_all(disk.join("y")).unwrap();
        std::fs::write(disk.join("x/a.txt"), b"a").unwrap();
        std::fs::write(disk.join("y/b.txt"), b"b").unwrap();
        std::os::unix::fs::symlink("../y", disk.join("x/l1")).unwrap();
        std::os::unix::fs::symlink("../x", disk.join("y/l2")).unwrap();
    }

    /// The incident (2026-12-05): a program walked `Devices/` through a
    /// Wine prefix's `z: -> /`, which the mount showed as a folder, so the
    /// walk never ended and every path it named stayed in the agent (68 GB
    /// resident and 161 GB of swap in three days). Walked as `find` does
    /// (into what the listing says is a folder), through the mount as
    /// `drive mount` builds it, the walk now ends: a link is a link.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_walk_of_a_disk_with_symlink_loops_ends() {
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, disk, mnt) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        loops(disk.path());
        let (a, view, path, _node) = studio(dir.path(), disk.path()).await;
        let rt = Handle::current();
        let devices = DevicesFs::new(
            a.clone(),
            view,
            rt.clone(),
            crate::one::DEVICES_BASE,
            vec![mnt.path().to_path_buf()],
        );
        let one = crate::one::OneFs::new(
            crate::fs::DriveFs::new(a.clone(), rt.clone()),
            Some(devices),
        );
        let fs = crate::adopt_fs::AdoptFs::new(one, a.clone(), rt);
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-loop-test".into())];
        config.n_threads = Some(4);
        let session = match fuser::spawn_mount(fs, mnt.path(), &config) {
            Ok(s) => s,
            Err(_) => return, // no FUSE here (a CI container)
        };
        let top = path
            .iter()
            .fold(mnt.path().join(crate::one::DEVICES), |p, c| p.join(c));
        let (walked, through_links) = tokio::task::spawn_blocking(move || {
            fn walk(at: &Path, rel: &str, depth: usize, out: &mut Vec<String>) {
                let mut es: Vec<_> = std::fs::read_dir(at).unwrap().map(|e| e.unwrap()).collect();
                es.sort_by_key(|e| e.file_name());
                for e in es {
                    let name = format!("{rel}{}", e.file_name().to_string_lossy());
                    out.push(name.clone());
                    // Far deeper than the folder goes: a walk that gets
                    // here has gone round a loop.
                    if e.file_type().unwrap().is_dir() && depth < 40 {
                        walk(&e.path(), &format!("{name}/"), depth + 1, out);
                    }
                }
            }
            let mut out = Vec::new();
            walk(&top, "", 0, &mut out);
            // Followed by name, they lead where they do on the disk.
            let through = |p: &str| std::fs::read(top.join(p)).unwrap();
            let links = (
                through("x/l1/b.txt"),
                through("wine/dosdevices/z:/take.wav"),
            );
            (out, links)
        })
        .await
        .unwrap();
        drop(session);
        assert_eq!(
            walked,
            [
                "take.wav",
                "wine",
                "wine/dosdevices",
                "wine/dosdevices/z:",
                "x",
                "x/a.txt",
                "x/l1",
                "y",
                "y/b.txt",
                "y/l2",
            ],
            "links are links, so a walk does not enter them"
        );
        assert_eq!(through_links, (b"b".to_vec(), b"RIFF".to_vec()));
    }

    /// A big folder is opened, read to its end and looked up in without
    /// being listed again for each piece or each name (2026-12-22: the
    /// mount spent a core and a quarter for a day on `/nix/store`, 400 000
    /// entries, sorted anew for every 2000 of them and every 10 seconds).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_big_folder_reads_in_one_go() {
        const FILES: usize = 20_000;
        if !Path::new("/dev/fuse").exists() {
            return;
        }
        let (dir, disk, mnt) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        for i in 0..FILES {
            std::fs::write(disk.path().join(format!("Take {i:05}.wav")), b"RIFF").unwrap();
        }
        let (a, view, path, _node) = studio(dir.path(), disk.path()).await;
        let guard = vec![mnt.path().to_path_buf()];
        let fs = DevicesFs::new(a.clone(), view, Handle::current(), 0, guard);
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-big-test".into())];
        config.n_threads = Some(4);
        let Ok(session) = fuser::spawn_mount(fs, mnt.path(), &config) else {
            return; // no FUSE here (a CI container)
        };
        let top = mnt.path().to_path_buf();
        let (marked, names, last, took) = tokio::task::spawn_blocking(move || {
            let marked = std::fs::read(top.join(NO_INDEXING));
            let folder = path.iter().fold(top, |p, c| p.join(c));
            let t = Instant::now();
            let names: std::collections::HashSet<_> = std::fs::read_dir(&folder)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            let last = std::fs::read(folder.join(format!("Take {:05}.wav", FILES - 1)));
            (marked, names.len(), last, t.elapsed())
        })
        .await
        .unwrap();
        drop(session);
        eprintln!("{FILES} files listed and one read in {took:?}");
        assert_eq!(marked.unwrap(), b"", "GNOME's indexer is told to stay out");
        assert_eq!(names, FILES, "each file once");
        assert_eq!(last.unwrap(), b"RIFF");
    }

    /// Every path a walk of `Devices/` named is let go once the kernel
    /// forgets it, through the whole mount (adopted folders over the tree
    /// and `Devices/`): before, nothing passed the kernel's `forget` on and
    /// the devices' side kept every path for the life of the mount.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_walk_the_kernel_forgets_leaves_nothing_behind() {
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        loops(disk.path());
        let (a, view, path, _node) = studio(dir.path(), disk.path()).await;
        let rt = Handle::current();
        let devices = DevicesFs::new(
            a.clone(),
            view,
            rt.clone(),
            crate::one::DEVICES_BASE,
            Vec::new(),
        );
        let one = crate::one::OneFs::new(
            crate::fs::DriveFs::new(a.clone(), rt.clone()),
            Some(devices),
        );
        let fs = Arc::new(crate::adopt_fs::AdoptFs::new(one, a.clone(), rt));
        let mount = fs.clone();
        tokio::task::spawn_blocking(move || {
            let d = mount.inner().devices_side().expect("the Devices folder");
            // Down to the disk folder and through it: each name looked up
            // as the kernel does (twice for some, as it does when it asks
            // again), then forgotten as the kernel's cache lets it go.
            let mut held = Vec::new();
            let mut at = d.root_ino();
            for name in &path {
                at = d.entry(at, OsStr::new(name)).expect(name).ino;
                held.push((at, 1));
            }
            for name in ["take.wav", "y", "wine"] {
                held.push((d.entry(at, OsStr::new(name)).expect(name).ino, 1));
            }
            let x = d.entry(at, OsStr::new("x")).unwrap().ino;
            assert_eq!(
                d.entry(at, OsStr::new("x")).unwrap().ino,
                x,
                "one inode per path"
            );
            held.push((x, 2));
            let l1 = d.entry(x, OsStr::new("l1")).unwrap();
            assert_eq!(l1.kind, FileType::Symlink);
            held.push((l1.ino, 1));
            assert_eq!(d.inodes_kept(), 1 + held.len(), "the top and each path");
            mount.forget_inode(x, 1);
            assert_eq!(d.inodes_kept(), 1 + held.len(), "x is still held once");
            for (ino, n) in held {
                mount.forget_inode(ino, if ino == x { n - 1 } else { n });
            }
            assert_eq!(d.inodes_kept(), 1, "only the Devices folder itself is kept");
        })
        .await
        .unwrap();
    }

    #[test]
    fn refusals_and_answers_become_errors() {
        assert_eq!(errno_of_refusal("no such file or folder"), Errno::ENOENT);
        assert_eq!(errno_of_refusal("a path outside the volume"), Errno::EACCES);
        assert_eq!(errno_of_status(503), Errno::EHOSTDOWN);
        assert_eq!(errno_of_status(404), Errno::ENOENT);
        assert_eq!(errno_of_status(504), Errno::ETIMEDOUT);
    }
}
