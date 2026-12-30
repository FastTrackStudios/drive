//! The folders of a working copy. Files carry the bytes, but a person moves
//! and renames folders: one renamed on disk is the same folder of the Drive
//! under its new name (its files keep their identity and are not read
//! again), and one emptied or removed on one side does not stay behind on
//! the other.

use std::collections::{BTreeMap, BTreeSet};

use drive_files::tree;

use super::plan::{OnDisk, Synced};
use super::state::View;
use super::walk::Disk;
use super::{InDrive, Pass, ensure_tree_dir, split};
use crate::agent::Agent;

/// A folder renamed or moved on disk since the last sync.
#[derive(Debug, PartialEq, Eq)]
struct Renamed {
    from: String,
    to: String,
}

impl Agent {
    /// Folders renamed on disk, renamed in the tree: how many. The view and
    /// the uploads under way follow them. The tree is to be walked again
    /// after any.
    pub(super) fn rename_folders(
        &self,
        root: loro::TreeID,
        folder: &std::path::Path,
        disk: &Disk,
        in_tree: &InDrive,
        last: &mut View,
    ) -> Result<usize, String> {
        let mut dirs: BTreeSet<String> = in_tree.dirs.keys().cloned().collect();
        let mut done = 0;
        while let Some(r) = renamed(disk, &dirs, last) {
            let id = self
                .tree_dir(root, &r.from)
                .ok_or_else(|| format!("{}: not a folder in the Drive", r.from))?;
            let (parent, name) = split(&r.to);
            let parent = ensure_tree_dir(&self.files, root, parent)?;
            tree::rename(&self.files, id, Some(parent), name).map_err(|e| e.to_string())?;
            last.files = moved_keys(std::mem::take(&mut last.files), &r);
            last.seen.dirs = moved_set(&last.seen.dirs, &r);
            dirs = moved_set(&dirs, &r);
            dirs.insert(r.to.clone());
            self.pending
                .moved(&folder.join(&r.from), &folder.join(&r.to));
            tracing::info!(working.from = %r.from, working.to = %r.to, "a folder renamed on disk was renamed in the Drive");
            done += 1;
        }
        Ok(done)
    }

    /// Folders new on one side, made on the other. One that was on both and
    /// is gone from one is not new ([`Agent::drop_empty_folders`]).
    pub(super) fn make_folders(&self, disk: &Disk, in_tree: &InDrive, p: &mut Pass<'_>) {
        let known = p.last.seen.dirs.clone();
        let tree_dirs: BTreeSet<String> = in_tree.dirs.keys().cloned().collect();
        let mut both: BTreeSet<String> = disk.dirs.intersection(&tree_dirs).cloned().collect();
        for dir in disk.dirs.difference(&tree_dirs) {
            if known.contains(dir) {
                continue;
            }
            match self.folder_for(dir, p) {
                Ok(_) => _ = both.insert(dir.clone()),
                Err(e) => p.done.errors.push(format!("{dir}: {e}")),
            }
        }
        for dir in tree_dirs.difference(&disk.dirs) {
            if known.contains(dir) || disk.unseen.covers(dir) {
                continue;
            }
            match std::fs::create_dir_all(p.folder.join(dir)) {
                Ok(()) => _ = both.insert(dir.clone()),
                Err(e) => p.done.errors.push(format!("{dir}: {e}")),
            }
        }
        // Gone from one side: known until it is gone from the other too.
        let gone: Vec<String> = known
            .iter()
            .filter(|d| disk.dirs.contains(*d) || tree_dirs.contains(*d))
            .cloned()
            .collect();
        both.extend(gone);
        p.last.seen.dirs = both;
    }

    /// Folders that went from one side since the last sync, let go of on the
    /// other once nothing is in them, deepest first: on disk only an empty
    /// folder can be removed; in the Drive it goes to the Trash.
    pub(super) fn drop_empty_folders(&self, disk: &Disk, in_tree: &InDrive, p: &mut Pass<'_>) {
        let known: Vec<String> = p.last.seen.dirs.iter().rev().cloned().collect();
        for dir in known {
            let gone = match (disk.dirs.contains(&dir), in_tree.dirs.contains_key(&dir)) {
                (true, false) => {
                    // Refused by the system when anything is in it.
                    self.tree_dir(p.root, &dir).is_none()
                        && std::fs::remove_dir(p.folder.join(&dir)).is_ok()
                }
                (false, true) if !disk.unseen.covers(&dir) => {
                    let id = self.tree_dir(p.root, &dir);
                    let empty = id.filter(|id| tree::children(&self.files, Some(*id)).is_empty());
                    // (A file may have taken its name: a document saved as
                    // one file that was a folder before.)
                    !p.folder.join(&dir).is_dir()
                        && empty.is_some_and(|id| tree::trash(&self.files, id).is_ok())
                }
                _ => false,
            };
            if gone {
                p.last.seen.dirs.remove(&dir);
            }
        }
    }

