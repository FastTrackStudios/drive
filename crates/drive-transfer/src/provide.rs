//! Serving this device's files, read-only and in place.
//!
//! A file is added to the blob store with `ImportMode::TryReference`: the
//! store opens it for reading, computes its BLAKE3 outboard into the
//! store's own folder, and from then on reads the file where it is. The
//! store never writes, renames or deletes a referenced file (its deletes
//! only touch its own folder), push requests (a peer writing into the
//! store) are disabled, and the caller confines which files may be served.
//!
//! The store's garbage collection is on: it deletes only inside the
//! store's own folder (an outboard, or a blob the store copied in), never
//! a referenced file, and drops the outboards of paths whose tags
//! [`Provider::forget`] and [`Provider::prune`] removed.
//!
//! Nothing in this module opens a file for writing (the
//! `provider_never_writes` test reads this source to keep it so); what is
//! remembered about served files is `served.rs`'s, in the agent's folder.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt;
use iroh::endpoint::{Accepting, Connection};
use iroh::protocol::{AcceptError, DynProtocolHandler, ProtocolHandler, Router};
use iroh_blobs::api::blobs::{AddPathOptions, ImportMode};
use iroh_blobs::store::GcConfig;
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::store::fs::options::Options;
use iroh_blobs::{BlobFormat, BlobsProtocol};

use crate::served::{Line, Served};
use crate::{Door, EndpointAddr, EndpointId, Settings};

/// Who may connect: called with each peer's endpoint id at the handshake.
pub type Allow = Arc<dyn Fn(&EndpointId) -> bool + Send + Sync>;

/// A file ready to be fetched: its full BLAKE3 hash (hex), size and time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Provided {
    pub hash: String,
    pub size: u64,
    /// Modified, in ms since 1970.
    pub mtime: i64,
}

/// How often the store sweeps what no tag holds any more.
const GC_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// What [`Provider::prune`] let go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Paths gone, or changed since they were hashed.
    pub paths: usize,
    /// Lines dropped from `served.jsonl`.
    pub lines: usize,
}

/// This device's endpoint serving its files.
pub struct Provider {
    router: Router,
    store: FsStore,
    served: Served,
}

/// Another protocol the endpoint speaks beside the blobs (its ALPN and its
/// handler), behind the same door: the kache lookups (`drive-kache`).
pub type Extra = (Vec<u8>, Box<dyn DynProtocolHandler>);

/// A protocol behind a door: only peers the door lets in.
struct Gate {
    inner: Box<dyn DynProtocolHandler>,
    door: Arc<dyn Door>,
    endpoint: iroh::Endpoint,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gate")
    }
}

impl ProtocolHandler for Gate {
    async fn on_accepting(&self, accepting: Accepting) -> Result<Connection, AcceptError> {
        let conn = accepting.await?;
        if !self.door.admits(&self.endpoint, &conn).await {
            tracing::warn!(
                transfer.outcome = "refused",
                transfer.peer = %conn.remote_id().fmt_short(),
                "an endpoint that is not one of this org's devices or its node asked for files"
            );
            conn.close(1u32.into(), b"not one of this org's devices");
            return Err(AcceptError::from_err(std::io::Error::other(
                "not one of this org's devices",
            )));
        }
        Ok(conn)
    }

    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        self.inner.accept(conn).await
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await
    }
}

fn mtime_ms(m: &std::fs::Metadata) -> i64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

impl Provider {
    /// Start serving: the endpoint (its key in `dir/iroh.key`), the blob
    /// store (outboards in `dir/blobs`), and what was hashed before.
    pub async fn start(dir: &Path, settings: &Settings, allow: Allow) -> Result<Provider, String> {
        Provider::start_with(dir, settings, allow, Vec::new()).await
    }

    /// [`Provider::start`], also speaking `extra` protocols, each behind
    /// the same door as the blobs.
    pub async fn start_with(
        dir: &Path,
        settings: &Settings,
        allow: Allow,
        extra: Vec<Extra>,
    ) -> Result<Provider, String> {
        Provider::start_door(dir, settings, Arc::new(drive_net::Allowing(allow)), extra).await
    }

    /// [`Provider::start_with`] behind `door` (drive#183: device
    /// statements), which also speaks its own protocols, open to anyone.
    pub async fn start_door(
        dir: &Path,
        settings: &Settings,
        door: Arc<dyn Door>,
        extra: Vec<Extra>,
    ) -> Result<Provider, String> {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let key = crate::secret_key(&dir.join("iroh.key"))?;
        let root = dir.join("blobs");
        let mut opts = Options::new(&root);
        opts.gc = Some(GcConfig {
            interval: GC_EVERY,
            add_protected: None,
        });
        let store = FsStore::load_with_opts(root.join("blobs.db"), opts)
            .await
            .map_err(|e| format!("blob store: {e}"))?;
        let open = door.protocols();
        let mut alpns = vec![iroh_blobs::ALPN.to_vec()];
        alpns.extend(extra.iter().map(|(alpn, _)| alpn.clone()));
        alpns.extend(open.iter().map(|(alpn, _)| alpn.clone()));
        let endpoint = crate::endpoint(key, settings, alpns).await?;
        // Read-only: the default events refuse pushes (a peer writing into
        // the store) and observing; every get is served.
        let blobs = BlobsProtocol::new(&store, None);
        let gate = |inner: Box<dyn DynProtocolHandler>| Gate {
            inner,
            door: door.clone(),
            endpoint: endpoint.clone(),
        };
        let mut router =
            Router::builder(endpoint.clone()).accept(iroh_blobs::ALPN, gate(blobs.into()));
        for (alpn, inner) in extra {
            router = router.accept(alpn, gate(inner));
        }
        for (alpn, inner) in open {
            router = router.accept(alpn, inner);
        }
        let router = router.spawn();
        Ok(Provider {
            router,
            store,
            served: Served::open(dir),
        })
    }

