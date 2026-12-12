//! The sandbox session (docs/sandbox.md): a public, no-sign-in space `S`
//! that is a volatile fork of one setlist of a real org, shared live by
//! everyone who opens it.
//!
//! - **The fork.** `S`'s file tree (`S/drive:files`) holds the entries of
//!   the real org's setlist and its songs' folders, with the same content
//!   hashes: the blobs are the real ones, read where they are, never
//!   copied. It lives in memory only: [`Docs`](crate::rooms) sends every
//!   document of `S` to a map here, never to the database.
//! - **Everyone shares it.** A visitor with no (valid) sign-in is a *guest*:
//!   a member of `S` and of nothing else, who may open `S`'s documents
//!   but its registry (`S/drive:space`, where projects and share links
//!   would be made). Edits travel over `/sync` as any org's do.
//! - **Nothing is kept.** A guest's blobs go to a memory store with caps
//!   ([`Volatile`]), and every `every_s` seconds [`Sandbox::reset`] throws
//!   the documents and the blobs away and forks the real ones again.
//!   Connected guests are sent "sandbox reset" and hung up on; a guest
//!   that comes back holding what it had before is refused
//!   (`Rooms::knows`), so an edit made before a reset cannot return.
//! - **Bounded.** One switch (`<data>/sandbox.off`), per-address rate
//!   limits and socket caps, caps on a blob, on all blobs and on a
//!   document's growth; every route outside a short allowlist is closed to
//!   guests ([`classify`]).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::extract::{Extension, Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use drive_files::blob::{BlobStore, valid_hash};
use drive_files::storage::StorageConfig;
use drive_files::tree;
use loro::{ExportMode, LoroDoc, TreeID};
use serde::Deserialize;
use tokio::sync::watch;

use crate::auth;
use crate::rooms::Rooms;

/// Who a guest is, as the node names them (never an email, so never a
/// real person's name).
pub const GUEST: &str = "sandbox guest";

/// Most documents of `S` a guest may open (its tree, a transport, …).
const MAX_DOCS: usize = 64;
/// Longest document id a guest may name.
const MAX_ID: usize = 160;
/// Biggest websocket message a guest may send, bytes.
pub const GUEST_MAX_MESSAGE: usize = 8 << 20;
/// How long a node waits past `every_s` for the timer before it resets
/// by itself.
const SELF_RESET_GRACE: Duration = Duration::from_secs(30);

fn every() -> u64 {
    300
}
fn blob() -> u64 {
    16 << 20
}
fn total() -> u64 {
    256 << 20
}
fn doc() -> u64 {
    32 << 20
}
fn http_burst() -> f64 {
    300.0
}
fn http_per_s() -> f64 {
    100.0
}
fn msg_burst() -> f64 {
    400.0
}
fn msg_per_s() -> f64 {
    100.0
}
fn per_ip() -> usize {
    8
}
fn sockets() -> usize {
    200
}

/// `--sandbox FILE`: what the sandbox is a fork of, and its bounds.
#[derive(Clone, Debug, Deserialize)]
pub struct Config {
    /// The sandbox's own space (an org slug no real org has): what apps
    /// open.
    pub space: String,
    /// The real org the setlist is read from. Never written.
    pub from: String,
    /// The setlist to fork: its `id` or its `name` (the lines of its file),
    /// or its file's name without `.setlist`. The id keeps a person's
    /// name out of a node's configuration.
    pub setlist: String,
    /// Seconds between resets.
    #[serde(default = "every")]
    pub every_s: u64,
    /// Biggest blob a guest may upload, bytes.
    #[serde(default = "blob")]
    pub max_blob_bytes: u64,
    /// Most all of the guests' blobs may hold, bytes, until the next reset.
    #[serde(default = "total")]
    pub max_total_bytes: u64,
    /// Most the documents may take in, bytes of updates, until the next reset.
    #[serde(default = "doc")]
    pub max_doc_bytes: u64,
    /// More folders or files of the real org's tree to fork in, by path.
    #[serde(default)]
    pub include: Vec<String>,
    /// A guest address's requests: a burst, then this many a second.
    #[serde(default = "http_burst")]
    pub http_burst: f64,
    #[serde(default = "http_per_s")]
    pub http_per_s: f64,
    /// A guest address's sync messages: a burst, then this many a second.
    #[serde(default = "msg_burst")]
    pub msg_burst: f64,
    #[serde(default = "msg_per_s")]
    pub msg_per_s: f64,
    /// Sync sockets open at once, from one address and in all.
    #[serde(default = "per_ip")]
    pub sockets_per_ip: usize,
    #[serde(default = "sockets")]
    pub sockets_total: usize,
}

