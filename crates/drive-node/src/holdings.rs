//! What a space says this node has, against what it has. A device that sent
//! a blob here marks it in the registry (`holdings`: `node` → `stored`), and
//! by that mark nobody sends it again. A blob lost since then (the disk
//! replaced, a file gone bad) would count as kept for good: soon after the
//! start and once a day, the marks of blobs that are not here are taken
//! back.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use drive_files::blob::BlobStore;
use drive_files::space;
use loro::LoroDoc;

use crate::rooms::Rooms;

/// The node's name in a space's holdings.
const NODE: &str = "node";

/// How long the first check leaves the node to start.
const FIRST: Duration = Duration::from_secs(120);
const EVERY: Duration = Duration::from_secs(24 * 3600);

/// How many marks go in one edit: the registry waits for each.
const AT_ONCE: usize = 1000;

pub async fn daily(rooms: Arc<Rooms>, blobs: BlobStore) {
    tokio::time::sleep(FIRST).await;
    loop {
        if let Err(e) = check(&rooms, &blobs).await {
            tracing::warn!(error = %e, "the blobs this node should have were not checked");
        }
        tokio::time::sleep(EVERY).await;
    }
}

/// Take back the marks of blobs that are not here, in every space. The
/// store is listed once, after the marks are read: a blob marked by then
/// was here by then. When most are not here that is another folder than the
/// one they went to (a disk not mounted): no mark is taken back, as nothing
/// would put them there again.
async fn check(rooms: &Rooms, blobs: &BlobStore) -> Result<(), String> {
    let mut marks = Vec::new();
    for doc in rooms.store.ids().await.map_err(|e| e.to_string())? {
        if doc.ends_with("/drive:space") {
            let hashes = marked(rooms, &doc).await;
            marks.push((doc, hashes));
        }
    }
    if marks.iter().all(|(_, hashes)| hashes.is_empty()) {
        return Ok(());
    }
    let here: HashSet<String> = blobs
        .list()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .collect();
    let all: HashSet<&String> = marks.iter().flat_map(|(_, hashes)| hashes).collect();
    let lost = all.iter().filter(|h| !here.contains(**h)).count();
    if here.is_empty() || lost * 2 > all.len() {
        return Err(format!(
            "{lost} of the {} blobs said to be here are not: is the blob folder's disk mounted?",
            all.len()
        ));
    }
    for (doc, mut hashes) in marks {
        hashes.retain(|h| !here.contains(h));
        take_back(rooms, blobs, &doc, &hashes).await?;
    }
    Ok(())
}

/// The blobs a space says this node has. None when another server has some
/// too: then nobody can tell whose marks they are.
async fn marked(rooms: &Rooms, doc: &str) -> Vec<String> {
    let hashes = rooms
        .read(doc, |d| {
            (!another_server(d, rooms)).then(|| space::held_by(d, NODE))
        })
        .await;
    if hashes.is_none() {
        tracing::info!(doc.id = %doc, "another server has blobs of this space: what this one has is not checked");
    }
    hashes.unwrap_or_default()
}

/// Whether a server besides this one keeps blobs of a space: each is `node`
/// in its holdings (docs/p2p.md).
fn another_server(d: &LoroDoc, rooms: &Rooms) -> bool {
    let serving = space::endpoint_capabilities(d)
        .into_values()
        .filter(|caps| caps.iter().any(|c| c == drive_proto::cap::PEER_SYNC))
        .count();
    if rooms.blob_source.get().is_none() {
        return serving > 0;
    }
    // Beside an agent, its own device is one of those that serve; a node
    // with no agent beside it is in the registry only as an endpoint.
    let own = rooms.transfer.get().map(|t| t.id());
    serving > 1
        || space::node_endpoints(d)
            .iter()
            .any(|n| Some(n) != own.as_ref())
}

