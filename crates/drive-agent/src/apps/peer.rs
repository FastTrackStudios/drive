//! Asking another computer for a file: one small protocol on each agent's
//! iroh endpoint (ALPN `drive/apps/1`), behind the same door as its files
//! (only the space's devices and nodes get in at the handshake).
//!
//! One request per stream, JSON both ways:
//!
//! ```text
//! {"provide_location":{"location":"<id>","path":"Kits/kick.wav"}}
//! {"provide_path":{"path":"/Volumes/Samples/kick.wav"}}
//! {"blob":"<blake3>"}
//!   -> {"hash":"<blake3>","size":N,"mtime":MS} | {"err":"…"}
//! {"stat":{"provide_location":{…}}}
//!   -> {"size":N,"mtime":MS} (and "hash", when it is known already)
//! {"read":{"of":{"provide_location":{…}},"start":A,"end":B,"size":N,"mtime":MS}}
//!   -> {"size":N,"mtime":MS}\n and the bytes | {"err":"…"}
//! ```
//!
//! An answer means the file is fetchable from that device now as an
//! iroh-blobs blob named by its full BLAKE3, served read-only in place
//! (docs/transfer.md). Each request is confined exactly as the node's are:
//! a location's file inside its folder, a browsed file inside one of the
//! device's roots (never `/proc`, `/sys`, `/dev` or the agent's folder), a
//! blob only from the agent's own caches or its working copies' files.
//!
//! `stat` and `read` never hash the file: a song read while it arrives
//! must not wait until the other computer has read all of it. What came is
//! checked against the file's hash once it is whole (`live`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, DynProtocolHandler, ProtocolHandler};
use serde::{Deserialize, Serialize};

use super::Apps;
use super::cache::valid_hash;
use crate::agent::Agent;

pub const ALPN: &[u8] = b"drive/apps/1";
const MAX_REQUEST: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    ProvideLocation {
        location: String,
        path: String,
    },
    ProvidePath {
        path: String,
    },
    Blob(String),
    /// What a file is, without reading it.
    Stat(Box<Ask>),
    /// Bytes `start..end` of a file that is still `size` bytes of `mtime`.
    Read {
        of: Box<Ask>,
        start: u64,
        end: u64,
        size: u64,
        mtime: i64,
        /// The higher, the sooner, among what is being read now.
        #[serde(default)]
        rank: i32,
    },
}

/// What an agent says to an ask it does not know (`stat` and `read` are
/// newer than the rest).
pub const UNKNOWN: &str = "a request this agent does not understand";
/// The most one `read` gives.
const READ_MOST: u64 = 64 << 20;
/// A `read` goes from the disk to the line in pieces of this size.
const PIECE: u64 = 1 << 20;
/// And onto the line in pieces of this one.
const SENT: usize = 64 << 10;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
}

/// The protocol, for `drive_transfer::Provider::start_with`.
pub fn protocol(a: &Arc<Agent>, apps: &Arc<Apps>) -> drive_transfer::Extra {
    (
        ALPN.to_vec(),
        Box::new(Handler {
            a: Arc::downgrade(a),
            apps: Arc::downgrade(apps),
        }) as Box<dyn DynProtocolHandler>,
    )
}

struct Handler {
    a: Weak<Agent>,
    apps: Weak<Apps>,
}

impl std::fmt::Debug for Handler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("apps::Handler")
    }
}

impl ProtocolHandler for Handler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let (a, apps) = (self.a.clone(), self.apps.clone());
            tokio::spawn(async move {
                let Ok(req) = recv.read_to_end(MAX_REQUEST).await else {
                    return;
                };
                let ask = serde_json::from_slice::<Ask>(&req)
                    .ok()
                    .filter(|ask| knows(&apps, ask));
                let answer = match (ask, a.upgrade()) {
                    (
                        Some(Ask::Read {
                            of,
                            start,
                            end,
                            size,
                            mtime,
                            rank,
                        }),
                        Some(a),
                    ) => {
                        let _ = send.set_priority(rank);
                        // (A content is the same whatever its file's time.)
                        let mtime = (!matches!(*of, Ask::Blob(_))).then_some(mtime);
                        let near = apps.upgrade();
                        let file = blocking(move || file_of(&a, near.as_deref(), &of)).await;
                        pace(&apps, rank, 0).await;
                        read_out(&mut send, file, start..end, size, mtime, |n| {
                            pace(&apps, rank, n)
                        })
                        .await;
                        return;
                    }
                    (Some(ask), Some(a)) => answer(&a, apps.upgrade().as_deref(), ask).await,
                    (None, _) => Answer {
                        err: Some(UNKNOWN.into()),
                        ..Default::default()
                    },
                    (_, None) => Answer {
                        err: Some("the agent is stopping".into()),
                        ..Default::default()
                    },
                };
                let bytes = serde_json::to_vec(&answer).expect("an answer serializes");
                let _ = send.write_all(&bytes).await;
                let _ = send.finish();
            });
        }
        Ok(())
    }
}

