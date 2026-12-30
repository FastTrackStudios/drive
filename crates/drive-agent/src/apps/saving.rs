//! Saving what an app has written (docs/app-files.md, "Saving").
//!
//! The bytes are kept on this disk first and the file changed after, and
//! nothing here waits for a network:
//!
//! - a file of the Drive tree: into this device's cache and the queue for
//!   the node (the mount's write-back), then the tree entry;
//! - a file in a folder this computer keeps on its disk (a working copy, an
//!   adopted folder): the real file, the earlier one in the folder's
//!   `.drive-trash`; a working copy's next sync brings the Drive along.
//!
//! Other computers' folders, and locations and paths named as such, are
//! never written. A file that is not the version the app opened any more is
//! left as it is, and the app's goes beside it ([`Saved::conflict`]).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use drive_files::adopt::{self, Place};
use drive_files::tree;
use drive_local::proto::Op;
use drive_local::{Kept, SaveAs, SaveState, Saved};
use drive_rules::names::clean_piece;
use loro::TreeID;
use tokio::sync::oneshot;

use super::room;
use super::state::plain_file;
use super::{Apps, ConnCtx, json};
use crate::pending::sync_dir;
use crate::rules_fs::{self, TRASH_DIR};
use crate::working::{chrono_date, disk_now, plan};

/// The folders of the agent's own whose files an app can have been given.
const GIVEN_OUT: [&str; 4] = ["cache", "app-cache", "mirror", "remote"];

/// One look at a tree entry and its change at a time.
static CHANGING: Mutex<()> = Mutex::new(());

/// Where a save goes: from the top of the Drive, and the entry when it was
/// named by its id.
struct To {
    path: String,
    id: Option<TreeID>,
}

impl To {
    fn split(&self) -> (&str, &str) {
        self.path.rsplit_once('/').unwrap_or(("", &self.path))
    }
}

/// A file in a folder this computer keeps on its disk.
struct OnDisk {
    /// The folder whose `.drive-trash` takes what is replaced: the working
    /// copy's, or the location an adopted folder is in.
    folder: PathBuf,
    /// The path in it.
    rel: String,
    /// A working copy: the Drive follows what changes in it.
    synced: bool,
}

/// What a save does to a file kept on this disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// It takes the place of the file.
    Replace,
    /// The file is left as it is, and the app's version goes beside it.
    Beside,
    /// The Drive has a newer version than this disk, and the app has seen
    /// it: the save goes over that one, and comes down in its place.
    InTree,
}

/// Decide it from the versions (hashes) there are: the file on the disk,
/// what the last sync left there, the tree's, and the one the app opened.
fn way(disk: Option<&str>, synced: Option<&str>, tree: Option<&str>, base: Option<&str>) -> Way {
    if tree.is_some() && tree != synced && tree != disk {
        let seen = base == tree || (base.is_none() && disk.is_none());
        return if seen { Way::InTree } else { Way::Beside };
    }
    match (disk, base) {
        (Some(d), Some(b)) if d != b => Way::Beside,
        _ => Way::Replace,
    }
}

impl Apps {
    /// Save an app's file. Durable, and seen by every app here, when this
    /// returns; on its way to the Drive after that.
    pub(crate) async fn save(&self, s: &SaveAs) -> Result<Saved, String> {
        let from = self.source(&s.from)?;
        // Old copies make room for it. When that is not enough the save
        // still tries: it may take the last of the disk.
        let size = std::fs::metadata(&from).map_or(0, |m| m.len());
        let _ = self.has_room(size);
        let base = s.base.as_deref().map(|b| b.trim().to_ascii_lowercase());
        let base = base.as_deref().filter(|b| !b.is_empty());
        let to = self.save_to(&s.target)?;
        // One save of a file at a time, whoever asks.
        let lock = self.lock(&format!("save {}", to.path));
        let _one = lock.lock().await;
        let folder = self.on_disk(&to)?;
        let on_disk = match &folder {
            Some(f) => self.save_on_disk(&to, f, &from, base).await?,
            None => None,
        };
        let saved = match on_disk {
            Some(saved) => saved,
            None => self.save_in_tree(&to, &from, base).await?,
        };
        if folder.is_some_and(|f| f.synced) {
            // The Drive follows the folder, or the folder the Drive.
            self.a.reconcile_soon.notify_one();
        }
        if s.take && !s.from.is_symlink() {
            self.let_go(&from, &saved);
        }
        Ok(saved)
    }

