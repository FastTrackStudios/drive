//! Working copies (docs/working-copies.md): a Drive tree folder that this
//! device also keeps as plain files in a folder on its disk, synced both
//! ways. The tree's files are the Drive's own (every device and the File
//! Provider see them as ordinary files); the folder on disk stays where it
//! was, so programs here keep editing it in place.
//!
//! One reconcile compares the folder on disk, the tree under the working
//! copy's root, and both as they were at the last sync ([`plan`]), then
//! does what that says. The last-sync view is this device's own
//! (`<agent dir>/working/<root>.json`), never synced.

pub(crate) mod by_hash;
pub mod plan;
pub(crate) mod status;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use drive_files::working::{self, WorkingCopy};
use drive_files::{hash, space, tree};
use loro::{LoroDoc, TreeID};

use crate::agent::Agent;
use plan::{Action, InTree, OnDisk, Synced};

/// The folder (in the agent's) where each working copy's last-sync view is.
const STATE_DIR: &str = "working";

/// What one reconcile did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reconciled {
    pub up: usize,
    pub down: usize,
    pub moved: usize,
    pub trashed: usize,
    pub conflicts: usize,
    conflict_paths: Vec<String>,
    held_back: usize,
    /// Pages changed on disk and in the Drive since the last sync, merged.
    pub merged: usize,
    pub errors: Vec<String>,
}

