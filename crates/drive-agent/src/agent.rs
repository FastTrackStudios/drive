//! The agent's core, shared by its commands and its file system: this
//! device's config, its cache of blobs, moving blobs to and from storage,
//! and each file's sync state.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use drive_files::blob::BlobStore;
use drive_files::space::{self, Device};
use drive_files::storage::StorageConfig;
use drive_files::tree::{self, Entry};
use drive_files::{files_doc, hash, space_doc};
use drive_native::Drive;
use loro::{LoroDoc, TreeID};
use serde::{Deserialize, Serialize};

/// One storage this device runs, with its credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnStorage {
    pub id: String,
    pub name: String,
    pub config: StorageConfig,
}

/// This device's config (in its data folder; never synced).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// The node's sync address: `ws://host:port/sync`.
    pub node: String,
    pub space: String,
    pub device_id: String,
    pub device_name: String,
    #[serde(default)]
    pub storages: Vec<OwnStorage>,
    /// Files kept here always (their tree ids).
    #[serde(default)]
    pub pins: Vec<String>,
    /// The issuer's session for this device (`drive sign-in`): the
    /// node asks for one when it is reached from another computer. Kept
    /// only in this file (mode 600).
    #[serde(default)]
    pub token: Option<String>,
    /// When that session runs out (RFC 3339), and whose it is. With no
    /// session: when it ended, and this device must sign in again.
    #[serde(default)]
    pub token_expires: Option<String>,
    /// When it began, as the issuer said (RFC 3339): it is renewed once
    /// half of its life is over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_since: Option<String>,
    #[serde(default)]
    pub signed_in_as: Option<String>,
    /// The issuer that session is from (`drive sign-in` writes it): asked
    /// for this device's statement, and whose keys check its peers'
    /// (drive#183). None: the server's `--issuer`, else the node's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    /// Other Drives to sync the space's documents with over iroh, by
    /// address (a ticket, or an endpoint id): for a fresh device that
    /// doesn't have the registry yet (drive#215). Those in the registry
    /// are found there.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
    /// Whether this device may let go of its copies of Drive files once a
    /// storage holds them (eviction, unpinning). Off unless turned on by
    /// hand: until there are verified second copies, Drive keeps every
    /// byte it has.
    #[serde(default)]
    pub allow_evict: bool,
    /// The iroh relays for file transfers between devices, in order: a
    /// list (`["https://relay.example.com", "n0"]`) or one string, entries
    /// separated by commas; `n0` is n0's public relays. None: ours, then
    /// n0's (`drive_net::DEFAULT_RELAYS`, docs/transfer.md). A list
    /// replaces the default; `DRIVE_RELAY` overrides both.
    #[serde(default, deserialize_with = "relay_list")]
    pub relay: Option<String>,
    /// Whether file rules may move or rename files in this device's
    /// locations (docs/rules.md). Off unless turned on by hand; even on, a
    /// move is a verified copy and the original goes to the location's
    /// `.drive-trash`, never deleted.
    #[serde(default)]
    pub allow_rule_moves: bool,
    /// kache build caches shared with this device's build group
    /// (docs/kache.md): its port, how much is kept here.
    #[serde(default)]
    pub kache: crate::kache::Settings,
    /// Files for apps (docs/app-files.md): the app cache's budget, and a
    /// loopback port beside the socket.
    #[serde(default)]
    pub apps: crate::apps::Settings,
    /// The server this process runs beside the agent (`drive serve`,
    /// `drive mount`; drive#215): on by default when `node` is on this
    /// machine. `--server`, `--no-server` and `--server-<flag>` override it.
    #[serde(
        default,
        skip_serializing_if = "crate::server::ServerConfig::is_default"
    )]
    pub server: crate::server::ServerConfig,
    /// Search (drive#215): whether this device keeps every location's
    /// index to answer searches itself (`catalog = "full"`, the default)
    /// or asks a peer that does (`"peer"`, for small devices).
    #[serde(
        default,
        skip_serializing_if = "crate::search::SearchConfig::is_default"
    )]
    pub search: crate::search::SearchConfig,
    /// This device's files stay on it ([`crate::stay_home`]). Never taken
    /// back, and never read from anywhere but this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stay_home: Option<crate::stay_home::Settings>,
}

impl Config {
    pub fn load(dir: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(dir.join("config.json")).map_err(|_| {
            format!(
                "no config in {}: run `drive init` or `join` first",
                dir.display()
            )
        })?;
        serde_json::from_str(&text).map_err(|e| format!("config: {e}"))
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let _lock = crate::session::config_lock(dir)?;
        // A pin, budget or storage change can come from a process that
        // loaded the config before another process rotated the session.
        let mut next = self.clone();
        if dir
            .join("config.json")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            let saved = Config::load(dir)?;
            if self.same_device(&saved) && self.token != saved.token {
                next.take_session(&saved);
            }
            // Files that stay here go on staying, also when the device
            // joins again.
            next.stay_home = next.stay_home.or(saved.stay_home);
        }
        next.write_config(dir)
    }

    pub(crate) fn same_device(&self, other: &Self) -> bool {
        self.device_id == other.device_id && self.node == other.node
    }

    pub(crate) fn take_session(&mut self, saved: &Self) {
        self.token.clone_from(&saved.token);
        self.token_expires.clone_from(&saved.token_expires);
        self.token_since.clone_from(&saved.token_since);
        self.signed_in_as.clone_from(&saved.signed_in_as);
        self.issuer.clone_from(&saved.issuer);
    }

    pub fn save_session(&self, dir: &Path) -> Result<(), String> {
        let _lock = crate::session::config_lock(dir)?;
        if !dir
            .join("config.json")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return self.write_config(dir);
        }
        let mut saved = Config::load(dir)?;
        if !self.same_device(&saved) {
            return Err("device changed during sign-in".into());
        }
        saved.take_session(self);
        saved.write_config(dir)
    }

    pub(crate) fn write_config(&self, dir: &Path) -> Result<(), String> {
        let path = dir.join("config.json");
        // Credentials inside: readable by this user only, from the start.
        drive_local::write_private(
            &path,
            serde_json::to_string_pretty(self)
                .expect("a config serializes")
                .as_bytes(),
        )
        .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The node's HTTP address, from its sync address.
    pub fn node_http(&self) -> String {
        self.node
            .replacen("wss://", "https://", 1)
            .replacen("ws://", "http://", 1)
            .trim_end_matches("/sync")
            .trim_end_matches('/')
            .to_string()
    }
}

/// A busy mark of [`Agent::busy_while`], taken off when dropped.
struct Busy<'a> {
    agent: &'a Agent,
    key: String,
    state: State,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.agent.mark(&self.key, self.state, false);
    }
}