/// Whether this agent knows `ask`: always, but for a test's older agent.
fn knows(_apps: &Weak<Apps>, _ask: &Ask) -> bool {
    #[cfg(test)]
    if let Some(apps) = _apps.upgrade()
        && apps.old.load(std::sync::atomic::Ordering::Relaxed)
    {
        return !matches!(_ask, Ask::Stat(_) | Ask::Read { .. });
    }
    true
}

/// Wait until `bytes` more may go out (0: for the way there and back):
/// at once, but over a test's line.
async fn pace(_apps: &Weak<Apps>, _rank: i32, _bytes: usize) {
    #[cfg(test)]
    {
        let line = _apps
            .upgrade()
            .and_then(|a| a.line.lock().expect("line").clone());
        match line {
            Some(l) if _bytes == 0 => l.trip().await,
            Some(l) => l.send(_rank, _bytes).await,
            None => {}
        }
    }
}

/// The file an ask is for, confined as when it is made fetchable.
fn file_of(a: &Agent, apps: Option<&Apps>, ask: &Ask) -> Result<PathBuf, String> {
    match ask {
        Ask::ProvideLocation { location, path } => a.location_file(location, path),
        Ask::ProvidePath { path } => {
            let (root, rel) = browsed(a, path)?;
            a.browse_rules().resolve(&root, &rel)
        }
        Ask::Blob(hash) => blob_file(a, apps, hash),
        Ask::Stat(_) | Ask::Read { .. } => Err(UNKNOWN.into()),
    }
}

/// Size and time (ms) of a plain file.
fn size_and_time(m: &std::fs::Metadata) -> Result<(u64, i64), String> {
    if !m.is_file() {
        return Err("not a file".into());
    }
    let ms = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    Ok((m.len(), ms))
}

async fn stat(
    a: &Agent,
    apps: Option<&Apps>,
    ask: &Ask,
) -> Result<drive_transfer::Provided, String> {
    let file = file_of(a, apps, ask)?;
    let meta = tokio::fs::metadata(&file)
        .await
        .map_err(|e| e.to_string())?;
    let (size, mtime) = size_and_time(&meta)?;
    // Its hash, when saying it costs no reading.
    let hash = match (ask, a.provider.get()) {
        (Ask::Blob(hash), _) => hash.clone(),
        (_, Some(p)) if p.hashed(&file).await => p.provide(&file).await?.hash,
        _ => String::new(),
    };
    Ok(drive_transfer::Provided { hash, size, mtime })
}

/// Answer a `read`: a line that says what follows, then the bytes. A file
/// that is not what the asker thinks it is gives none.
async fn read_out<P: Future<Output = ()>>(
    send: &mut iroh::endpoint::SendStream,
    file: Result<PathBuf, String>,
    range: std::ops::Range<u64>,
    size: u64,
    mtime: Option<i64>,
    pace: impl Fn(usize) -> P,
) {
    let same = move |f: &std::fs::File| -> Result<(), String> {
        let is = size_and_time(&f.metadata().map_err(|e| e.to_string())?)?;
        if is.0 != size || mtime.is_some_and(|t| t != is.1) {
            return Err("the file changed on its computer".into());
        }
        Ok(())
    };
    let opened = async {
        let file = file?;
        if range.start >= range.end || range.end > size || range.end - range.start > READ_MOST {
            return Err("not a range of that file".to_string());
        }
        blocking(move || {
            let f = crate::browse::open_read_only(&file).map_err(|e| e.to_string())?;
            same(&f)?;
            Ok(Arc::new(f))
        })
        .await
    }
    .await;
    let head = Answer {
        size,
        mtime: mtime.unwrap_or(0),
        err: opened.as_ref().err().cloned(),
        ..Default::default()
    };
    let mut line = serde_json::to_vec(&head).expect("an answer serializes");
    line.push(b'\n');
    if send.write_all(&line).await.is_err() {
        return;
    }
    let mut at = range.start;
    if let Ok(f) = opened {
        while at < range.end {
            let n = PIECE.min(range.end - at);
            let f = f.clone();
            let piece = blocking(move || {
                let mut buf = vec![0; n as usize];
                super::live::read_at(&f, &mut buf, at).map_err(|e| e.to_string())?;
                // (Written to while it was read: of no one version.)
                same(&f)?;
                Ok(buf)
            });
            let Ok(piece) = piece.await else {
                // Cut short, not ended.
                let _ = send.reset(1u32.into());
                return;
            };
            for p in piece.chunks(SENT) {
                pace(p.len()).await;
                if send.write_all(p).await.is_err() {
                    return;
                }
            }
            at += n;
        }
    }
    let _ = send.finish();
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| e.to_string())?
}

