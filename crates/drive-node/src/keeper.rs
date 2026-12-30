//! Nothing two people did at the same time is lost: the node, where
//! everybody's changes to a Drive tree meet, looks at each change and puts
//! back what another change made disappear without anybody choosing it:
//!
//! - of two saves of one file, the one the tree dropped, beside the file
//!   ([`drive_files::conflicts`]);
//! - a file made or saved in a folder that somebody else threw away
//!   meanwhile, where it was ([`drive_files::rescue`]).
//!
//! It is done here and nowhere else, so two devices don't both do it. Two
//! nodes may: then one of the two copies goes to the Trash again.
//!
//! A save whose bytes are nowhere yet is put back when they arrive, or after
//! [`WAIT_MS`]: they may have been replaced on that computer before they were
//! sent, and then its next save says that nothing is missing.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use drive_files::blob::{BlobStore, valid_hash};
use drive_files::{conflicts, rescue, space, tree};
use loro::{LoroDoc, TreeID, VersionVector};
use serde::{Deserialize, Serialize};

use crate::rooms::Rooms;

/// How often the open trees are looked at. Short: until then the file is
/// missing from its place on every computer.
const EVERY: Duration = Duration::from_secs(2);

/// How long a save's bytes are waited for. A copy without them is better
/// than nobody knowing of the save.
const WAIT_MS: i64 = 60 * 60 * 1000;

/// Up to which version each files document was looked at.
#[derive(Default, Serialize, Deserialize)]
struct Seen(BTreeMap<String, Vec<u8>>);

/// Of each files document, the files with a save whose bytes are waited for,
/// and since when.
#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Waiting(BTreeMap<String, BTreeMap<String, i64>>);

/// What the keeper knows from one look to the next.
#[derive(Default)]
struct Notes {
    seen: Seen,
    waiting: Waiting,
}