/// A file's sync state on this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum State {
    /// In the tree; its bytes are not here.
    Cloud,
    Downloading,
    /// Its bytes are here (may be evicted).
    Local,
    /// Always kept here.
    Pinned,
    /// A plain file on this disk: in a folder this device has a working
    /// copy of.
    InPlace,
    /// Changed here; going to storage.
    Uploading,
    /// Made on another device; its bytes have not arrived anywhere yet.
    Waiting,
    Folder,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Cloud => "cloud",
            State::Downloading => "downloading",
            State::Local => "local",
            State::Pinned => "pinned",
            State::InPlace => "here",
            State::Uploading => "uploading",
            State::Waiting => "waiting",
            State::Folder => "folder",
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            State::Cloud => "☁",
            State::Downloading => "↓",
            State::Local => "✓",
            State::Pinned => "●",
            State::InPlace => "⌂",
            State::Uploading => "↑",
            State::Waiting => "…",
            State::Folder => " ",
        }
    }
}

pub struct Agent {
    pub dir: PathBuf,
    pub cfg: Mutex<Config>,
    pub drive: Drive,
    /// This device's files stay on it.
    pub(crate) home: Option<std::sync::Arc<crate::stay_home::Home>>,
    pub files: LoroDoc,
    pub space: LoroDoc,
    pub outgoing: LoroDoc,
    /// The spine: the kinds apps register (which of them to keep available).
    pub spine: LoroDoc,
    pub files_id: String,
    pub space_id: String,
    pub(crate) stores: Vec<(String, BlobStore)>,
    pub(crate) http: Mutex<reqwest::Client>,
    /// A renewed session the config does not have yet.
    pub(crate) unsaved: crate::session::Unsaved,
    busy: Mutex<HashSet<(String, State)>>,
    /// One save of a tree file's content at a time: what it replaces is read
    /// and replaced in one go.
    saving: Mutex<()>,
    /// This device's iroh endpoint serving its files (docs/transfer.md),
    /// once the daemon has started it.
    pub provider: std::sync::OnceLock<drive_transfer::Provider>,
    /// Who that endpoint lets in (drive#183: device statements).
    pub door: std::sync::OnceLock<std::sync::Arc<crate::vouch::Door>>,
    /// The rooms of the server this process runs, once open: shared with
    /// the account's other Drives (crate::mesh).
    pub server_rooms: std::sync::OnceLock<crate::server::RoomsCell>,
    /// What this device says it speaks in the registry, beyond the build's
    /// own: it holds a device statement; it shares its documents.
    pub holds_statement: std::sync::atomic::AtomicBool,
    pub peer_sync: std::sync::atomic::AtomicBool,
    /// What apps hold pinned here (docs/app-files.md): never evicted.
    pub leases: crate::apps::Leases,
    /// Every location's index, decoded once and shared until its file
    /// changes: a big disk's index is millions of entries, and placement,
    /// the view, the rules and the tags each read every index often.
    /// Locations whose index changed here but did not reach the node:
    /// published again on a later walk, changed or not, each failure
    /// waiting longer ([`crate::places::Unpublished`]).
    pub(crate) unpublished: Mutex<HashMap<String, crate::places::Unpublished>>,
    /// Locations whose folder walk is still running, also one given up
    /// on because its filesystem stopped answering (`crate::stall`): not
    /// walked again until that walk ends.
    pub(crate) walking: crate::stall::InFlight,
    /// Every location's index (drive#47): this process's own database
    /// when it is the running agent (or none runs), else asked of the
    /// running agent over the app socket (drive#157).
    pub(crate) index_db: crate::indexes::Indexes,
    /// Each other device's location: the published index (its registry
    /// `built`) this device last downloaded, so it is not fetched again.
    pub(crate) fetched: Mutex<std::collections::HashMap<String, i64>>,
    /// Blobs written here still to be sent to the node (write-back).
    pub pending: crate::pending::Pending,
    /// Downloads under way for [`Agent::fetch_once`], by hash.
    in_flight: Mutex<std::collections::HashMap<String, InFlight>>,
    /// The apps' peer protocol (set by [`crate::apps::Apps::open`]): how a
    /// blob only another device keeps is fetched from it over iroh.
    peers: std::sync::OnceLock<std::sync::Weak<crate::apps::Apps>>,
    /// The working copies' files by hash, for peers ([`crate::working`]).
    pub(crate) working_files: crate::working::by_hash::ByHash,
    /// When they were last looked through, for this device's presence.
    pub(crate) looked: crate::working::status::Looked,
    pub(crate) working: crate::working::Memory,
    /// Woken when a working copy should be reconciled soon: a file of one
    /// changed before its upload, so the tree points at bytes nobody has
    /// until the next pass sends the new ones (the daemon listens).
    pub(crate) reconcile_soon: tokio::sync::Notify,
    /// Folders asked to be kept in the Drive, not done yet.
    pub(crate) keeping: crate::keep::Asked,
    /// Woken when a share link is made or changed: what it shows is hashed
    /// now, not at the next pass (the daemon listens).
    pub(crate) hash_soon: tokio::sync::Notify,
    /// Bytes the last placement pass had no room for.
    pub(crate) no_room: std::sync::atomic::AtomicU64,
}

/// How long [`Agent::start`] waits for the node's copies before going on
/// with this device's own (offline).
const FIRST_SYNC: std::time::Duration = std::time::Duration::from_secs(4);

/// The space's registry did not arrive from the node in time.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the node at {node} did not send the space's registry within {within:?}: is it reachable, \
     is this device's sign-in still good for it (`drive sign-in`), and is the space name right?"
)]
pub struct RegistryNotReceived {
    pub node: String,
    pub within: std::time::Duration,
}

/// One download of [`Agent::fetch_once`], awaited by everyone asking.
pub(crate) type InFlight =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<PathBuf, String>>>;

impl Agent {
    /// Clone the pool, not its lock, for the lifetime of a request.
    pub fn http(&self) -> reqwest::Client {
        self.http.lock().expect("http").clone()
    }

    /// Connect, open the space's documents, and wait for the node's copy
    /// (or go on with this device's own after a few seconds: offline).
    pub async fn start(dir: &Path, cfg: Config) -> Agent {
        let author = cfg.device_name.clone();
        let agent = Agent::start_with(dir, cfg, &author, dir.join("state")).await;
        agent.announce();
        agent
    }

    /// [`Agent::start`], with the name every edit records as its author in
    /// the documents' history, its own folder for the documents' copies,
    /// and without saying this device is here (the MCP server: an AI agent
    /// working through this device is not its agent).
    pub async fn start_with(dir: &Path, cfg: Config, author: &str, state: PathBuf) -> Agent {
        Agent::start_waiting(dir, cfg, author, state, FIRST_SYNC).await
    }