async fn answer(a: &Agent, apps: Option<&Apps>, ask: Ask) -> Answer {
    if let Ask::Stat(of) = &ask {
        return match stat(a, apps, of).await {
            Ok(s) => Answer {
                hash: (!s.hash.is_empty()).then_some(s.hash),
                size: s.size,
                mtime: s.mtime,
                err: None,
            },
            Err(e) => Answer {
                err: Some(e),
                ..Default::default()
            },
        };
    }
    let r = match &ask {
        Ask::ProvideLocation { location, path } => a.provide_location(location, path, false).await,
        Ask::ProvidePath { path } => provide_path(a, path).await,
        Ask::Blob(hash) => provide_blob(a, apps, hash).await,
        Ask::Stat(_) | Ask::Read { .. } => Err(UNKNOWN.into()),
    };
    match r {
        Ok(p) => Answer {
            hash: Some(p.hash),
            size: p.size,
            mtime: p.mtime,
            err: None,
        },
        Err(e) => {
            tracing::debug!(apps.ask = ?ask, error = %e, "a peer's ask for a file was refused");
            Answer {
                err: Some(e),
                ..Default::default()
            }
        }
    }
}

/// A file of one of this device's disks, by its absolute path: confined to
/// the root it is under, as browsing is.
async fn provide_path(a: &Agent, path: &str) -> Result<drive_proto::Provided, String> {
    let (root, rel) = browsed(a, path)?;
    a.provide_browsed(&a.browse_rules(), &root, &rel, false)
        .await
}

/// The disk an absolute path is on, and the path on it.
fn browsed(a: &Agent, path: &str) -> Result<(String, String), String> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err("not an absolute path".into());
    }
    let root = a
        .browse_roots()
        .into_iter()
        .filter(|r| p.starts_with(&r.mount))
        .max_by_key(|r| r.mount.len())
        .ok_or("not under any disk of this computer")?;
    let rel = p
        .strip_prefix(&root.mount)
        .map_err(|_| "not under that disk")?
        .to_string_lossy()
        .into_owned();
    Ok((root.mount, rel))
}

/// Where this device keeps blob `hash`: its caches (the Drive tree's, or
/// the app cache), a working copy's file still on its way to the node, or
/// one already there, unchanged since its last sync (drive#263), so a peer
/// can fetch a save while the node is down, and from this device's disk
/// when its cache has no copy. The provider checks the bytes against the
/// hash before serving them.
pub(crate) fn blob_file(a: &Agent, apps: Option<&Apps>, hash: &str) -> Result<PathBuf, String> {
    if !valid_hash(hash) {
        return Err("not a content hash".into());
    }
    let tree = a.cache_path(hash)?;
    if tree.is_file() {
        return Ok(tree);
    }
    if let Some((p, _)) = apps.and_then(|x| x.cache.get(hash)) {
        return Ok(p);
    }
    if let Some(f) = a.pending.get(hash).and_then(|i| i.in_place)
        && f.unchanged()
    {
        return Ok(f.path);
    }
    a.working_file_of(hash)
        .ok_or_else(|| "not kept here".into())
}

