//! Backups of every document the node keeps: one compressed file holding
//! each document's latest snapshot, written every day into the data
//! folder's `backups/` (the newest few kept) and, when a backup storage is
//! configured (the R2 bucket, Starcommand), there too. File indexes are not
//! in it: the computers publish them again. Blobs are not either: they are
//! content kept by the computers and storages that hold it.
//!
//! Format: `DRIVEBK1`, then per document a u32 id length, the id, a u64
//! snapshot length and the snapshot; all of it zstd-compressed.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use drive_files::storage::StorageConfig;

use crate::store::Store;

const MAGIC: &[u8] = b"DRIVEBK1";

/// How often a backup is made.
const EVERY: Duration = Duration::from_secs(24 * 3600);

/// Every document's snapshot, in one compressed file's bytes.
pub struct Archive {
    pub packed: Vec<u8>,
    pub docs: usize,
    /// The documents whose stored snapshot does not import. They are in it
    /// as they are; an older backup may have a good one.
    pub unreadable: Vec<String>,
}

pub async fn archive(store: &Store) -> Result<Archive, String> {
    let mut raw = MAGIC.to_vec();
    let ids = store.list().await.map_err(|e| e.to_string())?;
    let mut docs = 0;
    let mut unreadable = Vec::new();
    for (id, _) in ids.iter() {
        let Some(snap) = store.load(id).await.map_err(|e| e.to_string())? else {
            continue;
        };
        if !imports(&snap) {
            unreadable.push(id.clone());
        }
        raw.extend_from_slice(&(id.len() as u32).to_le_bytes());
        raw.extend_from_slice(id.as_bytes());
        raw.extend_from_slice(&(snap.len() as u64).to_le_bytes());
        raw.extend_from_slice(&snap);
        docs += 1;
    }
    let packed = zstd::encode_all(raw.as_slice(), 9).map_err(|e| e.to_string())?;
    Ok(Archive {
        packed,
        docs,
        unreadable,
    })
}

/// Whether a snapshot is a document. (An empty one is a document nobody
/// wrote in.)
fn imports(snap: &[u8]) -> bool {
    snap.is_empty() || loro::LoroDoc::new().import(snap).is_ok()
}

/// The documents in a backup file's bytes.
pub fn unpack(packed: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let raw = zstd::decode_all(packed).map_err(|e| format!("not a backup: {e}"))?;
    let mut rest = raw.strip_prefix(MAGIC).ok_or("not a Drive backup")?;
    let mut out = Vec::new();
    let take = |r: &mut &[u8], n: usize| -> Result<Vec<u8>, String> {
        if r.len() < n {
            return Err("the backup is cut short".into());
        }
        let (a, b) = r.split_at(n);
        *r = b;
        Ok(a.to_vec())
    };
    while !rest.is_empty() {
        let len =
            u32::from_le_bytes(take(&mut rest, 4)?.try_into().map_err(|_| "bad length")?) as usize;
        let id =
            String::from_utf8(take(&mut rest, len)?).map_err(|_| "a document id is not text")?;
        let len =
            u64::from_le_bytes(take(&mut rest, 8)?.try_into().map_err(|_| "bad length")?) as usize;
        out.push((id, take(&mut rest, len)?));
    }
    Ok(out)
}

