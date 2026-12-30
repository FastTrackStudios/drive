//! Which working-copy file on this disk has a blob's bytes, by hash
//! (drive#263): so a peer asking this device for a blob is served from the
//! file in place, also after it reached the node and when this device's
//! cache has no copy of it.
//!
//! Built from each working copy's last-sync record (`Synced`), one map per
//! working copy, read again only when its record file changed: a lookup is
//! a stat of each working copy's record and one map lookup in each, never
//! a walk of the folders. A file is answered only while its size and
//! modified time on disk are still what the record says (the provider also
//! checks its bytes against the hash before serving them).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use super::disk_now;
use super::plan::Synced;
use super::state::load_files;
use crate::pending::InPlace;

/// The index, per working copy (by its record file).
#[derive(Debug, Default)]
pub(crate) struct ByHash {
    copies: Mutex<HashMap<PathBuf, Loaded>>,
}

/// One working copy's record, as read.
#[derive(Debug)]
struct Loaded {
    /// The record file's size and modified time when read (`None`: none).
    stamp: Option<(u64, SystemTime)>,
    files: HashMap<String, Vec<InPlace>>,
}

/// One working copy: its record file and its folder on disk.
pub(crate) struct Copy {
    pub state: PathBuf,
    pub folder: PathBuf,
}

impl ByHash {
    /// A file of one of `copies` whose bytes were `hash` at its last sync
    /// and that has not changed on disk since.
    pub(crate) fn find(&self, copies: &[Copy], hash: &str) -> Option<PathBuf> {
        let candidates: Vec<InPlace> = {
            let mut map = self.copies.lock().expect("working by_hash");
            map.retain(|state, _| copies.iter().any(|c| &c.state == state));
            let mut out = Vec::new();
            for c in copies {
                if let Some(found) = loaded(&mut map, c).files.get(hash) {
                    out.extend(found.iter().cloned());
                }
            }
            out
        };
        candidates
            .into_iter()
            .find(|f| disk_now(&f.path).is_some_and(|d| d.size == f.size && d.mtime == f.mtime))
            .map(|f| f.path)
    }

    /// What the last sync recorded of the file at `path`, of a working copy
    /// in `copies`: its hash, and the size and time it had then.
    pub(crate) fn recorded(&self, copies: &[Copy], path: &Path) -> Option<(String, InPlace)> {
        let mut map = self.copies.lock().expect("working by_hash");
        copies.iter().find_map(|c| {
            path.starts_with(&c.folder).then_some(())?;
            loaded(&mut map, c).files.iter().find_map(|(hash, at)| {
                let f = at.iter().find(|f| f.path == path)?;
                Some((hash.clone(), f.clone()))
            })
        })
    }

    /// A working copy's record was just written: read again next time,
    /// whatever its stamp says.
    pub(crate) fn forget(&self, state: &Path) {
        self.copies.lock().expect("working by_hash").remove(state);
    }
}

/// A working copy's record in `map`, read again when its file changed.
fn loaded<'a>(map: &'a mut HashMap<PathBuf, Loaded>, c: &Copy) -> &'a Loaded {
    let stamp = stamp_of(&c.state);
    let read = || Loaded {
        stamp,
        files: index(&c.folder, &load_files(&c.state)),
    };
    let l = map.entry(c.state.clone()).or_insert_with(read);
    if l.stamp != stamp {
        *l = read();
    }
    l
}

/// A record file's size and modified time (`None`: not there).
fn stamp_of(state: &Path) -> Option<(u64, SystemTime)> {
    let md = std::fs::metadata(state).ok()?;
    Some((md.len(), md.modified().ok()?))
}

/// A working copy's last-sync record, by hash.
fn index(folder: &Path, last: &BTreeMap<String, Synced>) -> HashMap<String, Vec<InPlace>> {
    let mut out: HashMap<String, Vec<InPlace>> = HashMap::new();
    for (rel, s) in last.iter().filter(|(_, s)| !s.hash.is_empty()) {
        out.entry(s.hash.clone()).or_default().push(InPlace {
            path: folder.join(rel),
            size: s.size,
            mtime: s.mtime,
        });
    }
    out
}
