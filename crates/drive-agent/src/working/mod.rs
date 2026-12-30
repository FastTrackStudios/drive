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
mod held;
pub mod plan;
mod state;
pub(crate) mod status;
mod touched;
mod uploads;
pub(crate) mod walk;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use drive_files::standing::HeldBack;
use drive_files::working::{self, WorkingCopy};
use drive_files::{conflicts, hash, space, tree};
use loro::{LoroDoc, TreeID};

use crate::agent::Agent;
use folders::respell_folders;
pub(crate) use held::allow_deletes;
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
    held_back: HeldBack,
    /// Pages changed on disk and in the Drive since the last sync, merged.
    pub merged: usize,
    pub errors: Vec<String>,
}

/// What an agent keeps in memory of its working copies between passes.
#[derive(Default)]
pub(crate) struct Memory {
    /// Views that could not be written (a full disk), by state file, with
    /// what was there instead: the next pass goes on from these, or what a
    /// person saves next would be compared with a version long gone.
    unsaved: std::sync::Mutex<HashMap<PathBuf, (Option<OnDisk>, View)>>,
    /// Since when changes a view was made from are missing from the tree.
    missing: std::sync::Mutex<HashMap<PathBuf, std::time::Instant>>,
}

impl Memory {
    /// The view to go on from.
    fn view(&self, state_file: &Path) -> View {
        let unsaved = self.unsaved.lock().expect("unsaved views");
        match unsaved.get(state_file) {
            Some((there, view)) if *there == disk_now(state_file) => view.clone(),
            // (Another process wrote it since.)
            _ => View::load(state_file),
        }
    }

    fn has_unsaved(&self, state_file: &Path) -> bool {
        let unsaved = self.unsaved.lock().expect("unsaved views");
        unsaved.contains_key(state_file)
    }

    fn keep(&self, state_file: &Path, view: Option<View>) {
        let mut unsaved = self.unsaved.lock().expect("unsaved views");
        match view {
            Some(v) => unsaved.insert(state_file.to_path_buf(), (disk_now(state_file), v)),
            None => unsaved.remove(state_file),
        };
    }

    /// Whether changes have been missing for long enough to be lost, not
    /// late: the command that made them may still be sending them.
    fn is_lost(&self, state_file: &Path) -> bool {
        let mut missing = self.missing.lock().expect("missing changes");
        match missing.get(state_file) {
            Some(since) => since.elapsed() >= LATE,
            None => {
                missing.insert(state_file.to_path_buf(), std::time::Instant::now());
                false
            }
        }
    }

    fn is_level(&self, state_file: &Path) {
        let mut missing = self.missing.lock().expect("missing changes");
        missing.remove(state_file);
    }
}

/// How long changes that are on no computer yet may be on their way.
const LATE: std::time::Duration = if cfg!(test) {
    std::time::Duration::ZERO
} else {
    std::time::Duration::from_secs(60)
};

