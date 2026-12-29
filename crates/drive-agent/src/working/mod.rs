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
mod folders;
pub mod plan;
mod state;
pub(crate) mod status;
mod touched;
mod uploads;
pub(crate) mod walk;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use drive_files::working::{self, WorkingCopy};
use drive_files::{hash, space, tree};
use loro::{LoroDoc, TreeID};

use crate::agent::Agent;
use plan::{Action, InTree, OnDisk, Synced};
use state::View;
use walk::{Disk, Unseen, Why};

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
        let copies: Vec<by_hash::Copy> = self
            .my_working_copies()
            .iter()
            .filter_map(|w| {
                Some(by_hash::Copy {
                    state: self.state_file(w),
                    folder: self.working_folder(w).ok()?,
                })
            })
            .collect();
        self.working_files.find(&copies, hash)
    }

    /// Make the adopted folder at `at` (a logical path) the Drive tree's
    /// own, with its folder on this disk as its working copy: the adoption
    /// goes, a tree folder takes its place, and the first reconcile puts
    /// every file in the tree. Nothing on disk is moved or changed. Run on
    /// the device whose disk has the folder.
    pub async fn own(&self, at: &str) -> Result<(WorkingCopy, Reconciled), String> {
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
        root: TreeID,
        state_file: &Path,
    ) -> Result<Reconciled, String> {
        if tree::entry(&self.files, root).is_none() || tree::in_trash(&self.files, root) {
            return Err(format!("the working copy's tree folder {} is gone", w.root));
        }
        let folder = self.working_folder(w)?;
        if !folder.is_dir() {
            return Err(format!("{} is not there", folder.display()));
        }
        let (mut last, doubted) = self.last_sync(state_file)?;
        let before = last.clone();
        let walk = folder.clone();
        let disk = tokio::task::spawn_blocking(move || walk::walk_disk(&walk))
            .await
            .map_err(|e| e.to_string())??;
        let pages = self.page_texts(root, &last.files).await;
        let mut in_tree = walk_tree(&self.files, root, &pages);
        if is_another_disk(&disk, &in_tree, &last) {
            return Err(format!(
                "none of the files of {} are there: is its disk connected? nothing was changed",
                folder.display()
            ));
        }
        if self.rename_folders(root, &folder, &disk, &in_tree, &mut last)? > 0 {
            in_tree = walk_tree(&self.files, root, &pages);
        }
        touched::settle(&folder, &disk.files, &in_tree.files, &mut last.files).await;
        if doubted {
            doubt(&mut last.files, &in_tree.files);
        }
        let actions = plan::plan(&disk.files, &in_tree.files, &last.files);
        let actions = in_tree.unseen.leave_alone(disk.unseen.leave_alone(actions));

        let mut pass = Pass {
            root,
            folder: &folder,
            disk: &disk.files,
            tree: &in_tree.files,
            tree_dirs: in_tree
                .dirs
                .iter()
                .map(|(d, id)| (d.clone(), *id))
                .collect(),
            vanished: vanished(&actions, &disk.files, &last.files),
            last,
            changed_folders: BTreeSet::new(),
            done: Reconciled::default(),
        };
        pass.done.errors = disk.unseen.errors();
        self.make_folders(&disk, &in_tree, &mut pass);
        self.run(actions, state_file, &mut pass).await;
        self.drop_empty_folders(&disk, &in_tree, &mut pass);
        self.queue_unsent(&mut pass).await;
        self.commit_files();
        if pass.last != before
            && let Err(e) = self.checkpoint(state_file, &mut pass).await
        {
            pass.done.errors.push(e);
        }
        Ok(pass.done)
    }

    /// The last-sync view, unless this process's copy of the tree is behind
    /// it: then what the view has and the tree lacks would read as gone, and
    /// what the tree has not caught up on as put back to an older version.
    /// `true`: the tree lacks changes the view was made from and the node
    /// does not have them either (a crash lost them, in a Drive that did not
    /// wait for the tree to be saved first). They will not come back, so the
    /// view is only trusted where it agrees with the tree ([`doubt`]).
    fn last_sync(&self, state_file: &Path) -> Result<(View, bool), String> {
        let mut last = View::load(state_file);
        let known = |s: &Synced| {
            tree::parse_id(&s.id)
                .and_then(|t| tree::entry(&self.files, t))
                .is_some()
        };
        let unknown = last.files.values().filter(|s| !known(s)).count();
        let caught_up = last.seen.is_in(&self.files);
        if unknown == 0 && caught_up {
            return Ok((last, false));
        }
        if !self.drive.is_synced(&self.files_id) {
            return Err(format!(
                "this copy of the Drive tree is behind the last sync ({unknown} files it does not have yet); later"
            ));
        }
        tracing::warn!(
            working.state = %state_file.display(),
            working.unknown = unknown,
            "changes a working copy last synced are nowhere any more; its files are compared again"
        );
        last.files.retain(|_, s| known(s));
        last.seen = Default::default();
        Ok((last, true))
    }

    /// Do `actions`: for files gone from their path last, once every new
    /// file has had the chance to claim them as moved; and nothing goes to a
    /// trash when that is more than a few files (a folder that went missing,
    /// a copy of the tree that is wrong).
    async fn run(&self, actions: Vec<Action>, state_file: &Path, p: &mut Pass<'_>) {
        let (last, first): (Vec<Action>, Vec<Action>) = actions
            .into_iter()
            .partition(|a| a.is_trash() || a.gone_here(p.disk, &p.last.files).is_some());
        for (n, a) in first.iter().enumerate() {
            self.act_or_say(a, p).await;
            if (n + 1).is_multiple_of(50)
                && let Err(e) = self.checkpoint(state_file, p).await
            {
                // What is done stays done and is found so next time; more
                // would only fail the same way.
                p.done.errors.push(e);
                return;
            }
        }
        let (trash, back): (Vec<Action>, Vec<Action>) = last
            .into_iter()
            .filter(|a| !p.is_claimed(a))
            .partition(Action::is_trash);
        for a in &back {
            self.act_or_say(a, p).await;
        }
        let limit = (p.disk.len().max(p.tree.len()) / 20).max(20);
        if trash.len() > limit {
            p.done.held_back = trash.len();
            p.done.errors.push(format!(
                "{} files would go to a trash in one pass (more than {limit}): left alone; check the folder and the Drive",
                trash.len()
            ));
            return;
        }
        for a in &trash {
            self.act_or_say(a, p).await;
        }
    }

    async fn act_or_say(&self, a: &Action, p: &mut Pass<'_>) {
        if let Err(e) = self.act(a, p).await {
            p.done.errors.push(e);
        }
    }

    /// What was done so far, for good: the tree first, on this disk and not
    /// only about to be; then the files put in place; then the view that
    /// says both happened. A crash or a power cut at any point leaves the
    /// view behind what was done (it is done again), never ahead of it: a
    /// view ahead of the tree takes the version before an edit for a newer
    /// one from elsewhere, and puts it over the file.
    async fn checkpoint(&self, state_file: &Path, p: &mut Pass<'_>) -> Result<(), String> {
        self.commit_files();
        self.commit_space();
        let at = self.files.oplog_vv();
        self.drive
            .save_now()
            .await
            .map_err(|e| format!("the Drive could not be saved on this computer: {e}"))?;
        let folders = std::mem::take(&mut p.changed_folders);
        tokio::task::spawn_blocking(move || {
            for dir in folders.iter().filter(|d| d.is_dir()) {
                std::fs::File::open(dir)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            Ok::<_, String>(())
        })
        .await
        .map_err(|e| e.to_string())??;
        p.last.seen.tree_at = at.encode();
        p.last.save(state_file)?;
        self.working_files.forget(state_file);
        Ok(())
    }

    async fn act(&self, a: &Action, p: &mut Pass<'_>) -> Result<(), String> {
        match a {
            Action::Up { rel, id } => {
                if let Some(id) = id {
                    let planned = p.tree.get(rel).map(|t| t.hash.as_str()).unwrap_or("");
                    if self.tree_hash_now(id).await != planned {
                        return Err(format!(
                            "{rel}: changed in the Drive during the pass; next time"
                        ));
                    }
                }
                self.up(rel, id.as_deref(), p).await?;
                p.done.up += 1;
            }
            Action::Down { rel, id, hash } => {
                self.down(rel, id, hash, p.disk.get(rel), p).await?;
                p.done.down += 1;
            }
            Action::Move { from, to, id } => self.move_on_disk(from, to, id, p).await?,
            Action::TrashInTree { rel, id } => {
                let synced = p.last.files.get(rel).map(|s| s.hash.clone());
                if self.tree_hash_now(id).await != synced.unwrap_or_default() {
                    return Err(format!("{rel}: changed in the Drive during the pass; kept"));
                }
                // (Not when a folder took its name, or it is there under
                // other capitals on a disk that does not tell them apart.)
                let path = p.folder.join(rel);
                if may_exist(&path) && !path.is_dir() && !p.is_respelled(rel) {
                    return Err(format!("{rel}: back on disk during the pass; kept"));
                }
                let tid = tree::parse_id(id).ok_or("a bad tree id")?;
                tree::trash(&self.files, tid).map_err(|e| format!("{rel}: {e}"))?;
                p.last.files.remove(rel);
                p.done.trashed += 1;
            }
            Action::TrashOnDisk { rel } => {
                if disk_now(&p.folder.join(rel)).as_ref() != p.disk.get(rel) {
                    return Err(format!("{rel}: changed on disk during the pass; kept"));
                }
                self.to_disk_trash(rel, p)?;
                p.last.files.remove(rel);
                p.done.trashed += 1;
            }
            Action::Conflict { rel, id, hash } => self.both_changed(rel, id, hash, p).await?,
            Action::Forget { rel } => {
                p.last.files.remove(rel);
            }
        }
        Ok(())
    }

    /// Moved or renamed in the Drive: the same on disk.
    async fn move_on_disk(
        &self,
        from: &str,
        to: &str,
        id: &str,
        p: &mut Pass<'_>,
    ) -> Result<(), String> {
        let (src, dst) = (p.folder.join(from), p.folder.join(to));
        let moving = |e: std::io::Error| format!("moving {from} to {to}: {e}");
        if disk_now(&src).as_ref() != p.disk.get(from) {
            return Err(format!(
                "{from}: changed on disk during the pass; next time"
            ));
        }
        if let Some(d) = dst.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{to}: {e}"))?;
        }
        if same_file(&src, &dst) {
            // Only its capitals changed, on a disk that does not tell them
            // apart.
            std::fs::rename(&src, &dst).map_err(moving)?;
        } else {
            crate::rules_fs::rename_noreplace(&src, &dst).map_err(moving)?;
        }
        p.touched(&src);
        p.touched(&dst);
        if let Some(mut s) = p.last.files.remove(from) {
            s.id = id.to_string();
            if let Some(d) = disk_now(&dst).filter(|d| d.size == s.size && d.mtime == s.mtime) {
                s.ctime = d.ctime;
            }
            self.pending.moved(&src, &dst);
            p.last.files.insert(to.to_string(), s);
        }
        p.done.moved += 1;
        Ok(())
    }

    /// Changed on disk and in the Drive: the same bytes are in step, a page
    /// is merged, and of anything else both versions are kept.
    async fn both_changed(
        &self,
        rel: &str,
        id: &str,
        hash: &str,
        p: &mut Pass<'_>,
    ) -> Result<(), String> {
        let path = p.folder.join(rel);
        let before = disk_now(&path);
        if before.is_none() || before.as_ref() != p.disk.get(rel) {
            return Err(format!("{rel}: changed on disk during the pass; next time"));
        }
        let ours = crate::stream::hash_file(&path)
            .await
            .map_err(|e| format!("{rel}: {e}"))?;
        if disk_now(&path) != before {
            return Err(format!("{rel}: being written; next time"));
        }
        if ours == hash {
            if let Some(d) = before {
                let page_at = p.last.files.get(rel).map(|s| s.page_at.clone());
                let synced = Synced::of(id, hash, &d, page_at.unwrap_or_default());
                p.last.files.insert(rel.to_string(), synced);
            }
            return Ok(());
        }
        // A page: merged (its edits since the last sync and the file's), and
        // the merged text written back to disk.
        if let Some(((page, doc), base)) = self.page_base(id, p.last.files.get(rel)).await {
            let text = text_of(&path, rel, &ours).await?;
            drive_spine::pages::merge_since(&doc, &base, &text)
                .map_err(|e| format!("{rel}: {e}"))?;
            self.commit_page(&page);
            let merged = hash::of_bytes(drive_spine::pages::text(&doc).as_bytes());
            self.down(rel, id, &merged, before.as_ref(), p).await?;
            p.done.merged += 1;
            return Ok(());
        }
        // Both kept: the disk's version under a conflict name (and up to the
        // tree), the tree's at the name.
        let aside = self.set_aside(rel, p)?;
        self.up(&aside, None, p).await?;
        self.down(rel, id, hash, None, p).await?;
        p.done.conflicts += 1;
        p.done.conflict_paths.push(aside);
        Ok(())
    }

    /// The file at `rel` into the folder's `.drive-trash`. If its bytes still
    /// wait to be sent they are sent from there: the Drive's Trash, or
    /// another name, may need them.
    fn to_disk_trash(&self, rel: &str, p: &mut Pass<'_>) -> Result<(), String> {
        let trashed = p.folder.join(crate::rules_fs::to_trash(p.folder, rel)?);
        let from = p.folder.join(rel);
        self.pending.moved(&from, &trashed);
        p.touched(&from);
        p.touched(&trashed);
        Ok(())
    }

    /// The file at `rel` renamed on disk to a free conflict name.
    fn set_aside(&self, rel: &str, p: &mut Pass<'_>) -> Result<String, String> {
        let me = self.device_id();
        let device = space::devices(&self.space)
            .into_iter()
            .find(|d| d.id == me)
            .map_or(me, |d| d.name);
        let date = chrono_date(drive_files::now_ms());
        let path = p.folder.join(rel);
        for n in 1.. {
            let when = match n {
                1 => date.clone(),
                n => format!("{date} {n}"),
            };
            let aside = plan::conflict_name(rel, &device, &when);
            if tree::resolve(&self.files, &aside_path(p.root, &self.files, &aside)).is_some() {
                continue;
            }
            match crate::rules_fs::rename_noreplace(&path, &p.folder.join(&aside)) {
                Ok(()) => {
                    self.pending.moved(&path, &p.folder.join(&aside));
                    p.touched(&path);
                    return Ok(aside);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{rel}: {e}")),
            }
        }
        unreachable!("a free name is found")
    }

    /// The text of every page under `root`, by tree id (one open each).
    /// `None`: this device does not have the page as it was last synced yet
    /// (its document has not arrived), so its text here says nothing.
    async fn page_texts(
        &self,
        root: TreeID,
        last: &BTreeMap<String, Synced>,
    ) -> HashMap<String, Option<String>> {
        let synced: HashMap<&str, &[u8]> = last
            .values()
            .map(|s| (s.id.as_str(), s.page_at.as_slice()))
            .collect();
        let mut out = HashMap::new();
        let mut todo = vec![root];
        while let Some(id) = todo.pop() {
            for e in tree::children(&self.files, Some(id)) {
                if e.dir {
                    todo.push(e.id);
                } else if !e.page.is_empty() {
                    let id = tree::id_string(e.id);
                    let doc = self.page(&e.page).await;
                    let at = synced.get(id.as_str()).copied().unwrap_or_default();
                    let here = match at {
                        [] => !doc.oplog_vv().is_empty(),
                        at => drive_spine::pages::has_version(&doc, at),
                    };
                    out.insert(id, here.then(|| drive_spine::pages::text(&doc)));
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
    async fn up(&self, rel: &str, id: Option<&str>, p: &mut Pass<'_>) -> Result<(), String> {
        let path = p.folder.join(rel);
        let before = disk_now(&path).ok_or_else(|| format!("{rel}: gone"))?;
        // Hashed a piece at a time (drive#263: never the whole file in
        // memory); its text is read only for a page or a vault note.
        let h = crate::stream::hash_file(&path).await?;
        if disk_now(&path).as_ref() != Some(&before) {
            return Err(format!("{rel}: being written; next time"));
        }
        let file = crate::pending::InPlace {
            path: path.clone(),
            size: before.size,
            mtime: before.mtime,
        };
        let tid = match id.and_then(tree::parse_id) {
            // Reading it may have taken minutes: still what was planned from.
            Some(t) if self.is_as_planned(t, rel, p) => t,
            Some(_) => {
                return Err(format!(
                    "{rel}: changed in the Drive during the pass; next time"
                ));
            }
            None => match p.vanished.get_mut(&h).and_then(Vec::pop) {
                // The same bytes left another path here: that tree file
                // moves. Its upload may still be under way from the path it
                // left, so what is sent now is the file where it is.
                Some((old_rel, old)) => {
                    let t = tree::parse_id(&old).ok_or("a bad tree id")?;
                    let (dir, name) = split(rel);
                    let parent = self.folder_for(dir, p)?;
                    tree::rename(&self.files, t, Some(parent), name).map_err(|e| e.to_string())?;
                    let page_at = p.last.files.remove(&old_rel).map(|s| s.page_at);
                    let is_page = page_at.as_ref().is_some_and(|v| !v.is_empty());
                    let synced = Synced::of(&old, &h, &before, page_at.unwrap_or_default());
                    p.last.files.insert(rel.to_string(), synced);
                    // (Changed in the Drive meanwhile, the newer version
                    // comes down to its new path next.)
                    if !is_page && self.live_hash(t).as_deref() == Some(h.as_str()) {
                        self.keep_in_place(&h, file)
                            .await
                            .map_err(|e| format!("{rel}: {e}"))?;
                    }
                    return Ok(());
                }
                None => self.tree_file(rel, &path, &h, p).await?,
            },
        };
        let page = tree::entry(&self.files, tid)
            .map(|e| e.page)
            .unwrap_or_default();
        let id = tree::id_string(tid);
        if !page.is_empty() {
            let at = p.last.files.get(rel).map(|s| s.page_at.clone());
            let page_at = self
                .page_from_file(&page, rel, &path, &h, &at.unwrap_or_default())
                .await?;
            let synced = Synced::of(&id, &h, &before, page_at);
            p.last.files.insert(rel.to_string(), synced);
            return Ok(());
        }
        let current = self.live_hash(tid);
        if current.as_deref() != Some(h.as_str()) {
            self.keep_in_place(&h, file)
                .await
                .map_err(|e| format!("{rel}: {e}"))?;
            // The upload may have taken a while: what was sent is the file
            // only if it stayed as it was; and a change to the tree file
            // that arrived meanwhile wins (the next pass compares again),
            // and one put in the Trash is not written to there.
            if disk_now(&path).as_ref() != Some(&before) {
                return Err(format!("{rel}: being written; next time"));
            }
            if self.live_hash(tid) != current || current.is_none() {
                return Err(format!(
                    "{rel}: changed in the Drive during the upload; next time"
                ));
            }
            tree::set_content(&self.files, tid, before.size, &h).map_err(|e| e.to_string())?;
        }
        let synced = Synced::of(&id, &h, &before, Vec::new());
        p.last.files.insert(rel.to_string(), synced);
        Ok(())
    }

    /// The tree file at `rel`, made when there is none.
    async fn tree_file(
        &self,
        rel: &str,
        path: &Path,
        h: &str,
        p: &mut Pass<'_>,
    ) -> Result<TreeID, String> {
        let vault_note =
            is_vault_note(path) && std::str::from_utf8(&read_as(path, rel, h).await?).is_ok();
        let (dir, name) = split(rel);
        let parent = self.folder_for(dir, p)?;
        match tree::lookup(&self.files, Some(parent), name) {
            // One made elsewhere since the pass began: the next pass sees
            // both and keeps both.
            Some(e) if !e.dir && (!e.page.is_empty() || !(e.hash.is_empty() || e.hash == h)) => {
                return Err(format!(
                    "{rel}: made in the Drive during the pass; next time"
                ));
            }
            Some(e) if !e.dir => Ok(e.id),
            Some(_) => Err(format!("{rel} is a folder in the Drive")),
            // A new note in an Obsidian vault becomes a page, so it is
            // edited live everywhere from now on.
            None if vault_note => {
                let page = drive_spine::pages::new_id(&self.files, drive_files::now_ms());
                tree::create_page(&self.files, Some(parent), name, &page)
            }
            None => tree::create_file(&self.files, Some(parent), name),
        }
        .map_err(|e| e.to_string())
    }

    /// A page's file as it is on disk (its bytes hashed as `h`), applied to
    /// the page as a diff against the version it was last synced from
    /// (`base`; empty: not known), so whatever others typed since stays.
    /// The page's version then.
    async fn page_from_file(
        &self,
        page: &str,
        rel: &str,
        path: &Path,
        h: &str,
        base: &[u8],
    ) -> Result<Vec<u8>, String> {
        let text = text_of(path, rel, h).await?;
        let doc = self.page(page).await;
        if drive_spine::pages::text(&doc) != text {
            if base.is_empty() {
                drive_spine::pages::write(&doc, &text)
            } else {
                drive_spine::pages::merge_since(&doc, base, &text)
            }
            .map_err(|e| format!("{rel}: {e}"))?;
            self.commit_page(page);
        }
        Ok(drive_spine::pages::version(&doc))
    }

    /// Whether tree file `id` is still what the pass planned `rel` from (a
    /// page: still there; its text is merged, whatever it is).
    fn is_as_planned(&self, id: TreeID, rel: &str, p: &Pass<'_>) -> bool {
        let is_page = tree::entry(&self.files, id).is_some_and(|e| !e.page.is_empty());
        let planned = p.tree.get(rel).map_or("", |t| t.hash.as_str());
        self.live_hash(id).is_some_and(|h| is_page || h == planned)
    }

    /// A tree file's hash now; `None` when it is gone or in the Trash.
    fn live_hash(&self, id: TreeID) -> Option<String> {
        tree::entry(&self.files, id)
            .filter(|_| !tree::in_trash(&self.files, id))
            .map(|e| e.hash)
    }

    /// The tree file's bytes onto disk at `rel`, where the walk saw
    /// `expected` (`None`: nothing). A file that changed since is left
    /// alone; the one replaced goes to `.drive-trash`.
    async fn down(
        &self,
        rel: &str,
        id: &str,
        h: &str,
        expected: Option<&OnDisk>,
        p: &mut Pass<'_>,
    ) -> Result<(), String> {
        let path = p.folder.join(rel);
        // Anything there that is not the file the walk saw (a link or a
        // folder too) is a person's, and stays.
        let changed = || match expected {
            Some(_) => disk_now(&path).as_ref() != expected,
            None => may_exist(&path),
        };
        if changed() {
            return Err(format!("{rel}: changed on disk during the pass; next time"));
        }
        let page = tree::parse_id(id)
            .and_then(|t| tree::entry(&self.files, t))
            .map(|e| e.page)
            .unwrap_or_default();
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{rel}: {e}"))?;
        }
        // The new bytes beside the file first: a page's text, or the blob a
        // piece at a time and checked against its hash (drive#218: never
        // the whole file in memory), on the disk and not only written.
        // Nothing on disk is replaced until then.
        let tmp = crate::stream::tmp_beside(&path);
        let placed = async {
            let page_at = self.fill(&tmp, &page, h).await?;
            let len = crate::stream::on_disk(&tmp).await?;
            // The fetch may have taken a while: check again just before.
            if changed() {
                return Err("changed on disk during the pass; next time".to_string());
            }
            if expected.is_some() {
                self.to_disk_trash(rel, p)?;
            }
            // Never over a file that appeared there since.
            crate::rules_fs::rename_noreplace(&tmp, &path).map_err(|e| e.to_string())?;
            p.touched(&path);
            Ok((len, page_at))
        }
        .await;
        let (len, page_at) = match placed {
            Ok(placed) => placed,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(format!("{rel}: {e}"));
            }
        };
        if !h.is_empty() && page.is_empty() {
            let _ = space::set_held(&self.space, &self.device_id(), h, Some("local"));
        }
        match disk_now(&path) {
            // Written and not touched since: synced.
            Some(d) if d.size == len => {
                let synced = Synced::of(id, h, &d, page_at);
                p.last.files.insert(rel.to_string(), synced);
            }
            // Edited at once: not recorded, so the next pass compares hashes.
            _ => {
                p.last.files.remove(rel);
            }
        }
        Ok(())
    }

    /// The bytes that belong at a path into `tmp`: a page's text (its
    /// version is returned), a blob, or nothing (an empty file).
    async fn fill(&self, tmp: &Path, page: &str, h: &str) -> Result<Vec<u8>, String> {
        if page.is_empty() {
            if h.is_empty() {
                let made = tokio::fs::write(tmp, b"").await;
                return made.map(|()| Vec::new()).map_err(|e| e.to_string());
            }
            return self.blob_into(h, tmp).await.map(|()| Vec::new());
        }
        let doc = self.page(page).await;
        let at = drive_spine::pages::version(&doc);
        let text = drive_spine::pages::text(&doc);
        if !h.is_empty() && hash::of_bytes(text.as_bytes()) != h {
            return Err("the bytes came back changed".into());
        }
        tokio::fs::write(tmp, text)
            .await
            .map(|()| at)
            .map_err(|e| e.to_string())
    }
}

/// One pass over a working copy: what it planned from, what it has done,
/// and the view it will leave.
struct Pass<'a> {
    root: TreeID,
    folder: &'a Path,
    disk: &'a BTreeMap<String, OnDisk>,
    tree: &'a BTreeMap<String, InTree>,
    /// The tree's folders, by path ([`Agent::folder_for`]).
    tree_dirs: HashMap<String, TreeID>,
    last: View,
    /// Files gone from their paths here, by their bytes (path, tree id):
    /// one of them turning up elsewhere is a move.
    vanished: HashMap<String, Vec<(String, String)>>,
    /// Folders on disk a file was put in or taken from, not yet synced.
    changed_folders: BTreeSet<PathBuf>,
    done: Reconciled,
}

impl Pass<'_> {
    /// `path` was put in place or taken away.
    fn touched(&mut self, path: &Path) {
        self.changed_folders
            .extend(path.parent().map(Path::to_path_buf));
    }

    /// Whether a file on disk differs from `rel` only by its capitals.
    fn is_respelled(&self, rel: &str) -> bool {
        let name = rel.to_lowercase();
        self.disk
            .keys()
            .any(|k| k != rel && k.to_lowercase() == name)
    }

    /// Whether a new file claimed the one `a` finds gone, as moved.
    fn is_claimed(&self, a: &Action) -> bool {
        // (A claimed one is not in the view under its old path any more.)
        let gone = matches!(a, Action::TrashInTree { .. } | Action::Down { .. });
        gone && !a
            .paths()
            .iter()
            .any(|rel| self.vanished.values().flatten().any(|(r, _)| r == rel))
    }
}

