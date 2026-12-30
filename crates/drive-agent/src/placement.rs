//! Carrying out this device's role (see `drive_files::placement`): a
//! storage server fetches every file's bytes and mirrors other computers'
//! locations while they are on; a workstation keeps its active folders
//! and pins, and lets other bytes go once a storage holds them.
//!
//! A mirror copies each file by range into a partial kept outside the
//! indexed folder, on the same mount, so a pass that stops (the
//! computer went off, the network dropped) resumes the file where it
//! stopped on the next: straight from that computer over iroh when it
//! speaks protocol 4 with `provide` (drive#37), else from the node. A
//! mirrored file is checked against the index and gets its original's
//! modified time, which is how a changed one is known (its size may be the
//! same: a mix rendered again).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use drive_files::index::IndexEntry;
use drive_files::placement::{self, Inputs, Role};
use drive_files::space::Location;
use drive_files::{space, tree};

use crate::agent::Agent;

/// A workstation leaves this much free on a big disk, where a tenth is far
/// more than anybody needs.
const FREE_ON_A_WORKSTATION: u64 = 20_000_000_000;
/// An opened file stays three days after its last use.
const GRACE_MS: i64 = 3 * 24 * 3600 * 1000;
/// A mirror pass in which no file has come through for this long goes on
/// at the next one: the network or the node is gone, not one file.
const NOTHING_COMES: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub struct Done {
    pub fetched: usize,
    pub evicted: usize,
    pub mirrored: usize,
    pub no_room: u64,
    /// Bytes of mirrored files already here from a pass before (resumed).
    pub resumed: u64,
    /// Files that could not be mirrored this pass (tried again at the next).
    pub failed: usize,
}

fn set_modified(file: &Path, ms: i64) -> std::io::Result<()> {
    std::fs::File::options()
        .write(true)
        .open(file)?
        .set_modified(UNIX_EPOCH + Duration::from_millis(ms.max(0) as u64))
}

/// Whether `file` holds what the index says of `e` (all it can say of one
/// its computer could not read is nothing).
fn holds(file: &Path, e: &IndexEntry) -> bool {
    e.sampled.is_empty() || drive_files::hash::sampled(file).is_ok_and(|s| s == e.sampled)
}

/// Whether file `e` is mirrored at `dest` as it is now: by its size and
/// time, or, when the time differs, by what it holds.
fn mirrored(dest: &Path, e: &IndexEntry) -> bool {
    let Ok(meta) = std::fs::metadata(dest) else {
        return false;
    };
    if meta.len() != e.size {
        return false;
    }
    let time = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    if time.is_some_and(|t| t.as_millis() as i64 == e.mtime) {
        return true;
    }
    let same = holds(dest, e);
    if same && !e.sampled.is_empty() {
        // Not read again at every pass.
        let _ = set_modified(dest, e.mtime);
    }
    same
}

/// A file copied whole into `part`, checked: a source saved while it was
/// copied, or between two passes, leaves bytes of two versions. Such a part
/// is dropped, and copied from its start at the next pass.
fn check_part(part: &Path, e: &IndexEntry) -> Result<(), String> {
    if holds(part, e) {
        let _ = set_modified(part, e.mtime);
        return Ok(());
    }
    let _ = std::fs::remove_file(part);
    Err("what came is not what its index says (saved since?)".into())
}

// No location id can contain "..". Keep partial files on a dedicated
// mirror mount outside all indexed roots, so publication is an atomic rename.
pub(crate) const PARTS: &str = "..drive-part";

fn partials(state: &Path, mirror: &Path, mounted: bool) -> std::path::PathBuf {
    if mounted {
        mirror.join(PARTS)
    } else {
        state.join("mirror-part")
    }
}

/// Bytes a device of `role` may still fill on the disk holding `dir`.
fn room(dir: &Path, role: Role) -> u64 {
    crate::disks::holding(dir).map_or(0, |d| d.available.saturating_sub(to_leave(d.total, role)))
}

/// Bytes to leave free on a disk of `total`: a tenth.
fn to_leave(total: u64, role: Role) -> u64 {
    match role {
        Role::StorageServer => total / 10,
        Role::Workstation => (total / 10).min(FREE_ON_A_WORKSTATION),
    }
}