/// A blob this device keeps ([`blob_file`]), served over iroh.
async fn provide_blob(
    a: &Agent,
    apps: Option<&Apps>,
    hash: &str,
) -> Result<drive_proto::Provided, String> {
    let file = blob_file(a, apps, hash)?;
    let p = a
        .provider
        .get()
        .ok_or("this device does not serve files over iroh yet")?;
    let got = p.provide(&file).await?;
    if got.hash != hash {
        return Err("the kept copy no longer matches its hash".into());
    }
    Ok(drive_proto::Provided {
        hash: got.hash,
        size: got.size,
        mtime: got.mtime,
        endpoint: drive_transfer::addr_to_string(&p.addr()),
    })
}

impl Apps {
    pub(super) async fn peer_conn(
        &self,
        addr: &drive_transfer::EndpointAddr,
    ) -> Result<Connection, String> {
        let known = || {
            let conns = self.conns.lock().expect("conns");
            conns
                .get(&addr.id)
                .filter(|c| c.close_reason().is_none())
                .cloned()
        };
        if let Some(c) = known() {
            return Ok(c);
        }
        // Many asks at once (a song's files): one of them dials, and when
        // that fails it failed for all of them.
        let asked = std::time::Instant::now();
        let dial = self.lock(&format!("dial:{}", addr.id));
        let _one = dial.lock().await;
        if let Some(c) = known() {
            return Ok(c);
        }
        let failed = self
            .undialled
            .lock()
            .expect("undialled")
            .get(&addr.id)
            .cloned();
        if let Some((when, why)) = failed
            && when > asked
        {
            return Err(why);
        }
        let dialled = self.dial(addr).await;
        let mut undialled = self.undialled.lock().expect("undialled");
        match &dialled {
            Ok(_) => undialled.remove(&addr.id),
            Err(e) => undialled.insert(addr.id, (std::time::Instant::now(), e.clone())),
        };
        dialled
    }

    async fn dial(&self, addr: &drive_transfer::EndpointAddr) -> Result<Connection, String> {
        let ep = self
            .a
            .provider
            .get()
            .ok_or(
                "this device does not serve files over iroh, so it cannot reach other computers",
            )?
            .endpoint()
            .clone();
        let c = tokio::time::timeout(Duration::from_secs(10), ep.connect(addr.clone(), ALPN))
            .await
            .map_err(|_| "it could not be reached in time".to_string())?
            .map_err(|e| format!("connecting: {e}"))?;
        self.conns.lock().expect("conns").insert(addr.id, c.clone());
        Ok(c)
    }

    /// Ask device `device` to make a file fetchable.
    pub async fn ask(
        &self,
        device: &str,
        ask: &Ask,
    ) -> Result<(drive_transfer::EndpointAddr, Answer), String> {
        let addr = self.device_addr(device)?;
        let r = async {
            let c = self.peer_conn(&addr).await?;
            let (mut send, mut recv) = c.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(&serde_json::to_vec(ask).expect("an ask serializes"))
                .await
                .map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            // Answering may hash the file there first (once per version).
            let bytes =
                tokio::time::timeout(Duration::from_secs(300), recv.read_to_end(MAX_REQUEST))
                    .await
                    .map_err(|_| "no answer in time".to_string())?
                    .map_err(|e| e.to_string())?;
            serde_json::from_slice::<Answer>(&bytes).map_err(|e| e.to_string())
        }
        .await;
        match r {
            Ok(ans) => Ok((addr, ans)),
            Err(e) => {
                self.hang_up(&addr.id);
                Err(e)
            }
        }
    }

    /// The connection to a device is no good: the next ask dials again.
    pub(super) fn hang_up(&self, id: &drive_transfer::EndpointId) {
        self.conns.lock().expect("conns").remove(id);
    }

    /// Where a device's endpoint is (the registry's last word).
    pub fn device_addr(&self, device: &str) -> Result<drive_transfer::EndpointAddr, String> {
        let (id, addr) = drive_files::space::endpoints(&self.a.space)
            .remove(device)
            .ok_or("its agent does not serve files over iroh (an older agent, or never started)")?;
        let eid: drive_transfer::EndpointId = id.parse().map_err(|_| "a bad endpoint id")?;
        let addr = drive_transfer::addr_from_str(&addr)
            .unwrap_or_else(|_| drive_transfer::EndpointAddr::new(eid));
        Ok(addr)
    }
}