impl Config {
    /// A config for `space`, a fork of `from`'s `setlist`, with the default bounds.
    pub fn new(space: &str, from: &str, setlist: &str) -> Config {
        Config {
            space: space.into(),
            from: from.into(),
            setlist: setlist.into(),
            every_s: every(),
            max_blob_bytes: blob(),
            max_total_bytes: total(),
            max_doc_bytes: doc(),
            include: Vec::new(),
            http_burst: http_burst(),
            http_per_s: http_per_s(),
            msg_burst: msg_burst(),
            msg_per_s: msg_per_s(),
            sockets_per_ip: per_ip(),
            sockets_total: sockets(),
        }
    }

    /// Why this config cannot run, or `Ok`.
    ///
    /// # Errors
    ///
    /// A space or org that is not a slug, the sandbox over its own source,
    /// or a bound of nothing.
    pub fn check(&self) -> Result<(), String> {
        let slug = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        };
        if !slug(&self.space) || !slug(&self.from) {
            return Err("sandbox space and from are org slugs (letters, digits, - and _)".into());
        }
        if self.space == self.from {
            return Err(
                "the sandbox's space is the org it forks: it would write to the real documents"
                    .into(),
            );
        }
        if self.setlist.trim().is_empty() || self.setlist.contains('/') {
            return Err("sandbox setlist is a setlist's name".into());
        }
        if self.every_s == 0
            || self.max_blob_bytes == 0
            || self.max_total_bytes == 0
            || self.max_doc_bytes == 0
            || self.sockets_per_ip == 0
            || self.sockets_total == 0
        {
            return Err("sandbox bounds must be above zero".into());
        }
        Ok(())
    }

    /// Read from the JSON at `file`.
    ///
    /// # Errors
    ///
    /// The file cannot be read, is not a config, or [`Config::check`] refuses it.
    pub fn read(file: &Path) -> Result<Config, String> {
        let json = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let cfg: Config =
            serde_json::from_str(&json).map_err(|e| format!("{}: {e}", file.display()))?;
        cfg.check()
            .map_err(|e| format!("{}: {e}", file.display()))?;
        Ok(cfg)
    }
}

/// What the sessions are told of: how many resets so far, and whether it is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Phase {
    pub epoch: u64,
    pub on: bool,
}

/// The guests' blobs: in memory, and counted.
struct Volatile {
    store: BlobStore,
    sizes: HashMap<String, u64>,
    total: u64,
    /// The hashes of the forked tree: what a guest may ask to be signed.
    seed: HashSet<String>,
}

impl Volatile {
    fn fresh(seed: HashSet<String>) -> Volatile {
        Volatile {
            store: StorageConfig::Memory.blobs().expect("a memory store opens"),
            sizes: HashMap::new(),
            total: 0,
            seed,
        }
    }
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

#[derive(Default)]
struct Limits {
    http: Mutex<HashMap<IpAddr, Bucket>>,
    msgs: Mutex<HashMap<IpAddr, Bucket>>,
    sockets: Mutex<(HashMap<IpAddr, usize>, usize)>,
}

fn take(map: &Mutex<HashMap<IpAddr, Bucket>>, ip: IpAddr, burst: f64, per_s: f64) -> bool {
    let mut m = map.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if m.len() > 10_000 {
        m.retain(|_, b| now.duration_since(b.at) < Duration::from_secs(600));
    }
    let b = m.entry(ip).or_insert(Bucket {
        tokens: burst,
        at: now,
    });
    let refill = now.duration_since(b.at).as_secs_f64() * per_s;
    b.tokens = (b.tokens + refill).min(burst);
    b.at = now;
    if b.tokens >= 1.0 {
        b.tokens -= 1.0;
        true
    } else {
        false
    }
}

/// A guest's place among the open sync sockets, and its messages' budget.
/// Given back when the socket ends, or at once when the connection turns
/// out to be a signed-in person's.
pub struct Slot {
    sb: Arc<Sandbox>,
    ip: IpAddr,
    released: AtomicBool,
}

impl Slot {
    /// A sync message from this address: `false` when it is past its rate.
    pub fn allow_msg(&self) -> bool {
        take(
            &self.sb.limits.msgs,
            self.ip,
            self.sb.cfg.msg_burst,
            self.sb.cfg.msg_per_s,
        )
    }

    /// Give the place back (a signed-in person is not a guest).
    pub fn release(&self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            let mut s = self
                .sb
                .limits
                .sockets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(n) = s.0.get_mut(&self.ip) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    s.0.remove(&self.ip);
                }
            }
            s.1 = s.1.saturating_sub(1);
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.release();
    }
}

/// Marks a request the gate took for a guest's.
#[derive(Clone, Copy, Debug)]
pub struct Guest;