    /// The app's file, as it really is on this disk.
    fn source(&self, from: &Path) -> Result<PathBuf, String> {
        let named = from.display();
        if !from.is_absolute() {
            return Err(format!(
                "{named}: the file to save is named by its whole path"
            ));
        }
        let real = std::fs::canonicalize(from).map_err(|e| format!("{named}: {e}"))?;
        if !real.is_file() {
            return Err(format!("{named} is not a file"));
        }
        let own = self.own_folder();
        if real.starts_with(&own) && !GIVEN_OUT.iter().any(|d| real.starts_with(own.join(d))) {
            return Err(format!("{named} is Drive's own"));
        }
        Ok(real)
    }

    fn own_folder(&self) -> PathBuf {
        std::fs::canonicalize(&self.a.dir).unwrap_or_else(|_| self.a.dir.clone())
    }

    fn save_to(&self, target: &str) -> Result<To, String> {
        let t = target.trim();
        if let Some(path) = t.strip_prefix("drive:") {
            if path.ends_with('/') {
                return Err(format!("{path} is a folder: name the file to save in it"));
            }
            let path = adopt::logical_path(path)?;
            return Ok(To { path, id: None });
        }
        if let Some(id) = t.strip_prefix("file:") {
            let tid = tree::parse_id(id).ok_or_else(|| format!("{id} is not a tree id"))?;
            let e = tree::entry(&self.a.files, tid).ok_or_else(|| format!("no file {id}"))?;
            plain_file(&self.a.files, &e)?;
            return Ok(To {
                path: tree::path_of(&self.a.files, tid),
                id: Some(tid),
            });
        }
        Err(format!(
            "{t}: a file is saved to a place in the Drive (drive:Folder/name); what is only in a computer's own folders is not changed for an app"
        ))
    }

    /// The tree's entry there.
    fn entry(&self, to: &To) -> Option<tree::Entry> {
        match to.id {
            Some(id) => tree::entry(&self.a.files, id),
            None => tree::resolve(&self.a.files, &to.path).flatten(),
        }
    }

    /// The file on this disk a save goes to (`None`: the tree has it).
    fn on_disk(&self, to: &To) -> Result<Option<OnDisk>, String> {
        let shown = tree::resolve(&self.a.files, &to.path).flatten();
        if to.id.is_some() && shown.map(|e| e.id) != to.id {
            // Another entry has its name, and its place on the disk.
            return Ok(None);
        }
        let in_place = self.a.in_place();
        let (adoption, rel) = match adopt::place(&in_place, &to.path) {
            Place::Outside => return Ok(None),
            Place::Inside { adoption, rel } if !rel.is_empty() => (adoption, rel),
            _ => return Err(format!("{} is a folder", to.path)),
        };
        let here = self.a.my_locations();
        let Some(location) = here
            .iter()
            .find(|l| l.id == adoption.location && l.storage.is_empty())
        else {
            return Err(format!(
                "{} is in a folder on {}: it is changed there only",
                to.path,
                self.a.whereabouts(adoption)
            ));
        };
        let synced = self.a.adoptions().iter().all(|a| a.at != adoption.at);
        let root = PathBuf::from(&location.path);
        let shown = root.join(&adoption.sub);
        if !shown.is_dir() {
            // Its disk is away. The Drive has a working copy's files all
            // the same, and they come down when the disk is back.
            return if synced {
                Ok(None)
            } else {
                Err(format!("{}: its folder is not on this disk now", to.path))
            };
        }
        let inner = adopt::join(&adoption.sub, &rel);
        // Neither out of its folder nor into the agent's own.
        if crate::places::confined(&root, &inner, &self.a.dir).is_none() {
            return Err(format!("{} leads out of its folder", to.path));
        }
        let (folder, rel) = if synced { (shown, rel) } else { (root, inner) };
        if rel.split('/').next() == Some(TRASH_DIR) {
            return Err(format!("{} is in the folder's trash", to.path));
        }
        rules_fs::under(&folder, &rel)?;
        Ok(Some(OnDisk {
            folder,
            rel,
            synced,
        }))
    }

    /// Save over a tree file, or as a new one.
    async fn save_in_tree(
        &self,
        to: &To,
        from: &Path,
        base: Option<&str>,
    ) -> Result<Saved, String> {
        let now = self.entry(to);
        match &now {
            Some(e) => plain_file(&self.a.files, e)?,
            None => self.folder_can_be(to.split().0)?,
        }
        // What this save takes the place of; anything else there by the end
        // of it was not seen by the app.
        let seen = base
            .map(String::from)
            .or_else(|| now.as_ref().map(|e| e.hash.clone()));
        let (hash, size) = match &now {
            Some(e) => self.a.write_back(e.id, from).await?,
            None => self.a.keep_here(from).await?,
        };
        let (id, conflict) = self.point_at(to, &hash, size, seen.as_deref())?;
        let named = tree::id_string(id);
        Ok(Saved {
            state: self.state_of(&format!("file:{named}")),
            id: Some(named),
            path: self.a.cache_path(&hash).ok().filter(|p| p.exists()),
            hash,
            size,
            drive_path: tree::path_of(&self.a.files, id),
            conflict,
        })
    }

