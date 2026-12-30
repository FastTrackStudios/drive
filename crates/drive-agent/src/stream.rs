//! Moving a whole file's bytes a piece at a time (drive#218): into the
//! cache from a storage or the node, and from a file on disk to the node
//! and this device's storages, so no file is ever held whole in memory
//! however big it is (a 10 GB video took 20 GB before: the download, then
//! a copy of it).

use std::path::{Path, PathBuf};

use drive_files::blob::BlobStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How much is read or written at once.
pub(crate) const PIECE: usize = 4 << 20;

/// A temp file of this write's own beside `dest` (hidden, `.tmp`).
pub(crate) fn tmp_beside(dest: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    dest.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// A file being written and hashed as its pieces arrive.
struct Sink {
    file: tokio::fs::File,
    hasher: blake3::Hasher,
}

impl Sink {
    async fn create(path: &Path) -> Result<Sink, String> {
        let file = tokio::fs::File::create(path)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Sink {
            file,
            hasher: blake3::Hasher::new(),
        })
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.hasher.update(bytes);
        self.file.write_all(bytes).await.map_err(|e| e.to_string())
    }

    /// Done: refused unless what was written has this hash.
    async fn finish(self, hash: &str) -> Result<(), String> {
        if self.done().await? != hash {
            return Err(format!("blob {hash} came back changed"));
        }
        Ok(())
    }

    /// Done: the hash of what was written.
    async fn done(mut self) -> Result<String, String> {
        self.file.flush().await.map_err(|e| e.to_string())?;
        Ok(self.hasher.finalize().to_hex().to_string())
    }
}

/// Object `key` of a storage into `tmp`, a piece at a time; its hash.
/// For a file a location in a storage has, whose hash nobody knows yet.
pub(crate) async fn object_to_file(
    op: &opendal::Operator,
    key: &str,
    tmp: &Path,
) -> Result<String, String> {
    let size = op
        .stat(key)
        .await
        .map_err(|e| format!("{key}: {e}"))?
        .content_length();
    let mut out = Sink::create(tmp).await?;
    let mut pos = 0u64;
    while pos < size {
        let to = (pos + PIECE as u64).min(size);
        let piece = op
            .read_with(key)
            .range(pos..to)
            .await
            .map_err(|e| format!("{key}: {e}"))?
            .to_bytes();
        if piece.is_empty() {
            return Err(format!("{key} got shorter"));
        }
        out.write(&piece).await?;
        pos += piece.len() as u64;
    }
    out.done().await
}

/// Wait until a file just written is on the disk; its length. Before it is
/// renamed over anything: a power cut after the rename could otherwise
/// leave an empty file where a whole one was.
pub(crate) async fn on_disk(file: &Path) -> Result<u64, String> {
    let path = file.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let f = std::fs::File::open(path)?;
        crate::pending::sync_file(&f)?;
        f.metadata().map(|m| m.len())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{}: {e}", file.display()))
}

/// A file on disk into `tmp`, a piece at a time, checked against `hash`
/// (a cached blob into a working copy's folder).
pub(crate) async fn file_to_file(src: &Path, hash: &str, tmp: &Path) -> Result<(), String> {
    let mut f = tokio::fs::File::open(src)
        .await
        .map_err(|e| format!("{}: {e}", src.display()))?;
    let mut out = Sink::create(tmp).await?;
    let mut buf = vec![0u8; PIECE];
    loop {
        let n = f.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out.write(&buf[..n]).await?;
    }
    out.finish(hash).await
}

/// Blob `hash` from `store` into `tmp`, a piece at a time, checked.
pub(crate) async fn store_to_file(store: &BlobStore, hash: &str, tmp: &Path) -> Result<(), String> {
    let size = store
        .size(hash)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no blob {hash} here"))?;
    let mut out = Sink::create(tmp).await?;
    let mut pos = 0u64;
    while pos < size {
        let to = (pos + PIECE as u64).min(size);
        let piece = store
            .read_range(hash, pos, to)
            .await
            .map_err(|e| e.to_string())?;
        if piece.is_empty() {
            return Err(format!("blob {hash} got shorter"));
        }
        out.write(&piece).await?;
        pos += piece.len() as u64;
    }
    out.finish(hash).await
}

