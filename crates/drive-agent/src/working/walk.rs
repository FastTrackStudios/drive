//! A working copy's folder as one walk sees it: its files and folders, and
//! what is there that the walk could not look into ([`Unseen`]). A file the
//! walk did not see is only gone when nothing of that kind is in its way:
//! a `Media` folder moved to a bigger disk and linked back, a folder this
//! user may not read, or a read that failed halfway is not a deletion.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::plan::{Action, OnDisk};

/// What a walk of a working copy's folder found.
#[derive(Debug, Default)]
pub(crate) struct Disk {
    pub files: BTreeMap<String, OnDisk>,
    pub dirs: BTreeSet<String>,
    pub unseen: Unseen,
    /// Nothing at all is in the folder, not even what Drive leaves there.
    pub bare: bool,
}

/// Paths that are on disk but not synced: why, by path. Everything under
/// such a path is unknown, not gone.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Unseen(BTreeMap<String, Why>);

/// Why a walk did not look into something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Why {
    /// A link: never followed (it can lead anywhere, itself included).
    Link,
    /// A program's or Drive's own temporary file, a socket, a device.
    NotAFile,
    /// It went away while the folder was being read: moved, as likely as
    /// deleted. The next pass sees which.
    Moving,
    /// It could not be read.
    Unreadable(String),
    /// A page whose text has not arrived on this device.
    NotHereYet,
    /// A file with no content yet: somebody is still writing it.
    BeingWritten,
}

impl Why {
    fn from_error(e: std::io::Error) -> Why {
        match e.kind() {
            std::io::ErrorKind::NotFound => Why::Moving,
            _ => Why::Unreadable(e.to_string()),
        }
    }
}

impl Unseen {
    pub fn add(&mut self, rel: String, why: Why) {
        self.0.insert(rel, why);
    }

    /// Whether `rel` is one of these paths, or under one.
    pub fn covers(&self, rel: &str) -> bool {
        !self.0.is_empty()
            && std::iter::successors(Some(rel), |r| r.rsplit_once('/').map(|(dir, _)| dir))
                .any(|r| self.0.contains_key(r))
    }

    /// What could not be read, as a pass's errors.
    pub fn errors(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|(rel, why)| match why {
                Why::Unreadable(e) => Some(format!("{rel}: {e}; left as it is")),
                Why::Link | Why::NotAFile | Why::Moving | Why::NotHereYet | Why::BeingWritten => {
                    None
                }
            })
            .collect()
    }

    /// `actions` without those that act on what the walk could not see.
    pub fn leave_alone(&self, actions: Vec<Action>) -> Vec<Action> {
        actions
            .into_iter()
            .filter(|a| !a.paths().iter().any(|rel| self.covers(rel)))
            .collect()
    }
}

/// The folder on disk. Left out: any `.drive-trash` (where deleted and
/// replaced files go) and temporary files (a write in progress,
/// `.name.pid.n.tmp`). Only the folder itself being unreadable is an error.
pub(crate) fn walk_disk(root: &Path) -> Result<Disk, String> {
    let mut out = Disk {
        bare: std::fs::read_dir(root).is_ok_and(|mut d| d.next().is_none()),
        ..Disk::default()
    };
    let mut todo = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = todo.pop() {
        match read_folder(&dir, &rel, &mut out, &mut todo) {
            Ok(()) => {}
            Err(e) if rel.is_empty() => return Err(format!("{}: {e}", dir.display())),
            // What was read of it before it failed is known; the rest is not.
            Err(e) => out.unseen.add(rel, Why::from_error(e)),
        }
    }
    Ok(out)
}

fn read_folder(
    dir: &Path,
    rel: &str,
    out: &mut Disk,
    todo: &mut Vec<(PathBuf, String)>,
) -> std::io::Result<()> {
    for ent in std::fs::read_dir(dir)? {
        let ent = ent?;
        let name = ent.file_name();
        let text = name.to_string_lossy();
        if text == crate::rules_fs::TRASH_DIR {
            continue;
        }
        let sub = if rel.is_empty() {
            text.clone().into_owned()
        } else {
            format!("{rel}/{text}")
        };
        if name.to_str().is_none() {
            let why = "its name is not readable text, so it stays only on this computer";
            out.unseen.add(sub, Why::Unreadable(why.into()));
            continue;
        }
        let md = match ent.metadata() {
            Ok(md) => md,
            Err(e) => {
                out.unseen.add(sub, Why::from_error(e));
                continue;
            }
        };
        if md.is_symlink() {
            out.unseen.add(sub, Why::Link);
        } else if md.is_dir() {
            out.dirs.insert(sub.clone());
            todo.push((ent.path(), sub));
        } else if md.is_file() && !is_temporary(&text) {
            out.files.insert(sub, OnDisk::of(&md));
        } else {
            out.unseen.add(sub, Why::NotAFile);
        }
    }
    Ok(())
}

fn is_temporary(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_walk_could_not_look_into_covers_everything_under_it() {
        let mut u = Unseen::default();
        assert!(!u.covers("Media/kick.wav"));
        u.add("Media".into(), Why::Link);
        assert!(u.covers("Media"));
        assert!(u.covers("Media/kick.wav") && u.covers("Media/a/b"));
        assert!(!u.covers("Media 2/kick.wav") && !u.covers("a/Media"));
    }

    #[cfg(unix)]
    #[test]
    fn links_and_temporary_files_are_seen_as_there_and_not_synced() {
        let t = tempfile::tempdir().unwrap();
        let (root, away) = (t.path().join("Song"), t.path().join("big disk"));
        std::fs::create_dir_all(root.join("Audio")).unwrap();
        std::fs::create_dir_all(&away).unwrap();
        std::fs::write(away.join("take.wav"), b"t").unwrap();
        std::fs::write(root.join("Audio/kick.wav"), b"k").unwrap();
        std::fs::write(root.join(".song.12.3.tmp"), b"half").unwrap();
        std::os::unix::fs::symlink(&away, root.join("Media")).unwrap();
        std::os::unix::fs::symlink(away.join("take.wav"), root.join("take.wav")).unwrap();
        let d = walk_disk(&root).unwrap();
        let files: Vec<&str> = d.files.keys().map(String::as_str).collect();
        assert_eq!(files, ["Audio/kick.wav"]);
        assert!(d.unseen.covers("Media/take.wav"));
        assert!(d.unseen.covers("take.wav") && d.unseen.covers(".song.12.3.tmp"));
        assert!(d.unseen.errors().is_empty(), "a link is nothing gone wrong");
        assert!(walk_disk(&t.path().join("not there")).is_err());
    }
}