/// Unmark the blobs of `hashes` that are not here, each asked for once more
/// (it may have come since the store was listed).
async fn take_back(
    rooms: &Rooms,
    blobs: &BlobStore,
    doc: &str,
    hashes: &[String],
) -> Result<(), String> {
    for some in hashes.chunks(AT_ONCE) {
        let mut lost = Vec::with_capacity(some.len());
        for h in some {
            if matches!(blobs.has(h).await, Ok(false)) {
                lost.push(h);
            }
        }
        if lost.is_empty() {
            continue;
        }
        rooms
            .edit(doc, NODE, |d| {
                for h in &lost {
                    let _ = space::set_held(d, NODE, h, None);
                }
            })
            .await
            .map_err(|e| e.to_string())?;
        tracing::warn!(doc.id = %doc, blobs.lost = lost.len(), "blobs said to be on this node are not: whoever has them is to send them again");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REGISTRY: &str = "home/drive:space";

    /// A node with an empty store; its registry says `hashes` are on it.
    async fn node(dir: &std::path::Path, hashes: &[&String]) -> (Rooms, BlobStore) {
        let store = crate::store::Store::open(&dir.join("drive.db"))
            .await
            .unwrap();
        let rooms = Rooms::new(store, crate::auth::Auth::new(None));
        let blobs = drive_files::storage::StorageConfig::Fs {
            root: dir.join("blobs").to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        rooms
            .edit(REGISTRY, "t", |d| {
                for h in hashes {
                    space::set_held(d, NODE, h, Some("stored")).unwrap();
                    space::set_held(d, "pc", h, Some("local")).unwrap();
                }
            })
            .await
            .unwrap();
        // The spaces are those stored.
        rooms.flush_now().await;
        (rooms, blobs)
    }

    async fn on_node(rooms: &Rooms) -> Vec<String> {
        rooms.read(REGISTRY, |d| space::held_by(d, NODE)).await
    }

    #[tokio::test]
    async fn the_marks_of_lost_blobs_are_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let (here, lost) = (
            drive_files::hash::of_bytes(b"a take"),
            drive_files::hash::of_bytes(b"a lost take"),
        );
        let (rooms, blobs) = node(dir.path(), &[&here, &lost]).await;
        blobs.put(b"a take".to_vec()).await.unwrap();
        check(&rooms, &blobs).await.unwrap();
        assert_eq!(on_node(&rooms).await, [here]);
        // Who else has it is not this node's to say.
        let others = rooms.read(REGISTRY, |d| space::holders(d, &lost)).await;
        assert_eq!(others, [("pc".to_string(), "local".to_string())]);
    }

    /// An empty blob folder is a disk that is not mounted, not lost blobs.
    #[tokio::test]
    async fn an_empty_blob_folder_takes_no_mark_back() {
        let dir = tempfile::tempdir().unwrap();
        let hash = drive_files::hash::of_bytes(b"a take");
        let (rooms, blobs) = node(dir.path(), &[&hash]).await;
        assert!(check(&rooms, &blobs).await.is_err());
        std::fs::create_dir_all(dir.path().join("blobs/blobs")).unwrap();
        assert!(check(&rooms, &blobs).await.is_err());
        assert_eq!(on_node(&rooms).await, [hash]);
    }

    /// The disk with the blobs was not there when the node started, and
    /// new ones came since, into the folder it is mounted on.
    #[tokio::test]
    async fn a_few_new_blobs_in_a_mount_point_take_no_mark_back() {
        let dir = tempfile::tempdir().unwrap();
        let of = |i: usize| format!("take {i}").into_bytes();
        let hashes: Vec<String> = (0..9)
            .map(|i| drive_files::hash::of_bytes(&of(i)))
            .collect();
        let (rooms, blobs) = node(dir.path(), &hashes.iter().collect::<Vec<_>>()).await;
        for i in 0..3 {
            blobs.put(of(i)).await.unwrap();
        }
        assert!(check(&rooms, &blobs).await.is_err());
        assert_eq!(on_node(&rooms).await.len(), 9);
    }

    /// Every server is `node` in the holdings: with two, a blob that is not
    /// here may be on the other.
    #[tokio::test]
    async fn marks_that_may_be_another_servers_stay() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = drive_files::hash::of_bytes(b"on the laptop's server");
        let (rooms, blobs) = node(dir.path(), &[&theirs]).await;
        blobs.put(b"a take".to_vec()).await.unwrap();
        rooms
            .edit(REGISTRY, "t", |d| {
                space::set_endpoint(d, "laptop", "e1", "{}").unwrap();
                space::set_capabilities(d, "laptop", &[drive_proto::cap::PEER_SYNC]).unwrap();
            })
            .await
            .unwrap();
        check(&rooms, &blobs).await.unwrap();
        assert_eq!(on_node(&rooms).await, [theirs]);
    }
}
