//! This device's locations (folders indexed in place, on its disks or in
//! storages it runs), its volumes, publishing their indexes, and answering
//! the node when someone elsewhere opens one of their files.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use drive_files::index::{self, IndexEntry, WalkStats};
use drive_files::space::{self, Location, Volume};

use crate::agent::Agent;

/// How long a folder walk may hand nothing over (a batch is
/// [`index::EMIT`] entries) before it is taken as stuck: generous for a
/// slow share, short beside a day of every other pass waiting.
const WALK_STALL: Duration = Duration::from_secs(600);
use crate::index_db::IndexDb;

/// What a walk of a location found.
struct Walked {
    stats: WalkStats,
    /// What it could not look at (paths in the location; `""`: all of it).
    unread: Vec<String>,
    /// When it finished.
    built: i64,
}

/// Pseudo and system file systems: never volumes worth showing.
const SKIP_FS: &[&str] = &[
    "tmpfs",
    "devtmpfs",
    "overlay",
    "squashfs",
    "proc",
    "sysfs",
    "efivarfs",
    "ramfs",
    "fuse.drive",
    "fuse.portal",
    "nsfs",
];

/// The disks this device has now.
pub fn volumes(device: &str) -> Vec<Volume> {
    let mut seen = std::collections::HashSet::new();
    crate::disks::list()
        .into_iter()
        .filter(|d| {
            let mount = d.mount.to_string_lossy();
            !SKIP_FS.iter().any(|s| d.fs.starts_with(s))
                && !mount.starts_with("/nix/store")
                && !mount.starts_with("/boot")
                && !mount.starts_with("/run/user")
                && d.total > 0
        })
        // One volume per device (btrfs subvolumes show once per mount).
        .filter(|d| seen.insert(d.name.clone()))
        .map(|d| Volume {
            device: device.to_string(),
            mount: d.mount.to_string_lossy().into_owned(),
            name: d.name,
            fs: d.fs,
            total: d.total as i64,
            free: d.available as i64,
            removable: d.removable,
            seen: drive_files::now_ms(),
        })
        .collect()
}

/// The volume a path is on: the longest mount point containing it, of all
/// mounts (including the ones `volumes` leaves out, then mapped back).
pub fn volume_of(path: &Path) -> String {
    crate::disks::holding(path).map_or("/".into(), |d| d.mount.to_string_lossy().into_owned())
}

/// Folders a location may hold and still be watched live: a recursive
/// watch keeps a watch (and the watcher's bookkeeping) per folder, which on
/// a big sample drive is gigabytes. Bigger locations are rescanned on the
/// agent's schedule instead.
pub const WATCH_MAX_DIRS: usize = 20_000;

/// File systems a live watch cannot follow (changes made by other machines
/// never arrive) or that would walk the network to set one up.
const UNWATCHABLE_FS: &[&str] = &[
    "nfs", "cifs", "smb", "afpfs", "webdav", "fuse", "autofs", "9p", "sshfs",
];

/// Whether a location should be watched live, and if not, why.
pub fn watch_refusal(path: &Path, dirs: Option<usize>) -> Option<String> {
    let fs = crate::disks::holding(path)
        .map(|d| d.fs)
        .unwrap_or_default();
    if UNWATCHABLE_FS.iter().any(|u| fs.starts_with(u)) {
        return Some(format!("on a {fs} file system"));
    }
    match dirs {
        None => Some("not indexed yet".into()),
        Some(n) if n > WATCH_MAX_DIRS => Some(format!("{n} folders")),
        Some(_) => None,
    }
}

/// A path inside a location, made safe: relative, no `..`.
pub fn inside(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel.trim_start_matches('/'));
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(root.join(rel))
}

/// A path inside a location as it really is on disk (symlinks resolved),
/// or `None` when it leads out of the location or into the agent's own
/// folder (its credentials and keys). A path not there yet is judged by
/// the deepest folder of it that is. The agent's mirrors live in its
/// folder and are locations too: a path in one is confined to the mirror.
pub fn confined(root: &Path, rel: &str, agent_dir: &Path) -> Option<PathBuf> {
    let named = inside(root, rel)?;
    let base = std::fs::canonicalize(root).ok()?;
    let mut real = None;
    let mut rest = Vec::new();
    for p in named.ancestors() {
        if let Ok(c) = std::fs::canonicalize(p) {
            real = Some(rest.iter().rev().fold(c, |acc: PathBuf, n| acc.join(n)));
            break;
        }
        if std::fs::symlink_metadata(p).is_ok() {
            // A dangling symlink: where it points is unknown.
            return None;
        }
        rest.push(p.file_name()?.to_owned());
    }
    let real = real?;
    let agent = std::fs::canonicalize(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
    if real.starts_with(agent.join("mirror").join(crate::placement::PARTS)) {
        return None;
    }
    let in_agent = real.starts_with(&agent) && !base.starts_with(agent.join("mirror"));
    (real.starts_with(&base) && !in_agent).then_some(real)
}

/// An index the node did not take. It is up to a hundred MB, and a node that
/// failed at it once (out of memory, a full disk) fails again: sent every
/// ten minutes, it kept a node down for days. So each failure waits twice as
/// long as the one before, [`Unpublished::LONGEST`] at most.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Unpublished {
    failures: u32,
    not_before: Instant,
}

impl Unpublished {
    const FIRST: Duration = Duration::from_secs(10 * 60);
    const LONGEST: Duration = Duration::from_secs(2 * 60 * 60);

