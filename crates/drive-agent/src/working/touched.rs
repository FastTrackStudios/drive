//! Files whose dates changed since the last sync, told apart by their
//! bytes: a file only touched (copied back from a backup, unpacked again,
//! its rights changed) is as it was and must not win over, or be set aside
//! from, a real change made elsewhere; and a file whose bytes changed under
//! the same size and modified time (`cp -p`, `rsync -t`, two saves in one
//! tick of the clock) must not be taken for unchanged.

use std::collections::BTreeMap;
use std::path::Path;

use super::plan::{InTree, OnDisk, Synced};

/// How much is read in one pass to check files only their change time
/// speaks for; the rest wait for the next pass.
const READ_PER_PASS: u64 = 8 << 30;

/// Bring `last`'s dates up to the disk's for every file that is still as it
/// was last synced, and mark as changed what is not.
pub(super) async fn settle(
    folder: &Path,
    disk: &BTreeMap<String, OnDisk>,
    tree: &BTreeMap<String, InTree>,
    last: &mut BTreeMap<String, Synced>,
) {
    let mut left = READ_PER_PASS;
    for (rel, d) in disk {
        let Some(s) = last.get_mut(rel).filter(|s| s.size == d.size) else {
            continue;
        };
        let same_time = s.mtime == d.mtime;
        if same_time && s.ctime == 0 {
            // From before change times were kept: trusted as it stands.
            s.ctime = d.ctime;
        }
        if same_time && s.ctime == d.ctime {
            continue;
        }
        // About to be replaced or trashed here: always looked at.
        let matters = tree
            .get(rel)
            .is_none_or(|t| t.hash != s.hash || t.id != s.id);
        if same_time && !matters {
            // A file larger than that is still read: as the first of a pass.
            if d.size > left && left < READ_PER_PASS {
                continue;
            }
            left = left.saturating_sub(d.size);
        }
        let path = folder.join(rel);
        let Ok(hash) = crate::stream::hash_file(&path).await else {
            continue;
        };
        // Written while it was read: the next pass looks again.
        if super::disk_now(&path).as_ref() != Some(d) {
            continue;
        }
        if hash == s.hash && crate::stream::on_disk(&path).await.is_ok() {
            s.mtime = d.mtime;
            s.ctime = d.ctime;
        } else if hash != s.hash {
            s.mark_changed();
        }
    }
}