/// How long an entry with no content yet is taken for a file somebody is
/// still writing (a big copy, a recording).
const STILL_WRITING_MS: i64 = 24 * 60 * 60 * 1000;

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
        self.may_send()?;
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
        let (pages, lost) = self.page_texts(root, &last.files, state_file).await;
        for s in last.files.values_mut().filter(|s| lost.contains(&s.id)) {
            // The text on disk may be the only one that has those edits, and
            // there is nothing to merge it against: compared, and both kept.
            s.page_at.clear();
            s.mark_changed();
        }
        let walk = folder.clone();
        let mut disk = tokio::task::spawn_blocking(move || walk::walk_disk(&walk))
            .await
            .map_err(|e| e.to_string())??;
        let mut in_tree = walk_tree(&self.files, root, &pages);
        let folder_id = folder_id(&folder);
        let disks_now = other_disks(&folder, &disk.dirs);
        if is_another_disk(&disk, &in_tree, &last, folder_id) {
            return Err(format!(
                "none of the files of {} are there: is its disk connected? nothing was changed",
                folder.display()
            ));
        }
        respell_folders(&folder, &mut disk, &in_tree, &mut last)?;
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
            folder_id,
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
        let answer = held::take(self, w, state_file);
        self.run(actions, answer, state_file, &mut pass).await;
        self.drop_empty_folders(&disk, &in_tree, &mut pass);
        self.queue_unsent(&mut pass).await;
        self.commit_files();
        pass.last.seen.folder = folder_id;
        // (One that was there stays known until files of it are there again,
        // or none of it are known any more.)
        let files = &pass.last.files;
        let known = |dir: &str| {
            let inside = format!("{dir}/");
            let of_it = files.range(inside.clone()..);
            let mut of_it = of_it.take_while(|(rel, _)| rel.starts_with(&inside));
            let any = of_it.clone().next().is_some();
            (any, of_it.any(|(rel, _)| disk.files.contains_key(rel)))
        };
        let disks = &mut pass.last.seen.disks;
        disks.retain(|dir, _| known(dir) == (true, false));
        for (dir, id) in disks_now {
            disks.entry(dir).or_insert(id);
        }
        if (pass.last != before || self.working.has_unsaved(state_file))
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
        let mut last = self.working.view(state_file);
        let known = |s: &Synced| {
            tree::parse_id(&s.id)
                .and_then(|t| tree::entry(&self.files, t))
                .is_some()
        };
        let unknown = last.files.values().filter(|s| !known(s)).count();
        let caught_up = last.seen.is_in(&self.files);
        if unknown == 0 && caught_up {
            self.working.is_level(state_file);
            return Ok((last, false));
        }
        if !self.drive.is_synced(&self.files_id) || !self.working.is_lost(state_file) {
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
    async fn run(
        &self,
        actions: Vec<Action>,
        answer: Option<working::Request>,
        state_file: &Path,
        p: &mut Pass<'_>,
    ) {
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
        let (moved, trash): (Vec<Action>, Vec<Action>) =
            trash.into_iter().partition(|a| self.is_elsewhere(a, p));
        for a in &moved {
            self.act_or_say(a, p).await;
        }
        let limit = (p.disk.len().max(p.tree.len()) / 20).max(20);
        let trash = self.let_through(trash, limit, answer, state_file, p).await;
        for a in &trash {
            self.act_or_say(a, p).await;
        }
    }

    /// Whether this file is gone from the folder only because somebody moved
    /// it to another one of the Drive: it is there, not in the Trash, with
    /// the bytes that are on this disk, and the node has them. That is no
    /// deletion, however many they are.
    fn is_elsewhere(&self, a: &Action, p: &Pass<'_>) -> bool {
        let Action::TrashOnDisk { rel } = a else {
            return false;
        };
        let Some(was) = p.last.files.get(rel) else {
            return false;
        };
        let there = tree::parse_id(&was.id)
            .filter(|&id| !tree::in_trash(&self.files, id))
            .and_then(|id| tree::entry(&self.files, id));
        there.is_some_and(|e| !e.hash.is_empty() && e.hash == was.hash)
            && drive_files::space::holders(&self.space, &was.hash)
                .iter()
                .any(|(who, how)| who == "node" && how == "stored")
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
        let saved = self.save_view(state_file, p).await;
        let unsaved = saved.is_err().then(|| p.last.clone());
        self.working.keep(state_file, unsaved);
        saved
    }

    async fn save_view(&self, state_file: &Path, p: &mut Pass<'_>) -> Result<(), String> {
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
                crate::pending::sync_folder(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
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
        if folder_id(p.folder) != p.folder_id {
            return Err(format!(
                "{} is not the folder it was: was its disk disconnected?",
                p.folder.display()
            ));
        }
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
                // Made as a file here and as a folder elsewhere: the folder
                // has the name, the file one beside it. (A folder both had
                // that is a file here now goes first: `drop_empty_folders`.)
                if id.is_none()
                    && !p.last.seen.dirs.contains(rel)
                    && self.tree_dir(p.root, rel).is_some()
                {
                    let aside = self.set_aside(rel, p)?;
                    self.up(&aside, None, p).await?;
                    p.done.conflicts += 1;
                    p.done.conflict_paths.push(aside);
                    return Ok(());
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
                // In a folder that is a disk of its own, which is not there.
                for (dir, was) in &p.last.seen.disks {
                    let inside = rel.strip_prefix(dir).is_some_and(|r| r.starts_with('/'));
                    if inside && folder_id(&p.folder.join(dir)) != Some(*was) {
                        return Err(format!(
                            "{rel}: {dir} is not the folder it was: is its disk connected? kept"
                        ));
                    }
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
            crate::stream::on_disk(&path).await?;
            p.touched(&path);
            if let Some(d) = before {
                // (A page: at the version that has this text, or the next
                // edit on disk would undo what was typed since.)
                let page_at = match self.page_now(id).await {
                    Some((text, _)) if hash::of_bytes(text.as_bytes()) != hash => {
                        return Err(format!(
                            "{rel}: changed in the Drive during the pass; next time"
                        ));
                    }
                    Some((_, at)) => at,
                    None => Vec::new(),
                };
                let synced = Synced::of(id, hash, &d, page_at);
                p.last.files.insert(rel.to_string(), synced);
            }
            return Ok(());
        }
        // A page: merged (its edits since the last sync and the file's), and
        // the merged text written back to disk.
        if let Some((page, base)) = self.page_base(id, p.last.files.get(rel)).await {
            let text = text_of(&path, rel, &ours).await?;
            let at = self
                .merge_page(&page, &base, &text)
                .await
                .map_err(|e| format!("{rel}: {e}"))?;
            // The page has the disk's text from here on, whatever becomes of
            // writing the merged one back: it is not merged in again.
            if let Some(d) = &before {
                let synced = Synced::of(id, &ours, d, at);
                p.last.files.insert(rel.to_string(), synced);
            }
            let merged = drive_spine::pages::text(&self.page(&page).await);
            let merged = hash::of_bytes(merged.as_bytes());
            if merged != ours {
                self.down(rel, id, &merged, before.as_ref(), p).await?;
            }
            p.done.merged += 1;
            return Ok(());
        }
        let tid = tree::parse_id(id).ok_or("a bad tree id")?;
        if let Some((text, _)) = self.page_now(id).await {
            // A page nobody wrote in yet (made here, and the text did not
            // follow): the file's text is its first.
            if text.is_empty() && !p.last.files.contains_key(rel) {
                let d = before.ok_or_else(|| format!("{rel}: gone"))?;
                self.up_page(rel, Some(tid), &path, &ours, &d, p).await?;
                p.done.up += 1;
                return Ok(());
            }
            // Two texts with nothing in common to merge them by: the disk's
            // under a conflict name (and up), the page's at the name.
            let aside = self.set_aside(rel, p)?;
            self.up(&aside, None, p).await?;
            self.down(rel, id, hash, None, p).await?;
            p.done.conflicts += 1;
            p.done.conflict_paths.push(aside);
            return Ok(());
        }
        // Both kept. The disk's version keeps the name: a program may have
        // the file open, and would write its next save over anything else
        // that is put there. The Drive's goes beside it, and comes down.
        let d = before.ok_or_else(|| format!("{rel}: gone"))?;
        crate::stream::on_disk(&path).await?;
        let file = crate::pending::InPlace {
            path: path.clone(),
            size: d.size,
            mtime: d.mtime,
        };
        self.keep_in_place(&ours, file)
            .await
            .map_err(|e| format!("{rel}: {e}"))?;
        if disk_now(&path).as_ref() != Some(&d) {
            return Err(format!("{rel}: being written; next time"));
        }
        if self.live_hash(tid).as_deref() != Some(hash) {
            return Err(format!(
                "{rel}: changed in the Drive during the pass; next time"
            ));
        }
        let base = p.last.files.get(rel).map_or("", |s| s.hash.as_str());
        let beside = self.save_content(tid, d.size, &ours, Some(base))?;
        p.touched(&path);
        let synced = Synced::of(id, &ours, &d, Vec::new());
        p.last.files.insert(rel.to_string(), synced);
        p.done.conflicts += 1;
        for copy in beside {
            let Some(e) = tree::entry(&self.files, copy) else {
                continue;
            };
            let (dir, _) = split(rel);
            let copy_rel = if dir.is_empty() {
                e.name.clone()
            } else {
                format!("{dir}/{}", e.name)
            };
            p.done.conflict_paths.push(copy_rel.clone());
            // (One that was there already, with an earlier version of the
            // same program's: the next pass brings the newer one.)
            if !may_exist(&p.folder.join(&copy_rel)) {
                let id = tree::id_string(copy);
                self.down(&copy_rel, &id, &e.hash, None, p).await?;
            }
        }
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
        let date = conflicts::date(drive_files::now_ms());
        let path = p.folder.join(rel);
        let (dir, _) = split(rel);
        let in_tree: HashSet<String> = self
            .tree_dir(p.root, dir)
            .map(|id| tree::children(&self.files, Some(id)))
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.name)
            .collect();
        let aside = conflicts::free_name(rel, &device, &date, |name| {
            in_tree.contains(split(name).1) || may_exist(&p.folder.join(name))
        });
        crate::rules_fs::rename_noreplace(&path, &p.folder.join(&aside))
            .map_err(|e| format!("{rel}: {e}"))?;
        self.pending.moved(&path, &p.folder.join(&aside));
        p.touched(&path);
        Ok(aside)
    }

    /// A page's text and version now (tree file `id`); `None` for any other
    /// file.
    async fn page_now(&self, id: &str) -> Option<(String, Vec<u8>)> {
        let page = tree::parse_id(id)
            .and_then(|t| tree::entry(&self.files, t))
            .map(|e| e.page)
            .filter(|p| !p.is_empty())?;
        Some(drive_spine::pages::read(&self.page(&page).await))
    }

    /// `text`, made from the page as it was at `base`, merged into it, sent
    /// and saved. The version that is exactly `text`.
    async fn merge_page(&self, page: &str, base: &[u8], text: &str) -> Result<Vec<u8>, String> {
        let doc = self.page(page).await;
        let space = self.cfg.lock().expect("cfg").space.clone();
        let id = drive_spine::pages::page_doc(&space, page);
        // (What was typed in this process goes the usual way.)
        self.drive.commit(&id);
        let before = doc.oplog_vv();
        let at = drive_spine::pages::merge_since(&doc, base, text)?;
        self.drive.commit_imported(&id, &before);
        Ok(at)
    }

    /// The text of every page under `root`, by tree id (one open each).
    /// `None`: this device does not have the page as it was last synced yet
    /// (its document has not arrived), so its text here says nothing. And
    /// the pages whose last synced version is on no computer any more (the
    /// node has answered, and a while has passed).
    async fn page_texts(
        &self,
        root: TreeID,
        last: &BTreeMap<String, Synced>,
        state_file: &Path,
    ) -> (HashMap<String, Option<String>>, HashSet<String>) {
        let synced: HashMap<&str, &[u8]> = last
            .values()
            .map(|s| (s.id.as_str(), s.page_at.as_slice()))
            .collect();
        let (mut out, mut lost) = (HashMap::new(), HashSet::new());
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
                        // (One nobody ever wrote in is empty, not late.)
                        [] => !doc.oplog_vv().is_empty() || self.has_all_of_page(&e.page),
                        at if drive_spine::pages::has_version(&doc, at) => {
                            self.working.is_level(&state_file.join(&id));
                            true
                        }
                        _ => {
                            let gone = self.has_all_of_page(&e.page)
                                && self.working.is_lost(&state_file.join(&id));
                            if gone {
                                lost.insert(id.clone());
                            }
                            gone
                        }
                    };
                    out.insert(id, here.then(|| drive_spine::pages::text(&doc)));
                }
            }
        }
        (out, lost)
    }

    /// For a page whose last sync recorded its version: the page's id and
    /// that version, to merge a disk edit against.
    async fn page_base(&self, id: &str, synced: Option<&Synced>) -> Option<(String, Vec<u8>)> {
        let base = synced
            .map(|s| s.page_at.clone())
            .filter(|v| !v.is_empty())?;
        let page = tree::parse_id(id)
            .and_then(|t| tree::entry(&self.files, t))
            .map(|e| e.page)
            .filter(|p| !p.is_empty())?;
        Some((page, base))
    }

    fn commit_page(&self, page: &str) {
        let space = self.cfg.lock().expect("cfg").space.clone();
        self.drive
            .commit(&drive_spine::pages::page_doc(&space, page));
    }

    /// Whether this device has all the node has of a page.
    fn has_all_of_page(&self, page: &str) -> bool {
        let space = self.cfg.lock().expect("cfg").space.clone();
        self.drive
            .is_synced(&drive_spine::pages::page_doc(&space, page))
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
        // On the disk too, before anything calls it synced: a program that
        // saved it a moment ago may have left that to the system, and after
        // a power cut the empty file there would go up as the newest one.
        crate::stream::on_disk(&path).await?;
        p.touched(&path);
        if disk_now(&path).as_ref() != Some(&before) {
            return Err(format!("{rel}: being written; next time"));
        }
        let file = crate::pending::InPlace {
            path: path.clone(),
            size: before.size,
            mtime: before.mtime,
        };
        let id = id.and_then(tree::parse_id);
        // Reading it may have taken minutes: still what was planned from.
        if id.is_some_and(|t| !self.is_as_planned(t, rel, p)) {
            return Err(format!(
                "{rel}: changed in the Drive during the pass; next time"
            ));
        }
        if id.is_none()
            && let Some((old_rel, old)) = p.vanished.get_mut(&h).and_then(Vec::pop)
        {
            return self.renamed_here(rel, &old_rel, &old, &h, file, p).await;
        }
        let id = match id {
            Some(t) => Some(t),
            None => self.same_file_or_none(rel, &h, p)?,
        };
        let is_page = |t: TreeID| tree::entry(&self.files, t).is_some_and(|e| !e.page.is_empty());
        let note = match id {
            Some(t) => is_page(t),
            None => {
                is_vault_note(&path) && std::str::from_utf8(&read_as(&path, rel, &h).await?).is_ok()
            }
        };
        if note {
            return self.up_page(rel, id, &path, &h, &before, p).await;
        }
        let current = id.and_then(|t| self.live_hash(t));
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
            if id.is_some_and(|t| self.live_hash(t) != current) {
                return Err(format!(
                    "{rel}: changed in the Drive during the upload; next time"
                ));
            }
        }
        // Made only now that its bytes are kept, and with them: an entry with
        // no content would be an empty file to every other computer.
        let tid = match id {
            Some(t) => t,
            None => match self.same_file_or_none(rel, &h, p)? {
                Some(t) => t,
                None => {
                    let (dir, name) = split(rel);
                    let parent = self.folder_for(dir, p)?;
                    tree::create_file(&self.files, Some(parent), name).map_err(|e| e.to_string())?
                }
            },
        };
        if p.last.files.get(rel).is_some_and(|s| s.replaced)
            && let Some(over) = current.as_deref().filter(|c| *c != h && !c.is_empty())
        {
            // That version came down here over one a program may have had
            // open: it may never have been seen, so it stays findable.
            conflicts::keep_in_trash(&self.files, tid, over).map_err(|e| e.to_string())?;
        }
        self.save_content(tid, before.size, &h, current.as_deref())?;
        let synced = Synced::of(&tree::id_string(tid), &h, &before, Vec::new());
        p.last.files.insert(rel.to_string(), synced);
        Ok(())
    }

    /// The bytes of tree file `old`, gone from `old_rel`, are at `rel` now:
    /// renamed or moved here, so the tree file moves. Its upload may still be
    /// under way from the path it left, so what is sent now is the file where
    /// it is.
    async fn renamed_here(
        &self,
        rel: &str,
        old_rel: &str,
        old: &str,
        h: &str,
        file: crate::pending::InPlace,
        p: &mut Pass<'_>,
    ) -> Result<(), String> {
        let t = tree::parse_id(old).ok_or("a bad tree id")?;
        let (dir, name) = split(rel);
        let parent = self.folder_for(dir, p)?;
        tree::rename(&self.files, t, Some(parent), name).map_err(|e| e.to_string())?;
        let page_at = p.last.files.remove(old_rel).map(|s| s.page_at);
        let is_page = page_at.as_ref().is_some_and(|v| !v.is_empty());
        if let Some(d) = p.disk.get(rel) {
            let synced = Synced::of(old, h, d, page_at.unwrap_or_default());
            p.last.files.insert(rel.to_string(), synced);
        }
        // (Changed in the Drive meanwhile, the newer version comes down to
        // its new path next.)
        if !is_page && self.live_hash(t).as_deref() == Some(h) {
            self.keep_in_place(h, file)
                .await
                .map_err(|e| format!("{rel}: {e}"))?;
        }
        Ok(())
    }

    /// For a file the plan saw only on disk: the tree file that is at `rel`
    /// by now, if it has the same bytes; `None` when there is none. Another
    /// one, made elsewhere since the pass began, is an error: the next pass
    /// sees both and keeps both.
    fn same_file_or_none(
        &self,
        rel: &str,
        h: &str,
        p: &mut Pass<'_>,
    ) -> Result<Option<TreeID>, String> {
        let (dir, name) = split(rel);
        let parent = self.folder_for(dir, p)?;
        match tree::lookup(&self.files, Some(parent), name) {
            None => Ok(None),
            Some(e) if e.dir => Err(format!("{rel} is a folder in the Drive")),
            Some(e) if e.page.is_empty() && e.hash == h => Ok(Some(e.id)),
            Some(_) => Err(format!(
                "{rel}: made in the Drive during the pass; next time"
            )),
        }
    }

    /// [`Agent::up`] for a page, and for a new note in an Obsidian vault,
    /// which becomes one (`id`: none), so it is edited live everywhere from
    /// now on.
    async fn up_page(
        &self,
        rel: &str,
        id: Option<TreeID>,
        path: &Path,
        h: &str,
        before: &OnDisk,
        p: &mut Pass<'_>,
    ) -> Result<(), String> {
        let page = match id {
            Some(t) => tree::entry(&self.files, t).map_or(String::new(), |e| e.page),
            None => drive_spine::pages::new_id(&self.files, drive_files::now_ms()),
        };
        let at = p.last.files.get(rel).map(|s| s.page_at.clone());
        let page_at = self
            .page_from_file(&page, rel, path, h, &at.unwrap_or_default())
            .await?;
        let tid = match id {
            Some(t) => t,
            // Only now, with its text: a name with an empty page behind it
            // would be an empty note on every computer. (After a crash in
            // between: `both_changed`.)
            None => {
                let (dir, name) = split(rel);
                let parent = self.folder_for(dir, p)?;
                tree::create_page(&self.files, Some(parent), name, &page)
                    .map_err(|e| e.to_string())?
            }
        };
        let synced = Synced::of(&tree::id_string(tid), h, before, page_at);
        p.last.files.insert(rel.to_string(), synced);
        Ok(())
    }

    /// A page's file as it is on disk (its bytes hashed as `h`), applied to
    /// the page as a diff against the version it was last synced from
    /// (`base`; empty: not known), so whatever others typed since stays.
    /// The version that is exactly the file's text.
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
        let (now, at) = drive_spine::pages::read(&doc);
        if now == text {
            return Ok(at);
        }
        if doc.oplog_vv().is_empty() {
            // Its first text.
            drive_spine::pages::write(&doc, &text).map_err(|e| format!("{rel}: {e}"))?;
            self.commit_page(page);
            return Ok(drive_spine::pages::version(&doc));
        }
        let base = if base.is_empty() { &at } else { base };
        let merged = self.merge_page(page, base, &text).await;
        merged.map_err(|e| format!("{rel}: {e}"))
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
                let mut synced = Synced::of(id, h, &d, page_at);
                synced.replaced = expected.is_some() && page.is_empty();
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
        let (text, at) = drive_spine::pages::read(&doc);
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
    /// Which folder that is ([`folder_id`]).
    folder_id: Option<u64>,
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
/// deleted. When it is still the very folder of the last sync, a person did
/// delete them.
fn is_another_disk(disk: &Disk, in_tree: &InDrive, last: &View, now: Option<u64>) -> bool {
    if now.is_some() && last.seen.folder == now {
        return false;
    }
    let synced: Vec<(&String, &Synced)> = last
        .files
        .iter()
        .filter(|(rel, _)| in_tree.files.contains_key(*rel))
        .collect();
    if disk.bare {
        return !synced.is_empty();
    }
    let dates: HashSet<(u64, i64)> = disk.files.values().map(|d| (d.size, d.mtime)).collect();
    let there = |(rel, s): &&(&String, &Synced)| {
        disk.files.contains_key(*rel)
            || disk.unseen.covers(rel)
            || dates.contains(&(s.size, s.mtime))
    };
    // Another folder than before (copied to a new disk, or a view of an
    // earlier Drive, which did not say): it is the same one when most of its
    // files are there, or all but the last one or two of a small one.
    let gone = synced.len() - synced.iter().filter(there).count();
    gone > 2 && gone * 2 > synced.len()
}

