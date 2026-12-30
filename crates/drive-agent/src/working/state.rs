//! A working copy's last-sync view: every file as it was when the disk and
//! the Drive last agreed. This device's own, in the agent's folder, never
//! synced:
//!
//! - `<root>.json`: the files ([`Synced`], by path);
//! - `<root>.seen.json`: the tree's version that view was made from, and
//!   the folders there were ([`Seen`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use loro::{LoroDoc, VersionVector};
use serde::{Deserialize, Serialize};

use super::plan::Synced;

/// The last-sync view.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct View {
    pub files: BTreeMap<String, Synced>,
    pub seen: Seen,
}

/// What a view was made from. Absent (a view of an earlier Drive): unknown.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Seen {
    /// The tree document's version (encoded). A copy of the tree without
    /// it is behind the view, whatever its files look like.
    pub tree_at: Vec<u8>,
    /// The folders on both sides.
    pub dirs: BTreeSet<String>,
    /// Which folder on disk it was ([`super::folder_id`]).
    #[serde(default)]
    pub folder: Option<u64>,
    /// The folders in it that were on a disk of their own, and which.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub disks: BTreeMap<String, u64>,
}

impl Seen {
    /// Whether `tree` has every change the view was made from.
    pub fn is_in(&self, tree: &LoroDoc) -> bool {
        self.tree_at.is_empty()
            || VersionVector::decode(&self.tree_at).is_ok_and(|at| tree.oplog_vv().includes_vv(&at))
    }
}

impl View {
    pub fn load(path: &Path) -> View {
        let seen = std::fs::read(seen_file(path))
            .ok()
            .and_then(|t| serde_json::from_slice(&t).ok())
            .unwrap_or_default();
        View {
            files: load_files(path),
            seen,
        }
    }

    /// On the disk before this returns. The version first: a view is never
    /// newer than the version it says it was made from.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let write = |to: &Path, bytes: serde_json::Result<Vec<u8>>| {
            let bytes = bytes.map_err(|e| e.to_string())?;
            crate::pending::write_durably(to, &bytes).map_err(|e| format!("{}: {e}", to.display()))
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        write(&seen_file(path), serde_json::to_vec(&self.seen))?;
        write(path, serde_json::to_vec(&self.files))
    }
}

/// The files alone. One that does not read is as if nothing was ever
/// synced: the hashes decide, and nothing is taken for gone.
pub(super) fn load_files(path: &Path) -> BTreeMap<String, Synced> {
    let Ok(text) = std::fs::read(path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&text).unwrap_or_else(|e| {
        tracing::warn!(state = %path.display(), error = %e, "a working copy's last sync did not read; its files are compared again");
        BTreeMap::new()
    })
}

fn seen_file(path: &Path) -> PathBuf {
    path.with_extension("seen.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_says_whether_a_copy_of_the_tree_is_behind_it() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("working/1_2.json");
        let tree = LoroDoc::new();
        tree.get_map("m").insert("k", 1).unwrap();
        tree.commit();
        let old = LoroDoc::new();
        old.import(&tree.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        tree.get_map("m").insert("k", 2).unwrap();
        tree.commit();
        let v = View {
            files: BTreeMap::new(),
            seen: Seen {
                tree_at: tree.oplog_vv().encode(),
                dirs: ["Audio".to_string()].into(),
                folder: Some(7),
                disks: [("Audio".to_string(), 8)].into(),
            },
        };
        v.save(&path).unwrap();
        let back = View::load(&path);
        assert_eq!(back, v);
        assert!(back.seen.is_in(&tree));
        assert!(!back.seen.is_in(&old), "a tree without the last change");
        // An earlier Drive's view has no such file.
        assert!(View::load(&t.path().join("none.json")).seen.is_in(&old));
        // A torn one is as none, not as an empty folder.
        std::fs::write(&path, b"{\"a\":").unwrap();
        assert!(View::load(&path).files.is_empty());
    }
}
