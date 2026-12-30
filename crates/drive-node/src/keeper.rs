//! Nothing two people did at the same time is lost: the node, where
//! everybody's changes to a Drive tree meet, looks at each change and puts
//! back what another change made disappear without anybody choosing it:
//!
//! - of two saves of one file, the one the tree dropped, beside the file
//!   ([`drive_files::conflicts`]);
//! - a file made or saved in a folder that somebody else threw away
//!   meanwhile, where it was ([`drive_files::rescue`]).
//!
//! It is done here and nowhere else, so two devices don't both do it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use drive_files::{conflicts, rescue};
use loro::{LoroDoc, TreeID, VersionVector};
use serde::{Deserialize, Serialize};

use crate::rooms::Rooms;

/// How often the open trees are looked at. Short: until then the file is
/// missing from its place on every computer.
const EVERY: Duration = Duration::from_secs(2);

/// Up to which version each files document was looked at.
#[derive(Default, Serialize, Deserialize)]
struct Seen(BTreeMap<String, Vec<u8>>);

/// Run until the process stops.
pub async fn run_loop(rooms: Arc<Rooms>, data: PathBuf) {
    let path = data.join("keeper-state.json");
    let mut seen: Seen = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut tick = tokio::time::interval(EVERY);
    loop {
        tick.tick().await;
        if pass(&rooms, &mut seen).await {
            // The trees first: "looked at" written down before what was put
            // back is on the disk would, after a power cut, never be looked
            // at again.
            if rooms.sync.flush_now().await {
                save(&path, &seen);
            }
        }
    }
}

fn save(path: &Path, seen: &Seen) {
    if let Ok(b) = serde_json::to_vec(seen)
        && let Err(e) = crate::write_atomic(path, &b)
    {
        // The same changes are looked at again after a restart: harmless.
        tracing::warn!(error = %e, "the keeper's state was not saved");
    }
}

/// What a look at a tree found.
#[derive(Debug, Default, PartialEq)]
struct Lost {
    /// Files whose displaced saves are to be put beside them.
    displaced: Vec<TreeID>,
    /// Entries of the Trash that nobody who threw them away knew of.
    thrown_away: Vec<TreeID>,
}

/// What the document says was written since `seen` (nothing for a tree that
/// was never looked at: its records say enough).
fn history_since(doc: &LoroDoc, seen: Option<&VersionVector>) -> conflicts::History {
    seen.map_or_else(conflicts::History::default, |vv| {
        conflicts::History::since(doc, vv)
    })
}

/// What was lost since version `seen`; `None`: this tree was never looked at.
fn lost_since(doc: &LoroDoc, seen: Option<&VersionVector>) -> Lost {
    let history = history_since(doc, seen);
    let (mut displaced, thrown_away) = match seen {
        Some(vv) => (history.files(), rescue::unknown_to_the_trash(doc, vv)),
        None => (
            conflicts::all_saved(doc),
            rescue::all_unknown_to_the_trash(doc),
        ),
    };
    displaced.retain(|id| conflicts::has_displaced(doc, *id, &history));
    Lost {
        displaced,
        thrown_away,
    }
}

/// Look at every open tree that changed. Whether any had.
async fn pass(rooms: &Rooms, seen: &mut Seen) -> bool {
    let mut any = false;
    // (A tree that is not open does not change.)
    for (id, now) in rooms.sync.versions(&drive_files::files_doc("")).await {
        let before = seen.0.get(&id);
        let before = before.and_then(|b| VersionVector::decode(b).ok());
        if before.as_ref() == Some(&now) {
            continue;
        }
        let look = |d: &LoroDoc| {
            // (Not one that was closed since and does not read now.)
            let whole = d.oplog_vv().includes_vv(&now);
            whole.then(|| lost_since(d, before.as_ref()))
        };
        let Some(lost) = rooms.read(&id, look).await else {
            continue;
        };
        if lost != Lost::default()
            && let Err(e) = put_back(rooms, &id, &lost, before.as_ref()).await
        {
            tracing::warn!(doc.id = %id, error = %e, "a displaced change was not put back; tried again");
            continue;
        }
        any = true;
        // Up to where it was looked at, not to where it is by now: what
        // arrived in between is looked at next time.
        seen.0.insert(id, now.encode());
    }
    any
}

async fn put_back(
    rooms: &Rooms,
    id: &str,
    lost: &Lost,
    since: Option<&VersionVector>,
) -> Result<(), String> {
    let space = id.strip_suffix(&drive_files::files_doc("")).unwrap_or(id);
    let registry = drive_files::space_doc(space);
    let names = rooms.read(&registry, conflicts::device_names).await;
    let (copies, back) = rooms
        .edit(id, "drive (node)", |d| {
            // Out of the Trash first: a copy is made beside its file.
            let history = history_since(d, since);
            let back = rescue::put_back(d, &lost.thrown_away)?;
            let copies =
                conflicts::keep_displaced(d, lost.displaced.iter().copied(), &history, &names)?;
            Ok::<_, loro::LoroError>((copies.len(), back.len()))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    tracing::info!(
        doc.id = %id,
        keeper.copies = copies,
        keeper.back_from_trash = back,
        "changes that did not know of each other: both are kept"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