/// A `GET`'s body into `tmp` as it arrives, checked against `hash`.
pub(crate) async fn response_to_file(
    mut resp: reqwest::Response,
    hash: &str,
    tmp: &Path,
) -> Result<(), String> {
    let mut out = Sink::create(tmp).await?;
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        out.write(&chunk).await?;
    }
    out.finish(hash).await
}

/// Whether `file` can be the blob `hash`: there, and not the empty file a
/// power cut leaves of one that was being written.
pub(crate) fn is_whole(file: &Path, hash: &str) -> bool {
    std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.len() > 0)
        || (file.is_file() && hash == drive_files::hash::of_bytes(b""))
}

/// Fill `dest` whole or not at all, a power cut included: `fill` writes a
/// temp file beside it, renamed over `dest` only when `fill` succeeded and
/// its bytes are on the disk.
pub(crate) async fn into_place<F, Fut>(dest: &Path, fill: F) -> Result<(), String>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let tmp = tmp_beside(dest);
    let done = async {
        fill(tmp.clone()).await?;
        on_disk(&tmp).await?;
        tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| format!("{}: {e}", dest.display()))?;
        let at = dest.to_path_buf();
        tokio::task::spawn_blocking(move || crate::pending::sync_dir(&at))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{}: {e}", dest.display()))
    }
    .await;
    if done.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    done
}

/// A file's bytes as a request body, read a piece at a time.
pub(crate) fn file_body(file: tokio::fs::File) -> reqwest::Body {
    let s = futures::stream::unfold(Some(file), |file| async move {
        let mut f = file?;
        let mut buf = vec![0u8; PIECE];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), Some(f)))
            }
            // The error ends the body (the request fails); nothing after.
            Err(e) => Some((Err(e), None)),
        }
    });
    reqwest::Body::wrap_stream(s)
}

/// Whether the node already keeps the blob at `url`, all `size` bytes of it:
/// one that a crash there cut short is sent again. Asked before an upload:
/// the same bytes under many paths (dated backup folders) went up once per
/// path.
pub(crate) async fn node_has(http: &reqwest::Client, url: &str, size: u64) -> bool {
    use reqwest::header::{ACCEPT_ENCODING, CONTENT_LENGTH};
    let asked = http.head(url).header(ACCEPT_ENCODING, "identity");
    asked.send().await.is_ok_and(|r| {
        // (The client's own `content_length` is of the empty body.)
        let said = r.headers().get(CONTENT_LENGTH);
        let len = said.and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        r.status().is_success() && len == Some(size)
    })
}

/// `PUT` a file to `url` as it is read; its length said up front.
pub(crate) async fn put_file(
    http: &reqwest::Client,
    url: &str,
    file: &Path,
) -> Result<reqwest::Response, String> {
    let f = tokio::fs::File::open(file)
        .await
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let len = f.metadata().await.map_err(|e| e.to_string())?.len();
    http.put(url)
        .header("content-length", len)
        .body(file_body(f))
        .send()
        .await
        .map_err(|e| e.to_string())
}

/// Keep a file in `store` as blob `hash`, a piece at a time (refused by
/// the store when the bytes are not the hash's). Already there, as long as
/// the file is (a shorter one was cut short by a crash): nothing written.
pub(crate) async fn file_to_store(
    store: &BlobStore,
    hash: &str,
    file: &Path,
) -> Result<(), String> {
    let mut f = tokio::fs::File::open(file)
        .await
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let len = f.metadata().await.map_err(|e| e.to_string())?.len();
    if matches!(store.size(hash).await, Ok(Some(n)) if n == len) {
        return Ok(());
    }
    let mut w = store.writer(hash).await.map_err(|e| e.to_string())?;
    loop {
        let mut buf = vec![0u8; PIECE];
        let n = match f.read(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                w.abandon().await;
                return Err(e.to_string());
            }
        };
        if n == 0 {
            break;
        }
        buf.truncate(n);
        if let Err(e) = w.write(buf.into()).await {
            w.abandon().await;
            return Err(e.to_string());
        }
    }
    w.finish().await.map_err(|e| e.to_string())
}