    /// [`Agent::start_with`], waiting at most `first_sync` for the node's
    /// copies of the files and the registry before going on with this
    /// device's own. A fresh device has no copy: it asks
    /// [`Agent::registry`] for the registry before it reads it.
    pub async fn start_waiting(
        dir: &Path,
        cfg: Config,
        author: &str,
        state: PathBuf,
        first_sync: std::time::Duration,
    ) -> Agent {
        let drive = Drive::connect_with(&cfg.node, author, state, cfg.token.clone()).await;
        let files_id = files_doc(&cfg.space);
        let space_id = space_doc(&cfg.space);
        let files = drive.open(&files_id).await;
        let space = drive.open(&space_id).await;
        let outgoing = drive.open(&drive_files::links::links_doc(&cfg.space)).await;
        let spine = drive.open(&drive_spine::spine_doc(&cfg.space)).await;
        let _ = tokio::time::timeout(first_sync, async {
            drive.synced(&files_id).await;
            drive.synced(&space_id).await;
        })
        .await;
        let stores = cfg
            .storages
            .iter()
            .filter_map(|s| s.config.blobs().ok().map(|b| (s.id.clone(), b)))
            .collect();
        let _ = std::fs::create_dir_all(dir.join("cache"));
        // Every HTTP call to the node carries this device's session, as the
        // sync connection does: a node reached from another computer refuses
        // uploads (an index, a blob) without it.
        let http = http_client(cfg.token.as_deref());
        let index_db = crate::indexes::Indexes::new(dir);
        import_index_files(dir, &index_db).await;
        let home = cfg.stay_home.is_some();
        let home = home.then(|| std::sync::Arc::new(crate::stay_home::Home::new(dir)));
        Agent {
            dir: dir.to_path_buf(),
            home,
            cfg: Mutex::new(cfg),
            drive,
            files,
            space,
            outgoing,
            spine,
            files_id,
            space_id,
            stores,
            http: Mutex::new(http),
            unsaved: Default::default(),
            busy: Mutex::new(HashSet::new()),
            saving: Mutex::new(()),
            provider: std::sync::OnceLock::new(),
            door: std::sync::OnceLock::new(),
            server_rooms: std::sync::OnceLock::new(),
            holds_statement: Default::default(),
            peer_sync: Default::default(),
            leases: Default::default(),
            unpublished: Default::default(),
            walking: Default::default(),
            index_db,
            fetched: Default::default(),
            pending: crate::pending::Pending::new(dir),
            in_flight: Default::default(),
            peers: Default::default(),
            working_files: Default::default(),
            looked: Default::default(),
            working: Default::default(),
            reconcile_soon: tokio::sync::Notify::new(),
            keeping: Default::default(),
            hash_soon: tokio::sync::Notify::new(),
            no_room: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Wait until the node has answered for the space's registry, so what
    /// is read from [`Agent::space`] is the space's and not an empty copy
    /// a fresh device has before it arrives.
    ///
    /// # Errors
    /// [`RegistryNotReceived`] when `within` runs out first (the node is
    /// down or slow, refused this device's sign-in, or has no such space).
    pub async fn registry(&self, within: std::time::Duration) -> Result<(), RegistryNotReceived> {
        tokio::time::timeout(within, self.drive.synced(&self.space_id))
            .await
            .map_err(|_| RegistryNotReceived {
                node: self.cfg.lock().expect("cfg").node.clone(),
                within,
            })
    }

    /// Say this device is here (others see it online).
    pub fn announce(&self) {
        let cfg = self.cfg.lock().expect("cfg").clone();
        self.drive.set_presence(
            &self.space_id,
            serde_json::json!({ "hue": 175, "data": {
                "device": cfg.device_id, "agent": true,
                "build": env!("CARGO_PKG_VERSION"),
                // Protocol 4: what this agent speaks (MCP `devices`, the app).
                "protocol": drive_proto::VERSION, "capabilities": self.capabilities(),
                "working": self.looked.said()
            } })
            .to_string(),
        );
    }

    pub fn device_id(&self) -> String {
        self.cfg.lock().expect("cfg").device_id.clone()
    }

    pub fn commit_files(&self) {
        self.drive.commit(&self.files_id);
    }

    pub fn commit_space(&self) {
        self.drive.commit(&self.space_id);
    }

    /// A blob's file in the cache; refused for what is not a hash.
    pub fn cache_path(&self, hash: &str) -> Result<PathBuf, String> {
        Ok(self.dir.join("cache").join(crate::synced::hash(hash)?))
    }

    pub fn is_cached(&self, hash: &str) -> bool {
        self.cached(hash).is_ok_and(|(_, here)| here)
    }

    /// A blob's file in the cache, and whether its bytes are there.
    fn cached(&self, hash: &str) -> Result<(PathBuf, bool), String> {
        let path = self.cache_path(hash)?;
        let here = crate::stream::is_whole(&path, hash);
        Ok((path, here))
    }

    /// Pinned here: read from the space's registry (so the mount, the
    /// command line and every app agree), or this device's own config.
    pub fn is_pinned(&self, e: &Entry) -> bool {
        let me = self.device_id();
        (!e.hash.is_empty()
            && space::holders(&self.space, &e.hash)
                .iter()
                .any(|(who, how)| *who == me && how == "pinned"))
            || space::pins(&self.space, &me).contains(&tree::id_string(e.id))
            || self
                .cfg
                .lock()
                .expect("cfg")
                .pins
                .contains(&tree::id_string(e.id))
    }

    fn mark(&self, key: &str, state: State, on: bool) {
        let mut b = self.busy.lock().expect("busy");
        if on {
            b.insert((key.to_string(), state));
        } else {
            b.remove(&(key.to_string(), state));
        }
    }

    /// `key` marked `state` until the returned guard is dropped: also when
    /// the work is given up on midway (a mount request past its deadline
    /// drops the fetch it waited on, drive#217), so it never stays shown
    /// as under way.
    fn busy_while(&self, key: &str, state: State) -> Busy<'_> {
        self.mark(key, state, true);
        Busy {
            agent: self,
            key: key.to_string(),
            state,
        }
    }

    fn is_busy(&self, key: &str, state: State) -> bool {
        self.busy
            .lock()
            .expect("busy")
            .contains(&(key.to_string(), state))
    }

    /// A file's state on this device.
    pub fn state(&self, e: &Entry) -> State {
        if e.dir {
            return State::Folder;
        }
        let id = tree::id_string(e.id);
        if self.is_busy(&id, State::Uploading) {
            return State::Uploading;
        }
        if e.hash.is_empty() {
            return State::Waiting;
        }
        // Saved here, its bytes not on the node yet (write-back).
        if self.pending.has(&e.hash) {
            return State::Uploading;
        }
        if self.is_busy(&e.hash, State::Downloading) {
            return State::Downloading;
        }
        if self.is_in_place(e) {
            return State::InPlace;
        }
        match (self.is_cached(&e.hash), self.is_pinned(e)) {
            (true, true) => State::Pinned,
            (true, false) => State::Local,
            (false, _) if self.not_stored_yet(&e.hash) => State::Waiting,
            (false, _) => State::Cloud,
        }
    }

    /// Whether a file of the tree is in a folder on this disk
    /// ([`Agent::in_place`]).
    fn is_in_place(&self, e: &Entry) -> bool {
        let at = tree::path_of(&self.files, e.id);
        matches!(self.spot(&at), Some(crate::adopt::Spot::Here { path, .. }) if path.is_file())
    }

    /// Whether blob `hash` is held only on devices' own disks so far: saved
    /// on another device, which has yet to send it to the node or a storage.
    fn not_stored_yet(&self, hash: &str) -> bool {
        let holders = space::holders(&self.space, hash);
        !holders.is_empty() && !holders.iter().any(|(_, how)| how == "stored")
    }

    /// Who holds a file's bytes, by name (devices and storages).
    pub fn holders(&self, hash: &str) -> Vec<String> {
        let devices = space::devices(&self.space);
        let storages = space::storages(&self.space);
        space::holders(&self.space, hash)
            .into_iter()
            .map(|(who, how)| {
                let name = if who == "node" {
                    "the node".to_string()
                } else if let Some(d) = devices.iter().find(|d| d.id == who) {
                    d.name.clone()
                } else if let Some(s) = storages.iter().find(|s| s.id == who) {
                    s.name.clone()
                } else {
                    who
                };
                format!("{name} ({how})")
            })
            .collect()
    }

    /// Who to ask for a blob that only other devices keep (once).
    pub(crate) fn set_peers(&self, apps: &std::sync::Arc<crate::apps::Apps>) {
        let _ = self.peers.set(std::sync::Arc::downgrade(apps));
    }

    /// What device `device`'s agent says it speaks (its presence, protocol
    /// 4); `None` while it is not connected.
    pub(crate) fn speaking(&self, device: &str) -> Option<drive_proto::Speaking> {
        self.drive
            .others(&self.space_id)
            .into_iter()
            .find_map(|(_, _, json)| {
                let v = serde_json::from_str::<serde_json::Value>(&json).ok()?;
                (v["data"]["device"].as_str()? == device).then(|| speaking_of(&v["data"]))
            })
    }

    /// The peer protocol, when this device may read `device`'s files
    /// straight from it over iroh (drive#37): this device serves over
    /// iroh, `device` has an endpoint in the registry, and its agent is
    /// connected and says it speaks protocol 4 with [`drive_proto::cap::PROVIDE`].
    /// Otherwise (`None`: an agent of version 3, an older one, one that is
    /// off) its files come through the node as before.
    pub(crate) fn direct_to(&self, device: &str) -> Option<std::sync::Arc<crate::apps::Apps>> {
        if device == self.device_id() || self.provider.get().is_none() {
            return None;
        }
        let apps = self.peers.get().and_then(std::sync::Weak::upgrade)?;
        if !space::endpoints(&self.space).contains_key(device) {
            return None;
        }
        let sp = self.speaking(device)?;
        (sp.version >= 4 && sp.can(drive_proto::cap::PROVIDE)).then_some(apps)
    }

    /// A blob's bytes on this device's disk, fetching them if needed (see
    /// [`Agent::fetch_into`] for from where). Checked against the hash
    /// either way, and written as they come (drive#218: never the whole
    /// blob in memory). Callers go through [`Agent::fetch_once`], so one
    /// blob is never downloaded twice at once.
    async fn fetch(&self, hash: &str) -> Result<PathBuf, String> {
        let (path, here) = self.cached(hash)?;
        if here {
            return Ok(path);
        }
        let busy = self.busy_while(hash, State::Downloading);
        let result =
            crate::stream::into_place(
                &path,
                |tmp| async move { self.fetch_into(hash, &tmp).await },
            )
            .await;
        drop(busy);
        result?;
        let _ = space::set_held(&self.space, &self.device_id(), hash, Some("local"));
        self.commit_space();
        Ok(path)
    }

    /// [`Agent::fetch`] once per blob, however many ask at once: the
    /// first to ask starts the download on its own task, and everyone
    /// asking while it runs waits on that same one. One who gives up
    /// waiting (a mount request past its deadline) leaves it running, so
    /// the next to ask picks it up rather than starting over.
    pub async fn fetch_once(self: &std::sync::Arc<Self>, hash: &str) -> Result<PathBuf, String> {
        use futures::FutureExt;
        let (path, here) = self.cached(hash)?;
        if here {
            return Ok(path);
        }
        let download = {
            let mut m = self.in_flight.lock().expect("in flight");
            match m.get(hash) {
                Some(d) => d.clone(),
                None => {
                    let (a, h) = (self.clone(), hash.to_string());
                    // Taken off once done: under the same lock, so never
                    // before it was put in.
                    let task = tokio::spawn(async move {
                        let r = a.fetch(&h).await;
                        a.in_flight.lock().expect("in flight").remove(&h);
                        r
                    });
                    let d = async move { task.await.map_err(|e| e.to_string())? }
                        .boxed()
                        .shared();
                    m.insert(hash.to_string(), d.clone());
                    d
                }
            }
        };
        download.await
    }

    /// The download of blob `hash` under way for [`Agent::fetch_once`], if
    /// there is one, to wait on rather than start another.
    pub(crate) fn downloading(&self, hash: &str) -> Option<InFlight> {
        self.in_flight.lock().expect("in flight").get(hash).cloned()
    }

    /// Blob `hash` into `tmp`, a piece at a time: from this device's
    /// storages, else the node, else another device that keeps it (over
    /// iroh, verified by hash: drive#37). A blob saved on a device that
    /// has not sent it to the node yet (write-back: no holder has it
    /// `stored`) is asked of the devices first, the node after.
    pub(crate) async fn fetch_into(&self, hash: &str, tmp: &Path) -> Result<(), String> {
        for (_, store) in &self.stores {
            if crate::stream::store_to_file(store, hash, tmp).await.is_ok() {
                return Ok(());
            }
        }
        let devices_first = self.not_stored_yet(hash);
        let mut why = Vec::new();
        if devices_first {
            match self.fetch_from_devices(hash, tmp).await {
                Ok(()) => return Ok(()),
                Err(e) => why.push(e),
            }
        }
        // Whatever a failed try left in `tmp` goes before the next one.
        let _ = tokio::fs::remove_file(tmp).await;
        match self.fetch_from_node(hash, tmp).await {
            Ok(()) => return Ok(()),
            Err(e) => why.push(e),
        }
        if !devices_first {
            let _ = tokio::fs::remove_file(tmp).await;
            match self.fetch_from_devices(hash, tmp).await {
                Ok(()) => return Ok(()),
                Err(e) => why.push(e),
            }
        }
        Err(why.join("; "))
    }

    /// Blob `hash` into `tmp` from a device that keeps it, over iroh.
    async fn fetch_from_devices(&self, hash: &str, tmp: &Path) -> Result<(), String> {
        let apps = self
            .peers
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or("other devices: this agent does not reach them over iroh")?;
        apps.fetch_from_keepers(hash, tmp, &|_| {})
            .await
            .map(|_| ())
            .map_err(|why| {
                if why.is_empty() {
                    "no other device keeps it".to_string()
                } else {
                    why.join("; ")
                }
            })
    }

    /// Blob `hash` into `tmp` from the node.
    async fn fetch_from_node(&self, hash: &str, tmp: &Path) -> Result<(), String> {
        let url = format!("{}/blobs/{hash}", self.cfg.lock().expect("cfg").node_http());
        let resp = self
            .http()
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("the node: {e}"))?;
        if !resp.status().is_success() {
            if self.not_stored_yet(hash) {
                return Err(format!(
                    "blob {hash} is not on the node yet: the device that saved it has still to send it ({})",
                    resp.status()
                ));
            }
            return Err(format!("no storage has blob {hash} ({})", resp.status()));
        }
        crate::stream::response_to_file(resp, hash, tmp).await
    }