/// One reconcile at a time on this device: two would both act on the same
/// change.
static RECONCILING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Agent {
    /// The working copies whose folder is on this device's disk.
    pub fn my_working_copies(&self) -> Vec<WorkingCopy> {
        let me = self.device_id();
        working::working_copies(&self.space)
            .into_iter()
            .filter(|w| w.device == me)
            .collect()
    }

    /// A working copy's folder on this disk.
    pub fn working_folder(&self, w: &WorkingCopy) -> Result<PathBuf, String> {
        let loc = self
            .my_locations()
            .into_iter()
            .find(|l| l.id == w.location)
            .ok_or_else(|| {
                format!(
                    "the working copy's location {} is not on this device",
                    w.location
                )
            })?;
        let mut p = PathBuf::from(loc.path);
        if !w.sub.is_empty() {
            p.push(&w.sub);
        }
        Ok(p)
    }

    /// Where a working copy's last-sync view is kept.
    fn state_file(&self, w: &WorkingCopy) -> PathBuf {
        self.dir
            .join(STATE_DIR)
            .join(format!("{}.json", w.root.replace(['@', '/'], "_")))
    }

    /// A file of one of this device's working copies whose bytes are blob
    /// `hash` (as its last sync recorded, and unchanged on disk since), so
    /// a peer can be served it in place (drive#263), also once it reached
    /// the node. Cheap: no folder is walked ([`by_hash`]).
    pub(crate) fn working_file_of(&self, hash: &str) -> Option<PathBuf> {
        self.working_files.find(&self.copies_here(), hash)
    }

    /// The blob a file of one of this device's working copies had at its
    /// last sync, and whether it is unchanged on disk since (`None`: not
    /// synced yet). As cheap as [`Agent::working_file_of`].
    pub(crate) fn last_synced(&self, file: &Path) -> Option<(String, bool)> {
        let (hash, then) = self.working_files.recorded(&self.copies_here(), file)?;
        let same = disk_now(file).is_some_and(|d| d.size == then.size && d.mtime == then.mtime);
        Some((hash, same))
    }

    /// This device's working copies: their records and folders.
    fn copies_here(&self) -> Vec<by_hash::Copy> {
        self.my_working_copies()
            .iter()
            .filter_map(|w| {
                Some(by_hash::Copy {
                    state: self.state_file(w),
                    folder: self.working_folder(w).ok()?,
                })
            })
            .collect()
    }

    /// Make the adopted folder at `at` (a logical path) the Drive tree's
    /// own, with its folder on this disk as its working copy: the adoption
    /// goes, a tree folder takes its place, and the first reconcile puts
    /// every file in the tree. Nothing on disk is moved or changed. Run on
    /// the device whose disk has the folder.
    pub async fn own(&self, at: &str) -> Result<(WorkingCopy, Reconciled), String> {
        let w = self.make_own(at)?;
        // Owned from here on. The first sync may run in the agent instead
        // (it took the lock first, or this copy of the tree is behind it).
        let done = match self.reconcile(&w).await {
            Ok(d) => d,
            Err(e) => Reconciled {
                errors: vec![format!(
                    "the first sync did not run here ({e}); the agent does it"
                )],
                ..Default::default()
            },
        };
        Ok((w, done))
    }

    /// [`Agent::own`] without its first reconcile, which the running agent
    /// does (nudged by [`Agent::reconcile_soon`]).
    pub(crate) fn make_own(&self, at: &str) -> Result<WorkingCopy, String> {
        let at = drive_files::adopt::logical_path(at)?;
        let ad = self
            .adoptions()
            .into_iter()
            .find(|a| a.at == at)
            .ok_or_else(|| format!("nothing is adopted at {at}"))?;
        let Some(loc) = self
            .my_locations()
            .into_iter()
            .find(|l| l.id == ad.location)
        else {
            let holder = space::locations(&self.space)
                .into_iter()
                .find(|l| l.id == ad.location)
                .map(|l| l.device)
                .and_then(|d| space::devices(&self.space).into_iter().find(|x| x.id == d))
                .map_or_else(|| "another device".to_string(), |d| d.name);
            return Err(format!(
                "{at} is a folder on {holder}: run `drive own` there"
            ));
        };
        if !loc.storage.is_empty() {
            return Err(format!("{at} is in a storage, not on a disk here"));
        }
        let mut real = PathBuf::from(&loc.path);
        if !ad.sub.is_empty() {
            real.push(&ad.sub);
        }
        if !real.is_dir() {
            return Err(format!("{} is not there", real.display()));
        }
        let (dir, name) = split(&at);
        let parent = match tree::resolve(&self.files, dir) {
            Some(Some(e)) if e.dir => Some(e.id),
            Some(None) => None,
            _ => ensure_top_dir(&self.files, dir)?,
        };
        // The tree folder and the binding first, the adoption last: a step
        // that fails leaves the folder adopted as it was.
        let root = match tree::lookup(&self.files, parent, name) {
            Some(e) if e.dir => e.id,
            Some(_) => return Err(format!("{at} is a file in the Drive")),
            None => tree::mkdir(&self.files, parent, name).map_err(|e| e.to_string())?,
        };
        let w = WorkingCopy {
            root: tree::id_string(root),
            device: self.device_id(),
            location: ad.location,
            sub: ad.sub,
            added: drive_files::now_ms(),
        };
        working::bind(&self.space, &w).map_err(|e| e.to_string())?;
        drive_files::adopt::unadopt(&self.space, &at).map_err(|e| e.to_string())?;
        self.commit_files();
        self.commit_space();
        Ok(w)
    }

    /// Bring a working copy's folder and its tree folder level: what
    /// changed on one side since the last sync goes to the other.
    ///
    /// Safety, in order: one reconcile per working copy (in this process,
    /// and across processes by a lock taken before anything is read); none
    /// at all while this process's copy of the tree lacks a file the last
    /// sync recorded (it is behind, and would read those files as gone);
    /// every file checked again right before it is acted on; a file
    /// replaced on disk kept in `.drive-trash`; and no pass that would send
    /// more than a few files to a trash.
    pub async fn reconcile(&self, w: &WorkingCopy) -> Result<Reconciled, String> {
        let _one = RECONCILING.lock().await;
        let root_id =
            tree::parse_id(&w.root).ok_or_else(|| format!("not a tree id: {}", w.root))?;
        // Keep the report in the same critical section as the state it describes.
        let state_file = self.state_file(w);
        let _held = lock_file(state_file.with_extension("lock")).await?;
        let pass = self.reconcile_locked(w, root_id, &state_file).await;
        status::record(self, w, &pass);
        pass
    }

    async fn reconcile_locked(
        &self,
        w: &WorkingCopy,
        root_id: TreeID,
        state_file: &Path,
    ) -> Result<Reconciled, String> {
        if tree::entry(&self.files, root_id).is_none() || tree::in_trash(&self.files, root_id) {
            return Err(format!("the working copy's tree folder {} is gone", w.root));
        }
        let folder = self.working_folder(w)?;
        if !folder.is_dir() {
            return Err(format!("{} is not there", folder.display()));
        }
        let mut last = load_state(state_file);
        let unknown = last
            .values()
            .filter(|s| {
                tree::parse_id(&s.id)
                    .and_then(|t| tree::entry(&self.files, t))
                    .is_none()
            })
            .count();
        if unknown > 0 {
            return Err(format!(
                "this copy of the Drive tree is behind the last sync ({unknown} files it does not have yet); later"
            ));
        }
        let walk = folder.clone();
        let disk = tokio::task::spawn_blocking(move || walk_disk(&walk))
            .await
            .map_err(|e| e.to_string())??;
        let pages = self.page_texts(root_id).await;
        let in_tree = walk_tree(&self.files, root_id, &pages);
        let actions = plan::plan(&disk.files, &in_tree.files, &last);

        // A file new on disk with the bytes of one gone from it: renamed or
        // moved here, so the tree file moves rather than going to the Trash.
        let mut vanished: HashMap<String, Vec<(String, String)>> = HashMap::new();
        for a in &actions {
            if let Action::TrashInTree { rel, id } = a
                && let Some(s) = last.get(rel)
            {
                vanished
                    .entry(s.hash.clone())
                    .or_default()
                    .push((rel.clone(), id.clone()));
            }
        }

        let mut done = Reconciled::default();
        for dir in disk.dirs.iter().filter(|d| !in_tree.dirs.contains(*d)) {
            if let Err(e) = ensure_tree_dir(&self.files, root_id, dir) {
                done.errors.push(format!("{dir}: {e}"));
            }
        }
        for dir in in_tree.dirs.iter().filter(|d| !disk.dirs.contains(*d)) {
            if let Err(e) = std::fs::create_dir_all(folder.join(dir)) {
                done.errors.push(format!("{dir}: {e}"));
            }
        }
        let views = Views {
            disk: &disk.files,
            tree: &in_tree.files,
        };
        let is_trash =
            |a: &Action| matches!(a, Action::TrashInTree { .. } | Action::TrashOnDisk { .. });
        let (trash, rest): (Vec<Action>, Vec<Action>) = actions.into_iter().partition(is_trash);
        let mut n = 0usize;
        let checkpoint = |last: &BTreeMap<String, Synced>| {
            // The tree first, then the state that refers to it: a crash in
            // between leaves the state behind the tree (redone next time),
            // never ahead of it.
            self.commit_files();
            self.commit_space();
            save_state(state_file, last);
            self.working_files.forget(state_file);
        };
        for a in &rest {
            if let Err(e) = self
                .act(
                    a,
                    root_id,
                    &folder,
                    &views,
                    &mut last,
                    &mut vanished,
                    &mut done,
                )
                .await
            {
                done.errors.push(e);
            }
            n += 1;
            if n.is_multiple_of(50) {
                checkpoint(&last);
            }
        }
        // What goes to a trash goes last, once every new file has had the
        // chance to claim it as moved; and not at all if it is more than a
        // few files (a folder that went missing, a copy of the tree behind).
        let claimed = |a: &Action| match a {
            Action::TrashInTree { rel, .. } => !vanished.values().flatten().any(|(r, _)| r == rel),
            _ => false,
        };
        let trash: Vec<Action> = trash.into_iter().filter(|a| !claimed(a)).collect();
        let limit = (disk.files.len().max(in_tree.files.len()) / 20).max(20);
        if trash.len() > limit {
            done.held_back = trash.len();
            done.errors.push(format!(
                "{} files would go to a trash in one pass (more than {limit}): left alone; check the folder and the Drive",
                trash.len()
            ));
        } else {
            for a in &trash {
                if let Err(e) = self
                    .act(
                        a,
                        root_id,
                        &folder,
                        &views,
                        &mut last,
                        &mut vanished,
                        &mut done,
                    )
                    .await
                {
                    done.errors.push(e);
                }
            }
        }
        checkpoint(&last);
        Ok(done)
    }

    #[allow(clippy::too_many_arguments)]
    async fn act(
        &self,
        a: &Action,
        root: TreeID,
        folder: &Path,
        views: &Views<'_>,
        last: &mut BTreeMap<String, Synced>,
        vanished: &mut HashMap<String, Vec<(String, String)>>,
        done: &mut Reconciled,
    ) -> Result<(), String> {
        match a {
            Action::Up { rel, id } => {
                if let Some(id) = id {
                    let planned = views.tree.get(rel).map(|t| t.hash.as_str()).unwrap_or("");
                    if self.tree_hash_now(id).await != planned {
                        return Err(format!(
                            "{rel}: changed in the Drive during the pass; next time"
                        ));
                    }
                }
                self.up(rel, id.as_deref(), root, folder, last, vanished)
                    .await?;
                done.up += 1;
            }
            Action::Down { rel, id, hash } => {
                self.down(rel, id, hash, folder, last, views.disk.get(rel))
                    .await?;
                done.down += 1;
            }
            Action::Move { from, to, id } => {
                let (src, dst) = (folder.join(from), folder.join(to));
                if disk_now(&src).as_ref() != views.disk.get(from) || dst.exists() {
                    return Err(format!(
                        "{from}: changed on disk during the pass; next time"
                    ));
                }
                if let Some(p) = dst.parent() {
                    std::fs::create_dir_all(p).map_err(|e| format!("{to}: {e}"))?;
                }
                std::fs::rename(&src, &dst).map_err(|e| format!("moving {from} to {to}: {e}"))?;
                if let Some(mut s) = last.remove(from) {
                    s.id = id.clone();
                    last.insert(to.clone(), s);
                }
                done.moved += 1;
            }
            Action::TrashInTree { rel, id } => {
                let synced_hash = last.get(rel).map(|s| s.hash.clone()).unwrap_or_default();
                if self.tree_hash_now(id).await != synced_hash {
                    return Err(format!("{rel}: changed in the Drive during the pass; kept"));
                }
                let tid = tree::parse_id(id).ok_or("a bad tree id")?;
                tree::trash(&self.files, tid).map_err(|e| format!("{rel}: {e}"))?;
                last.remove(rel);
                done.trashed += 1;
            }
            Action::TrashOnDisk { rel } => {
                if disk_now(&folder.join(rel)).as_ref() != views.disk.get(rel) {
                    return Err(format!("{rel}: changed on disk during the pass; kept"));
                }
                crate::rules_fs::to_trash(folder, rel)?;
                last.remove(rel);
                done.trashed += 1;
            }
            Action::Conflict { rel, id, hash } => {
                let path = folder.join(rel);
                let before = disk_now(&path);
                if before.as_ref() != views.disk.get(rel) {
                    return Err(format!("{rel}: changed on disk during the pass; next time"));
                }
                let bytes = tokio::fs::read(&path)
                    .await
                    .map_err(|e| format!("{rel}: {e}"))?;
                if disk_now(&path) != before {
                    return Err(format!("{rel}: being written; next time"));
                }
                if hash::of_bytes(&bytes) == *hash {
                    if let Some(d) = before {
                        last.insert(
                            rel.clone(),
                            Synced {
                                id: id.clone(),
                                hash: hash.clone(),
                                size: d.size,
                                mtime: d.mtime,
                                page_at: last
                                    .get(rel)
                                    .map(|s| s.page_at.clone())
                                    .unwrap_or_default(),
                            },
                        );
                    }
                    return Ok(());
                }
                // A page: merged (its edits since the last sync and the
                // file's), and the merged text written back to disk.
                let base = self.page_base(id, last.get(rel)).await;
                if let Some(base) = base {
                    let (page, doc) = base.0;
                    let text =
                        String::from_utf8(bytes).map_err(|_| format!("{rel}: not UTF-8 text"))?;
                    drive_spine::pages::merge_since(&doc, &base.1, &text)
                        .map_err(|e| format!("{rel}: {e}"))?;
                    self.commit_page(&page);
                    let merged = hash::of_bytes(drive_spine::pages::text(&doc).as_bytes());
                    self.down(rel, id, &merged, folder, last, before.as_ref())
                        .await?;
                    done.merged += 1;
                    return Ok(());
                }
                // Both kept: the disk's version under a conflict name (and up
                // to the tree), the tree's at the name.
                let device = space::devices(&self.space)
                    .into_iter()
                    .find(|d| d.id == self.device_id())
                    .map_or_else(|| self.device_id(), |d| d.name);
                let date = chrono_date(drive_files::now_ms());
                let mut aside = plan::conflict_name(rel, &device, &date);
                let mut n = 2;
                while folder.join(&aside).exists()
                    || tree::resolve(&self.files, &aside_path(root, &self.files, &aside)).is_some()
                {
                    aside = plan::conflict_name(rel, &device, &format!("{date} {n}"));
                    n += 1;
                }
                std::fs::rename(&path, folder.join(&aside)).map_err(|e| format!("{rel}: {e}"))?;
                self.up(&aside, None, root, folder, last, vanished).await?;
                self.down(rel, id, hash, folder, last, None).await?;
                done.conflicts += 1;
                done.conflict_paths.push(aside);
            }
            Action::Forget { rel } => {
                last.remove(rel);
            }
        }
        Ok(())
    }

    /// The text of every page under `root`, by tree id (one open each).
    async fn page_texts(&self, root: TreeID) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let mut todo = vec![root];
        while let Some(id) = todo.pop() {
            for e in tree::children(&self.files, Some(id)) {
                if e.dir {
                    todo.push(e.id);
                } else if !e.page.is_empty() {
                    let doc = self.page(&e.page).await;
                    out.insert(tree::id_string(e.id), drive_spine::pages::text(&doc));
                }
            }
        }
        out
    }

    /// For a page whose last sync recorded its version: the page (its id
    /// and document) and that version, to merge a disk edit against.
    async fn page_base(
        &self,
        id: &str,
        synced: Option<&Synced>,
    ) -> Option<((String, LoroDoc), Vec<u8>)> {
        let base = synced
            .map(|s| s.page_at.clone())
            .filter(|v| !v.is_empty())?;
        let page = tree::parse_id(id)
            .and_then(|t| tree::entry(&self.files, t))
            .map(|e| e.page)
            .filter(|p| !p.is_empty())?;
        let doc = self.page(&page).await;
        Some(((page, doc), base))
    }

    fn commit_page(&self, page: &str) {
        let space = self.cfg.lock().expect("cfg").space.clone();
        self.drive
            .commit(&drive_spine::pages::page_doc(&space, page));
    }

    /// A page's document.
    async fn page(&self, page: &str) -> LoroDoc {
        let space = self.cfg.lock().expect("cfg").space.clone();
        self.drive
            .open(&drive_spine::pages::page_doc(&space, page))
            .await
    }

    /// A tree file's hash now: a page's by its text ("" if not a file).
    async fn tree_hash_now(&self, id: &str) -> String {
        let page = tree::parse_id(id)
            .and_then(|t| tree::entry(&self.files, t))
            .map(|e| e.page)
            .unwrap_or_default();
        if page.is_empty() {
            return tree_hash(&self.files, id);
        }
        hash::of_bytes(drive_spine::pages::text(&self.page(&page).await).as_bytes())
    }

    /// `rel` on disk into the tree (`id`: the file to update). A file that
    /// changes while it is read is left for the next pass.
    async fn up(
        &self,
        rel: &str,
        id: Option<&str>,
        root: TreeID,
        folder: &Path,
        last: &mut BTreeMap<String, Synced>,
        vanished: &mut HashMap<String, Vec<(String, String)>>,
    ) -> Result<(), String> {
        let path = folder.join(rel);
        let before = disk_now(&path).ok_or_else(|| format!("{rel}: gone"))?;
        // Hashed a piece at a time (drive#263: never the whole file in
        // memory); its text is read only for a page or a vault note.
        let h = crate::stream::hash_file(&path).await?;
        if disk_now(&path).as_ref() != Some(&before) {
            return Err(format!("{rel}: being written; next time"));
        }
        let size = before.size;
        let vault_note = is_vault_note(&path) && {
            let bytes = read_as(&path, rel, &h).await?;
            std::str::from_utf8(&bytes).is_ok()
        };
        let record = |id: &str| Synced {
            id: id.to_string(),
            hash: h.clone(),
            size: before.size,
            mtime: before.mtime,
            page_at: Vec::new(),
        };
        let (dir, name) = split(rel);
        let parent = ensure_tree_dir(&self.files, root, dir)?;
        let tid = match id.and_then(tree::parse_id) {
            Some(t) => t,
            None => match vanished.get_mut(&h).and_then(Vec::pop) {
                // The same bytes left another path here: that tree file moves.
                Some((old_rel, old)) => {
                    let t = tree::parse_id(&old).ok_or("a bad tree id")?;
                    tree::rename(&self.files, t, Some(parent), name).map_err(|e| e.to_string())?;
                    last.remove(&old_rel);
                    last.insert(rel.to_string(), record(&old));
                    return Ok(());
                }
                None => match tree::lookup(&self.files, Some(parent), name) {
                    Some(e) if !e.dir => e.id,
                    Some(_) => return Err(format!("{rel} is a folder in the Drive")),
                    // A new note in an Obsidian vault becomes a page, so it
                    // is edited live everywhere from now on.
                    None if vault_note => {
                        let page = drive_spine::pages::new_id(&self.files, drive_files::now_ms());
                        tree::create_page(&self.files, Some(parent), name, &page)
                            .map_err(|e| e.to_string())?
                    }
                    None => tree::create_file(&self.files, Some(parent), name)
                        .map_err(|e| e.to_string())?,
                },
            },
        };
        let page = tree::entry(&self.files, tid)
            .map(|e| e.page)
            .unwrap_or_default();
        if !page.is_empty() {
            // A page: the file's text applied to it as a diff, so what
            // others typed into the page meanwhile stays.
            let text = text_of(&path, rel, &h).await?;
            let doc = self.page(&page).await;
            if drive_spine::pages::text(&doc) != text {
                // Against the version the file was last synced from, when
                // known: whatever reached the page since stays.
                match last
                    .get(rel)
                    .map(|s| s.page_at.as_slice())
                    .filter(|v| !v.is_empty())
                {
                    Some(base) => drive_spine::pages::merge_since(&doc, base, &text),
                    None => drive_spine::pages::write(&doc, &text),
                }
                .map_err(|e| format!("{rel}: {e}"))?;
                self.commit_page(&page);
            }
            let mut synced = record(&tree::id_string(tid));
            synced.page_at = drive_spine::pages::version(&doc);
            last.insert(rel.to_string(), synced);
            return Ok(());
        }
        let current = tree::entry(&self.files, tid)
            .map(|e| e.hash)
            .unwrap_or_default();
        if current != h {
            let file = crate::pending::InPlace {
                path: path.clone(),
                size,
                mtime: before.mtime,
            };
            self.keep_in_place(&h, file)
                .await
                .map_err(|e| format!("{rel}: {e}"))?;
            // The upload may have taken a while: a change to the tree file
            // that arrived meanwhile wins (the next pass compares again).
            let now = tree::entry(&self.files, tid)
                .map(|e| e.hash)
                .unwrap_or_default();
            if now != current {
                return Err(format!(
                    "{rel}: changed in the Drive during the upload; next time"
                ));
            }
            tree::set_content(&self.files, tid, size, &h).map_err(|e| e.to_string())?;
        }
        last.insert(rel.to_string(), record(&tree::id_string(tid)));
        Ok(())
    }

    /// The tree file's bytes onto disk at `rel`, where the walk saw
    /// `expected` (`None`: nothing). A file that changed since is left
    /// alone; the one replaced goes to `.drive-trash`.
    async fn down(
        &self,
        rel: &str,
        id: &str,
        h: &str,
        folder: &Path,
        last: &mut BTreeMap<String, Synced>,
        expected: Option<&OnDisk>,
    ) -> Result<(), String> {
        let path = folder.join(rel);
        let changed = || disk_now(&path).as_ref() != expected;
        if changed() {
            return Err(format!("{rel}: changed on disk during the pass; next time"));
        }
        let page = tree::parse_id(id)
            .and_then(|t| tree::entry(&self.files, t))
            .map(|e| e.page)
            .unwrap_or_default();
        let mut page_at = Vec::new();
        // The new bytes beside the file first: a page's text, or the blob a
        // piece at a time and checked against its hash (drive#218: never
        // the whole file in memory). Nothing on disk is replaced until then.
        let tmp = crate::stream::tmp_beside(&path);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("{rel}: {e}"))?;
        }
        let filled = if !page.is_empty() {
            let doc = self.page(&page).await;
            page_at = drive_spine::pages::version(&doc);
            let text = drive_spine::pages::text(&doc);
            if !h.is_empty() && hash::of_bytes(text.as_bytes()) != h {
                return Err(format!("{rel}: the bytes came back changed"));
            }
            tokio::fs::write(&tmp, text)
                .await
                .map_err(|e| e.to_string())
        } else if h.is_empty() {
            tokio::fs::write(&tmp, b"").await.map_err(|e| e.to_string())
        } else {
            self.blob_into(h, &tmp).await
        };
        let placed = async {
            filled.map_err(|e| format!("{rel}: {e}"))?;
            let len = tokio::fs::metadata(&tmp)
                .await
                .map_err(|e| format!("{rel}: {e}"))?
                .len();
            // The fetch may have taken a while: check again just before.
            if changed() {
                return Err(format!("{rel}: changed on disk during the pass; next time"));
            }
            if expected.is_some() {
                crate::rules_fs::to_trash(folder, rel)?;
            }
            tokio::fs::rename(&tmp, &path)
                .await
                .map_err(|e| format!("{rel}: {e}"))?;
            Ok(len)
        }
        .await;
        let len = match placed {
            Ok(len) => len,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        if !h.is_empty() && page.is_empty() {
            let _ = space::set_held(&self.space, &self.device_id(), h, Some("local"));
        }
        match disk_now(&path) {
            // Written and not touched since: synced.
            Some(d) if d.size == len => {
                last.insert(
                    rel.to_string(),
                    Synced {
                        id: id.to_string(),
                        hash: h.to_string(),
                        size: d.size,
                        mtime: d.mtime,
                        page_at,
                    },
                );
            }
            // Edited at once: not recorded, so the next pass compares hashes.
            _ => {
                last.remove(rel);
            }
        }
        Ok(())
    }
}