/// Which folder is at `path`, whatever its files: the number its disk gives
/// it (`None`: this system has none). A mount point and the disk mounted on
/// it differ, and a disk connected again has the same one as before.
pub(crate) fn folder_id(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).ok()?;
        // The top folder of a disk has the same number on every disk of its
        // kind, so when it was made counts too (`None` where nobody says).
        let made = m
            .created()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        let both = hash::of_bytes(format!("{} {}", m.ino(), made.as_nanos()).as_bytes());
        u64::from_str_radix(both.get(..16)?, 16).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// The folders of `dirs` in `root` that are on another disk than `root`
/// itself, and which they are ([`folder_id`]).
fn other_disks(root: &Path, dirs: &BTreeSet<String>) -> BTreeMap<String, u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
        let own = dev(root);
        dirs.iter()
            .filter(|d| dev(&root.join(d)) != own)
            .filter_map(|d| Some((d.clone(), folder_id(&root.join(d))?)))
            .collect()
    }
    #[cfg(not(unix))]
    {
        let _ = (root, dirs);
        BTreeMap::new()
    }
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
            // (A file elsewhere made under this name: the folder gets it,
            // and the file is `name (2)` beside it, on every computer.)
            _ => tree::mkdir(doc, Some(at), part).map_err(|e| e.to_string())?,
        };
    }
    Ok(at)
}

/// The tree under a working copy's root, by path.
#[derive(Debug, Default)]
struct InDrive {
    files: BTreeMap<String, InTree>,
    dirs: BTreeMap<String, TreeID>,
    /// Pages whose text has not arrived here yet, and files somebody is
    /// still writing.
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
                // An entry with no content: left alone while whoever made it
                // may still be writing the file.
                None if e.hash.is_empty()
                    && (drive_files::now_ms() - e.mtime).abs() < STILL_WRITING_MS =>
                {
                    out.unseen.add(sub, Why::BeingWritten);
                    continue;
                }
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