    /// This device's endpoint id.
    pub fn id(&self) -> EndpointId {
        self.router.endpoint().id()
    }

    /// The endpoint itself: to dial other devices from this device's own
    /// id ([`crate::Fetcher::on`]), which their doors know.
    pub fn endpoint(&self) -> &iroh::Endpoint {
        self.router.endpoint()
    }

    /// Where it can be reached now (relay and direct addresses).
    pub fn addr(&self) -> EndpointAddr {
        self.router.endpoint().addr()
    }

    /// Wait (up to `wait`) until the endpoint has a relay, so its address
    /// is dialable from anywhere.
    pub async fn online(&self, wait: std::time::Duration) {
        let _ = tokio::time::timeout(wait, self.router.endpoint().online()).await;
    }

    /// Whether `file` is ready to serve as it is now (hashed at its size
    /// and time, its outboard kept): [`Provider::provide`] then answers
    /// without reading it.
    pub async fn hashed(&self, file: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(file) else {
            return false;
        };
        let key = file.to_string_lossy();
        match self.served.get(&key, meta.len(), mtime_ms(&meta)) {
            Some(hash) => match hash.parse::<iroh_blobs::Hash>() {
                Ok(h) => self.store.has(h).await.unwrap_or(false),
                Err(_) => false,
            },
            None => false,
        }
    }

    /// Make a file fetchable: its hash (computed the first time, and again
    /// when its size or time changed). `file` must already be confined by
    /// the caller (an absolute, resolved path it lets be read).
    pub async fn provide(&self, file: &Path) -> Result<Provided, String> {
        let file: PathBuf = file.to_path_buf();
        let meta = std::fs::metadata(&file).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("not a file".into());
        }
        let (size, mtime) = (meta.len(), mtime_ms(&meta));
        let key = file.to_string_lossy().into_owned();
        if let Some(hash) = self.served.get(&key, size, mtime)
            && let Ok(h) = hash.parse::<iroh_blobs::Hash>()
            && self.store.has(h).await.unwrap_or(false)
        {
            return Ok(Provided { hash, size, mtime });
        }
        let started = std::time::Instant::now();
        let tag = self
            .store
            .add_path_with_opts(AddPathOptions {
                path: file.clone(),
                format: BlobFormat::Raw,
                mode: ImportMode::TryReference,
            })
            .with_named_tag(format!("path:{key}"))
            .await
            .map_err(|e| format!("hashing {}: {e}", file.display()))?;
        // Changed while it was read: its hash is of no one version.
        let after = std::fs::metadata(&file).map_err(|e| e.to_string())?;
        if after.len() != size || mtime_ms(&after) != mtime {
            let _ = self.store.tags().delete(format!("path:{key}")).await;
            return Err("the file changed while it was hashed".into());
        }
        let hash = tag.hash.to_hex().to_string();
        tracing::debug!(
            transfer.size = size,
            transfer.hash_ms = started.elapsed().as_millis() as u64,
            "a file hashed for serving"
        );
        self.served.put(Line {
            path: key,
            size,
            mtime,
            hash: hash.clone(),
        });
        Ok(Provided { hash, size, mtime })
    }

    /// [`Provider::provide`], hashing the file again even though its size
    /// and time did not change: it changed in place (some tools keep the
    /// time), and a fetch of the hash remembered failed verification.
    pub async fn provide_fresh(&self, file: &Path) -> Result<Provided, String> {
        self.served.remove(&file.to_string_lossy());
        self.provide(file).await
    }

    /// Stop serving a file this device no longer has (a cache object let
    /// go): its entry in the blob store and its remembered hash go; the
    /// file is not touched.
    pub async fn forget(&self, file: &Path) {
        let key = file.to_string_lossy().into_owned();
        self.served.remove(&key);
        let _ = self.store.tags().delete(format!("path:{key}")).await;
    }

    /// Let go of every served path that is gone or changed since it was
    /// hashed: its remembered hash and its tag (the store's collection
    /// then drops its outboard), and compact `served.jsonl`. Files are
    /// only looked at, never touched. A path being hashed now (tagged,
    /// not yet remembered) is kept while its file is there.
    pub async fn prune(&self) -> Pruned {
        let unchanged = |path: &str, line: Option<&Line>| {
            let Ok(meta) = std::fs::metadata(path) else {
                return false;
            };
            line.is_none_or(|l| {
                meta.is_file() && l.size == meta.len() && l.mtime == mtime_ms(&meta)
            })
        };
        let mut pruned = Pruned::default();
        let mut gone = std::collections::HashSet::new();
        for line in self.served.all() {
            if !unchanged(&line.path, Some(&line)) {
                self.served.remove(&line.path);
                gone.insert(line.path);
            }
        }
        let mut tags = Vec::new();
        if let Ok(mut list) = self.store.tags().list_prefix("path:").await {
            while let Some(Ok(t)) = list.next().await {
                tags.push(t.name);
            }
        }
        for name in tags {
            let Some(path) = std::str::from_utf8(name.as_ref())
                .ok()
                .and_then(|n| n.strip_prefix("path:"))
                .map(str::to_string)
            else {
                continue;
            };
            if gone.contains(&path) || !unchanged(&path, None) {
                let _ = self.store.tags().delete(&name).await;
                gone.insert(path);
            }
        }
        pruned.paths = gone.len();
        pruned.lines = self.served.compact();
        pruned
    }

    pub async fn shutdown(&self) {
        let _ = self.router.shutdown().await;
        let _ = self.store.shutdown().await;
    }
}