/// The files `actions` find gone from disk, by their bytes: one new on disk
/// with the same bytes was renamed or moved here, so the tree file moves
/// rather than going to the Trash.
fn vanished(
    actions: &[Action],
    disk: &BTreeMap<String, OnDisk>,
    last: &BTreeMap<String, Synced>,
) -> HashMap<String, Vec<(String, String)>> {
    let mut out: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for a in actions {
        if let Some((rel, id)) = a.gone_here(disk, last)
            && let Some(s) = last.get(rel)
        {
            out.entry(s.hash.clone())
                .or_default()
                .push((rel.to_string(), id.to_string()));
        }
    }
    out
}

/// Where the last-sync view and the tree do not agree and the tree is known
/// to have lost changes, nobody can say which is newer: both changed, so
/// both are kept.
fn doubt(last: &mut BTreeMap<String, Synced>, tree: &BTreeMap<String, InTree>) {
    for (rel, s) in last {
        if tree.get(rel).is_some_and(|t| t.hash != s.hash) {
            s.mark_changed();
        }
    }
}

/// Whether the folder on disk is not the one last synced: a disk that is
/// not connected leaves its mount point, an empty folder (or one with a
/// stray file some program put there), which must not read as every file
/// deleted.
fn is_another_disk(disk: &Disk, in_tree: &InDrive, last: &View) -> bool {
    let synced: Vec<(&String, &Synced)> = last
        .files
        .iter()
        .filter(|(rel, _)| in_tree.files.contains_key(*rel))
        .collect();
    if disk.bare {
        return !synced.is_empty();
    }
    // A person does delete the last file or two of a folder.
    if synced.len() <= 2 {
        return false;
    }
    let dates: HashSet<(u64, i64)> = disk.files.values().map(|d| (d.size, d.mtime)).collect();
    !synced.iter().any(|(rel, s)| {
        disk.files.contains_key(*rel)
            || disk.unseen.covers(rel)
            || dates.contains(&(s.size, s.mtime))
    })
}