    /// The tree folder for `dir`, made as needed. One the pass knows is
    /// found by its id: renamed in the Drive meanwhile, it is the same
    /// folder, and what goes in it goes there, not into a second one under
    /// the old name.
    pub(super) fn folder_for(&self, dir: &str, p: &mut Pass<'_>) -> Result<loro::TreeID, String> {
        if dir.is_empty() {
            return Ok(p.root);
        }
        if let Some(id) = p.tree_dirs.get(dir).copied()
            && tree::entry(&self.files, id).is_some()
            && !tree::in_trash(&self.files, id)
        {
            return Ok(id);
        }
        let (above, name) = split(dir);
        let above = self.folder_for(above, p)?;
        let id = ensure_tree_dir(&self.files, above, name)?;
        p.tree_dirs.insert(dir.to_string(), id);
        Ok(id)
    }

    /// The tree folder at `dir` in the working copy.
    pub(super) fn tree_dir(&self, root: loro::TreeID, dir: &str) -> Option<loro::TreeID> {
        let mut at = root;
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            at = tree::lookup(&self.files, Some(at), part)
                .filter(|e| e.dir)?
                .id;
        }
        Some(at)
    }
}

/// Folders whose capitals changed in the Drive, renamed on a disk that does
/// not tell capitals apart: to such a disk the new name is there already, so
/// nothing would ever be made or moved, and the old spelling would go back up
/// as a rename made here.
pub(super) fn respell_folders(
    folder: &std::path::Path,
    disk: &mut Disk,
    in_tree: &InDrive,
    last: &mut View,
) -> Result<(), String> {
    for to in in_tree.dirs.keys() {
        if disk.dirs.contains(to) {
            continue;
        }
        let spelled = disk
            .dirs
            .iter()
            .find(|d| last.seen.dirs.contains(*d) && d.to_lowercase() == to.to_lowercase())
            .cloned();
        let Some(from) = spelled else { continue };
        let (old, new) = (folder.join(&from), folder.join(to));
        if in_tree.dirs.contains_key(&from) || !is_one_folder(&old, &new) {
            continue;
        }
        std::fs::rename(&old, &new).map_err(|e| format!("{from} to {to}: {e}"))?;
        let r = Renamed {
            from,
            to: to.clone(),
        };
        disk.files = moved_keys(std::mem::take(&mut disk.files), &r);
        disk.dirs = moved_set(&disk.dirs, &r);
        last.files = moved_keys(std::mem::take(&mut last.files), &r);
        last.seen.dirs = moved_set(&last.seen.dirs, &r);
    }
    Ok(())
}

/// Whether two paths lead to one folder.
fn is_one_folder(a: &std::path::Path, b: &std::path::Path) -> bool {
    let id = |p: &std::path::Path| super::folder_id(p);
    id(a).is_some() && id(a) == id(b)
}

/// The first folder of the last sync that is gone from disk while one new
/// there has most of its files, as they were. Only the size and the time
/// are compared, and only for that: whatever turns out different is found
/// file by file afterwards.
fn renamed(disk: &Disk, tree_dirs: &BTreeSet<String>, last: &View) -> Option<Renamed> {
    let new: Vec<&String> = disk
        .dirs
        .iter()
        .filter(|d| !tree_dirs.contains(*d) && !last.seen.dirs.contains(*d))
        .collect();
    if new.is_empty() {
        return None;
    }
    last.seen
        .dirs
        .iter()
        .filter(|d| {
            let (parent, _) = split(d);
            tree_dirs.contains(*d)
                && !disk.dirs.contains(*d)
                && !disk.unseen.covers(d)
                // The one renamed, not the folders that went with it.
                && (parent.is_empty() || disk.dirs.contains(parent))
        })
        .find_map(|from| {
            let files: Vec<(&str, &Synced)> = under(&last.files, from).collect();
            let same = |to: &str| {
                files
                    .iter()
                    .filter(|(rest, s)| {
                        disk.files
                            .get(&format!("{to}/{rest}"))
                            .is_some_and(|d| is_as_it_was(d, s))
                    })
                    .count()
            };
            let (n, to) = new
                .iter()
                .map(|to| (same(to), *to))
                // The most files; of two alike, the first by name.
                .max_by(|(a, x), (b, y)| a.cmp(b).then_with(|| y.cmp(x)))?;
            (n > 0 && n * 2 > files.len()).then(|| Renamed {
                from: from.clone(),
                to: to.clone(),
            })
        })
}