/// The disk's and the tree's views a pass planned from.
struct Views<'a> {
    disk: &'a BTreeMap<String, OnDisk>,
    tree: &'a BTreeMap<String, InTree>,
}

/// A path under the working copy's root as a path of the Drive.
fn aside_path(root: TreeID, doc: &LoroDoc, rel: &str) -> String {
    let base = tree::path_of(doc, root);
    if base.is_empty() {
        rel.to_string()
    } else {
        format!("{base}/{rel}")
    }
}

/// A file's size and modified time now (`None`: not a file there).
pub(crate) fn disk_now(path: &Path) -> Option<OnDisk> {
    let md = std::fs::symlink_metadata(path).ok()?;
    md.is_file().then(|| OnDisk {
        size: md.len(),
        mtime: mtime_ms(&md),
    })
}

/// A Markdown note (UTF-8 text, `.md`) in an Obsidian vault: a folder at
/// or above it holds `.obsidian/`.
/// (Whether it is UTF-8 is checked on its bytes.)
fn is_vault_note(path: &Path) -> bool {
    let md = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    md && path
        .ancestors()
        .skip(1)
        .any(|d| d.join(".obsidian").is_dir())
}

/// The bytes of the file at `path` (`rel` in the working copy), which was
/// hashed as `h`: refused when they changed since. Only for small files
/// (a page's or a note's text).
async fn read_as(path: &Path, rel: &str, h: &str) -> Result<Vec<u8>, String> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|e| format!("{rel}: {e}"))?;
    if hash::of_bytes(&bytes) != h {
        return Err(format!("{rel}: being written; next time"));
    }
    Ok(bytes)
}