/// Merge a backup's documents into the store (nothing newer is lost:
/// snapshots merge, they do not replace). A stored one that does not import
/// (the node opens no room for it) is kept as a file in `aside`, and the
/// backup's takes its place. One that does not import in the backup is left
/// out, and so changes nothing in the store. Returns how many were restored
/// and the ids of those left out.
pub async fn restore(
    store: &Store,
    packed: &[u8],
    aside: &Path,
) -> Result<(usize, Vec<String>), String> {
    let docs = unpack(packed)?;
    let mut unreadable = Vec::new();
    for (id, snap) in &docs {
        if !imports(snap) {
            tracing::error!(doc.id = %id, "this backup's copy of a document cannot be read: left out; an older backup may have a good one");
            unreadable.push(id.clone());
            continue;
        }
        if snap.is_empty() {
            continue;
        }
        let mut doc = loro::LoroDoc::new();
        if let Some(have) = store.load(id).await.map_err(|e| e.to_string())?
            && let Err(why) = doc.import(&have)
        {
            let file = aside.join(format!("{}.loro", drive_files::hash::of_bytes(&have)));
            std::fs::create_dir_all(aside).map_err(|e| e.to_string())?;
            crate::write_atomic(&file, &have).map_err(|e| e.to_string())?;
            tracing::warn!(doc.id = %id, error = %why, kept.file = %file.display(), "a stored document could not be read: the backup's takes its place");
            doc = loro::LoroDoc::new();
        }
        doc.import(snap).map_err(|e| format!("{id}: {e}"))?;
        let merged = doc
            .export(loro::ExportMode::Snapshot)
            .map_err(|e| e.to_string())?;
        store.save(id, merged).await.map_err(|e| e.to_string())?;
    }
    Ok((docs.len() - unreadable.len(), unreadable))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// What the name of a backup ends in when some document in it cannot be
/// read.
const PARTIAL: &str = "-partial.drvbk";

/// Write one backup now: into `dir` (keeping the newest `keep`, and the
/// newest in which every document can be read, however old) and into the
/// backup storage if there is one. Returns the file written.
pub async fn write(
    store: &Store,
    dir: &Path,
    keep: usize,
    to: Option<&StorageConfig>,
) -> Result<PathBuf, String> {
    let Archive {
        packed,
        docs,
        unreadable,
    } = archive(store).await?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let end = if unreadable.is_empty() {
        ".drvbk"
    } else {
        tracing::error!(backup.unreadable = ?unreadable, "documents of this node cannot be read: the last backup with good ones is kept; `drive-node restore` brings them back");
        PARTIAL
    };
    let name = format!("drive-{}{end}", now_secs());
    let path = dir.join(&name);
    crate::write_atomic(&path, &packed).map_err(|e| e.to_string())?;
    let mut all: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "drvbk"))
        .collect();
    // One named for a time yet to come was made while the clock was wrong:
    // those go first, never this one or a true one before it.
    all.sort_by(|a, b| (*a <= path, a).cmp(&(*b <= path, b)));
    let is_partial = |p: &PathBuf| p.to_string_lossy().ends_with(PARTIAL);
    let whole = all.iter().rposition(|p| !is_partial(p));
    let old = all.len().saturating_sub(keep);
    for (_, gone) in all
        .iter()
        .enumerate()
        .take(old)
        .filter(|(i, _)| Some(*i) != whole)
    {
        let _ = std::fs::remove_file(gone);
    }
    if let Some(cfg) = to {
        let op = cfg.operator().map_err(|e| e.to_string())?;
        op.write(&format!("backups/{name}"), packed.clone())
            .await
            .map_err(|e| format!("the backup storage: {e}"))?;
    }
    tracing::info!(backup.file = %name, backup.docs = docs, backup.bytes = packed.len(), backup.remote = to.is_some(), "backed up every document");
    Ok(path)
}

/// When each backup in a folder was made.
fn made_in(dir: &Path) -> impl Iterator<Item = SystemTime> {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.metadata().ok()?.modified().ok())
}

/// Whether no backup was made in the last day. One dated after `now` was
/// made while the clock was wrong: it is not a recent one.
fn due(mut made: impl Iterator<Item = SystemTime>, now: SystemTime) -> bool {
    !made.any(|t| now.duration_since(t).is_ok_and(|age| age <= EVERY))
}