fn read<T: Default + serde::de::DeserializeOwned>(path: &Path) -> T {
    let kept = std::fs::read(path).ok();
    kept.and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Run until the process stops.
pub async fn run_loop(rooms: Arc<Rooms>, blobs: BlobStore, data: PathBuf) {
    let path = data.join("keeper-state.json");
    // (A file of its own: an earlier Drive reads the other one.)
    let waiting = data.join("keeper-waiting.json");
    let mut notes = Notes {
        seen: read(&path),
        waiting: read(&waiting),
    };
    let mut tick = tokio::time::interval(EVERY);
    loop {
        tick.tick().await;
        if pass(&rooms, &blobs, &mut notes, drive_files::now_ms()).await {
            // The trees first: "looked at" written down before what was put
            // back is on the disk would, after a power cut, never be looked
            // at again.
            if rooms.sync.flush_now().await {
                save(&waiting, &notes.waiting);
                save(&path, &notes.seen);
            }
        }
    }
}

fn save(path: &Path, state: &impl Serialize) {
    if let Ok(b) = serde_json::to_vec(state)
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
    /// Conflict copies that are there twice.
    twice: Vec<TreeID>,
}

/// What the document says was written since `seen` (nothing for a tree that
/// was never looked at: its records say enough).
fn history_since(doc: &LoroDoc, seen: Option<&VersionVector>) -> conflicts::History {
    seen.map_or_else(conflicts::History::default, |vv| {
        conflicts::History::since(doc, vv)
    })
}

/// What was lost since version `seen`; `None`: this tree was never looked at.
/// The files `waiting` are looked at too.
fn lost_since(doc: &LoroDoc, seen: Option<&VersionVector>, waiting: &[TreeID]) -> Lost {
    let history = history_since(doc, seen);
    let (mut displaced, thrown_away, twice) = match seen {
        Some(vv) => {
            let files = history.files();
            let twice = conflicts::twice(doc, files.iter().copied());
            (files, rescue::unknown_to_the_trash(doc, vv), twice)
        }
        None => (
            conflicts::all_saved(doc),
            rescue::all_unknown_to_the_trash(doc),
            conflicts::twice(doc, tree::files(doc).into_iter().map(|(_, e)| e.id)),
        ),
    };
    for id in waiting {
        if !displaced.contains(id) {
            displaced.push(*id);
        }
    }
    displaced.retain(|id| conflicts::has_displaced(doc, *id, &history));
    Lost {
        displaced,
        thrown_away,
        twice,
    }
}

/// Of the displaced saves, those (by hash) whose bytes are nowhere yet;
/// `waiting` then has their files, and no others.
async fn not_yet(
    rooms: &Rooms,
    blobs: &BlobStore,
    id: &str,
    displaced: &[TreeID],
    waiting: &mut BTreeMap<String, i64>,
    now: i64,
) -> HashSet<String> {
    let look = |d: &LoroDoc| {
        let each = displaced.iter().map(|f| (*f, conflicts::can_wait(d, *f)));
        each.collect::<Vec<_>>()
    };
    let registry = drive_files::space_doc(space_of(id));
    let (mut out, mut still) = (HashSet::new(), BTreeSet::new());
    for (file, hashes) in rooms.read(id, look).await {
        let file = tree::id_string(file);
        for hash in hashes.into_iter().filter(|h| valid_hash(h)) {
            if is_stored(rooms, blobs, &registry, &hash).await {
                continue;
            }
            let since = *waiting.entry(file.clone()).or_insert(now);
            // (Of a clock that was set back since, too.)
            if (0..WAIT_MS).contains(&(now - since)) {
                out.insert(hash);
                still.insert(file.clone());
            }
        }
    }
    waiting.retain(|file, _| still.contains(file));
    out
}

/// Whether this node or another storage has the bytes.
async fn is_stored(rooms: &Rooms, blobs: &BlobStore, registry: &str, hash: &str) -> bool {
    if blobs.has(hash).await.unwrap_or(false) {
        return true;
    }
    let holders = rooms.read(registry, |d| space::holders(d, hash)).await;
    holders.iter().any(|(_, how)| how == "stored")
}

/// The space a files document is of.
fn space_of(id: &str) -> &str {
    id.strip_suffix(&drive_files::files_doc("")).unwrap_or(id)
}

/// Look at every open tree that changed, or waits for bytes. Whether there
/// is anything new to write down.
async fn pass(rooms: &Rooms, blobs: &BlobStore, notes: &mut Notes, now_ms: i64) -> bool {
    let mut any = false;
    // (A tree that is not open does not change.)
    for (id, now) in rooms.sync.versions(&drive_files::files_doc("")).await {
        let before = notes.seen.0.get(&id);
        let before = before.and_then(|b| VersionVector::decode(b).ok());
        let waited = notes.waiting.0.get(&id).cloned().unwrap_or_default();
        let changed = before.as_ref() != Some(&now);
        if !changed && waited.is_empty() {
            continue;
        }
        let files: Vec<TreeID> = waited.keys().filter_map(|f| tree::parse_id(f)).collect();
        let look = |d: &LoroDoc| {
            // (Not one that was closed since and does not read now.)
            let whole = d.oplog_vv().includes_vv(&now);
            whole.then(|| lost_since(d, before.as_ref(), &files))
        };
        let Some(lost) = rooms.read(&id, look).await else {
            continue;
        };
        let mut waiting = waited.clone();
        let later = not_yet(rooms, blobs, &id, &lost.displaced, &mut waiting, now_ms).await;
        // Nothing but what is waited for: nothing to write.
        let only_waits = !changed && waiting == waited;
        if lost != Lost::default()
            && !only_waits
            && let Err(e) = put_back(rooms, &id, &lost, before.as_ref(), &later).await
        {
            tracing::warn!(doc.id = %id, error = %e, "a displaced change was not put back; tried again");
            continue;
        }
        if waiting.is_empty() {
            notes.waiting.0.remove(&id);
        } else {
            notes.waiting.0.insert(id.clone(), waiting);
        }
        any |= !only_waits;
        // Up to where it was looked at, not to where it is by now: what
        // arrived in between is looked at next time.
        notes.seen.0.insert(id, now.encode());
    }
    any
}

async fn put_back(
    rooms: &Rooms,
    id: &str,
    lost: &Lost,
    since: Option<&VersionVector>,
    not_yet: &HashSet<String>,
) -> Result<(), String> {
    let registry = drive_files::space_doc(space_of(id));
    let names = rooms.read(&registry, conflicts::device_names).await;
    let (copies, back, twice) = rooms
        .edit(id, "drive (node)", |d| {
            // Out of the Trash first: a copy is made beside its file.
            let history = history_since(d, since);
            let back = rescue::put_back(d, &lost.thrown_away)?;
            let displaced = lost.displaced.iter().copied();
            let copies = conflicts::keep_displaced(d, displaced, &history, &names, not_yet)?;
            let mut twice = 0;
            for copy in &lost.twice {
                twice += usize::from(tree::trash(d, *copy)?);
            }
            Ok::<_, loro::LoroError>((copies.len(), back.len(), twice))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if copies + back + twice == 0 {
        return Ok(());
    }
    tracing::info!(
        doc.id = %id,
        keeper.copies = copies,
        keeper.back_from_trash = back,
        keeper.twice = twice,
        keeper.waits_for = not_yet.len(),
        "changes that did not know of each other: both are kept"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