impl Agent {
    pub fn role(&self) -> Role {
        let me = self.device_id();
        space::devices(&self.space)
            .into_iter()
            .find(|d| d.id == me)
            .map_or(Role::Workstation, |d| Role::of(&d.roles))
    }

    fn cached_blobs(&self) -> HashMap<String, i64> {
        let ms = |t: std::io::Result<std::time::SystemTime>| {
            t.ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as i64)
        };
        std::fs::read_dir(self.dir.join("cache"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                if !drive_files::blob::valid_hash(&name) {
                    return None;
                }
                let m = e.metadata().ok()?;
                Some((name, ms(m.accessed()).max(ms(m.modified()))))
            })
            .collect()
    }

    /// One pass of this device's role.
    #[tracing::instrument(name = "drive.place", skip_all, fields(process.rss_mb = tracing::field::Empty))]
    pub async fn place(self: &std::sync::Arc<Self>) -> Done {
        if self.may_send().is_err() {
            return Done::default();
        }
        let _rss = crate::telemetry::RssOnDrop;
        let me = self.device_id();
        let role = self.role();
        let files = tree::files(&self.files);
        let active = space::active(&self.space, &me);
        let pinned: HashSet<String> = files
            .iter()
            .filter(|(_, e)| !e.hash.is_empty() && self.is_pinned(e))
            .map(|(_, e)| e.hash.clone())
            .collect();
        let cached = self.cached_blobs();
        let space_doc = self.space.clone();
        let holders = move |h: &str| space::holders(&space_doc, h);
        let p = placement::plan(&Inputs {
            role,
            me: &me,
            files: &files,
            active: &active,
            pinned: &pinned,
            cached: &cached,
            holders: &holders,
            room: room(&self.dir, role),
            now: drive_files::now_ms(),
            grace_ms: GRACE_MS,
        });
        let mut done = Done {
            no_room: p.no_room,
            ..Done::default()
        };
        let how = if role == Role::StorageServer {
            "stored"
        } else {
            "local"
        };
        let mut told = Instant::now();
        for h in &p.fetch {
            match self.fetch_once(h).await {
                Ok(_) => {
                    let _ = space::set_held(
                        &self.space,
                        &me,
                        h,
                        Some(if pinned.contains(h) { "pinned" } else { how }),
                    );
                    done.fetched += 1;
                    // Others see the count grow while much is fetched.
                    if told.elapsed() > Duration::from_secs(5) {
                        self.commit_space();
                        told = Instant::now();
                    }
                }
                Err(e) => tracing::debug!(blob.hash = %h, error = %e, "not fetched this pass"),
            }
        }
        // Already here before this device became a storage server: say so.
        if role == Role::StorageServer {
            for h in cached.keys() {
                if space::holders(&self.space, h)
                    .iter()
                    .any(|(w, how)| *w == me && how == "local")
                {
                    let _ = space::set_held(&self.space, &me, h, Some("stored"));
                }
            }
        }
        // A blob saved here and not on the node yet is never let go
        // (write-back, crate::pending): this may be its only copy.
        // Letting copies go is off unless this device was told it may
        // (`allow_evict`): Drive keeps every byte it has until then.
        let may_evict = self.cfg.lock().expect("cfg").allow_evict;
        if !may_evict && !p.evict.is_empty() {
            tracing::info!(
                placement.kept = p.evict.len(),
                "eviction is off: copies kept"
            );
        }
        for h in p
            .evict
            .iter()
            .filter(|_| may_evict)
            .filter(|h| self.may_drop(h))
        {
            if self
                .cache_path(h)
                .is_ok_and(|p| std::fs::remove_file(p).is_ok())
            {
                let _ = space::set_held(&self.space, &me, h, None);
                done.evicted += 1;
            }
        }
        if role == Role::StorageServer {
            self.mirror(&mut done).await;
        }
        self.no_room
            .store(done.no_room, std::sync::atomic::Ordering::Relaxed);
        if done.fetched + done.evicted > 0 {
            self.commit_space();
        }
        if done.fetched + done.evicted + done.mirrored + done.failed > 0 {
            tracing::info!(
                placement.role = ?role,
                placement.fetched = done.fetched,
                placement.evicted = done.evicted,
                placement.mirrored = done.mirrored,
                placement.failed = done.failed,
                "placement pass"
            );
        }
        done
    }

    /// A storage server's copy of every other computer's locations (the
    /// ones whose computer is on now), each kept as a location of its own
    /// so its files count as copies. Adds what it copied, resumed, could
    /// not copy and had no room for to `done`.
    async fn mirror(&self, done: &mut Done) {
        // The mirror may have its own mount, separate from the agent database.
        let mirror = self.dir.join("mirror");
        self.mirror_with(done, || room(&mirror, Role::StorageServer))
            .await;
    }

    /// [`Agent::mirror`], with `room` saying how many bytes it may fill.
    pub(crate) async fn mirror_with(&self, done: &mut Done, room: impl Fn() -> u64) {
        let me = self.device_id();
        let online = crate::daemon::online_devices(self);
        self.sync_indexes().await;
        let all = space::locations(&self.space);
        let mirror = self.dir.join("mirror");
        let mounted = crate::disks::holding(&mirror).is_some_and(|d| d.mount == mirror);
        let staging = partials(&self.dir, &mirror, mounted);
        for src in all
            .iter()
            .filter(|l| l.device != me && l.mirror_of.is_empty() && online.contains(&l.device))
            // What stays on its computer is copied by nobody.
            .filter(|l| !space::stays_home(&self.space, &l.id))
        {
            if self.index_db.meta(&src.id).await.ok().flatten().is_none() {
                continue;
            }
            let Ok(id) = crate::synced::id(&src.id) else {
                tracing::warn!(location = %src.id, "not mirrored: its id is not a plain name");
                continue;
            };
            let root = self.dir.join("mirror").join(id);
            let parts = staging.join(id);
            let mut room_left = room();
            if room_left == 0 {
                // Do not even adjust timestamps or promote completed partials.
                continue;
            }
            let mut changed = false;
            let mut failed = 0;
            let mut last_came = Instant::now();
            let mut pages = self.index_pages(&src.id, "");
            'pages: while let Some(page) = pages.next().await {
                for e in page.iter().filter(|e| !e.dir) {
                    let Some(dest) = crate::places::inside(&root, &e.path) else {
                        continue;
                    };
                    if mirrored(&dest, e) {
                        continue;
                    }
                    // One partial per version of the file: a file changed
                    // since never resumes from bytes of the one before.
                    let Some(part) = crate::places::inside(
                        &parts,
                        &format!("{}.{}-{}.part", e.path, e.size, e.mtime),
                    ) else {
                        continue;
                    };
                    let have = std::fs::metadata(&part).map_or(0, |m| m.len());
                    if room_left == 0 || e.size.saturating_sub(have) > room_left {
                        done.no_room += e.size;
                        continue;
                    }
                    let copied = self.mirror_copy(src, e, &part).await;
                    match copied.and_then(|from| {
                        check_part(&part, e)?;
                        std::fs::create_dir_all(dest.parent().expect("a parent"))
                            .map_err(|e| e.to_string())?;
                        std::fs::rename(&part, &dest).map_err(|e| e.to_string())?;
                        Ok(from)
                    }) {
                        Ok(from) => {
                            last_came = Instant::now();
                            room_left = room_left.saturating_sub(e.size - from);
                            done.resumed += from;
                            done.mirrored += 1;
                            changed = true;
                        }
                        // One file its computer cannot read must not keep
                        // the ones after it from being mirrored.
                        Err(why) => {
                            failed += 1;
                            if failed == 1 {
                                tracing::warn!(location.name = %src.name, file.path = %e.path, why = %why, "a file was not mirrored; it is tried again next pass");
                            }
                            let on = crate::daemon::online_devices(self).contains(&src.device);
                            if !on || last_came.elapsed() > NOTHING_COMES {
                                break 'pages;
                            }
                        }
                    }
                }
            }
            done.failed += failed;
            let existing = all
                .iter()
                .find(|l| l.mirror_of == src.id && l.device == me)
                .cloned();
            let loc = match existing {
                Some(l) => l,
                None if changed => {
                    let l = space::Location {
                        id: space::new_id(),
                        name: format!("{} (mirror)", src.name),
                        device: me.clone(),
                        path: root.to_string_lossy().into_owned(),
                        volume: crate::places::volume_of(&root),
                        storage: String::new(),
                        mirror_of: src.id.clone(),
                        index: String::new(),
                        files: 0,
                        bytes: 0,
                        built: 0,
                    };
                    let _ = space::add_location(&self.space, &l);
                    self.commit_space();
                    l
                }
                None => continue,
            };
            if changed && let Err(e) = self.index_location(&loc).await {
                tracing::warn!(location.name = %loc.name, error = %e, "a mirror did not index");
            }
        }
    }

    /// File `e` of another computer's location `src` into `part`, whole,
    /// resuming from what `part` already holds: straight from that computer
    /// over iroh-blobs (verified against the file's full BLAKE3) when it
    /// may be (`Agent::direct_to`), else from the node's `/fetch` by range.
    /// Returns where it resumed from. Refused for a location that stays on
    /// its computer, also one marked so since the pass began.
    pub(crate) async fn mirror_copy(
        &self,
        src: &Location,
        e: &IndexEntry,
        part: &Path,
    ) -> Result<u64, String> {
        let stays = || match space::stays_home(&self.space, &src.id) {
            true => Err(crate::stay_home::STAYS.to_string()),
            false => Ok(()),
        };
        stays()?;
        if let Some(apps) = self.direct_to(&src.device) {
            let ask = crate::apps::peer::Ask::ProvideLocation {
                location: src.id.clone(),
                path: e.path.clone(),
            };
            let direct = async {
                let s = apps.source_of(&src.device, &ask).await?;
                apps.fetch_iroh(s, part, &|_| {}).await
            }
            .await;
            match direct {
                Ok(from) => return Ok(from),
                Err(why) => {
                    tracing::debug!(location.name = %src.name, why = %why, "a mirror copy came from the node instead of its computer");
                }
            }
        }
        // The node would stream it, and this would keep the stream.
        stays()?;
        self.mirror_from_node(src, e, part).await
    }

    /// File `e` of `src` into `part` from the node, from where `part`
    /// stops (`Range`). Returns where it resumed from.
    async fn mirror_from_node(
        &self,
        src: &Location,
        e: &IndexEntry,
        part: &Path,
    ) -> Result<u64, String> {
        use tokio::io::AsyncWriteExt;
        let (node, space_name) = {
            let c = self.cfg.lock().expect("cfg");
            (c.node_http(), c.space.clone())
        };
        if let Some(d) = part.parent() {
            tokio::fs::create_dir_all(d)
                .await
                .map_err(|x| x.to_string())?;
        }
        let mut have = tokio::fs::metadata(part).await.map_or(0, |m| m.len());
        if have > e.size {
            let _ = tokio::fs::remove_file(part).await;
            have = 0;
        }
        let mut req = self
            .http()
            .get(format!("{node}/fetch/{space_name}/{}", src.id))
            .query(&[("path", e.path.as_str())]);
        if have > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
        }
        let mut r = req.send().await.map_err(|x| x.to_string())?;
        let from = match r.status().as_u16() {
            206 => have,
            200 => 0,
            416 if have == e.size => return Ok(have),
            s => return Err(format!("the node answered {s}")),
        };
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(from > 0)
            .truncate(from == 0)
            .open(part)
            .await
            .map_err(|x| x.to_string())?;
        let mut len = from;
        while let Some(chunk) = r.chunk().await.map_err(|x| x.to_string())? {
            f.write_all(&chunk).await.map_err(|x| x.to_string())?;
            len += chunk.len() as u64;
        }
        f.sync_all().await.map_err(|x| x.to_string())?;
        if len != e.size {
            return Err(format!("stopped at {len} of {} bytes", e.size));
        }
        Ok(from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_follows_the_mirror_mount() {
        let state = Path::new("/state");
        let mirror = state.join("mirror");
        assert!(crate::synced::id(PARTS).is_err());
        assert_eq!(partials(state, &mirror, false), state.join("mirror-part"));
        assert_eq!(partials(state, &mirror, true), mirror.join(PARTS));
    }

    #[test]
    fn a_big_disk_of_a_workstation_is_not_kept_a_tenth_empty() {
        const GB: u64 = 1_000_000_000;
        assert_eq!(to_leave(100 * GB, Role::Workstation), 10 * GB);
        assert_eq!(to_leave(2000 * GB, Role::Workstation), 20 * GB);
        assert_eq!(to_leave(2000 * GB, Role::StorageServer), 200 * GB);
    }
}