/// A file's BLAKE3 hash, read off the async workers.
pub(crate) async fn hash_file(file: &Path) -> Result<String, String> {
    let f = file.to_path_buf();
    tokio::task::spawn_blocking(move || drive_files::hash::of_file(&f))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{}: {e}", file.display()))
}

impl crate::agent::Agent {
    /// Blob `hash` into `tmp`, a piece at a time and checked: from the
    /// cache when it is there, else wherever [`Agent::fetch_into`] finds
    /// it. Nothing is added to the cache.
    ///
    /// [`Agent::fetch_into`]: crate::agent::Agent::fetch_into
    pub(crate) async fn blob_into(&self, hash: &str, tmp: &Path) -> Result<(), String> {
        let cached = self.cache_path(hash)?;
        if cached.exists() && file_to_file(&cached, hash, tmp).await.is_ok() {
            return Ok(());
        }
        self.fetch_into(hash, tmp).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> BlobStore {
        let op =
            opendal::Operator::new(opendal::services::Fs::default().root(&dir.to_string_lossy()))
                .unwrap();
        BlobStore::new(op)
    }

    /// Bigger than a few pieces, and not a multiple of one.
    fn big() -> Vec<u8> {
        (0..(PIECE * 3 + 12_345))
            .map(|i| (i * 7 % 251) as u8)
            .collect()
    }

    #[tokio::test]
    async fn a_big_blob_goes_through_a_store_a_piece_at_a_time_and_is_checked() {
        let t = tempfile::tempdir().unwrap();
        let s = store(&t.path().join("store"));
        let bytes = big();
        let h = drive_files::hash::of_bytes(&bytes);
        let src = t.path().join("src.wav");
        std::fs::write(&src, &bytes).unwrap();

        assert_eq!(hash_file(&src).await.unwrap(), h);
        file_to_store(&s, &h, &src).await.unwrap();
        assert!(s.has(&h).await.unwrap());

        let dest = t.path().join("cache").join(&h);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let h1 = h.clone();
        into_place(
            &dest,
            |tmp| async move { store_to_file(&s, &h1, &tmp).await },
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);

        // Bytes that are not the hash's: refused, nothing left behind.
        let s = store(&t.path().join("store"));
        let wrong = "0".repeat(64);
        assert!(file_to_store(&s, &wrong, &src).await.is_err());
        assert!(!s.has(&wrong).await.unwrap());
        let other = t.path().join("cache").join("other");
        let h2 = h.clone();
        let refused = into_place(&other, |tmp| async move {
            let mut out = Sink::create(&tmp).await?;
            out.write(b"not it").await?;
            out.finish(&h2).await
        })
        .await;
        assert!(refused.is_err());
        assert!(!other.exists());
        let left: Vec<_> = std::fs::read_dir(t.path().join("cache"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "only the blob, no temp file: {left:?}");
    }

    /// What a power cut leaves of a file that was being written: there, and
    /// empty.
    #[test]
    fn an_empty_file_is_not_the_blob_it_is_named_after() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("blob");
        let (some, none) = (
            drive_files::hash::of_bytes(b"take"),
            drive_files::hash::of_bytes(b""),
        );
        assert!(!is_whole(&file, &some) && !is_whole(&file, &none));
        std::fs::write(&file, b"").unwrap();
        assert!(!is_whole(&file, &some));
        assert!(is_whole(&file, &none), "a file that is empty");
        std::fs::write(&file, b"take").unwrap();
        assert!(is_whole(&file, &some));
    }

    /// A whole file `PUT` as a stream, and a body read back into a file:
    /// against a small server that keeps what it is sent.
    #[tokio::test]
    async fn a_file_is_put_and_fetched_as_a_stream() {
        use axum::routing::put;
        let t = tempfile::tempdir().unwrap();
        let kept = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
        let k = kept.clone();
        let app = axum::Router::new()
            .route(
                "/b",
                put(
                    move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                        let k = k.clone();
                        async move {
                            let said: usize =
                                headers["content-length"].to_str().unwrap().parse().unwrap();
                            assert_eq!(said, body.len());
                            *k.lock().await = body.to_vec();
                            "ok"
                        }
                    },
                )
                .get({
                    let k = kept.clone();
                    move || {
                        let k = k.clone();
                        async move { k.lock().await.clone() }
                    }
                }),
            )
            // A whole test file in one body (axum's default stops at 2 MB).
            .layer(axum::extract::DefaultBodyLimit::disable());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let url = format!("http://{addr}/b");

        let bytes = big();
        let h = drive_files::hash::of_bytes(&bytes);
        let src = t.path().join("take.wav");
        std::fs::write(&src, &bytes).unwrap();
        let http = reqwest::Client::new();
        let r = put_file(&http, &url, &src).await.unwrap();
        assert!(r.status().is_success());
        assert_eq!(*kept.lock().await, bytes);

        let dest = t.path().join("back.wav");
        let resp = http.get(&url).send().await.unwrap();
        into_place(&dest, |tmp| async move {
            response_to_file(resp, &h, &tmp).await
        })
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);

