//! Whether a working copy's files really have a second copy: each synced
//! file's bytes are at a storage or the node, or wait in the upload queue.
//! A file whose bytes are in neither place reads as synced everywhere while
//! no other computer can open it, so each pass looks and queues it.

use drive_files::space;

use super::Pass;
use crate::agent::Agent;
use crate::pending::InPlace;

impl Agent {
    /// Queue what is synced, still on disk as it was, and nowhere else; and
    /// let go of what waited to be sent from a file this pass found gone.
    pub(super) async fn queue_unsent(&self, p: &mut Pass<'_>) {
        for item in self.pending.list() {
            if let Some(file) = item.in_place.filter(|f| f.path.starts_with(p.folder))
                && !file.is_there()
            {
                self.pending.let_go(&item.hash, &file);
            }
        }
        let files: Vec<(String, InPlace)> = p
            .last
            .files
            .iter()
            // A page's text travels in its document.
            .filter(|(_, s)| !s.hash.is_empty() && s.page_at.is_empty())
            .map(|(rel, s)| {
                let file = InPlace {
                    path: p.folder.join(rel),
                    size: s.size,
                    mtime: s.mtime,
                };
                (s.hash.clone(), file)
            })
            .collect();
        let doc = self.space.clone();
        let nowhere = tokio::task::spawn_blocking(move || {
            files
                .into_iter()
                .filter(|(hash, _)| !is_stored(&doc, hash))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (hash, file) in nowhere {
            if self.pending.has(&hash) || !file.is_there() {
                continue;
            }
            if let Err(e) = self.pending.add_in_place(&hash, file.size, file.clone()) {
                p.done.errors.push(format!("{}: {e}", file.path.display()));
            }
        }
    }
}

/// Whether the node or a storage has the blob.
fn is_stored(doc: &loro::LoroDoc, hash: &str) -> bool {
    space::holders(doc, hash)
        .iter()
        .any(|(_, how)| how == "stored")
}
