//! The copies kept on this device, with no connection: which documents an
//! owner has here, what is in them, and merging one into another owner's.
//! For an app that brings copies from an earlier place over. Nothing here
//! removes anything, or changes what it reads from.

use drive_proto::DocId;
use loro::{ExportMode, LoroDoc};

use crate::{Owner, platform};

/// The copies of `owner`, if they have any here; without one, those of an
/// app that keeps one set.
async fn copies(owner: Option<&Owner>) -> Result<Option<platform::Copies>, String> {
    match owner {
        None => Ok(Some(platform::Copies::App)),
        Some(owner) => platform::Copies::existing(owner).await,
    }
}

/// Everybody with copies on this device: for an app that lost, or never had,
/// a note of whose it opened. A place that doesn't say whose it is, or can't
/// be read, is left out (and left alone). Empty where that can't be asked (a
/// browser that doesn't list its databases).
pub async fn owners() -> Vec<Owner> {
    let mut owners = platform::owners().await;
    owners.sort();
    owners
}

/// The documents with a copy here.
///
/// # Errors
///
/// When the place is marked as somebody else's, or can't be read: only a
/// place that is not there has none.
pub async fn ids(owner: Option<&Owner>) -> Result<Vec<DocId>, String> {
    match copies(owner).await? {
        Some(copies) => platform::list_docs(&copies).await,
        None => Ok(Vec::new()),
    }
}

/// The copy of `id`, everything saved so far included. `None`: there is none
/// (a copy of a registry that was only shown to an outsider is none of
/// theirs, either).
///
/// # Errors
///
/// When there is one and it can't be read whole.
pub async fn read(owner: Option<&Owner>, id: &str) -> Result<Option<LoroDoc>, String> {
    let Some(copies) = copies(owner).await? else {
        return Ok(None);
    };
    match platform::load_saved(&copies, id).await? {
        Some(pieces) if !only_shown(id, &pieces) => whole(id, &pieces).map(Some),
        _ => Ok(None),
    }
}

/// Merge exported Loro bytes into `owner`'s copy of `id`: read, merged and
/// written as one, so two at once both count. For a document no client of
/// theirs has open (one that has saves over this: use
/// [`crate::Drive::import_local`] there).
///
/// # Errors
///
/// When it could not be read, merged or written: nothing changed then.
pub async fn add(owner: &Owner, id: &str, bytes: &[u8]) -> Result<(), String> {
    let copies = platform::Copies::of(owner)?;
    let (name, bytes) = (id.to_string(), bytes.to_vec());
    let merge = move |old: Option<Vec<Vec<u8>>>| {
        if only_shown(&name, std::slice::from_ref(&bytes)) {
            return Err(SHOWN.into());
        }
        merged(&name, old, &bytes)
    };
    platform::change_doc(&copies, id, merge).await
}

const SHOWN: &str = "this was only shown here, and is nobody's copy";

/// Whether `ours` is to be merged with the copy `old`: `false` when that
/// one was only shown here, for it counts as none.
///
/// # Errors
///
/// When `ours` was only shown here and the copy was not.
pub(crate) fn goes_into(id: &str, old: &[Vec<u8>], ours: &[u8]) -> Result<bool, String> {
    if old.is_empty() || only_shown(id, old) {
        return Ok(false);
    }
    if only_shown(id, &[ours.to_vec()]) {
        return Err(SHOWN.into());
    }
    Ok(true)
}

/// The copy `old` with `ours` in it, whole.
pub(crate) fn merged(id: &str, old: Option<Vec<Vec<u8>>>, ours: &[u8]) -> Result<Vec<u8>, String> {
    let old = old.unwrap_or_default();
    let old: &[Vec<u8>] = if goes_into(id, &old, ours)? {
        &old
    } else {
        &[]
    };
    let doc = whole(id, old)?;
    doc.import(ours).map_err(|e| e.to_string())?;
    doc.export(ExportMode::Snapshot).map_err(|e| e.to_string())
}

/// The document `pieces` are: a snapshot, and the changes after it.
fn whole(id: &str, pieces: &[Vec<u8>]) -> Result<LoroDoc, String> {
    let doc = LoroDoc::new();
    for piece in pieces {
        doc.import(piece)
            .map_err(|e| format!("the copy of {id} can't be read: {e}"))?;
    }
    Ok(doc)
}

/// Whether these are a space's registry as it was shown to somebody outside
/// it: not to be read, or sent, as the registry itself.
pub(crate) fn only_shown(id: &str, pieces: &[Vec<u8>]) -> bool {
    is_registry(id)
        && pieces.iter().any(|piece| {
            LoroDoc::decode_import_blob_meta(piece, true)
                .is_ok_and(|meta| meta.partial_end_vv.contains_key(&drive_proto::OUTSIDE))
        })
}

/// Whether `id` is a space's registry, the one document an outsider is
/// shown a part of.
pub(crate) fn is_registry(id: &str) -> bool {
    id.ends_with("/drive:space")
}