    /// A try begun at `now`, counted as failed until the node answers.
    fn after(last: Option<Unpublished>, now: Instant) -> Unpublished {
        let failures = last.map_or(0, |l| l.failures).saturating_add(1);
        let wait = Self::FIRST
            .saturating_mul(1u32 << (failures - 1).min(8))
            .min(Self::LONGEST);
        Unpublished {
            failures,
            not_before: now + wait,
        }
    }

    /// How long until the next try, if it is not due.
    fn wait(&self, now: Instant) -> Option<Duration> {
        self.not_before
            .checked_duration_since(now)
            .filter(|d| !d.is_zero())
    }
}

impl Agent {
    pub fn report_volumes(&self) {
        let me = self.device_id();
        let _ = space::report_volumes(&self.space, &me, &volumes(&me));
        self.commit_space();
    }

    /// Make a folder on this device a location (registered now, indexed
    /// by the caller or the service's next pass). Refused when it already
    /// is one.
    pub fn add_location(&self, name: &str, folder: &Path) -> Result<Location, String> {
        let p = std::fs::canonicalize(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let path = p.to_string_lossy().into_owned();
        if let Some(l) = self
            .my_locations()
            .into_iter()
            .find(|l| l.storage.is_empty() && l.path == path)
        {
            return Err(format!("already a location: {}", l.name));
        }
        let loc = Location {
            id: space::new_id(),
            name: name.to_string(),
            device: self.device_id(),
            volume: volume_of(&p),
            path,
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        };
        if let Some(home) = &self.home {
            if !home.shows(&p) {
                return Err(format!("{}: not a folder this computer shows", loc.path));
            }
            // First, so that nobody ever sees it without.
            space::set_stay_home(&self.space, &loc.id).map_err(|e| e.to_string())?;
        }
        space::add_location(&self.space, &loc).map_err(|e| e.to_string())?;
        self.commit_space();
        Ok(loc)
    }

    /// This device's own locations.
    pub fn my_locations(&self) -> Vec<Location> {
        let me = self.device_id();
        space::locations(&self.space)
            .into_iter()
            .filter(|l| l.device == me)
            .filter(|l| self.home.as_ref().is_none_or(|h| h.serves(l)))
            .collect()
    }

    /// Whether what a location (a folder of this device) is known to hold
    /// is really there. An unplugged disk can leave its mount point behind:
    /// an empty folder on another disk, which takes whatever is written
    /// into it and is hidden once the disk is back.
    pub(crate) async fn still_there(&self, loc: &Location) -> Result<(), String> {
        let root = Path::new(&loc.path);
        unreadable_root(root)?;
        let known = self
            .index_db
            .page_under(&loc.id, "", "", KNOWN)
            .await
            .unwrap_or_default();
        if known.is_empty() {
            return on_a_mounted_volume(loc);
        }
        // Files, when there are any: a folder may have been made again.
        let only_folders = known.iter().all(|e| e.dir);
        let found = known
            .iter()
            .filter(|e| only_folders || !e.dir)
            .any(|e| std::fs::symlink_metadata(root.join(&e.path)).is_ok());
        found.then_some(()).ok_or_else(|| {
            format!(
                "{} holds nothing of what it held: is its disk mounted?",
                loc.path
            )
        })
    }

    /// A location's index file here; refused for an id that is not a
    /// plain name.
    pub(crate) fn index_cache(&self, location: &str) -> Result<PathBuf, String> {
        let id = crate::synced::id(location)?;
        Ok(self.dir.join("indexes").join(format!("{id}.idx")))
    }

    /// Move the tags and links of this location's folders that moved since
    /// the last walk (found by what they hold, `IndexDb::moved_folders`:
    /// the last walk is the location's rows, the new one `walk`) to their
    /// new paths.
    async fn carry_folder_keys(&self, db: &IndexDb, walk: &crate::index_db::Walk) -> usize {
        let location = walk.location();
        use drive_spine::tags::Target;
        let space = self.cfg.lock().expect("cfg").space.clone();
        let tags_id = drive_spine::tags::tags_doc(&space);
        let links_id = drive_spine::links::links_doc(&space);
        let (tags, links) = (
            self.drive.open(&tags_id).await,
            self.drive.open(&links_id).await,
        );
        let lib = drive_spine::tags::Library::load(&tags);
        let all_links = drive_spine::links::all(&links);
        let keyed = lib.targets().map(|(t, _)| t).chain(
            all_links
                .iter()
                .flat_map(|l| [l.from.clone(), l.to.clone()]),
        );
        let mut wanted: Vec<String> = keyed
            .filter_map(|t| match t {
                Target::Folder { location: l, path } if l == location => Some(path),
                _ => None,
            })
            .collect();
        wanted.sort();
        wanted.dedup();
        if wanted.is_empty() {
            return 0;
        }
        let moves = match db.moved_folders(walk, &wanted).await {
            Ok(moves) => moves,
            Err(e) => {
                tracing::warn!(location.id = %location, error = %e, "moved folders were not looked for");
                return 0;
            }
        };
        for (from, to) in &moves {
            let (f, t) = (
                Target::Folder {
                    location: location.into(),
                    path: from.clone(),
                },
                Target::Folder {
                    location: location.into(),
                    path: to.clone(),
                },
            );
            let _ = drive_spine::tags::rekey(&tags, &f, &t);
            let _ = drive_spine::links::rekey(&links, &f, &t);
        }
        if !moves.is_empty() {
            self.drive.commit(&tags_id);
            self.drive.commit(&links_id);
        }
        moves.len()
    }

    /// Walk one of this device's locations, publish its index to the node
    /// and record it in the registry.
    ///
    /// The walk goes into the index database as it is found (drive#156),
    /// is made the location's index there, and the upload is encoded from
    /// it: the whole index is never held.
    #[tracing::instrument(name = "drive.index", skip_all, fields(location.name = %loc.name, index.files = tracing::field::Empty, process.rss_mb = tracing::field::Empty, folders.moved = tracing::field::Empty))]
    pub async fn index_location(&self, loc: &Location) -> Result<WalkStats, String> {
        if space::is_paused(&self.space, &loc.id) {
            tracing::debug!(location.name = %loc.name, "paused: kept the last index");
            return Ok(WalkStats::default());
        }
        // A folder this process may not read (macOS privacy protection on a
        // background service, a drive not mounted, permissions) must never
        // publish an empty index over a full one: Drive would show the
        // files as gone.
        if loc.storage.is_empty() {
            unreadable_root(Path::new(&loc.path))?;
        }
        // A `drive` command beside the running agent: the agent walks it,
        // into the database it holds (drive#157).
        if let Some(done) = self.index_db.reindex_by_daemon(&loc.id).await {
            return done.map_err(|e| e.to_string());
        }
        let db = self
            .index_db
            .db()
            .await
            .map_err(|e| format!("the index database: {e}"))?;
        let walk = db
            .begin_walk(&loc.id)
            .await
            .map_err(|e| format!("the index database: {e}"))?;
        let done = self.walk_and_publish(db, loc, &walk).await;
        if let Err(e) = db.discard_walk(walk).await {
            tracing::debug!(location.id = %loc.id, error = %e, "a walk's table was left for the next start");
        }
        done
    }

    /// Walk `loc` into `walk`, make it the location's index and publish it.
    async fn walk_and_publish(
        &self,
        db: &Arc<IndexDb>,
        loc: &Location,
        walk: &crate::index_db::Walk,
    ) -> Result<WalkStats, String> {
        let previous = db.meta(&loc.id).await.ok().flatten();
        let had = self
            .space_files_of(&loc.id)
            .unwrap_or(0)
            .max(previous.as_ref().map_or(0, |p| (p.files + p.dirs) as usize));
        // The last walk, asked of the index database a folder at a time.
        let last = previous.is_some().then(|| crate::index_db::Previous {
            db: db.clone(),
            location: loc.id.clone(),
            rt: tokio::runtime::Handle::current(),
        });
        let Walked {
            stats,
            mut unread,
            built,
        } = if loc.storage.is_empty() {
            self.walk_folder(db, loc, walk, last).await?
        } else {
            self.walk_storage(db, loc, walk, last.as_ref()).await?
        };
        // Unless the location's own ignore list is what left everything out
        // (the folder is there, readable, and what is in it is ignored):
        // then the empty index is the truth.
        if stats.files + stats.dirs == 0
            && had > 0
            && !(loc.storage.is_empty()
                && ignored_away(
                    Path::new(&loc.path),
                    &index::Ignores::new(&space::ignores(&self.space, &loc.id)),
                ))
        {
            return Err(format!(
                "found nothing where {had} entries were before: kept the last index (is the folder readable by this process?)"
            ));
        }
        // Removed (`drive location rm`) while it was walked: nothing is
        // published for it.
        if !self.has_location(&loc.id) {
            return Err(format!("{} is no longer a location", loc.name));
        }
        // What could not be looked at is not gone: published as deleted,
        // its files would be lost to every other computer, and the ones
        // kept available to their share links.
        unread.extend(self.unplugged_in(loc));
        let kept = keep_known(db, walk, &unread)
            .await
            .map_err(|e| format!("the index database: {e}"))?;
        if let Some(first) = kept.first() {
            tracing::warn!(location.name = %loc.name, index.unread = kept.len(), folder.path = %first, "could not be read: what the last index says of it is kept");
        }
        // Tagged or linked folders that moved: their tags and links go with
        // them (this device walks the location, so it alone decides).
        let moved = self.carry_folder_keys(db, walk).await;
        if moved > 0 {
            tracing::Span::current().record("folders.moved", moved);
        }
        // Into the location's rows: only those that changed are written.
        let (written, held) = db
            .commit_walk(walk, &loc.path, built)
            .await
            .map_err(|e| format!("the index database: {e}"))?;
        // Nothing changed since the index the node has: publish nothing.
        // Every full pass used to send the whole index again (tens of MB
        // for millions of files), the node rewrote every row, and the new
        // `built` time made every other device download it again (drive#47).
        // One whose last publish failed is published again.
        let published = space::locations(&self.space)
            .into_iter()
            .any(|l| l.id == loc.id && !l.index.is_empty());
        let failed = self
            .unpublished
            .lock()
            .expect("unpublished")
            .get(&loc.id)
            .copied();
        if let Some(wait) = failed.and_then(|f| f.wait(Instant::now())) {
            tracing::debug!(location.name = %loc.name, index.wait_s = wait.as_secs(), "not published yet: the last tries failed");
            return Ok(stats);
        }
        if published && written == 0 && failed.is_none() {
            tracing::debug!(location.name = %loc.name, index.files = stats.files, "unchanged: nothing published");
            return Ok(stats);
        }
        let bytes = db
            .encode(&loc.id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the index database lost the index it was given")?;
        self.unpublished
            .lock()
            .expect("unpublished")
            .insert(loc.id.clone(), Unpublished::after(failed, Instant::now()));
        self.may_publish(&loc.id).await?;
        let (node, space_name) = {
            let c = self.cfg.lock().expect("cfg");
            (c.node_http(), c.space.clone())
        };
        let resp = self
            .http()
            .put(format!("{node}/index/{space_name}/{}", loc.id))
            .body(bytes)
            .send()
            .await
            .map_err(|e| format!("the node: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("the node refused the index ({})", resp.status()));
        }
        let v: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
        self.unpublished
            .lock()
            .expect("unpublished")
            .remove(&loc.id);
        // Removed while the index was on its way: the node drops it again,
        // so no rows stay behind for a location nobody has.
        if !self.has_location(&loc.id) {
            self.forget_index(&loc.id);
            let _ = self.drop_node_index(&loc.id).await;
            return Err(format!("{} is no longer a location", loc.name));
        }
        let hash = v["hash"].as_str().unwrap_or_default();
        space::set_index(
            &self.space,
            &loc.id,
            hash,
            held.files as i64,
            held.bytes as i64,
        )
        .map_err(|e| e.to_string())?;
        self.commit_space();
        tracing::info!(
            location.name = %loc.name,
            index.files = stats.files,
            index.dirs = stats.dirs,
            index.hashed = stats.hashed,
            "indexed"
        );
        tracing::Span::current().record("index.files", stats.files);
        crate::telemetry::mark_rss();
        Ok(stats)
    }

    /// Walk a folder on this device into `walk` as it is found: the
    /// walking threads hand their batches over a short queue, so a walk
    /// waits for the database rather than piling up in memory. Returns
    /// what it found.
    async fn walk_folder(
        &self,
        db: &IndexDb,
        loc: &Location,
        walk: &crate::index_db::Walk,
        last: Option<crate::index_db::Previous>,
    ) -> Result<Walked, String> {
        // Its last walk is still stuck in the filesystem (given up on
        // below): one stuck thread per location, not one per pass.
        let Some(running) = self.walking.start(&loc.id) else {
            return Err(format!(
                "{}: its last walk is still waiting on the filesystem (a network share not answering?)",
                loc.path
            ));
        };
        let root = PathBuf::from(&loc.path);
        // The location's ignore list (the registry's, set from anywhere).
        let ignores = index::Ignores::new(&space::ignores(&self.space, &loc.id));
        let (found, batches) = tokio::sync::mpsc::channel::<Vec<IndexEntry>>(8);
        let progress = crate::stall::Progress::default();
        let moved = progress.clone();
        let walking = tokio::task::spawn_blocking(move || {
            let _running = running;
            tracing::debug!("starting folder walk");
            // Dropping fill_walk on shutdown closes the channel and stops the scan.
            let emit = |batch| {
                moved.bump();
                drop(found.blocking_send(batch));
            };
            index::walk_until(
                &root,
                last.as_ref().map(|p| p as &dyn index::Previous),
                &ignores,
                index::walk_threads(),
                &emit,
                &|| found.is_closed(),
            )
        });
        let work = async {
            let filled = db.fill_walk(walk, batches).await;
            (filled, walking.await)
        };
        // A walk that hands nothing over for this long is stuck in the
        // kernel (an NFS server that stopped answering): given up, so the
        // indexing lock it holds goes to the other passes. Nothing of it
        // is published; the location keeps its last index.
        let Some((filled, walked)) =
            crate::stall::unless_stalled(work, &progress, WALK_STALL).await
        else {
            tracing::warn!(
                location.name = %loc.name,
                location.path = %loc.path,
                walk.stall_s = WALK_STALL.as_secs(),
                "a location's walk stopped moving and was given up; its last index is kept"
            );
            return Err(format!(
                "{}: the walk made no progress for {} s (a network share not answering?)",
                loc.path,
                WALK_STALL.as_secs()
            ));
        };
        filled.map_err(|e| format!("the index database: {e}"))?;
        let (stats, unread) = walked.map_err(|e| e.to_string())?.ok_or("walk cancelled")?;
        Ok(Walked {
            stats,
            unread,
            built: drive_files::now_ms(),
        })
    }

    /// Walk a location in one of this device's storages into `walk`.
    async fn walk_storage(
        &self,
        db: &IndexDb,
        loc: &Location,
        walk: &crate::index_db::Walk,
        last: Option<&crate::index_db::Previous>,
    ) -> Result<Walked, String> {
        let own = self
            .cfg
            .lock()
            .expect("cfg")
            .storages
            .iter()
            .find(|s| s.id == loc.storage)
            .cloned();
        let own = own.ok_or("this device does not run that location's storage")?;
        let op = own.config.operator().map_err(|e| e.to_string())?;
        let ignores = index::Ignores::new(&space::ignores(&self.space, &loc.id));
        let (idx, stats) = index::walk_storage(&loc.id, &op, &loc.path, last, &ignores)
            .await
            .map_err(|e| e.to_string())?;
        db.walk_put(walk, &idx.entries)
            .await
            .map_err(|e| format!("the index database: {e}"))?;
        Ok(Walked {
            stats,
            unread: Vec::new(),
            built: idx.built,
        })
    }

    /// The disks of this device whose place is in the location `loc` and
    /// that are not mounted now, as paths in it: an empty folder (or none)
    /// where their files were. A folder with something in it is taken for
    /// what it is, and an ignored one is left out like any other.
    fn unplugged_in(&self, loc: &Location) -> Vec<String> {
        if !loc.storage.is_empty() {
            return Vec::new();
        }
        let me = self.device_id();
        let mut inside: Vec<(PathBuf, String)> = space::volumes(&self.space)
            .into_iter()
            .filter(|v| v.device == me)
            .filter_map(|v| {
                let mount = PathBuf::from(v.mount);
                let rel = mount.strip_prefix(&loc.path).ok()?.to_str()?.to_string();
                (!rel.is_empty()).then_some((mount, rel))
            })
            .collect();
        if inside.is_empty() {
            return Vec::new();
        }
        let mounted = crate::disks::list();
        let ignores = index::Ignores::new(&space::ignores(&self.space, &loc.id));
        inside.retain(|(mount, rel)| {
            !mounted.iter().any(|d| d.mount == *mount)
                && !ignores.ignored(rel, true)
                && std::fs::read_dir(mount).map_or(true, |mut inside| inside.next().is_none())
        });
        inside.into_iter().map(|(_, rel)| rel).collect()
    }

    /// A location's entries (under `dir`; `""`: all), a page at a time.
    pub fn index_pages(&self, location: &str, dir: &str) -> crate::index_db::Pages {
        crate::index_db::Pages::new(self.index_db.clone(), location, dir)
    }

    /// One entry of a location's index, from the index database.
    pub async fn index_entry(&self, location: &str, path: &str) -> Option<IndexEntry> {
        self.index_db.get(location, path).await.ok().flatten()
    }

    /// A folder of a location's index (`""`: its root), folders first.
    pub async fn index_list(&self, location: &str, dir: &str) -> Vec<IndexEntry> {
        self.index_db.list(location, dir).await.unwrap_or_default()
    }

    /// Download every index the registry has newer than this device's
    /// copy into the index database (so browsing works offline after),
    /// holding each only while it is put there.
    #[tracing::instrument(name = "drive.indexes.sync", skip_all, fields(indexes.fetched = tracing::field::Empty, process.rss_mb = tracing::field::Empty))]
    pub async fn sync_indexes(&self) {
        // Beside the running agent: it downloads them, into its database.
        if let Some(done) = self.index_db.sync_by_daemon().await {
            if let Err(e) = done {
                tracing::debug!(error = %e, "the running agent did not download the indexes");
            }
            return;
        }
        // A device that keeps no catalog asks a peer to search
        // (`search.catalog = "peer"`, drive#215): it downloads none.
        if !self.cfg.lock().expect("cfg").search.full() {
            return;
        }
        let Ok(db) = self.index_db.db().await else {
            return;
        };
        let mut fetched = 0;
        for loc in space::locations(&self.space) {
            // This device's own locations are indexed here: its copy is the
            // one published.
            if loc.device == self.device_id() || loc.index.is_empty() {
                continue;
            }
            // Stale when the registry says it was built at another time,
            // well away from the copy here. Not only well after: a computer
            // whose clock was ahead once has published an index of a time
            // to come, and every one after it is older.
            let have = self.index_db.meta(&loc.id).await.ok().flatten();
            let got = self.fetched.lock().expect("fetched").get(&loc.id).copied();
            let stale = got != Some(loc.built)
                && have
                    .as_ref()
                    .is_none_or(|h| h.built.abs_diff(loc.built) > 60_000);
            if !stale {
                continue;
            }
            let index = match self.fetch_bytes(&loc.index).await {
                Ok(bytes) => index::decode(&bytes),
                Err(e) => {
                    tracing::debug!(location.id = %loc.id, error = %e, "an index could not be fetched");
                    continue;
                }
            };
            let Some(index) = index.filter(|i| i.location == loc.id) else {
                tracing::warn!(location.id = %loc.id, "a downloaded index did not decode as that location's");
                continue;
            };
            match db.put(&index).await {
                Ok(_) => {
                    fetched += 1;
                    self.fetched
                        .lock()
                        .expect("fetched")
                        .insert(loc.id.clone(), loc.built);
                }
                Err(e) => {
                    tracing::warn!(location.id = %loc.id, error = %e, "a downloaded index was not put in the index database")
                }
            }
        }
        tracing::Span::current().record("indexes.fetched", fetched);
        crate::telemetry::mark_rss();
    }

    /// The node asks for a file in one of this device's locations: put its
    /// bytes on the node and say their hash.
    #[tracing::instrument(name = "drive.fetch", skip_all, fields(fetch.bytes = tracing::field::Empty, process.rss_mb = tracing::field::Empty))]
    pub async fn answer_fetch(&self, location: &str, path: &str) -> Result<String, String> {
        self.may_send()?;
        let loc = self
            .my_locations()
            .into_iter()
            .find(|l| l.id == location)
            .ok_or("not one of this device's locations")?;
        if loc.storage.is_empty() {
            // From the disk a piece at a time (drive#218): hashed, then sent
            // as it is read; never the whole file in memory.
            let p = confined(Path::new(&loc.path), path, &self.dir)
                .ok_or("a path outside the location")?;
            let size = tokio::fs::metadata(&p)
                .await
                .map_err(|e| format!("{path}: {e}"))?
                .len();
            tracing::Span::current().record("fetch.bytes", size);
            let h = crate::stream::hash_file(&p).await?;
            let url = format!("{}/blobs/{h}", self.cfg.lock().expect("cfg").node_http());
            if crate::stream::node_has(&self.http(), &url, size).await {
                return Ok(h);
            }
            let r = crate::stream::put_file(&self.http(), &url, &p).await?;
            crate::telemetry::mark_rss();
            if !r.status().is_success() {
                return Err(format!("the node refused the bytes ({})", r.status()));
            }
            return Ok(h);
        }
        // From the storage a piece at a time into a temp file, hashed as it
        // comes (the node's URL needs the hash first), then sent from there
        // as it is read: never the whole file in memory.
        let op = {
            let own = self
                .cfg
                .lock()
                .expect("cfg")
                .storages
                .iter()
                .find(|s| s.id == loc.storage)
                .cloned();
            own.ok_or("its storage is not run here")?
                .config
                .operator()
                .map_err(|e| e.to_string())?
        };
        inside(Path::new("/"), path).ok_or("a path outside the location")?;
        let key = format!(
            "{}/{}",
            loc.path.trim_matches('/'),
            path.trim_start_matches('/')
        );
        let key = key.trim_start_matches('/');
        let cache = self.dir.join("cache");
        tokio::fs::create_dir_all(&cache)
            .await
            .map_err(|e| e.to_string())?;
        let tmp = crate::stream::tmp_beside(&cache.join("fetch"));
        let sent = async {
            let h = crate::stream::object_to_file(&op, key, &tmp).await?;
            let size = tokio::fs::metadata(&tmp)
                .await
                .map_err(|e| e.to_string())?
                .len();
            tracing::Span::current().record("fetch.bytes", size);
            let url = format!("{}/blobs/{h}", self.cfg.lock().expect("cfg").node_http());
            if crate::stream::node_has(&self.http(), &url, size).await {
                return Ok(h);
            }
            let r = crate::stream::put_file(&self.http(), &url, &tmp).await?;
            crate::telemetry::mark_rss();
            if !r.status().is_success() {
                return Err(format!("the node refused the bytes ({})", r.status()));
            }
            Ok(h)
        }
        .await;
        let _ = tokio::fs::remove_file(&tmp).await;
        sent
    }
}

/// Why a location's folder cannot be indexed now, if it cannot: missing, not
/// a folder, or not listable by this process.
/// Whether the folder at `root` has something in it and the location's
/// ignore list leaves out some of it at the top: an empty walk of it is
/// the ignore list's doing, not a disk gone or unreadable (an unmounted
/// mount point is an empty folder; one not there cannot be read).
fn ignored_away(root: &Path, ignores: &index::Ignores) -> bool {
    if ignores.is_empty() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|e| {
        let dir = e.file_type().is_ok_and(|t| t.is_dir());
        e.file_name()
            .to_str()
            .is_some_and(|n| ignores.ignored(n, dir))
    })
}

/// What the last index says at and under each of `unread` (paths in the
/// walk's location; `""`: all of it), put into the walk. What the walk
/// found itself stays as it found it. Returns those that hold something by
/// the last index.
async fn keep_known(
    db: &IndexDb,
    walk: &crate::index_db::Walk,
    unread: &[String],
) -> turso::Result<Vec<String>> {
    let location = walk.location();
    let mut kept = Vec::new();
    for path in unread {
        if !path.is_empty() {
            let Some(known) = db.get(location, path).await? else {
                continue;
            };
            let dir = known.dir;
            db.walk_put(walk, &[known]).await?;
            if !dir {
                kept.push(path.clone());
                continue;
            }
        }
        let mut after = String::new();
        loop {
            let known = db.page_under(location, path, &after, index::EMIT).await?;
            let Some(last) = known.last() else { break };
            if after.is_empty() {
                kept.push(path.clone());
            }
            after = last.path.clone();
            db.walk_put(walk, &known).await?;
        }
    }
    Ok(kept)
}

/// How many of a location's entries are looked for to say it is there.
const KNOWN: usize = 256;

/// Whether a location that is not known to hold anything is on a disk that
/// is mounted: the one it was added on.
fn on_a_mounted_volume(loc: &Location) -> Result<(), String> {
    let mounted = loc.volume.is_empty()
        || loc.volume == volume_of(Path::new(&loc.path))
        || crate::disks::list()
            .iter()
            .any(|d| d.mount == Path::new(&loc.volume));
    mounted
        .then_some(())
        .ok_or_else(|| format!("{}: its disk ({}) is not mounted", loc.path, loc.volume))
}

fn unreadable_root(root: &Path) -> Result<(), String> {
    match std::fs::read_dir(root) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{} cannot be read: {e}", root.display())),
    }
}

impl Agent {
    /// How many files the space's registry says a location had at its last
    /// index (what other devices see), when it says.
    fn space_files_of(&self, location: &str) -> Option<usize> {
        space::locations(&self.space)
            .into_iter()
            .find(|l| l.id == location)
            .map(|l| l.files as usize)
            .filter(|n| *n > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confined_paths_resolve_inside_the_location_and_never_into_the_agent() {
        let t = tempfile::tempdir().unwrap();
        let loc = t.path().join("loc");
        let agent = t.path().join("agent");
        let outside = t.path().join("outside");
        for d in [&loc, &agent, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(loc.join("a.wav"), "A").unwrap();
        std::fs::write(outside.join("secret"), "S").unwrap();
        std::fs::write(agent.join("config.json"), "{}").unwrap();
        let canon = |p: &Path| std::fs::canonicalize(p).unwrap();
        assert_eq!(
            confined(&loc, "a.wav", &agent),
            Some(canon(&loc.join("a.wav")))
        );
        // Not there yet: judged by the folder it would be in.
        assert_eq!(
            confined(&loc, "new/b.wav", &agent),
            Some(canon(&loc).join("new/b.wav"))
        );
        assert_eq!(confined(&loc, "../outside/secret", &agent), None);
        // A symlink inside the location pointing out of it.
        std::os::unix::fs::symlink(&outside, loc.join("out")).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), loc.join("s")).unwrap();
        assert_eq!(confined(&loc, "out/secret", &agent), None);
        assert_eq!(confined(&loc, "s", &agent), None);
        assert_eq!(confined(&loc, "out/new", &agent), None);
        // A location over the agent's own folder never reaches it.
        assert_eq!(confined(t.path(), "agent/config.json", &agent), None);
        std::os::unix::fs::symlink(&agent, loc.join("ag")).unwrap();
        assert_eq!(confined(t.path(), "loc/ag/config.json", &agent), None);
        // The agent's mirrors are locations too, confined to themselves.
        let mirror = agent.join("mirror/m1");
        std::fs::create_dir_all(&mirror).unwrap();
        std::fs::write(mirror.join("c.wav"), "C").unwrap();
        assert_eq!(
            confined(&mirror, "c.wav", &agent),
            Some(canon(&mirror.join("c.wav")))
        );
        assert_eq!(confined(&mirror, "../../config.json", &agent), None);
    }
}

#[cfg(test)]
mod unpublished_tests {
    use super::*;