    /// A blob's bytes in memory: for what is small (an index, a page, a
    /// rule's file); a file to keep goes through [`Agent::fetch`].
    pub async fn fetch_bytes(&self, hash: &str) -> Result<Vec<u8>, String> {
        for (_, store) in &self.stores {
            if let Ok(b) = store.get(hash).await {
                return Ok(b);
            }
        }
        let url = format!("{}/blobs/{hash}", self.cfg.lock().expect("cfg").node_http());
        let resp = self
            .http()
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("the node: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("no storage has blob {hash} ({})", resp.status()));
        }
        // The body as it came, not a second copy of it.
        let bytes: Vec<u8> = resp.bytes().await.map_err(|e| e.to_string())?.into();
        if hash::of_bytes(&bytes) != hash {
            return Err(format!("blob {hash} came back changed"));
        }
        Ok(bytes)
    }

    /// Keep a file's new bytes: committed to this device's cache and
    /// queued for the node ([`Agent::write_back`]), then one try at
    /// sending them now (a failed try stays queued, sent later). Returns
    /// the hash and size; the caller then commits the tree.
    /// `shown`: the entry it is shown on meanwhile, if there is one yet.
    pub async fn upload(
        &self,
        shown: impl Into<Option<TreeID>>,
        src: &Path,
    ) -> Result<(String, u64), String> {
        let id = shown.into().map(tree::id_string);
        let _busy = id.map(|id| self.busy_while(&id, State::Uploading));
        let (h, size) = self.keep_here(src).await?;
        if self.pending.has(&h) {
            let _ = self.send_pending(&h).await;
        }
        Ok((h, size))
    }