/// Whether anything at all is at `path` (a link that leads nowhere too).
/// When the system cannot say, there may be: only "no such file" is gone.
fn may_exist(path: &Path) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => !matches!(e.kind(), NotFound | NotADirectory),
    }
}

/// Whether two names lead to one file (a disk that does not tell capitals
/// apart).
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |p: &Path| {
            std::fs::symlink_metadata(p)
                .ok()
                .map(|m| (m.dev(), m.ino()))
        };
        // Not a hard link: those are two files to a person.
        let links = std::fs::symlink_metadata(a).map_or(0, |m| m.nlink());
        links == 1 && id(a).is_some() && id(a) == id(b)
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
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
    md.is_file().then(|| OnDisk::of(&md))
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
fn chrono_date(ms: i64) -> String {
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

/// The tree under a working copy's root, by path.
#[derive(Debug, Default)]
struct InDrive {
    files: BTreeMap<String, InTree>,
    dirs: BTreeMap<String, TreeID>,
    /// Pages whose text has not arrived here yet.
    unseen: Unseen,
}

/// The tree under `root`; a page (its text in its document, not a blob)
/// is hashed and sized by its text (`pages`: tree id → text).
fn walk_tree(doc: &LoroDoc, root: TreeID, pages: &HashMap<String, Option<String>>) -> InDrive {
    let mut out = InDrive::default();
    let mut todo = vec![(root, String::new())];
    while let Some((id, rel)) = todo.pop() {
        let mut taken: HashSet<String> = HashSet::new();
        for e in tree::children(doc, Some(id)) {
            // A name no disk can hold as one name in this folder is not
            // brought to one.
            if !is_a_name(&e.name)
                || (rel.is_empty() && e.name == crate::rules_fs::TRASH_DIR)
                || !taken.insert(e.name.clone())
            {
                continue;
            }
            let sub = if rel.is_empty() {
                e.name.clone()
            } else {
                format!("{rel}/{}", e.name)
            };
            if e.dir {
                out.dirs.insert(sub.clone(), e.id);
                todo.push((e.id, sub));
                continue;
            }
            let id = tree::id_string(e.id);
            let (hash, size) = match pages.get(&id) {
                Some(None) => {
                    out.unseen.add(sub, Why::NotHereYet);
                    continue;
                }
                Some(Some(text)) => (hash::of_bytes(text.as_bytes()), text.len() as u64),
                None => (e.hash, e.size),
            };
            out.files.insert(sub, InTree { id, hash, size });
        }
    }
    out
}

/// Whether `name` is one name in a folder on disk, not a path or a way out
/// of it.
fn is_a_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\0'])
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

#[cfg(test)]
mod tests;