    #[test]
    fn each_failure_waits_longer_up_to_two_hours() {
        let now = Instant::now();
        let mut last = None;
        let mut waits = Vec::new();
        for _ in 0..12 {
            let next = Unpublished::after(last, now);
            waits.push(next.wait(now).expect("not due at once").as_secs() / 60);
            last = Some(next);
        }
        assert_eq!(waits[..6], [10, 20, 40, 80, 120, 120]);
        assert_eq!(waits[11], 120);
        let first = Unpublished::after(None, now);
        assert_eq!(first.wait(now + Unpublished::FIRST), None, "due");
    }
}

#[cfg(test)]
mod reindex_tests {
    use drive_files::space;

    use crate::adopt::tests::{device, node, songs, wait_until};

    fn built(a: &crate::agent::Agent, id: &str) -> (String, i64) {
        let l = space::locations(&a.space)
            .into_iter()
            .find(|l| l.id == id)
            .unwrap();
        (l.index, l.built)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unchanged_location_publishes_nothing_and_a_change_publishes_again() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let songs = songs(disk.path());
        let loc = a.add_location("Songs", &songs).unwrap();
        a.index_location(&loc).await.unwrap();
        let first = built(&a, &loc.id);
        assert!(!first.0.is_empty());

        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        a.index_location(&loc).await.unwrap();
        assert_eq!(
            built(&a, &loc.id),
            first,
            "nothing changed: not published again"
        );

        std::fs::write(songs.join("new take.wav"), b"new").unwrap();
        a.index_location(&loc).await.unwrap();
        let after = built(&a, &loc.id);
        assert!(
            after.1 > first.1 && after.0 != first.0,
            "a change is published"
        );
        assert!(
            a.index_db
                .get(&loc.id, "new take.wav")
                .await
                .unwrap()
                .is_some(),
            "and kept in the index database"
        );
        assert!(!dir.path().join("indexes").exists(), "and in no index file");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn index_files_move_into_the_database_and_a_removed_location_leaves_it() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let songs = songs(disk.path());
        let loc = a.add_location("Songs", &songs).unwrap();
        a.index_location(&loc).await.unwrap();
        // An agent from before the database: only the file.
        let idx = a
            .index_db
            .db()
            .await
            .unwrap()
            .load(&loc.id)
            .await
            .unwrap()
            .unwrap();
        a.index_db.remove(&loc.id).await.unwrap();
        let file = dir.path().join("indexes").join(format!("{}.idx", loc.id));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, drive_files::index::encode(&idx)).unwrap();
        drop(a);
        let again = device(&url, dir.path(), "studio", "Studio PC").await;
        assert_eq!(
            again
                .index_db
                .db()
                .await
                .unwrap()
                .load(&loc.id)
                .await
                .unwrap()
                .unwrap()
                .entries,
            idx.entries,
            "imported at start"
        );
        assert!(!file.exists(), "and the file removed");