/// [`read_as`], as text: refused when it is not UTF-8.
async fn text_of(path: &Path, rel: &str, h: &str) -> Result<String, String> {
    String::from_utf8(read_as(path, rel, h).await?).map_err(|_| format!("{rel}: not UTF-8 text"))
}

/// A tree file's hash now ("" if it is not a file).
fn tree_hash(doc: &LoroDoc, id: &str) -> String {
    tree::parse_id(id)
        .and_then(|t| tree::entry(doc, t))
        .filter(|e| !e.dir && !tree::in_trash(doc, e.id))
        .map(|e| e.hash)
        .unwrap_or_default()
}

fn mtime_ms(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

/// `a/b/c` → (`a/b`, `c`); `c` → (``, `c`).
fn split(rel: &str) -> (&str, &str) {
    rel.rsplit_once('/').unwrap_or(("", rel))
}

/// `YYYY-MM-DD` (UTC) of a time in ms.
pub(crate) fn chrono_date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", if m <= 2 { y + 1 } else { y })
}

/// The tree folder at `rel` from the top, made as needed (`None`: the top).
fn ensure_top_dir(doc: &LoroDoc, rel: &str) -> Result<Option<TreeID>, String> {
    let mut at: Option<TreeID> = None;
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        at = Some(match tree::lookup(doc, at, part) {
            Some(e) if e.dir => e.id,
            Some(_) => return Err(format!("{rel}: {part} is a file in the Drive")),
            None => tree::mkdir(doc, at, part).map_err(|e| e.to_string())?,
        });
    }
    Ok(at)
}