fn is_as_it_was(d: &OnDisk, s: &Synced) -> bool {
    d.size == s.size && d.mtime == s.mtime
}

/// The entries under folder `dir`, by path in it.
fn under<'a, T>(
    map: &'a BTreeMap<String, T>,
    dir: &'a str,
) -> impl Iterator<Item = (&'a str, &'a T)> {
    let first = format!("{dir}/");
    map.range(first.clone()..)
        .take_while(move |(k, _)| k.starts_with(&first))
        .map(move |(k, v)| (&k[dir.len() + 1..], v))
}

/// `path` after `r`.
fn moved_path(path: &str, r: &Renamed) -> String {
    match path.strip_prefix(r.from.as_str()) {
        Some("") => r.to.clone(),
        Some(rest) if rest.starts_with('/') => format!("{}{rest}", r.to),
        _ => path.to_string(),
    }
}

fn moved_keys<T>(files: BTreeMap<String, T>, r: &Renamed) -> BTreeMap<String, T> {
    files
        .into_iter()
        .map(|(k, v)| (moved_path(&k, r), v))
        .collect()
}

fn moved_set(dirs: &BTreeSet<String>, r: &Renamed) -> BTreeSet<String> {
    dirs.iter().map(|d| moved_path(d, r)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn at(mtime: i64) -> OnDisk {
        OnDisk {
            size: 1,
            mtime,
            ctime: 0,
        }
    }

    fn view(files: &[(&str, i64)], folders: &[&str]) -> View {
        let mut v = View::default();
        v.seen.dirs = dirs(folders);
        for (rel, mtime) in files {
            let s = Synced::of("1@1", "h", &at(*mtime), Vec::new());
            v.files.insert(rel.to_string(), s);
        }
        v
    }

    fn disk(files: &[(&str, i64)], folders: &[&str]) -> Disk {
        Disk {
            files: files.iter().map(|(r, m)| (r.to_string(), at(*m))).collect(),
            dirs: dirs(folders),
            ..Disk::default()
        }
    }

    fn found(d: &Disk, last: &View) -> Option<(String, String)> {
        renamed(d, &last.seen.dirs, last).map(|r| (r.from, r.to))
    }

    #[test]
    fn a_folder_is_renamed_when_most_of_its_files_turn_up_in_a_new_one() {
        let last = view(
            &[("A/1", 1), ("A/2", 2), ("A/sub/3", 3), ("B/4", 4)],
            &["A", "A/sub", "B"],
        );
        // Renamed, and one file saved again since.
        let d = disk(
            &[("N/1", 1), ("N/2", 9), ("N/sub/3", 3), ("B/4", 4)],
            &["N", "N/sub", "B"],
        );
        assert_eq!(found(&d, &last), Some(("A".into(), "N".into())));
        // Into another folder.
        let d = disk(
            &[("B/A/1", 1), ("B/A/2", 2), ("B/A/sub/3", 3), ("B/4", 4)],
            &["B", "B/A", "B/A/sub"],
        );
        assert_eq!(found(&d, &last), Some(("A".into(), "B/A".into())));
        // Deleted, while something else was made.
        let d = disk(&[("N/1", 7), ("B/4", 4)], &["N", "B"]);
        assert_eq!(found(&d, &last), None);
        // Copied: the first is still there.
        let d = disk(&[("A/1", 1), ("N/1", 1)], &["A", "A/sub", "N", "B"]);
        assert_eq!(found(&d, &last), None);
    }

    #[test]
    fn the_view_follows_a_renamed_folder_and_no_other() {
        let last = view(&[("A/1", 1), ("A 2/2", 2)], &["A", "A 2"]);
        let r = Renamed {
            from: "A".into(),
            to: "B".into(),
        };
        let keys: Vec<String> = moved_keys(last.files, &r).into_keys().collect();
        assert_eq!(keys, ["A 2/2", "B/1"]);
        assert_eq!(moved_set(&last.seen.dirs, &r), dirs(&["B", "A 2"]));
    }
}