        again.remove_location("Songs", false).await.unwrap();
        for _ in 0..100 {
            if again.index_db.meta(&loc.id).await.unwrap().is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("a removed location's index stayed in the database");
    }

    /// An ignore list that leaves out everything empties the index; a
    /// folder emptied out from under it (an unmounted disk) still keeps
    /// the last one.
    #[tokio::test(flavor = "multi_thread")]
    async fn ignoring_everything_empties_the_index_but_an_emptied_folder_keeps_it() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "nas", "NAS").await;
        let root = disk.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("backups/2026")).unwrap();
        std::fs::write(root.join("backups/2026/a.tar"), b"a").unwrap();
        let loc = a.add_location("k8s", &root).unwrap();
        a.index_location(&loc).await.unwrap();
        assert!(a.index_entry(&loc.id, "backups/2026/a.tar").await.is_some());

        space::set_ignored(&a.space, &loc.id, "/backups/", true).unwrap();
        a.commit_space();
        let stats = a
            .index_location(&loc)
            .await
            .expect("the empty walk is real");
        assert_eq!(stats.files + stats.dirs, 0);
        assert!(a.index_entry(&loc.id, "backups").await.is_none());
        let meta = a.index_db.meta(&loc.id).await.unwrap().unwrap();
        assert_eq!((meta.files, meta.dirs), (0, 0), "the index is empty");