    /// Write-back (the mount's save): a file's new bytes committed to
    /// this device's cache, on the disk before this returns, and queued
    /// for the node, never waiting on the network. The caller then points
    /// the tree at the hash: reads here see the new bytes at once, and the
    /// background sender ([`Agent::send_pending_forever`]) brings them to
    /// the node, after which other devices can fetch them.
    pub async fn write_back(&self, file_id: TreeID, src: &Path) -> Result<(String, u64), String> {
        let id = tree::id_string(file_id);
        let _busy = self.busy_while(&id, State::Uploading);
        self.keep_here(src).await
    }

    /// The file copied into the cache first (by the kernel, never through
    /// memory), fsynced, then hashed there: the hash is of the bytes kept,
    /// even if `src` changes meanwhile. Recorded as held here and queued
    /// for the node (unless the node holds it already).
    pub(crate) async fn keep_here(&self, src: &Path) -> Result<(String, u64), String> {
        self.may_send()?;
        let cache = self.dir.join("cache");
        let tmp = crate::stream::tmp_beside(&cache.join("upload"));
        let copied = async {
            tokio::fs::copy(src, &tmp)
                .await
                .map_err(|e| format!("{}: {}", src.display(), crate::apps::room::said(&e)))?;
            let t = tmp.clone();
            tokio::task::spawn_blocking(move || std::fs::File::open(&t)?.sync_all())
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("{}: {}", tmp.display(), crate::apps::room::said(&e)))?;
            let h = crate::stream::hash_file(&tmp).await?;
            let size = tokio::fs::metadata(&tmp)
                .await
                .map_err(|e| e.to_string())?
                .len();
            let (cached, here) = self.cached(&h)?;
            // (One of another length is what a power cut left of it.)
            if here && std::fs::metadata(&cached).is_ok_and(|m| m.len() == size) {
                let _ = tokio::fs::remove_file(&tmp).await;
            } else {
                tokio::fs::rename(&tmp, &cached)
                    .await
                    .map_err(|e| e.to_string())?;
                let c = cached.clone();
                tokio::task::spawn_blocking(move || crate::pending::sync_dir(&c))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
            }
            Ok::<_, String>((h, size))
        }
        .await;
        let (h, size) = match copied {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        let on_node = space::holders(&self.space, &h)
            .iter()
            .any(|(who, how)| who == "node" && how == "stored");
        if !on_node {
            self.pending.add(&h, size)?;
        }
        let _ = space::set_held(&self.space, &self.device_id(), &h, Some("local"));
        self.commit_space();
        Ok((h, size))
    }

