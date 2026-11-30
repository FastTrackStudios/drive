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
    async fn finish(mut self, hash: &str) -> Result<(), String> {
        self.file.flush().await.map_err(|e| e.to_string())?;
        if self.hasher.finalize().to_hex().as_str() != hash {
            return Err(format!("blob {hash} came back changed"));
        }
        Ok(())
    }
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

/// Fill `dest` whole or not at all: `fill` writes a temp file beside it,
/// renamed over `dest` only when `fill` succeeded.
pub(crate) async fn into_place<F, Fut>(dest: &Path, fill: F) -> Result<(), String>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let tmp = tmp_beside(dest);
    let done = match fill(tmp.clone()).await {
        Ok(()) => tokio::fs::rename(&tmp, dest)
            .await
            .map_err(|e| format!("{}: {e}", dest.display())),
        Err(e) => Err(e),
    };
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
/// the store when the bytes are not the hash's). Already there: nothing
/// written.
pub(crate) async fn file_to_store(
    store: &BlobStore,
    hash: &str,
    file: &Path,
) -> Result<(), String> {
    if store.has(hash).await.unwrap_or(false) {
        return Ok(());
    }
    let mut f = tokio::fs::File::open(file)
        .await
        .map_err(|e| format!("{}: {e}", file.display()))?;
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
