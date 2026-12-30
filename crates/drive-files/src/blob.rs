//! Blobs: bytes named by their BLAKE3 hash, in any storage OpenDAL can
//! reach (`blobs/ab/cd/<hash>`). The same bytes are one blob, wherever
//! they come from; reading checks the hash, so no storage is trusted.

use opendal::Operator;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("storage: {0}")]
    Storage(#[from] opendal::Error),
    #[error("blob {0} did not match its hash")]
    Corrupt(String),
    #[error("not a blob hash: {0}")]
    BadHash(String),
    #[error("the disk is nearly full: no more blobs are kept")]
    Full,
}

pub fn valid_hash(h: &str) -> bool {
    h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Where a blob lives in a storage.
pub fn key(hash: &str) -> String {
    format!("blobs/{}/{}/{}", &hash[..2], &hash[2..4], hash)
}

/// Where a blob is while it is written: apart from the blobs, so what a
/// crash leaves half-written is never taken for one.
fn tmp_key(hash: &str) -> String {
    format!("tmp/{hash}.{}", crate::space::new_id())
}

/// One storage, holding blobs.
#[derive(Clone, Debug)]
pub struct BlobStore {
    op: Operator,
    /// See [`BlobStore::keeping_room`].
    room: Option<Room>,
}

/// The disk whose room is kept, and how much of its total.
#[derive(Clone, Debug)]
struct Room {
    dir: std::sync::Arc<std::path::Path>,
    floor: fn(u64) -> u64,
}

impl BlobStore {
    pub fn new(op: Operator) -> BlobStore {
        BlobStore { op, room: None }
    }

    /// Keep no new blob (`Error::Full`) while the disk holding `dir` is
    /// nearly full ([`crate::room::short`]): what is beside the blobs there
    /// (databases, documents) must still be written.
    pub fn keeping_room(self, dir: &std::path::Path) -> BlobStore {
        self.keeping(dir, crate::room::floor)
    }

    fn keeping(mut self, dir: &std::path::Path, floor: fn(u64) -> u64) -> BlobStore {
        self.room = Some(Room {
            dir: dir.into(),
            floor,
        });
        self
    }

    /// Refused while there is no room for more ([`BlobStore::keeping_room`]).
    pub fn check_room(&self) -> Result<(), Error> {
        match &self.room {
            Some(r) if crate::room::below(&r.dir, r.floor).is_some() => Err(Error::Full),
            _ => Ok(()),
        }
    }

    pub async fn has(&self, hash: &str) -> Result<bool, Error> {
        Ok(self.size(hash).await?.is_some())
    }

    /// Keep these bytes; returns their hash. Already there: nothing written.
    pub async fn put(&self, bytes: Vec<u8>) -> Result<String, Error> {
        let hash = crate::hash::of_bytes(&bytes);
        self.keep(&hash, bytes).await?;
        Ok(hash)
    }

    /// Keep bytes that should have this hash; refuse them if they do not.
    pub async fn put_checked(&self, hash: &str, bytes: Vec<u8>) -> Result<(), Error> {
        if !valid_hash(hash) {
            return Err(Error::BadHash(hash.into()));
        }
        if crate::hash::of_bytes(&bytes) != hash {
            return Err(Error::Corrupt(hash.into()));
        }
        self.keep(hash, bytes).await
    }

    /// Keep bytes whose hash this is, unless they are there already. A file
    /// of another length is not them (a crash cut it short): replaced.
    async fn keep(&self, hash: &str, bytes: Vec<u8>) -> Result<(), Error> {
        if self.size(hash).await? == Some(bytes.len() as u64) {
            return Ok(());
        }
        self.check_room()?;
        if !self.renames() {
            // A bucket, or memory: what is put there is there whole.
            self.op.write(&key(hash), bytes).await?;
            return Ok(());
        }
        let tmp = tmp_key(hash);
        let kept = match self.op.write(&tmp, bytes).await {
            Ok(_) => self.settle(&tmp, hash).await,
            Err(e) => Err(e.into()),
        };
        let _ = self.op.delete(&tmp).await;
        kept
    }

    fn renames(&self) -> bool {
        self.op.info().capability().rename
    }

    /// Give what was written at `tmp` the blob's own name, over anything
    /// there. Once this returns the blob outlives a power cut: a device may
    /// let its own copy go on that word. `tmp` is the caller's to delete.
    async fn settle(&self, tmp: &str, hash: &str) -> Result<(), Error> {
        let key = key(hash);
        if !self.renames() {
            self.op.copy(tmp, &key).await?;
        } else if self.op.rename(tmp, &key).await.is_err() {
            // On another disk (a pool of disks): a copy takes a while, so
            // it too gets the blob's name only once it is whole.
            let beside = format!("{key}.{}", crate::space::new_id());
            if let Err(e) = self.copy_and_rename(tmp, &beside, &key).await {
                let _ = self.op.delete(&beside).await;
                return Err(e);
            }
        }
        self.sync(&key).await;
        Ok(())
    }

    /// `tmp` to `key` by a copy at `beside`, which the disk has whole before
    /// it gets the name: what is copied is not synced as it is written, and
    /// a disk that then cannot take it says so only here.
    async fn copy_and_rename(&self, tmp: &str, beside: &str, key: &str) -> Result<(), Error> {
        self.op.copy(tmp, beside).await?;
        if let Some(file) = self.on_this_machine(beside) {
            let synced = tokio::task::spawn_blocking(move || {
                let file = std::fs::OpenOptions::new().write(true).open(&file)?;
                file.sync_all()
            });
            let synced = synced
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e)));
            synced.map_err(|e| {
                let why = "the copy did not reach the disk";
                opendal::Error::new(opendal::ErrorKind::Unexpected, why).set_source(e)
            })?;
        }
        self.op.rename(beside, key).await?;
        Ok(())
    }

    /// Where a key is as a file, for a store that is a folder here.
    fn on_this_machine(&self, key: &str) -> Option<std::path::PathBuf> {
        let info = self.op.info();
        (info.scheme() == "fs").then(|| std::path::Path::new(&info.root()).join(key))
    }

    /// Remove what crashes left half-written, once it is older than `age`
    /// (another process may be writing here now). Nothing else ever does.
    pub async fn sweep_unfinished(&self, age: std::time::Duration) {
        let Some(tmp) = self.on_this_machine("tmp") else {
            return;
        };
        let swept = tokio::task::spawn_blocking(move || {
            let Ok(entries) = std::fs::read_dir(tmp) else {
                return;
            };
            for e in entries.flatten() {
                let written = e.metadata().and_then(|m| m.modified()).ok();
                // (A date to come says nothing about its age.)
                if written
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|old| old > age)
                {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        });
        let _ = swept.await;
    }

    /// Have the disk hold a file and its name. Only for a folder of this
    /// machine: any other storage answers for what it took.
    async fn sync(&self, key: &str) {
        if let Some(file) = self.on_this_machine(key) {
            let _ = tokio::task::spawn_blocking(move || sync_with_folders(&file)).await;
        }
    }

    /// A blob's bytes, checked against its hash.
    pub async fn get(&self, hash: &str) -> Result<Vec<u8>, Error> {
        if !valid_hash(hash) {
            return Err(Error::BadHash(hash.into()));
        }
        let bytes = self.op.read(&key(hash)).await?.to_vec();
        if crate::hash::of_bytes(&bytes) != hash {
            return Err(Error::Corrupt(hash.into()));
        }
        Ok(bytes)
    }

    /// Write a blob as its bytes arrive (a file fetched from a device):
    /// into a temporary key first, renamed to the blob's own only once the
    /// bytes match the hash, so a blob is never there half-written.
    pub async fn writer(&self, hash: &str) -> Result<BlobWriter, Error> {
        if !valid_hash(hash) {
            return Err(Error::BadHash(hash.into()));
        }
        self.check_room()?;
        let tmp = tmp_key(hash);
        let w = self.op.writer(&tmp).await?;
        Ok(BlobWriter {
            store: self.clone(),
            w,
            tmp,
            hash: hash.into(),
            hasher: blake3::Hasher::new(),
            len: 0,
        })
    }

    /// A blob's size, if this store has it. An empty file under the hash of
    /// some bytes is what a crash left, not the blob: not there.
    pub async fn size(&self, hash: &str) -> Result<Option<u64>, Error> {
        if !valid_hash(hash) {
            return Err(Error::BadHash(hash.into()));
        }
        match self.op.stat(&key(hash)).await {
            Ok(m) => Ok(Some(m.content_length())
                .filter(|len| *len > 0 || hash == crate::hash::of_bytes(b""))),
            Err(e) if e.kind() == opendal::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Bytes `start..end` of a blob as the storage has them. Not checked
    /// against the hash (a range cannot be without the blob's outboard):
    /// for a store whose blobs were checked as they were written (the
    /// node's own), so a player can seek without reading the whole blob.
    pub async fn read_range(
        &self,
        hash: &str,
        start: u64,
        end: u64,
    ) -> Result<bytes::Bytes, Error> {
        if !valid_hash(hash) {
            return Err(Error::BadHash(hash.into()));
        }
        Ok(self
            .op
            .read_with(&key(hash))
            .range(start..end)
            .await?
            .to_bytes())
    }

    pub async fn delete(&self, hash: &str) -> Result<(), Error> {
        if !valid_hash(hash) {
            return Err(Error::BadHash(hash.into()));
        }
        Ok(self.op.delete(&key(hash)).await?)
    }

    /// Every blob hash this storage holds.
    pub async fn list(&self) -> Result<Vec<String>, Error> {
        let entries = self.op.list_with("blobs/").recursive(true).await?;
        let mut hashes = Vec::with_capacity(entries.len());
        for e in entries {
            let hash = e.name();
            if !valid_hash(hash) {
                continue;
            }
            // No length: an empty file, or a storage that lists without.
            if e.metadata().content_length() > 0 || self.has(hash).await? {
                hashes.push(hash.to_string());
            }
        }
        Ok(hashes)
    }
}

/// Sync a blob's file and the folders its name is in (`cd`, `ab`, `blobs`
/// and the store's own), as each may be new. A failure is let go: not every
/// file system syncs a folder, and the bytes were synced before the file got
/// this name.
fn sync_with_folders(file: &std::path::Path) {
    for path in file.ancestors().take(5) {
        if let Ok(f) = std::fs::File::open(path) {
            let _ = f.sync_all();
        }
    }
}

/// A blob being written ([`BlobStore::writer`]).
pub struct BlobWriter {
    store: BlobStore,
    w: opendal::Writer,
    tmp: String,
    hash: String,
    hasher: blake3::Hasher,
    /// Bytes written so far.
    len: u64,
}

impl BlobWriter {
    pub async fn write(&mut self, bytes: bytes::Bytes) -> Result<(), Error> {
        self.hasher.update(&bytes);
        self.len += bytes.len() as u64;
        self.w.write(bytes).await?;
        Ok(())
    }

    /// Keep it, if the bytes written are the blob's.
    pub async fn finish(mut self) -> Result<(), Error> {
        let kept = self.settle().await;
        let _ = self.store.op.delete(&self.tmp).await;
        kept
    }

    async fn settle(&mut self) -> Result<(), Error> {
        self.w.close().await?;
        if self.hasher.finalize().to_hex().as_str() != self.hash {
            return Err(Error::Corrupt(self.hash.clone()));
        }
        if self.store.size(&self.hash).await? == Some(self.len) {
            return Ok(());
        }
        self.store.settle(&self.tmp, &self.hash).await
    }

    /// Drop what was written (the bytes stopped coming).
    pub async fn abandon(mut self) {
        let _ = self.w.abort().await;
        let _ = self.store.op.delete(&self.tmp).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blobs_round_trip_and_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op.clone());
        let h = s.put(b"a stem".to_vec()).await.unwrap();
        assert!(s.has(&h).await.unwrap());
        assert_eq!(s.get(&h).await.unwrap(), b"a stem");
        assert_eq!(s.list().await.unwrap(), vec![h.clone()]);
        // Bytes changed behind its back are refused.
        op.write(&key(&h), b"tampered".to_vec()).await.unwrap();
        assert!(matches!(s.get(&h).await, Err(Error::Corrupt(_))));
        assert!(matches!(
            s.put_checked(&h, b"wrong".to_vec()).await,
            Err(Error::Corrupt(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_blob_is_kept_past_the_disks_floor() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let roomy = BlobStore::new(op).keeping(dir.path(), |_| 0);
        let h = roomy.put(b"here before".to_vec()).await.unwrap();
        let full = roomy.keeping(dir.path(), |_| u64::MAX);
        let new = crate::hash::of_bytes(b"new");
        assert!(matches!(full.put(b"new".to_vec()).await, Err(Error::Full)));
        assert!(matches!(
            full.put_checked(&new, b"new".to_vec()).await,
            Err(Error::Full)
        ));
        assert!(matches!(full.writer(&new).await, Err(Error::Full)));
        // What is there is still read, taken again as kept, and let go.
        assert_eq!(full.get(&h).await.unwrap(), b"here before");
        assert_eq!(full.put(b"here before".to_vec()).await.unwrap(), h);
        full.delete(&h).await.unwrap();
        assert!(full.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn blobs_written_as_they_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op);
        let bytes = b"a long take".to_vec();
        let h = crate::hash::of_bytes(&bytes);
        let mut w = s.writer(&h).await.unwrap();
        w.write(bytes[..4].to_vec().into()).await.unwrap();
        w.write(bytes[4..].to_vec().into()).await.unwrap();
        w.finish().await.unwrap();
        assert_eq!(s.get(&h).await.unwrap(), bytes);
        // Half a blob is never kept; nor wrong bytes.
        let other = crate::hash::of_bytes(b"other");
        let mut w = s.writer(&other).await.unwrap();
        w.write(b"oth".to_vec().into()).await.unwrap();
        w.abandon().await;
        assert!(!s.has(&other).await.unwrap());
        let mut w = s.writer(&other).await.unwrap();
        w.write(b"nope!".to_vec().into()).await.unwrap();
        assert!(matches!(w.finish().await, Err(Error::Corrupt(_))));
        assert!(!s.has(&other).await.unwrap());
        assert_eq!(s.list().await.unwrap(), vec![h]);
    }

    /// A crash while a blob was written straight to its name left the first
    /// bytes of it there; the same bytes sent again must not be thrown away.
    #[tokio::test]
    async fn a_blob_cut_short_is_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op.clone());
        let bytes = b"a long take".to_vec();
        let h = crate::hash::of_bytes(&bytes);
        for left in [b"a lo".as_slice(), b""] {
            let cut = async || op.write(&key(&h), left.to_vec()).await.unwrap();
            cut().await;
            assert_eq!(s.put(bytes.clone()).await.unwrap(), h);
            assert_eq!(s.get(&h).await.unwrap(), bytes);
            cut().await;
            s.put_checked(&h, bytes.clone()).await.unwrap();
            assert_eq!(s.get(&h).await.unwrap(), bytes);
            cut().await;
            let mut w = s.writer(&h).await.unwrap();
            w.write(bytes.clone().into()).await.unwrap();
            w.finish().await.unwrap();
            assert_eq!(s.get(&h).await.unwrap(), bytes);
        }
        assert_eq!(files_in(&dir.path().join("tmp")), 0);
    }

    #[tokio::test]
    async fn an_empty_file_is_only_the_blob_of_no_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op.clone());
        let h = crate::hash::of_bytes(b"a long take");
        op.write(&key(&h), Vec::<u8>::new()).await.unwrap();
        assert!(!s.has(&h).await.unwrap());
        assert_eq!(s.size(&h).await.unwrap(), None);
        assert!(s.list().await.unwrap().is_empty());
        let none = s.put(Vec::new()).await.unwrap();
        assert!(s.has(&none).await.unwrap());
        assert_eq!(s.size(&none).await.unwrap(), Some(0));
        assert_eq!(s.list().await.unwrap(), vec![none]);
    }

    /// What cannot be renamed (a bucket, memory) is put in one go.
    #[tokio::test]
    async fn a_storage_that_cannot_rename_takes_blobs() {
        let op = Operator::new(opendal::services::Memory::default()).unwrap();
        let s = BlobStore::new(op.clone());
        let h = s.put(b"a stem".to_vec()).await.unwrap();
        op.write(&key(&h), b"a s".to_vec()).await.unwrap();
        s.put_checked(&h, b"a stem".to_vec()).await.unwrap();
        assert_eq!(s.get(&h).await.unwrap(), b"a stem");
        assert_eq!(s.list().await.unwrap(), vec![h]);
    }

    fn files_in(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    #[tokio::test]
    async fn ranges_and_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op);
        let h = s.put(b"0123456789".to_vec()).await.unwrap();
        assert_eq!(s.size(&h).await.unwrap(), Some(10));
        assert_eq!(s.size(&"a".repeat(64)).await.unwrap(), None);
        assert_eq!(&s.read_range(&h, 2, 5).await.unwrap()[..], b"234");
    }

    #[tokio::test]
    async fn delete_refuses_what_is_not_a_hash() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op.clone());
        op.write("config.json", b"keep".to_vec()).await.unwrap();
        for bad in ["", "ab", "é", "../../config.json", &"../".repeat(16)] {
            assert!(
                matches!(s.delete(bad).await, Err(Error::BadHash(_))),
                "{bad}"
            );
        }
        assert!(op.exists("config.json").await.unwrap());
        let h = s.put(b"gone".to_vec()).await.unwrap();
        s.delete(&h).await.unwrap();
        assert!(!s.has(&h).await.unwrap());
    }

    /// What a store on a pool of disks does when the plain rename is refused.
    #[tokio::test]
    async fn a_blob_copied_from_another_disk_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op.clone());
        let h = crate::hash::of_bytes(b"a stem");
        op.write("tmp/x", b"a stem".to_vec()).await.unwrap();
        let beside = format!("{}.beside", key(&h));
        s.copy_and_rename("tmp/x", &beside, &key(&h)).await.unwrap();
        assert_eq!(s.get(&h).await.unwrap(), b"a stem");
        assert!(op.stat(&beside).await.is_err());
    }

    #[tokio::test]
    async fn what_a_crash_left_half_written_goes_after_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let op =
            Operator::new(opendal::services::Fs::default().root(&dir.path().to_string_lossy()))
                .unwrap();
        let s = BlobStore::new(op.clone());
        let day = std::time::Duration::from_secs(24 * 3600);
        let h = s.put(b"a stem".to_vec()).await.unwrap();
        op.write("tmp/left", b"half".to_vec()).await.unwrap();
        op.write("tmp/now", b"half".to_vec()).await.unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.path().join("tmp/left"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - 2 * day)
            .unwrap();
        s.sweep_unfinished(day).await;
        assert!(op.stat("tmp/left").await.is_err());
        assert!(op.stat("tmp/now").await.is_ok(), "somebody writes it");
        assert!(s.has(&h).await.unwrap());
    }
}