        let resp = http.get(&url).send().await.unwrap();
        let wrong = "1".repeat(64);
        let bad = t.path().join("bad.wav");
        assert!(
            into_place(&bad, |tmp| async move {
                response_to_file(resp, &wrong, &tmp).await
            })
            .await
            .is_err()
        );
        assert!(!bad.exists());
    }
}

/// The paths that still read whole files (drive#218), end to end: a node
/// and a device that runs a storage of its own.
#[cfg(test)]
mod agent_tests {
    use std::path::Path;
    use std::sync::Arc;

    use drive_files::{projects, space};

    use super::PIECE;
    use crate::adopt::tests::{config, node};
    use crate::agent::{Agent, OwnStorage};

    /// Bigger than a few pieces, and not a multiple of one.
    fn big() -> Vec<u8> {
        (0..(PIECE * 2 + 777))
            .map(|i| (i * 13 % 241) as u8)
            .collect()
    }

    /// A device whose own storage keeps its blobs (and its storage
    /// location's files) under `root`.
    async fn with_storage(url: &str, dir: &Path, root: &Path) -> Arc<Agent> {
        let mut cfg = config(url, "studio", "Studio PC");
        cfg.storages.push(OwnStorage {
            id: "bucket".into(),
            name: "Bucket".into(),
            config: drive_files::storage::StorageConfig::Fs {
                root: root.to_string_lossy().into_owned(),
            },
        });
        cfg.save(dir).unwrap();
        let a = Agent::start_with(dir, cfg, "Studio PC", dir.join("state")).await;
        a.drive.online().await;
        space::add_device(&a.space, &crate::agent::this_device("studio", "Studio PC")).unwrap();
        a.commit_space();
        Arc::new(a)
    }