    /// Whether folder `path` is in the tree, or can be made there.
    fn folder_can_be(&self, path: &str) -> Result<(), String> {
        let mut at = None;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            match tree::lookup(&self.a.files, at, part) {
                Some(e) if e.dir => at = Some(e.id),
                Some(_) => return Err(format!("{part} is a file, not a folder")),
                None => return Ok(()),
            }
        }
        Ok(())
    }

    /// Point the tree at bytes that are kept here: the entry when it is
    /// still the version `seen`, a new one (a conflict's, beside it) when it
    /// is not. Answers the entry that has them, and a conflict's name.
    fn point_at(
        &self,
        to: &To,
        hash: &str,
        size: u64,
        seen: Option<&str>,
    ) -> Result<(TreeID, Option<String>), String> {
        let _one = CHANGING.lock().expect("saves");
        let files = &self.a.files;
        let add = |parent: Option<TreeID>, name: &str| {
            let id = tree::create_file(files, parent, name)?;
            tree::set_content(files, id, size, hash)?;
            Ok::<_, loro::LoroError>(id)
        };
        let done = match self.entry(to) {
            Some(e) => {
                plain_file(files, &e)?;
                if e.hash == hash {
                    return Ok((e.id, None));
                }
                if seen == Some(e.hash.as_str()) {
                    tree::set_content(files, e.id, size, hash).map(|()| (e.id, None))
                } else {
                    let parent = tree::parent_of(files, e.id);
                    let name = self.beside(&e.name, |n| tree::lookup(files, parent, n).is_some());
                    add(parent, &name).map(|id| (id, Some(name)))
                }
            }
            None => {
                let (dir, name) = to.split();
                let parent = self.a.ensure_folder(dir)?;
                add(parent, name).map(|id| (id, None))
            }
        };
        self.a.commit_files();
        done.map_err(|e| e.to_string())
    }

    /// Save over a file of a folder kept on this disk, or as a new one
    /// (`None`: it goes to the tree, see [`Way::InTree`]).
    async fn save_on_disk(
        &self,
        to: &To,
        f: &OnDisk,
        from: &Path,
        base: Option<&str>,
    ) -> Result<Option<Saved>, String> {
        let entry = self.entry(to).filter(|_| f.synced);
        if let Some(e) = &entry {
            plain_file(&self.a.files, e)?;
        }
        let file = f.folder.join(&f.rel);
        let before = disk_now(&file);
        if before.is_none() && std::fs::symlink_metadata(&file).is_ok() {
            return Err(format!("{} is a folder", to.path));
        }
        let last = self.a.last_synced(&file);
        let disk = match (&before, &last) {
            (None, _) => None,
            (Some(_), Some((hash, true))) => Some(hash.clone()),
            (Some(_), _) => Some(crate::stream::hash_file(&file).await?),
        };
        let tree = entry.as_ref().map(|e| e.hash.as_str());
        let tree = tree.filter(|h| !h.is_empty());
        let synced = last.as_ref().map(|(h, _)| h.as_str());
        let mut way = way(disk.as_deref(), synced, tree, base);
        if way == Way::InTree {
            return Ok(None);
        }

        let tmp = Tmp::beside(&file)?;
        let (hash, size) = tmp
            .copy_of(from, before.is_some().then_some(file.as_path()))
            .await?;
        if way == Way::Beside && tree == Some(hash.as_str()) {
            // The very version the Drive has: nothing to keep beside it.
            return Ok(None);
        }
        let mut path = to.path.clone();
        let mut id = entry.map(|e| tree::id_string(e.id));
        let mut conflict = None;
        if disk.as_deref() != Some(hash.as_str()) {
            // Changed while the app's bytes were copied.
            if disk_now(&file) != before {
                way = Way::Beside;
            }
            let mut rel = f.rel.clone();
            if way == Way::Beside {
                let name = self.beside(to.split().1, |n| {
                    std::fs::symlink_metadata(file.with_file_name(n)).is_ok()
                        || tree::resolve(&self.a.files, &sibling(&to.path, n)).is_some()
                });
                rel = sibling(&rel, &name);
                path = sibling(&path, &name);
                id = None;
                conflict = Some(name);
            }
            put_in_place(
                &f.folder,
                &rel,
                &tmp.0,
                way == Way::Replace && before.is_some(),
            )?;
        }
        Ok(Some(Saved {
            id,
            hash,
            size,
            path: Some(file.with_file_name(path.rsplit('/').next().unwrap_or(&path))),
            state: self.state_of(&format!("drive:{path}")),
            drive_path: path,
            conflict,
        }))
    }

    fn state_of(&self, target: &str) -> SaveState {
        self.save_status(target)
            .map_or(SaveState::Sending, |s| s.state)
    }

    /// A free name beside `name`, for a version that did not take its place.
    fn beside(&self, name: &str, taken: impl Fn(&str) -> bool) -> String {
        let device = clean_piece(&self.this_computer());
        let date = chrono_date(drive_files::now_ms());
        (1..)
            .map(|n| match n {
                1 => plan::conflict_name(name, &device, &date),
                _ => plan::conflict_name(name, &device, &format!("{date} {n}")),
            })
            .find(|n| !taken(n))
            .expect("some number is free")
    }

    /// Remove an app's file it has no more use for; never the saved one,
    /// another file of the Drive, or the agent's own.
    fn let_go(&self, from: &Path, saved: &Saved) {
        let is_saved = saved.path.as_ref().is_some_and(|p| {
            std::fs::canonicalize(p).is_ok_and(|p| p == from) || p.as_path() == from
        });
        let in_drive = self
            .drive_path_of(from)
            .is_some_and(|p| tree::resolve(&self.a.files, &p).flatten().is_some());
        if is_saved || in_drive || from.starts_with(self.own_folder()) {
            return;
        }
        if let Err(e) = std::fs::remove_file(from) {
            tracing::warn!(error = %e, "a saved file's source could not be removed");
        }
    }

    /// Make a folder of this disk part of the Drive at `at`, where it is:
    /// adopted, then the tree's own with the folder as its working copy
    /// (`drive adopt`, `drive own`). The running agent's next pass brings
    /// its files into the tree.
    pub(crate) async fn keep_folder(&self, folder: &Path, at: &str) -> Result<Kept, String> {
        let at = adopt::logical_path(at)?;
        let named = folder.display();
        let real = std::fs::canonicalize(folder).map_err(|e| format!("{named}: {e}"))?;
        if !real.is_dir() {
            return Err(format!("{named} is not a folder"));
        }
        let lock = self.lock("keep");
        let _one = lock.lock().await;
        let at = match self.drive_path_of(&real) {
            None => {
                if self.own_folder().starts_with(&real) {
                    return Err(format!("{named} has Drive's own files in it"));
                }
                if crate::disks::holding(&real).is_some_and(|d| d.mount == real) {
                    return Err(format!("{named} is a whole disk: choose a folder on it"));
                }
                self.a.adopt(&real, &at).await?;
                at
            }
            Some(shown) => match adopt::place(&self.a.adoptions(), &shown) {
                Place::Inside { rel, .. } if rel.is_empty() => shown,
                Place::Inside { adoption, .. } => {
                    return Err(format!(
                        "{named} is in the folder shown as {} already: keep that one",
                        adoption.at
                    ));
                }
                // In a working copy: the Drive's already.
                _ => return Ok(self.kept(real, shown)),
            },
        };
        self.a.make_own(&at)?;
        self.a.reconcile_soon.notify_one();
        Ok(self.kept(real, at))
    }

    fn kept(&self, path: PathBuf, drive_path: String) -> Kept {
        let e = tree::resolve(&self.a.files, &drive_path).flatten();
        Kept {
            id: e.map(|e| tree::id_string(e.id)),
            path,
            drive_path,
        }
    }
}