/// The tree folder at `rel` under `root`, made as needed.
fn ensure_tree_dir(doc: &LoroDoc, root: TreeID, rel: &str) -> Result<TreeID, String> {
    let mut at = root;
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        at = match tree::lookup(doc, Some(at), part) {
            Some(e) if e.dir => e.id,
            Some(_) => return Err(format!("{rel}: {part} is a file in the Drive")),
            None => tree::mkdir(doc, Some(at), part).map_err(|e| e.to_string())?,
        };
    }
    Ok(at)
}

/// A folder's files and folders, by path under it.
#[derive(Debug)]
pub struct Walked<T> {
    pub files: BTreeMap<String, T>,
    pub dirs: std::collections::BTreeSet<String>,
}

impl<T> Default for Walked<T> {
    fn default() -> Self {
        Walked {
            files: BTreeMap::new(),
            dirs: std::collections::BTreeSet::new(),
        }
    }
}

/// The working copy's folder on disk. Left out: `.drive-trash` (where
/// deleted and replaced files go) and Drive's own temporary files (a write
/// in progress, `.name.pid.n.tmp`).
fn walk_disk(root: &Path) -> Result<Walked<OnDisk>, String> {
    let mut out = Walked::default();
    let mut todo = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = todo.pop() {
        let rd = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if rel.is_empty() && name == crate::rules_fs::TRASH_DIR {
                continue;
            }
            if name.starts_with('.') && name.ends_with(".tmp") {
                continue;
            }
            let ft = ent
                .file_type()
                .map_err(|e| format!("{}: {e}", ent.path().display()))?;
            let sub = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if ft.is_dir() {
                out.dirs.insert(sub.clone());
                todo.push((ent.path(), sub));
            } else if ft.is_file() {
                let md = ent
                    .metadata()
                    .map_err(|e| format!("{}: {e}", ent.path().display()))?;
                out.files.insert(
                    sub,
                    OnDisk {
                        size: md.len(),
                        mtime: mtime_ms(&md),
                    },
                );
            }
        }
    }
    Ok(out)
}