    /// Only the cache's own blobs: no temp file left behind.
    fn no_temp_left(cache: &Path) {
        let left: Vec<_> = std::fs::read_dir(cache)
            .map(|d| {
                d.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with(".tmp"))
                    .collect()
            })
            .unwrap_or_default();
        assert!(left.is_empty(), "temp files left: {left:?}");
    }

    async fn node_has(url: &str, hash: &str) -> Vec<u8> {
        let r = reqwest::get(format!("{url}/blobs/{hash}")).await.unwrap();
        assert!(r.status().is_success(), "{}", r.status());
        r.bytes().await.unwrap().to_vec()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_of_a_location_in_a_storage_reaches_the_node_intact() {
        let (url, _node_dir) = node().await;
        let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = with_storage(&url, dir.path(), root.path()).await;
        let bytes = big();
        std::fs::create_dir_all(root.path().join("media/Takes")).unwrap();
        std::fs::write(root.path().join("media/Takes/take.wav"), &bytes).unwrap();
        space::add_location(
            &a.space,
            &space::Location {
                id: "inbucket".into(),
                name: "Bucket media".into(),
                device: "studio".into(),
                path: "media".into(),
                volume: String::new(),
                storage: "bucket".into(),
                mirror_of: String::new(),
                index: String::new(),
                files: 0,
                bytes: 0,
                built: 0,
            },
        )
        .unwrap();

        let h = a.answer_fetch("inbucket", "Takes/take.wav").await.unwrap();
        assert_eq!(h, drive_files::hash::of_bytes(&bytes));
        assert_eq!(node_has(&url, &h).await, bytes);
        no_temp_left(&dir.path().join("cache"));
        assert!(a.answer_fetch("inbucket", "Takes/none.wav").await.is_err());
        assert!(a.answer_fetch("inbucket", "../escape").await.is_err());
        no_temp_left(&dir.path().join("cache"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_available_file_on_the_node_is_published_to_a_public_storage_intact() {
        let (url, _node_dir) = node().await;
        let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = with_storage(&url, dir.path(), root.path()).await;
        let bytes = big();
        let h = drive_files::hash::of_bytes(&bytes);
        let r = reqwest::Client::new()
            .put(format!("{url}/blobs/{h}"))
            .body(bytes.clone())
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let song = projects::add_project(&a.space, "Song A", "MusicRecording").unwrap();
        let mixes = projects::add_part(&a.space, &song, "Mixes", "loc", "Mixes").unwrap();
        projects::set_part_available(&a.space, &song, &mixes, true).unwrap();
        projects::set_available(
            &a.space,
            "loc",
            "Mixes/final.wav",
            Some(&projects::Available {
                hash: h.clone(),
                size: bytes.len() as i64,
                mtime: 1,
            }),
        )
        .unwrap();
        space::set_public(&a.space, "bucket", "https://media.example.com").unwrap();

        assert_eq!(a.publish_available().await, 1);
        let kept = std::fs::read(root.path().join(drive_files::blob::key(&h))).unwrap();
        assert_eq!(kept, bytes);
        assert!(
            space::holders(&a.space, &h)
                .iter()
                .any(|(who, _)| who == "bucket")
        );
        // Published from a temp file: the cache gains nothing, keeps nothing.
        assert!(!a.is_cached(&h));
        no_temp_left(&dir.path().join("cache"));
        // Already there: nothing again.
        assert_eq!(a.publish_available().await, 0);
    }

    /// A public storage's copy has no expiry: a file on the node only for a
    /// share link does not go there.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_only_a_share_link_keeps_is_not_published() {
        let (url, _node_dir) = node().await;
        let (dir, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = with_storage(&url, dir.path(), root.path()).await;
        let bytes = big();
        let h = drive_files::hash::of_bytes(&bytes);
        let r = reqwest::Client::new()
            .put(format!("{url}/blobs/{h}"))
            .body(bytes.clone())
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let song = projects::add_project(&a.space, "Song A", "MusicRecording").unwrap();
        let mixes = projects::add_part(&a.space, &song, "Mixes", "loc", "Mixes").unwrap();
        let token = "11111111-1111-4111-8111-111111111111";
        projects::add_share(&a.space, token, &song, &[], "t").unwrap();
        projects::set_share_keep(&a.space, token, true).unwrap();
        let kept = projects::Available {
            hash: h.clone(),
            size: bytes.len() as i64,
            mtime: 1,
        };
        projects::set_available(&a.space, "loc", "Mixes/final.wav", Some(&kept)).unwrap();
        space::set_public(&a.space, "bucket", "https://media.example.com").unwrap();
        assert_eq!(a.publish_available().await, 0);

        // Marked available for itself: published.
        projects::set_part_available(&a.space, &song, &mixes, true).unwrap();
        assert_eq!(a.publish_available().await, 1);
    }
}