/// `path` with its last part replaced by `name`.
fn sibling(path: &str, name: &str) -> String {
    adopt::join(path.rsplit_once('/').map_or("", |(dir, _)| dir), name)
}

/// The new bytes of a file, beside it until they take its place; whatever
/// is left there when it goes is removed.
struct Tmp(PathBuf);

impl Tmp {
    /// (With the folders on the way to it.)
    fn beside(file: &Path) -> Result<Tmp, String> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        Ok(Tmp(crate::stream::tmp_beside(file)))
    }

    /// `from`'s bytes, on the disk before this returns, with the
    /// permissions of the file `like`: their hash and size.
    async fn copy_of(&self, from: &Path, like: Option<&Path>) -> Result<(String, u64), String> {
        let (from, tmp, like) = (from.to_path_buf(), self.0.clone(), like.map(PathBuf::from));
        tokio::task::spawn_blocking(move || {
            let size = std::fs::copy(&from, &tmp)?;
            std::fs::File::open(&tmp)?.sync_all()?;
            let hash = drive_files::hash::of_file(&tmp)?;
            if let Some(m) = like.and_then(|f| std::fs::metadata(f).ok()) {
                std::fs::set_permissions(&tmp, m.permissions())?;
            }
            Ok::<_, std::io::Error>((hash, size))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("copying the file to save: {}", room::said(&e)))
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `tmp` as `folder/rel`. What it replaces goes to the folder's trash, and
/// comes back if its place cannot be taken; anything else there is left.
fn put_in_place(folder: &Path, rel: &str, tmp: &Path, replace: bool) -> Result<(), String> {
    let file = folder.join(rel);
    let earlier = if replace {
        Some(folder.join(rules_fs::to_trash(folder, rel)?))
    } else {
        None
    };
    if let Err(e) = rules_fs::rename_noreplace(tmp, &file) {
        if let Some(earlier) = &earlier {
            let _ = rules_fs::rename_noreplace(earlier, &file);
        }
        return Err(format!("{rel}: {e}"));
    }
    let _ = sync_dir(&file);
    Ok(())
}

// ── one connection's saves ──────────────────────────────────────────────

/// A connection's saves, one after another in the order they came (its
/// other requests go on beside them).
#[derive(Default)]
pub(crate) struct Line(Mutex<Option<oneshot::Receiver<()>>>);

/// A request's place in its connection's [`Line`]; its end lets the next
/// save go.
#[derive(Default)]
pub(crate) struct Turn {
    before: Option<oneshot::Receiver<()>>,
    _done: Option<oneshot::Sender<()>>,
}

impl Line {
    /// Called for each request as it is read.
    pub(crate) fn turn(&self, op: &Op) -> Turn {
        if !matches!(op, Op::Save(_)) {
            return Turn::default();
        }
        let (done, after) = oneshot::channel();
        Turn {
            before: self.0.lock().expect("saves").replace(after),
            _done: Some(done),
        }
    }
}

impl Turn {
    /// Wait until the save before it is over.
    pub(crate) async fn come(&mut self) {
        if let Some(before) = self.before.take() {
            let _ = before.await;
        }
    }
}

/// Answer `save`.
pub(crate) async fn start(c: Arc<ConnCtx>, id: u64, s: SaveAs) {
    let (apps, app) = (c.apps.clone(), c.app.clone());
    let r = to_its_end(async move {
        let r = apps.save(&s).await;
        match &r {
            Ok(saved) => tracing::info!(
                apps.app = %app,
                apps.bytes = saved.size,
                apps.conflict = saved.conflict.is_some(),
                "an app saved a file"
            ),
            Err(e) => tracing::warn!(apps.app = %app, error = %e, "an app's save failed"),
        }
        r
    })
    .await;
    c.answer(id, r.map(json));
}

/// Answer `keep`.
pub(crate) async fn keep(c: Arc<ConnCtx>, id: u64, folder: PathBuf, at: String) {
    let apps = c.apps.clone();
    let r = to_its_end(async move { apps.keep_folder(&folder, &at).await }).await;
    c.answer(id, r.map(json));
}

/// Work that goes on to its end once it began, also when its app leaves.
async fn to_its_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, String>> + Send + 'static,
) -> Result<T, String> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|e| Err(format!("it stopped half way: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_replaces_only_what_its_app_has_seen() {
        let (a, b, c) = (Some("a"), Some("b"), Some("c"));
        // Everywhere the same version, opened or not said.
        assert_eq!(way(a, a, a, a), Way::Replace);
        assert_eq!(way(a, a, a, None), Way::Replace);
        // New, and in a folder that is not synced.
        assert_eq!(way(None, None, None, None), Way::Replace);
        assert_eq!(way(a, None, None, a), Way::Replace);
        // Another version on the disk than the one opened.
        assert_eq!(way(b, a, a, a), Way::Beside);
        assert_eq!(way(b, None, None, a), Way::Beside);
        // Changed here and not synced yet, by the app itself.
        assert_eq!(way(b, a, a, b), Way::Replace);
        // Gone from the disk: back at its name.
        assert_eq!(way(None, a, a, a), Way::Replace);
        // The Drive has a version this disk has not got yet.
        assert_eq!(way(a, a, b, b), Way::InTree);
        assert_eq!(way(None, None, b, None), Way::InTree);
        assert_eq!(way(a, a, b, a), Way::Beside);
        assert_eq!(way(a, a, b, None), Way::Beside);
        assert_eq!(way(a, a, b, c), Way::Beside);
    }
}