    /// One try at sending a queued blob, from the cache (or the working
    /// copy's file it is, read in place), to every storage this device
    /// runs and the node. Off the queue only once the node holds it; a
    /// refusal or no answer keeps it queued (and the copy here), tried
    /// again later. A working copy's file changed since it was queued is
    /// let go of: those bytes are gone, the new ones are queued by the
    /// working copy's next pass, which is asked for at once
    /// ([`Agent::reconcile_soon`]).
    pub async fn send_pending(&self, h: &str) -> Result<(), String> {
        self.may_send()?;
        let (cached, here) = self.cached(h)?;
        let in_place = self.pending.get(h).and_then(|i| i.in_place);
        let file = match in_place {
            Some(f) if !here => {
                if f.is_there() {
                    f.path
                } else if let Some(path) = self.working_file_of(h) {
                    // Moved, or gone while another file has the same bytes.
                    path
                } else if f.path.parent().is_some_and(|d| !d.is_dir()) {
                    // Its folder was renamed (the next pass says where to) or
                    // its disk is not connected: not the end of the file.
                    let e = "its folder is not there now";
                    self.pending.failed(h, e, false);
                    self.reconcile_soon.notify_one();
                    return Err(e.into());
                } else {
                    tracing::info!(
                        blob.hash = %h,
                        file.path = %f.path.display(),
                        "a working copy's file changed before its upload; its next pass sends what is there now"
                    );
                    self.pending.let_go(h, &f);
                    self.reconcile_soon.notify_one();
                    return Ok(());
                }
            }
            _ => cached,
        };
        let Ok(meta) = tokio::fs::metadata(&file).await else {
            // Never dropped: it stays queued, and loudly so.
            let e = "its bytes are missing from this device's cache";
            tracing::error!(blob.hash = %h, "a pending upload's bytes are missing from the cache");
            self.pending.failed(h, e, false);
            return Err(e.into());
        };
        for (sid, store) in &self.stores {
            match crate::stream::file_to_store(store, h, &file).await {
                Ok(()) => {
                    let _ = space::set_held(&self.space, sid, h, Some("stored"));
                }
                Err(e) => tracing::warn!(storage.id = %sid, error = %e, "a storage refused a blob"),
            }
        }
        let url = format!("{}/blobs/{h}", self.cfg.lock().expect("cfg").node_http());
        // A node that takes the connection and never answers is given up
        // on (and tried again later): a minute, and a second per 256 KiB.
        let wait = std::time::Duration::from_secs(60 + meta.len() / (256 << 10));
        let sent = async {
            if crate::stream::node_has(&self.http(), &url, meta.len()).await {
                return Ok(None);
            }
            crate::stream::put_file(&self.http(), &url, &file)
                .await
                .map(Some)
        };
        let outcome = match tokio::time::timeout(wait, sent).await {
            Err(_) => Err((format!("no answer in {} s", wait.as_secs()), false)),
            Ok(Err(e)) => Err((e, false)),
            Ok(Ok(None)) => Ok(()),
            Ok(Ok(Some(r))) if r.status().is_success() => Ok(()),
            Ok(Ok(Some(r))) => Err((r.status().to_string(), r.status().is_client_error())),
        };
        let r = match outcome {
            Ok(()) => {
                let _ = space::set_held(&self.space, "node", h, Some("stored"));
                self.pending.done(h);
                tracing::info!(blob.hash = %h, blob.bytes = meta.len(), "a pending upload reached the node");
                Ok(())
            }
            Err((e, refused)) => {
                if refused {
                    tracing::warn!(blob.hash = %h, error = %e, "the node refused a blob; it stays here and is tried again");
                } else {
                    tracing::warn!(blob.hash = %h, error = %e, "the node is unreachable; the blob stays here and is sent later");
                }
                self.pending.failed(h, &e, refused);
                Err(e)
            }
        };
        self.commit_space();
        r
    }

    /// Every queued blob due for a try (all of them with `now`), tried
    /// once. Returns how long until the next one is due.
    pub async fn drain_pending(&self, now: bool) -> Option<std::time::Duration> {
        let at = if now { i64::MAX } else { drive_files::now_ms() };
        let (due, next) = self.pending.due(at);
        let mut sooner = next;
        for item in due {
            if self.send_pending(&item.hash).await.is_err() {
                let w = self.pending.wait_after(item.tries + 1);
                sooner = Some(sooner.map_or(w, |s| s.min(w)));
            }
        }
        sooner
    }