/// The tree under `root`; a page (its text in its document, not a blob)
/// is hashed and sized by its text (`pages`: tree id → text).
fn walk_tree(doc: &LoroDoc, root: TreeID, pages: &HashMap<String, String>) -> Walked<InTree> {
    let mut out = Walked::default();
    let mut todo = vec![(root, String::new())];
    while let Some((id, rel)) = todo.pop() {
        for e in tree::children(doc, Some(id)) {
            let sub = if rel.is_empty() {
                e.name.clone()
            } else {
                format!("{rel}/{}", e.name)
            };
            if e.dir {
                out.dirs.insert(sub.clone());
                todo.push((e.id, sub));
            } else {
                let id = tree::id_string(e.id);
                let (hash, size) = match pages.get(&id) {
                    Some(text) => (hash::of_bytes(text.as_bytes()), text.len() as u64),
                    None => (e.hash, e.size),
                };
                out.files.insert(sub, InTree { id, hash, size });
            }
        }
    }
    out
}

/// An exclusive lock on `path` (made if missing), held until dropped.
async fn lock_file(path: PathBuf) -> Result<std::fs::File, String> {
    tokio::task::spawn_blocking(move || {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
        }
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        f.lock()
            .map_err(|e| format!("locking {}: {e}", path.display()))?;
        Ok(f)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn load_state(path: &Path) -> BTreeMap<String, Synced> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(path: &Path, state: &BTreeMap<String, Synced>) {
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Ok(text) = serde_json::to_vec(state) {
        let _ = crate::agent::write_atomic(path, &text);
    }
}

#[cfg(test)]
mod tests;