/// Back up once a day (and at start, when the newest backup is older).
pub async fn daily(
    store: std::sync::Arc<crate::rooms::Rooms>,
    dir: PathBuf,
    to: Option<StorageConfig>,
) {
    loop {
        if due(made_in(&dir), SystemTime::now()) {
            store.flush_now().await;
            if let Err(e) = write(&store.store, &dir, 14, to.as_ref()).await {
                tracing::warn!(error = %e, "a backup failed");
            }
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[test]
    fn a_backup_from_the_future_does_not_stop_the_daily_ones() {
        let now = SystemTime::now();
        let year = EVERY * 365;
        let is_due = |made: &[SystemTime]| due(made.iter().copied(), now);
        assert!(is_due(&[]));
        assert!(!is_due(&[now - HOUR]));
        assert!(is_due(&[now - 25 * HOUR]));
        assert!(is_due(&[now + year]));
        assert!(!is_due(&[now + year, now - HOUR]), "one a day, not more");
    }

    #[tokio::test]
    async fn backups_from_the_future_go_before_the_true_ones() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let ahead = now_secs() + 365 * 24 * 3600;
        for i in 0..3 {
            std::fs::write(backups.join(format!("drive-{}.drvbk", ahead + i)), "x").unwrap();
        }
        let yesterday = backups.join(format!("drive-{}.drvbk", now_secs() - 24 * 3600));
        std::fs::write(&yesterday, "x").unwrap();
        let written = write(&store, &backups, 3, None).await.unwrap();
        assert!(written.exists() && yesterday.exists());
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn a_document_that_cannot_be_read_is_restored_from_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
        let doc = loro::LoroDoc::new();
        doc.get_map("m").insert("k", "v").unwrap();
        doc.commit();
        let good = doc.export(loro::ExportMode::Snapshot).unwrap();
        store.save("org/notes:a", good).await.unwrap();
        let packed = archive(&store).await.unwrap().packed;
        let broken = b"not a snapshot".to_vec();
        store.save("org/notes:a", broken.clone()).await.unwrap();

        let aside = dir.path().join("unreadable");
        let done = restore(&store, &packed, &aside).await.unwrap();
        assert_eq!(done, (1, Vec::new()));
        let back = loro::LoroDoc::new();
        back.import(&store.load("org/notes:a").await.unwrap().unwrap())
            .unwrap();
        assert_eq!(back.get_deep_value(), doc.get_deep_value());
        let kept = aside.join(format!("{}.loro", drive_files::hash::of_bytes(&broken)));
        assert_eq!(std::fs::read(kept).unwrap(), broken);
    }

    /// One damaged document is in every backup from then on: the others are
    /// still restored from those, and the last backup with a good copy of it
    /// is not thrown away for being old.
    #[tokio::test]
    async fn a_damaged_document_costs_neither_the_others_nor_its_last_good_backup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
        let backups = dir.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        let snapshot = |text: &str| {
            let doc = loro::LoroDoc::new();
            doc.get_map("m").insert("k", text).unwrap();
            doc.commit();
            doc.export(loro::ExportMode::Snapshot).unwrap()
        };
        for id in ["org/a", "org/b", "org/c"] {
            store.save(id, snapshot(id)).await.unwrap();
        }
        let whole = write(&store, &backups, 2, None).await.unwrap();
        store.save("org/b", b"damaged".to_vec()).await.unwrap();
        // Days later (backups are named by the second).
        let day = |n: u64| backups.join(format!("drive-{}{PARTIAL}", now_secs() - n));
        let old = backups.join("drive-1000.drvbk");
        std::fs::rename(&whole, &old).unwrap();
        for n in [3, 2, 1] {
            std::fs::write(day(n), "x").unwrap();
        }
        let partial = write(&store, &backups, 2, None).await.unwrap();
        assert!(old.exists(), "the last good one stays");
        assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 3);

        // A new computer, the newest backup, then the older one.
        let new = Store::open(&dir.path().join("new.db")).await.unwrap();
        let aside = dir.path().join("unreadable");
        let packed = std::fs::read(partial).unwrap();
        let done = restore(&new, &packed, &aside).await.unwrap();
        assert_eq!(done, (2, vec!["org/b".to_string()]));
        assert!(new.load("org/c").await.unwrap().is_some());
        let packed = std::fs::read(old).unwrap();
        assert_eq!(restore(&new, &packed, &aside).await.unwrap(), (3, vec![]));
    }
}