    /// The background sender: queued blobs to the node, from the queue
    /// left by the last run on, then as they come, each failed one tried
    /// again after a growing wait (and all of them once the node is back:
    /// [`crate::pending::Pending::retry_now`]).
    pub async fn send_pending_forever(self: std::sync::Arc<Self>) {
        loop {
            let now = self.pending.take_retry_now();
            let next = self.drain_pending(now).await;
            // Also picks up what another process (`drive put`) queued.
            let wait = next
                .unwrap_or(std::time::Duration::from_secs(60))
                .min(std::time::Duration::from_secs(60));
            tokio::select! {
                _ = self.pending.kick.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Whether this device may let go of its copy of blob `h`: no app
    /// holds it, and it is not still waiting to reach the node.
    pub fn may_drop(&self, h: &str) -> bool {
        !self.leases.holds_hash(h) && !self.pending.has(h)
    }

    /// A working copy's file (blob `h`, as `file` describes it) kept where
    /// it is: recorded as held here, queued for the node, and one try at
    /// sending it now, read a piece at a time from the file in place. A
    /// failed try stays queued and is sent later by the background sender
    /// ([`Agent::send_pending_forever`], at once when the node is back).
    pub async fn keep_in_place(
        &self,
        h: &str,
        file: crate::pending::InPlace,
    ) -> Result<(), String> {
        let _ = space::set_held(&self.space, &self.device_id(), h, Some("local"));
        let on_node = space::holders(&self.space, h)
            .iter()
            .any(|(who, how)| who == "node" && how == "stored");
        self.commit_space();
        if on_node {
            return Ok(());
        }
        self.pending.add_in_place(h, file.size, file)?;
        // Not waited for when the node cannot be reached: every file of a
        // big folder would wait out its own silence.
        if self.drive.is_online() {
            let _ = self.send_pending(h).await;
        }
        Ok(())
    }

    /// Keep a file here always (and fetch it now), or let it go.
    pub async fn pin(self: &std::sync::Arc<Self>, e: &Entry, on: bool) -> Result<(), String> {
        let id = tree::id_string(e.id);
        {
            let mut cfg = self.cfg.lock().expect("cfg");
            cfg.pins.retain(|p| *p != id);
            if on {
                cfg.pins.push(id);
            }
            cfg.save(&self.dir)?;
        }
        if e.hash.is_empty() {
            return Ok(());
        }
        let me = self.device_id();
        if on {
            self.fetch_once(&e.hash).await?;
            let _ = space::set_held(&self.space, &me, &e.hash, Some("pinned"));
        } else {
            // Unpinned and evicted: back to the cloud (if a storage has it).
            let stored = space::holders(&self.space, &e.hash)
                .iter()
                .any(|(_, how)| how == "stored");
            let allowed = self.cfg.lock().expect("cfg").allow_evict;
            if stored && allowed && !self.still_wanted(e) && !self.pending.has(&e.hash) {
                if let Ok(p) = self.cache_path(&e.hash) {
                    let _ = std::fs::remove_file(p);
                }
                let _ = space::set_held(&self.space, &me, &e.hash, None);
            }
        }
        self.commit_space();
        Ok(())
    }

    /// Whether a blob `e` was pinned for must stay here anyway: an app
    /// holds it, or another file with the same bytes is pinned or in one
    /// of this device's active folders.
    fn still_wanted(&self, e: &Entry) -> bool {
        if self.leases.holds_hash(&e.hash) {
            return true;
        }
        let me = self.device_id();
        let active = space::active(&self.space, &me);
        let mut pins = space::pins(&self.space, &me);
        pins.extend(self.cfg.lock().expect("cfg").pins.iter().cloned());
        tree::files(&self.files).iter().any(|(path, f)| {
            f.hash == e.hash
                && (active
                    .iter()
                    .any(|a| drive_files::placement::under(path, a))
                    || (f.id != e.id && pins.contains(&tree::id_string(f.id))))
        })
    }

    /// Add a file from this computer into the space.
    pub async fn put(
        &self,
        src: &Path,
        parent: Option<TreeID>,
        name: &str,
    ) -> Result<Entry, String> {
        let there = tree::lookup(&self.files, parent, name);
        if let Some(e) = &there {
            Self::takes_bytes(e)?;
        }
        // Its bytes first, then its entry with them: one without would be an
        // empty file to every other computer.
        let busy = there.as_ref().map(|e| e.id).or(parent);
        let (h, size) = self.upload(busy, src).await?;
        let id = match tree::lookup(&self.files, parent, name) {
            Some(e) => Self::takes_bytes(&e).map(|()| e.id)?,
            None => {
                // (Thrown away elsewhere while the bytes went: the folder is
                // made again, nothing new goes into the Trash.)
                let parent = drive_files::rescue::home_for(&self.files, parent)
                    .map_err(|e| e.to_string())?;
                let taken = |n: &str| tree::lookup(&self.files, parent, n).is_some();
                let name = tree::unused_name(name, taken);
                tree::create_file(&self.files, parent, &name).map_err(|e| e.to_string())?
            }
        };
        if tree::in_trash(&self.files, id) {
            drive_files::rescue::put_back(&self.files, &[id]).map_err(|e| e.to_string())?;
        }
        let base = there
            .filter(|e| e.id == id)
            .map_or(String::new(), |e| e.hash);
        self.save_content(id, size, &h, Some(&base))?;
        self.commit_files();
        tree::entry(&self.files, id).ok_or_else(|| "the file vanished".to_string())
    }

    /// Refused for what a file's bytes cannot be put in: a folder, and a
    /// page, whose text is in its document (they would be kept and shown to
    /// nobody).
    pub(crate) fn takes_bytes(e: &Entry) -> Result<(), String> {
        match e {
            e if e.dir => Err(format!("{} is a folder", e.name)),
            e if !e.page.is_empty() => Err(format!(
                "{} is a page: edit it in the app or in a working copy",
                e.name
            )),
            _ => Ok(()),
        }
    }

    /// Who saves here: this device, when this process is its agent (the one
    /// that serves its files); any other process on it is a writer of its
    /// own ([`drive_files::conflicts::writer`]).
    fn writer(&self) -> String {
        let device = self.device_id();
        if self.provider.get().is_some() {
            device
        } else {
            drive_files::conflicts::writer(&device, &self.files)
        }
    }

    /// A tree file's new content, saved on this device by a program that had
    /// the version `base` (its hash; `None`: it replaces whatever is there).
    /// A version it did not know of is kept beside the file
    /// ([`drive_files::conflicts`]): those copies. Not committed.
    pub(crate) fn save_content(
        &self,
        id: TreeID,
        size: u64,
        hash: &str,
        base: Option<&str>,
    ) -> Result<Vec<TreeID>, String> {
        use drive_files::conflicts::{Content, Saver, device_names, save};
        let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let (device, names) = (self.writer(), device_names(&self.space));
        let by = Saver {
            device: &device,
            names: &names,
        };
        let beside =
            save(&self.files, id, Content { hash, size }, base, by).map_err(|e| e.to_string())?;
        for copy in &beside {
            tracing::info!(
                file.id = %tree::id_string(id),
                file.copy = %tree::path_of(&self.files, *copy),
                "a version saved meanwhile was kept beside the file"
            );
        }
        Ok(beside)
    }

    /// File `from` renamed over file `onto` by a program that had the
    /// version `base` of it ([`drive_files::conflicts::replace`]). Not
    /// committed.
    pub(crate) fn replace_file(
        &self,
        onto: TreeID,
        from: TreeID,
        base: Option<&str>,
    ) -> Result<(), String> {
        use drive_files::conflicts::{Saver, device_names, replace};
        let _one = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        let (device, names) = (self.writer(), device_names(&self.space));
        let by = Saver {
            device: &device,
            names: &names,
        };
        replace(&self.files, onto, from, base, by)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Write `bytes` to `dest` whole or not at all: through a temp file of
/// this write's own beside it, renamed over `dest`, so concurrent writers
/// of the same file never share (or truncate) one another's bytes.
pub(crate) fn write_atomic(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = crate::stream::tmp_beside(dest);
    let written = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, dest));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// This device's description, for the registry.
/// What an agent's presence data says it speaks.
pub fn speaking_of(data: &serde_json::Value) -> drive_proto::Speaking {
    match data["protocol"].as_u64() {
        Some(v) => drive_proto::Speaking {
            version: v as u32,
            capabilities: Some(
                data["capabilities"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
        },
        None => drive_proto::Speaking::default(),
    }
}

pub fn this_device(id: &str, name: &str) -> Device {
    Device {
        id: id.to_string(),
        name: name.to_string(),
        kind: "computer".into(),
        os: std::env::consts::OS.into(),
        roles: vec!["client".into()],
        approved_by: String::new(),
        added: drive_files::now_ms(),
    }
}

/// Indexes kept as files (`indexes/<location>.idx`) before the database:
/// put in it once, each, the first time an agent starts with it, and the
/// file removed.
async fn import_index_files(dir: &Path, indexes: &crate::indexes::Indexes) {
    let Ok(files) = std::fs::read_dir(dir.join("indexes")) else {
        return;
    };
    // Into this process's own database only: a running agent imported
    // them when it started.
    if indexes.asks_daemon().await {
        return;
    }
    let Ok(db) = indexes.db().await else {
        return;
    };
    let have: HashSet<String> = db
        .locations()
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    for f in files.flatten() {
        let path = f.path();
        let Some(id) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".idx"))
        else {
            continue;
        };
        if have.contains(id) {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let Some(index) = std::fs::read(&path)
            .ok()
            .and_then(|b| drive_files::index::decode(&b))
        else {
            continue;
        };
        if index.location != id {
            continue;
        }
        match db.put(&index).await {
            Ok(n) => {
                tracing::info!(location.id = %id, index.entries = n, "an index file was put in the index database");
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => {
                tracing::warn!(location.id = %id, error = %e, "an index file could not be put in the index database")
            }
        }
    }
}

/// How this program names itself to the node, which counts by it what old
/// versions still do.
pub(crate) const USER_AGENT: &str = concat!("drive-agent/", env!("CARGO_PKG_VERSION"));

/// The agent's HTTP client: its session token, if it has one, on every
/// request.
pub(crate) fn http_client(token: Option<&str>) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    // This client also downloads to disk. Never advertise streaming by default.
    if let Some(t) = token.filter(|t| !t.is_empty())
        && let Ok(mut v) = reqwest::header::HeaderValue::from_str(&format!("Bearer {t}"))
    {
        v.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, v);
    }
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .default_headers(headers)
        .build()
        .unwrap_or_default()
}

/// The config's `relay`: one string or a list of them, kept as one
/// comma-separated string (what `drive_net::Settings::relay` takes).
fn relay_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let list = drive_net::deserialize_relays(d)?;
    Ok((!list.is_empty()).then(|| list.join(",")))
}

#[cfg(test)]
pub(crate) mod fetch_tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn storage_requests_do_not_claim_streaming_support() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route(
            "/fetch/s/l",
            axum::routing::get(|h: axum::http::HeaderMap| async move {
                assert!(!h.contains_key("drive-capability"));
                assert_eq!(h["range"], "bytes=3-");
                "ok"
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let r = http_client(None)
            .get(format!("http://{addr}/fetch/s/l"))
            .header("range", "bytes=3-")
            .send()
            .await
            .unwrap();
        assert_eq!(r.text().await.unwrap(), "ok");
        server.abort();
    }

    /// A node serving `/blobs/<hash>` from memory, counting its `GET`s,
    /// each answered after `delay`.
    pub(crate) struct CountingNode {
        pub blobs: Mutex<HashMap<String, Vec<u8>>>,
        pub gets: AtomicUsize,
        delay: Duration,
    }

    /// The node, serving; its sync address (`ws://…/sync`).
    pub(crate) async fn counting_node(delay: Duration) -> (String, Arc<CountingNode>) {
        use axum::extract::{Path as P, State as S};
        let node = Arc::new(CountingNode {
            blobs: Mutex::default(),
            gets: AtomicUsize::new(0),
            delay,
        });
        let app = axum::Router::new()
            .route(
                "/blobs/{hash}",
                axum::routing::get(|S(n): S<Arc<CountingNode>>, P(h): P<String>| async move {
                    n.gets.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(n.delay).await;
                    let b = n.blobs.lock().unwrap().get(&h).cloned();
                    b.ok_or(axum::http::StatusCode::NOT_FOUND)
                }),
            )
            .with_state(node.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("ws://{addr}/sync"), node)
    }

    pub(crate) fn config(node: &str) -> Config {
        Config {
            node: node.into(),
            space: "home".into(),
            device_id: "dev-1".into(),
            device_name: "Voyager".into(),
            storages: Vec::new(),
            pins: Vec::new(),
            token: None,
            token_expires: None,
            token_since: None,
            signed_in_as: None,
            allow_evict: false,
            relay: None,
            allow_rule_moves: false,
            issuer: None,
            peers: Vec::new(),
            kache: Default::default(),
            apps: Default::default(),
            server: Default::default(),
            search: Default::default(),
            stay_home: None,
        }
    }

    /// `relay` in config.json: absent (the default), one string, or a
    /// list; kept as one comma-separated string either way.
    #[test]
    fn the_relay_is_a_string_or_a_list() {
        let base = serde_json::to_value(config("ws://n/sync")).unwrap();
        let with = |relay: serde_json::Value| {
            let mut v = base.clone();
            match relay {
                serde_json::Value::Null => {
                    v.as_object_mut().unwrap().remove("relay");
                }
                r => {
                    v["relay"] = r;
                }
            }
            serde_json::from_value::<Config>(v).unwrap().relay
        };
        assert_eq!(with(serde_json::Value::Null), None);
        assert_eq!(
            with(serde_json::json!("https://r.example.com")).as_deref(),
            Some("https://r.example.com")
        );
        let list = with(serde_json::json!(["https://r.example.com", "n0"]));
        assert_eq!(list.as_deref(), Some("https://r.example.com,n0"));
        let settings = crate::transfer::settings(list);
        if std::env::var_os("DRIVE_RELAY").is_none() {
            assert_eq!(settings.relays(), ["https://r.example.com", "n0"]);
        }
        // Saved and read back, the same.
        let mut c = config("ws://n/sync");
        c.relay = Some("https://r.example.com,n0".into());
        let back: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.relay, c.relay);
    }

    /// Eight at once ask for a blob only the node has: one download.
    /// One who gives up midway leaves it running for the next.
    #[tokio::test]
    async fn a_blob_asked_for_at_once_is_fetched_once() {
        let dir = tempfile::tempdir().unwrap();
        let (url, node) = counting_node(Duration::from_millis(300)).await;
        let bytes = b"only on the node".to_vec();
        let h = hash::of_bytes(&bytes);
        node.blobs.lock().unwrap().insert(h.clone(), bytes.clone());
        let a = Arc::new(
            Agent::start_with(
                dir.path(),
                config(&url),
                "Voyager",
                dir.path().join("state"),
            )
            .await,
        );

        // Given up on before the node answers...
        let gave_up = tokio::time::timeout(Duration::from_millis(50), a.fetch_once(&h)).await;
        assert!(gave_up.is_err());
        // ...and asked for again by eight at once.
        let asks: Vec<_> = (0..8)
            .map(|_| {
                let (a, h) = (a.clone(), h.clone());
                tokio::spawn(async move { a.fetch_once(&h).await })
            })
            .collect();
        for t in asks {
            let p = t.await.unwrap().unwrap();
            assert_eq!(std::fs::read(p).unwrap(), bytes);
        }
        assert_eq!(node.gets.load(Ordering::SeqCst), 1, "one download");
        assert!(a.in_flight.lock().unwrap().is_empty(), "let go once done");
        // Here now: no download at all.
        a.fetch_once(&h).await.unwrap();
        assert_eq!(node.gets.load(Ordering::SeqCst), 1);
    }
}