        // Taken back: the files return; then the folder is emptied (a
        // disk unmounted leaves its mount point empty).
        space::set_ignored(&a.space, &loc.id, "/backups/", false).unwrap();
        a.commit_space();
        a.index_location(&loc).await.unwrap();
        assert!(a.index_entry(&loc.id, "backups/2026/a.tar").await.is_some());
        space::set_ignored(&a.space, &loc.id, "/other/", true).unwrap();
        a.commit_space();
        std::fs::remove_dir_all(root.join("backups")).unwrap();
        let err = a.index_location(&loc).await.unwrap_err();
        assert!(err.contains("kept the last index"), "{err}");
        assert!(a.index_entry(&loc.id, "backups/2026/a.tar").await.is_some());
    }

    /// A folder this process may not read is not gone: the other computers
    /// keep seeing its files, and what is kept available of it stays so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_that_cannot_be_read_keeps_its_place_in_the_index() {
        use std::os::unix::fs::PermissionsExt;
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let root = disk.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("Media/Takes")).unwrap();
        std::fs::write(root.join("Media/Takes/a.wav"), b"take one").unwrap();
        std::fs::write(root.join("b.txt"), b"b").unwrap();
        let loc = a.add_location("Home", &root).unwrap();
        a.index_location(&loc).await.unwrap();

        let mode = |mode| {
            let to = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(root.join("Media"), to).unwrap();
        };
        mode(0o000);
        // Root reads everything: there is nothing to see here as root.
        let denied = std::fs::read_dir(root.join("Media")).is_err();
        std::fs::remove_file(root.join("b.txt")).unwrap();
        let walked = a.index_location(&loc).await;
        mode(0o755);
        walked.unwrap();
        if !denied {
            return;
        }
        assert!(a.index_entry(&loc.id, "Media/Takes/a.wav").await.is_some());
        assert!(a.index_entry(&loc.id, "b.txt").await.is_none(), "gone is");
        let now = space::locations(&a.space)
            .into_iter()
            .find(|l| l.id == loc.id)
            .unwrap();
        assert_eq!((now.files, now.bytes), (1, 8), "as the others see it");
    }

    /// A disk mounted in a location and unplugged: its files stay in the
    /// index, until something else is put in its place.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unplugged_disk_in_a_location_keeps_its_place_in_the_index() {
        let (url, _node_dir) = node().await;
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let root = disk.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("Samples")).unwrap();
        std::fs::write(root.join("Samples/kick.wav"), b"kick").unwrap();
        std::fs::write(root.join("b.txt"), b"b").unwrap();
        let mounted = space::Volume {
            device: "studio".into(),
            name: "/dev/sdz1".into(),
            mount: root.join("Samples").to_string_lossy().into_owned(),
            fs: "ext4".into(),
            total: 1,
            free: 1,
            removable: true,
            seen: 1,
        };
        space::report_volumes(&a.space, "studio", &[mounted]).unwrap();
        a.commit_space();
        let loc = a.add_location("Home", &root).unwrap();
        a.index_location(&loc).await.unwrap();

        // Unplugged: only the empty mount point is left, then not even it.
        std::fs::remove_file(root.join("Samples/kick.wav")).unwrap();
        a.index_location(&loc).await.unwrap();
        assert!(a.index_entry(&loc.id, "Samples/kick.wav").await.is_some());
        std::fs::remove_dir(root.join("Samples")).unwrap();
        a.index_location(&loc).await.unwrap();
        assert!(a.index_entry(&loc.id, "Samples/kick.wav").await.is_some());

        // A folder of its own now.
        std::fs::create_dir(root.join("Samples")).unwrap();
        std::fs::write(root.join("Samples/snare.wav"), b"snare").unwrap();
        a.index_location(&loc).await.unwrap();
        assert!(a.index_entry(&loc.id, "Samples/kick.wav").await.is_none());
        assert!(a.index_entry(&loc.id, "Samples/snare.wav").await.is_some());
    }

    /// The other computers follow an index again once the clock of its
    /// computer, ahead by a year when it was last published, is right.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_index_of_a_time_to_come_is_replaced_by_the_next_one() {
        const YEAR_MS: i64 = 365 * 24 * 3600 * 1000;
        let (url, _node_dir) = node().await;
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let disk = tempfile::tempdir().unwrap();
        let a = device(&url, dir.path(), "studio", "Studio PC").await;
        let b = device(&url, other.path(), "laptop", "Laptop").await;
        let songs = songs(disk.path());
        let loc = a.add_location("Songs", &songs).unwrap();
        a.index_location(&loc).await.unwrap();
        let first = built(&a, &loc.id);
        let at_b = |index: &str| {
            space::locations(&b.space)
                .iter()
                .any(|l| l.id == loc.id && l.index == index)
        };
        wait_until("the laptop sees the index", || at_b(&first.0)).await;
        b.sync_indexes().await;
        // As it would be had it been built and published a year from now.
        let db = b.index_db.db().await.unwrap();
        let mut index = db.load(&loc.id).await.unwrap().unwrap();
        index.built += YEAR_MS;
        db.put(&index).await.unwrap();
        b.fetched
            .lock()
            .unwrap()
            .insert(loc.id.clone(), first.1 + YEAR_MS);

        std::fs::write(songs.join("new take.wav"), b"new").unwrap();
        a.index_location(&loc).await.unwrap();
        let next = built(&a, &loc.id);
        wait_until("the laptop sees the next index", || at_b(&next.0)).await;
        b.sync_indexes().await;
        assert!(b.index_entry(&loc.id, "new take.wav").await.is_some());
    }
}