/// Counts a guest connected over `/sync` (the status's `here`).
pub struct Here(Arc<Sandbox>);

impl Drop for Here {
    fn drop(&mut self) {
        self.0.here.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct Sandbox {
    cfg: Config,
    off_file: PathBuf,
    /// What the gate puts in a guest's request, so the node's guards see a
    /// member of `S`: random, per process, never sent out.
    token: String,
    docs: Mutex<HashMap<String, Vec<u8>>>,
    /// Documents of `S` a guest has named since the last reset.
    known: Mutex<HashSet<String>>,
    bytes_in: AtomicU64,
    vol: RwLock<Volatile>,
    state: watch::Sender<Phase>,
    ready: AtomicBool,
    here: AtomicUsize,
    limits: Limits,
    resetting: tokio::sync::Mutex<()>,
    last_reset: Mutex<Instant>,
    last_seed: Mutex<Option<(Vec<u8>, HashSet<String>)>>,
    off_seen: Mutex<Option<(Instant, bool)>>,
    main_blobs: OnceLock<BlobStore>,
}

impl Sandbox {
    /// A sandbox for `cfg`, its switch the file `sandbox.off` in `data`.
    ///
    /// # Errors
    ///
    /// The config is refused ([`Config::check`]).
    pub fn new(cfg: Config, data: &Path) -> Result<Arc<Sandbox>, String> {
        cfg.check()?;
        let mut key = [0u8; 24];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut key)
            .map_err(|_| "no random source".to_string())?;
        let token = format!(
            "sandbox-{}",
            key.iter().map(|b| format!("{b:02x}")).collect::<String>()
        );
        Ok(Arc::new(Sandbox {
            off_file: data.join("sandbox.off"),
            token,
            docs: Mutex::new(HashMap::new()),
            known: Mutex::new(HashSet::new()),
            bytes_in: AtomicU64::new(0),
            vol: RwLock::new(Volatile::fresh(HashSet::new())),
            state: watch::channel(Phase {
                epoch: 0,
                on: false,
            })
            .0,
            ready: AtomicBool::new(false),
            here: AtomicUsize::new(0),
            limits: Limits::default(),
            resetting: tokio::sync::Mutex::new(()),
            last_reset: Mutex::new(Instant::now()),
            last_seed: Mutex::new(None),
            off_seen: Mutex::new(None),
            main_blobs: OnceLock::new(),
            cfg,
        }))
    }

    /// Why a node whose persistent documents are `ids` cannot run this
    /// sandbox: its space already holds documents there (they would be
    /// shadowed, or worse, shown).
    ///
    /// # Errors
    ///
    /// A stored document belongs to the sandbox's space.
    pub fn refuse_if_persisted(cfg: &Config, ids: &[String]) -> Result<(), String> {
        match ids
            .iter()
            .find(|id| drive_proto::org_of(id) == Some(cfg.space.as_str()))
        {
            Some(id) => Err(format!(
                "sandbox space {} already exists in persistent storage ({id}): choose a space no org uses",
                cfg.space
            )),
            None => Ok(()),
        }
    }

    pub fn space(&self) -> &str {
        &self.cfg.space
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Whether guests are let in: a first seed has worked and the switch
    /// file is not there (looked for at most once a second).
    pub fn on(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.switched_off()
    }

    fn switched_off(&self) -> bool {
        let mut seen = self.off_seen.lock().unwrap_or_else(|e| e.into_inner());
        match *seen {
            Some((at, off)) if at.elapsed() < Duration::from_secs(1) => off,
            _ => {
                let off = self.off_file.exists();
                *seen = Some((Instant::now(), off));
                off
            }
        }
    }

    /// Look at the switch now, not within a second (tests).
    #[doc(hidden)]
    pub fn refresh(&self) -> bool {
        *self.off_seen.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.on()
    }

    /// Hear resets and the switch.
    pub fn watch(&self) -> watch::Receiver<Phase> {
        self.state.subscribe()
    }

    pub fn epoch(&self) -> u64 {
        self.state.borrow().epoch
    }

    /// How many guests are connected over `/sync`.
    pub fn here(&self) -> usize {
        self.here.load(Ordering::Acquire)
    }

    pub(crate) fn arrived(self: &Arc<Self>) -> Here {
        self.here.fetch_add(1, Ordering::AcqRel);
        Here(self.clone())
    }

    /// The status the apps poll.
    pub fn status(&self) -> serde_json::Value {
        let now = now_ms();
        let every = i64::try_from(self.cfg.every_s).unwrap_or(i64::MAX / 2000) * 1000;
        let resets_at = (now / every + 1) * every;
        serde_json::json!({
            "on": self.on(),
            "space": self.cfg.space,
            "epoch": self.epoch(),
            "resets_at": resets_at,
            "now": now,
            "every_s": self.cfg.every_s,
            "here": self.here(),
        })
    }

    /// Whether `id` is a document of the sandbox's space.
    pub fn owns(&self, id: &str) -> bool {
        drive_proto::org_of(id) == Some(self.cfg.space.as_str())
    }

    /// Whether a guest may open or change `id`: a document of `S`, not its
    /// registry, and one of at most [`MAX_DOCS`].
    pub fn admits(&self, id: &str) -> bool {
        if !self.owns(id) || id == drive_files::space_doc(&self.cfg.space) || id.len() > MAX_ID {
            return false;
        }
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        known.contains(id) || (known.len() < MAX_DOCS && known.insert(id.to_string()))
    }

    /// Take in `n` bytes of a guest's updates: `false` once the documents
    /// have grown past their cap since the last reset.
    pub fn account(&self, n: usize) -> bool {
        let now = self.bytes_in.fetch_add(n as u64, Ordering::AcqRel) + n as u64;
        now <= self.cfg.max_doc_bytes
    }

    // ---- the volatile documents, as `Docs` (rooms.rs) keeps them ----

    pub(crate) fn load_doc(&self, id: &str) -> Option<Vec<u8>> {
        self.docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub(crate) fn save_doc(&self, id: &str, snapshot: Vec<u8>) {
        let mut docs = self.docs.lock().unwrap_or_else(|e| e.into_inner());
        if docs.contains_key(id) || docs.len() < MAX_DOCS {
            docs.insert(id.to_string(), snapshot);
        }
    }

    pub(crate) fn list_docs(&self) -> Vec<(String, u64)> {
        self.docs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(id, s)| (id.clone(), s.len() as u64))
            .collect()
    }

    // ---- the guests' blobs ----

    /// The memory store, when it holds `hash`.
    pub async fn volatile_with(&self, hash: &str) -> Option<BlobStore> {
        let store = self
            .vol
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .store
            .clone();
        store.has(hash).await.ok()?.then_some(store)
    }

    /// Whether a guest may have `hash` signed: one of the forked tree's, or
    /// one a guest put here.
    pub fn allows_hash(&self, hash: &str) -> bool {
        let vol = self.vol.read().unwrap_or_else(|e| e.into_inner());
        vol.seed.contains(hash) || vol.sizes.contains_key(hash)
    }

    /// A guest's blob into memory, refused past a cap or unless its bytes
    /// are its hash's. The answer to send.
    pub async fn put_blob(&self, hash: &str, body: axum::body::Body) -> Response {
        use futures::StreamExt;
        if !valid_hash(hash) {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let max = self.cfg.max_blob_bytes as usize;
        let mut bytes: Vec<u8> = Vec::new();
        let mut stream = body.into_data_stream();
        while let Some(piece) = stream.next().await {
            let Ok(piece) = piece else {
                return StatusCode::BAD_REQUEST.into_response();
            };
            if bytes.len() + piece.len() > max {
                return (StatusCode::PAYLOAD_TOO_LARGE, "a demo blob is too big").into_response();
            }
            bytes.extend_from_slice(&piece);
        }
        if drive_files::hash::of_bytes(&bytes) != hash {
            return StatusCode::BAD_REQUEST.into_response();
        }
        let store = {
            let mut vol = self.vol.write().unwrap_or_else(|e| e.into_inner());
            if vol.sizes.contains_key(hash) {
                return StatusCode::CREATED.into_response();
            }
            if vol.total + bytes.len() as u64 > self.cfg.max_total_bytes {
                return (
                    StatusCode::INSUFFICIENT_STORAGE,
                    "the demo is full until it resets",
                )
                    .into_response();
            }
            vol.total += bytes.len() as u64;
            vol.sizes.insert(hash.to_string(), bytes.len() as u64);
            vol.store.clone()
        };
        match store.put_checked(hash, bytes).await {
            Ok(()) => StatusCode::CREATED.into_response(),
            Err(_) => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    // ---- limits ----

    pub fn allow_http(&self, ip: IpAddr) -> bool {
        take(
            &self.limits.http,
            ip,
            self.cfg.http_burst,
            self.cfg.http_per_s,
        )
    }

    /// A place among the open sync sockets for `ip`, or `None` when it or
    /// the node is full.
    pub fn slot(self: &Arc<Self>, ip: IpAddr) -> Option<Arc<Slot>> {
        {
            let mut s = self
                .limits
                .sockets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mine = s.0.get(&ip).copied().unwrap_or(0);
            if mine >= self.cfg.sockets_per_ip || s.1 >= self.cfg.sockets_total {
                return None;
            }
            *s.0.entry(ip).or_insert(0) += 1;
            s.1 += 1;
        }
        Some(Arc::new(Slot {
            sb: self.clone(),
            ip,
            released: AtomicBool::new(false),
        }))
    }

    // ---- starting and resetting ----

    /// Start: the first fork, then the clock (the switch looked at every
    /// second, a reset the timer missed made up for).
    pub async fn start(self: &Arc<Self>, rooms: Arc<Rooms>, blobs: BlobStore) {
        let _ = self.main_blobs.set(blobs);
        if let Err(why) = self.reset(&rooms).await {
            tracing::error!(sandbox.space = %self.cfg.space, sandbox.why = %why, "the sandbox could not fork its setlist; it stays off and tries again");
        }
        let sb = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                sb.tick(&rooms).await;
            }
        });
    }

    /// One second of the clock.
    pub async fn tick(&self, rooms: &Rooms) {
        let since = self
            .last_reset
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed();
        let due = Duration::from_secs(self.cfg.every_s) + SELF_RESET_GRACE;
        let wanted = !self.ready.load(Ordering::Acquire) && since >= Duration::from_secs(10);
        if wanted || since >= due {
            if let Err(why) = self.reset(rooms).await {
                tracing::error!(sandbox.why = %why, "a sandbox reset failed");
            } else if !wanted {
                tracing::warn!(
                    sandbox.late_s = since.as_secs(),
                    "no reset came from the timer: reset by the node itself"
                );
            }
        }
        self.publish();
    }

    fn publish(&self) {
        let on = self.on();
        self.state.send_if_modified(|s| {
            let changed = s.on != on;
            s.on = on;
            changed
        });
    }

    /// Throw away what the guests made (documents and blobs), fork the
    /// real setlist again, and tell the connected guests. The new epoch.
    ///
    /// # Errors
    ///
    /// The node is not started, or there is no fork to go back to (a
    /// failed re-fork goes back to the last good one).
    pub async fn reset(&self, rooms: &Rooms) -> Result<u64, String> {
        let _one = self.resetting.lock().await;
        let blobs = self
            .main_blobs
            .get()
            .ok_or("the sandbox is not started")?
            .clone();
        let fresh = seed(&self.cfg, rooms, &blobs).await;
        let (snapshot, hashes) = match fresh {
            Ok(forked) => {
                *self.last_seed.lock().unwrap_or_else(|e| e.into_inner()) = Some(forked.clone());
                forked
            }
            Err(why) => {
                let kept = self
                    .last_seed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match kept {
                    Some(old) => {
                        tracing::warn!(sandbox.why = %why, "the sandbox could not fork again; back to the last fork");
                        old
                    }
                    None => return Err(why),
                }
            }
        };
        let files = drive_files::files_doc(&self.cfg.space);
        let gone = rooms
            .sync
            .discard_prefix(&format!("{}/", self.cfg.space), || {
                let mut docs = self.docs.lock().unwrap_or_else(|e| e.into_inner());
                docs.clear();
                docs.insert(files.clone(), snapshot);
                let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
                known.clear();
                known.insert(files.clone());
                self.bytes_in.store(0, Ordering::Release);
                *self.vol.write().unwrap_or_else(|e| e.into_inner()) = Volatile::fresh(hashes);
            })
            .await;
        *self.last_reset.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.ready.store(true, Ordering::Release);
        let on = self.on();
        let mut epoch = 0;
        self.state.send_modify(|s| {
            s.epoch += 1;
            s.on = on;
            epoch = s.epoch;
        });
        tracing::info!(sandbox.space = %self.cfg.space, sandbox.epoch = epoch, sandbox.rooms_dropped = gone, sandbox.here = self.here(), "the sandbox was reset");
        Ok(epoch)
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

// ---- forking the real setlist ----

struct Plan {
    /// Each setlist file of `Studio/Setlists`: its path and its hash.
    setlists: Vec<(String, String)>,
    /// Each song folder's path and its `.song` file's hash.
    songs: Vec<(String, Option<String>)>,
}

fn plan(d: &LoroDoc) -> Plan {
    let setlists = match tree::resolve(d, "Studio/Setlists").flatten() {
        Some(dir) if dir.dir => tree::children(d, Some(dir.id))
            .into_iter()
            .filter(|e| !e.dir && e.name.ends_with(".setlist") && !e.hash.is_empty())
            .map(|e| (format!("Studio/Setlists/{}", e.name), e.hash))
            .collect(),
        _ => Vec::new(),
    };
    let songs = match tree::resolve(d, "Studio/Songs").flatten() {
        Some(dir) if dir.dir => tree::children(d, Some(dir.id))
            .into_iter()
            .filter(|e| e.dir)
            .map(|folder| {
                let song = tree::children(d, Some(folder.id))
                    .into_iter()
                    .find(|c| !c.dir && c.name.ends_with(".song") && !c.hash.is_empty())
                    .map(|c| c.hash);
                (format!("Studio/Songs/{}", folder.name), song)
            })
            .collect(),
        _ => Vec::new(),
    };
    Plan { setlists, songs }
}

/// The song ids a setlist's text names (`{id 2, song fire, title "Fire"}`).
pub fn song_ids(setlist: &str) -> HashSet<String> {
    setlist
        .lines()
        .filter_map(|line| {
            let rest = &line[line.find("song ")? + 5..];
            let id = rest.split([',', '}']).next()?.trim();
            (!id.is_empty() && !id.contains('"')).then(|| id.to_string())
        })
        .collect()
}

/// A setlist file's `id` and `name` lines (`id recital`, `name "Recital"`).
pub fn setlist_names(setlist: &str) -> (Option<String>, Option<String>) {
    let line = |key: &str| {
        setlist
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| v.trim().trim_matches('"').to_string())
    };
    (line("id "), line("name "))
}

/// A `.song` file's id (`id fire`).
pub fn song_id(song: &str) -> Option<String> {
    song.lines()
        .find_map(|line| line.strip_prefix("id "))
        .map(|id| id.trim().to_string())
}

async fn read_text(blobs: &BlobStore, hash: &str) -> Result<String, String> {
    let bytes = blobs
        .get(hash)
        .await
        .map_err(|e| format!("blob {hash}: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The tree of the forked setlist: `(snapshot, hashes it names)`.
async fn seed(
    cfg: &Config,
    rooms: &Rooms,
    blobs: &BlobStore,
) -> Result<(Vec<u8>, HashSet<String>), String> {
    let src = drive_files::files_doc(&cfg.from);
    let found = rooms.peek(&src, plan).await;
    // The setlist asked for, by id or name, or its file's name.
    let mut chosen = None;
    for (path, hash) in &found.setlists {
        let text = read_text(blobs, hash).await?;
        let (id, name) = setlist_names(&text);
        let stem = path
            .rsplit('/')
            .next()
            .and_then(|f| f.strip_suffix(".setlist"));
        if [id.as_deref(), name.as_deref(), stem].contains(&Some(cfg.setlist.as_str())) {
            chosen = Some((path.clone(), text));
            break;
        }
    }
    let (setlist_path, setlist_text) = chosen.ok_or_else(|| {
        format!(
            "{} has no setlist {:?} (by id or name) under Studio/Setlists",
            cfg.from, cfg.setlist
        )
    })?;
    let wanted = song_ids(&setlist_text);
    let mut folders = Vec::new();
    for (folder, hash) in found.songs {
        let Some(hash) = hash else { continue };
        match read_text(blobs, &hash).await {
            Ok(text) if song_id(&text).is_some_and(|id| wanted.contains(&id)) => {
                folders.push(folder)
            }
            Ok(_) => {}
            Err(why) => {
                tracing::warn!(sandbox.folder = %folder, sandbox.why = %why, "a song's file could not be read; its folder is left out")
            }
        }
    }
    if !wanted.is_empty() && folders.is_empty() {
        return Err(format!(
            "none of {setlist_path}'s {} songs has a folder under Studio/Songs",
            wanted.len()
        ));
    }
    let include = cfg.include.clone();
    rooms
        .peek(&src, move |d| {
            let dst = LoroDoc::new();
            let mut made: HashMap<String, TreeID> = HashMap::new();
            let mut hashes = HashSet::new();
            for path in std::iter::once(&setlist_path)
                .chain(&folders)
                .chain(&include)
            {
                copy_path(d, &dst, path, &mut made, &mut hashes)?;
            }
            dst.commit();
            let snapshot = dst
                .export(ExportMode::Snapshot)
                .map_err(|e| e.to_string())?;
            Ok((snapshot, hashes))
        })
        .await
}

/// `path` of `src` into `dst`, with its folders on the way and all that is under it.
fn copy_path(
    src: &LoroDoc,
    dst: &LoroDoc,
    path: &str,
    made: &mut HashMap<String, TreeID>,
    hashes: &mut HashSet<String>,
) -> Result<(), String> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let mut src_parent: Option<TreeID> = None;
    let mut dst_parent: Option<TreeID> = None;
    let mut so_far = String::new();
    for (i, part) in parts.iter().enumerate() {
        let Some(entry) = tree::lookup(src, src_parent, part) else {
            tracing::warn!(sandbox.path = %path, "a path to fork is not in the tree");
            return Ok(());
        };
        if !so_far.is_empty() {
            so_far.push('/');
        }
        so_far.push_str(part);
        if i + 1 == parts.len() {
            return copy_subtree(src, dst, &entry, dst_parent, &so_far, made, hashes);
        }
        dst_parent = Some(match made.get(&so_far) {
            Some(id) => *id,
            None => {
                let id = tree::copy_entry(dst, dst_parent, &entry).map_err(|e| e.to_string())?;
                made.insert(so_far.clone(), id);
                id
            }
        });
        src_parent = Some(entry.id);
    }
    Ok(())
}

fn copy_subtree(
    src: &LoroDoc,
    dst: &LoroDoc,
    entry: &tree::Entry,
    parent: Option<TreeID>,
    path: &str,
    made: &mut HashMap<String, TreeID>,
    hashes: &mut HashSet<String>,
) -> Result<(), String> {
    if made.contains_key(path) {
        return Ok(());
    }
    let id = tree::copy_entry(dst, parent, entry).map_err(|e| e.to_string())?;
    made.insert(path.to_string(), id);
    if entry.dir {
        for child in tree::children(src, Some(entry.id)) {
            copy_subtree(
                src,
                dst,
                &child,
                Some(id),
                &format!("{path}/{}", child.name),
                made,
                hashes,
            )?;
        }
    } else if !entry.hash.is_empty() {
        hashes.insert(entry.hash.clone());
    }
    Ok(())
}

// ---- the gate: what a guest may ask the node ----

/// What a request is, to a guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Not the sandbox's business: the node's own rules.
    Open,
    /// Open to a guest, in the space it names (`?space=`).
    Space,
    /// Open to a guest.
    Allowed,
    /// The sync socket: a guest takes a place among the sockets.
    Sync,
    /// Closed to a guest.
    Deny,
    /// Taken and dropped (a page's own traces).
    Drop,
}

/// The class of `method` `path`. Only these routes open to a guest; every
/// other route that needs a sign-in stays closed, as it always was, and
/// those that are listed as closed answer `403`.
pub fn classify(method: &Method, path: &str) -> Class {
    let read = method == Method::GET || method == Method::HEAD;
    match path {
        "/health" | "/sandbox/status" | "/sandbox/reset" => Class::Open,
        "/orgs" if read => Class::Allowed,
        "/tree" | "/tree/file" if read => Class::Space,
        "/media/sign" if method == Method::POST => Class::Space,
        "/sync" => Class::Sync,
        p if p.starts_with("/blobs/") && (read || method == Method::PUT) => Class::Allowed,
        p if p.starts_with("/m/") && read => Class::Allowed,
        p if p.starts_with("/otlp/") => Class::Drop,
        "/orgs" | "/tree" | "/tree/file" | "/media/sign" | "/search" | "/list" | "/copies"
        | "/protection" | "/at-risk" | "/stats" | "/shared" => Class::Deny,
        p if p.starts_with("/orgs/")
            || p.starts_with("/index/")
            || p.starts_with("/fetch/")
            || p.starts_with("/browse/")
            || p.starts_with("/media/")
            || p.starts_with("/blobs/")
            || p.starts_with("/pdf/")
            || p.starts_with("/sidecars/")
            || (p.starts_with("/sidecar/") && !read) =>
        {
            Class::Deny
        }
        _ => Class::Open,
    }
}

/// The address a request is from: the peer's, or (the peer being the
/// proxy on this computer) the last one the proxy wrote down.
pub fn client_ip(peer: Option<SocketAddr>, headers: &HeaderMap) -> IpAddr {
    let peer_ip = peer.map(|a| a.ip());
    if peer_ip.is_none_or(|ip| ip.is_loopback()) {
        let forwarded = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .or_else(|| headers.get("x-real-ip").and_then(|v| v.to_str().ok()))
            .and_then(|v| v.trim().parse::<IpAddr>().ok());
        if let Some(ip) = forwarded {
            return ip;
        }
    }
    peer_ip.unwrap_or(IpAddr::from([0, 0, 0, 0]))
}

fn query_space(uri: &axum::http::Uri) -> Option<String> {
    uri.query()?.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == "space").then(|| v.to_string())
    })
}

fn refuse(status: StatusCode, why: &'static str) -> Response {
    (status, why).into_response()
}

/// The outermost layer of the node's routes: a request with no valid
/// sign-in, while the sandbox is on, is a guest's. Closed routes answer
/// `403`; open ones are rate limited, and carry the guest's own token so
/// the node's guards see a member of `S` and nothing more.
pub async fn gate(
    State(rooms): State<Arc<Rooms>>,
    peer: crate::Remote,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(sb) = rooms.sandbox.clone() else {
        return next.run(req).await;
    };
    let class = classify(req.method(), req.uri().path());
    if class == Class::Open {
        return next.run(req).await;
    }
    let addr = crate::peer_addr(&peer);
    let local = auth::is_local(addr, req.headers());
    let token = auth::bearer(req.headers());
    if rooms
        .auth
        .principal(token.as_deref(), local)
        .await
        .is_some()
        || !sb.on()
    {
        return next.run(req).await;
    }
    let ip = client_ip(addr, req.headers());
    match class {
        Class::Deny => {
            tracing::warn!(auth.outcome = "denied", sandbox.ip = %ip, sandbox.route = req.uri().path(), "a guest asked for a route the sandbox keeps closed");
            return refuse(StatusCode::FORBIDDEN, "the demo does not open this");
        }
        Class::Drop => return StatusCode::NO_CONTENT.into_response(),
        _ => {}
    }
    if !sb.allow_http(ip) {
        let mut r = refuse(StatusCode::TOO_MANY_REQUESTS, "slow down");
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        return r;
    }
    if class == Class::Space && query_space(req.uri()).as_deref() != Some(sb.space()) {
        return refuse(StatusCode::FORBIDDEN, "the demo opens only its own space");
    }
    // Only a browser (it names its origin) joins as a guest: a device or an
    // agent with no sign-in is turned away at its first message.
    if class == Class::Sync && req.headers().contains_key(header::ORIGIN) {
        match sb.slot(ip) {
            Some(slot) => {
                req.extensions_mut().insert(slot);
            }
            None => {
                let mut r = refuse(StatusCode::TOO_MANY_REQUESTS, "too many demo connections");
                r.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
                return r;
            }
        }
    }
    if class != Class::Sync
        && let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", sb.token()))
    {
        req.headers_mut().insert(header::AUTHORIZATION, v);
        req.headers_mut().remove(header::COOKIE);
    }
    req.extensions_mut().insert(Guest);
    next.run(req).await
}

/// The blob routes' first layer: a guest's `PUT` goes to memory, and a
/// blob a guest put is read from memory, whoever asks.
pub async fn blobs_gate(
    State(rooms): State<Arc<Rooms>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(sb) = rooms.sandbox.clone() else {
        return next.run(req).await;
    };
    let Some(hash) = req.uri().path().strip_prefix("/blobs/").map(str::to_string) else {
        return next.run(req).await;
    };
    match *req.method() {
        Method::PUT if req.extensions().get::<Guest>().is_some() => {
            sb.put_blob(&hash, req.into_body()).await
        }
        Method::GET | Method::HEAD => match sb.volatile_with(&hash).await {
            Some(_) if req.method() == Method::HEAD => StatusCode::OK.into_response(),
            Some(store) => {
                let query = Query::try_from_uri(req.uri())
                    .map(|q| q.0)
                    .unwrap_or_default();
                crate::get_blob_ranged(
                    UrlPath(hash),
                    Query(query),
                    req.headers().clone(),
                    State(store),
                )
                .await
                .unwrap_or_else(IntoResponse::into_response)
            }
            None => next.run(req).await,
        },
        _ => next.run(req).await,
    }
}

/// `GET /sandbox/status`.
pub async fn status(State(rooms): State<Arc<Rooms>>) -> Response {
    let Some(sb) = &rooms.sandbox else {
        return (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({ "on": false })),
        )
            .into_response();
    };
    let mut r = axum::Json(sb.status()).into_response();
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// `POST /sandbox/reset`: from this computer itself only (the timer's `curl`).
pub async fn reset(
    State(rooms): State<Arc<Rooms>>,
    peer: crate::Remote,
    headers: HeaderMap,
) -> Response {
    let Some(sb) = &rooms.sandbox else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !auth::is_local(crate::peer_addr(&peer), &headers) {
        tracing::warn!(
            auth.outcome = "denied",
            "a sandbox reset was asked for from outside this computer"
        );
        return refuse(
            StatusCode::FORBIDDEN,
            "a reset is this computer's to ask for",
        );
    }
    match sb.reset(&rooms).await {
        Ok(epoch) => {
            let mut r = axum::Json(serde_json::json!({ "epoch": epoch })).into_response();
            r.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            r
        }
        Err(why) => {
            tracing::error!(sandbox.why = %why, "a sandbox reset failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "the sandbox could not fork its setlist",
            )
                .into_response()
        }
    }
}

/// For handlers that must know a guest asked.
pub type MaybeGuest = Option<Extension<Guest>>;

#[cfg(test)]
mod tests;
