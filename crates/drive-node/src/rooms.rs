//! Rooms: each open document, the peers that have it open, and their
//! presence (`drive-sync`'s, which an app runs too), and what only a node
//! does on top: who may open what (the issuer's orgs), and the agents
//! connected to it. The node is one more peer of every document: it
//! merges what it is sent, keeps it, and passes it on; it never decides
//! who wins.

mod guests;
mod outside;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use drive_proto::{DocId, Peer, ToClient, ToNode};
use futures::{SinkExt, StreamExt};
use loro::LoroDoc;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::sandbox::Sandbox;
use crate::store::Store;

pub use drive_sync::IDLE;

fn restrict_previews(kinds: &mut Vec<String>) -> Result<(), FetchError> {
    kinds.retain(|k| matches!(k.as_str(), "thumb-256" | "peaks"));
    if kinds.is_empty() {
        return Err(FetchError::Refused(
            "no generator: only small thumbnails and waveforms".into(),
        ));
    }
    Ok(())
}

type Outbox = mpsc::UnboundedSender<ToClient>;
type PendingFetch = (Peer, oneshot::Sender<Result<String, String>>);
/// A connected agent: its peer, outbox, and what it said it speaks.
struct AgentConn {
    peer: Peer,
    out: Outbox,
    speaks: drive_proto::Speaking,
    heard_ms: Arc<AtomicI64>,
}
type PendingBrowse = (Peer, oneshot::Sender<Result<drive_proto::Browsed, String>>);

/// The node's database as `drive-sync`'s store of snapshots, except the
/// sandbox's space, whose documents are the sandbox's own, in memory only
/// (sandbox.rs): nothing of it is ever read from or written to the database.
struct Docs(Arc<Store>, Option<Arc<Sandbox>>);

impl drive_sync::Store for Docs {
    fn load<'a>(
        &'a self,
        id: &'a str,
    ) -> drive_sync::BoxFuture<'a, Result<Option<Vec<u8>>, String>> {
        Box::pin(async move {
            if let Some(sb) = self.1.as_ref().filter(|sb| sb.owns(id)) {
                return Ok(sb.load_doc(id));
            }
            self.0.load(id).await.map_err(|e| e.to_string())
        })
    }
    fn save<'a>(
        &'a self,
        id: &'a str,
        snapshot: Vec<u8>,
    ) -> drive_sync::BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if let Some(sb) = self.1.as_ref().filter(|sb| sb.owns(id)) {
                sb.save_doc(id, snapshot);
                return Ok(());
            }
            self.0.save(id, snapshot).await.map_err(|e| e.to_string())
        })
    }
    fn list(&self) -> drive_sync::BoxFuture<'_, Result<Vec<(DocId, u64)>, String>> {
        Box::pin(async move {
            let mut docs = self
                .0
                .list()
                .await
                .map(|l| l.as_ref().clone())
                .map_err(|e| e.to_string())?;
            if let Some(sb) = &self.1 {
                docs.extend(sb.list_docs());
            }
            Ok(docs)
        })
    }
}

pub struct Rooms {
    /// The documents, their peers and presence.
    pub sync: Arc<drive_sync::Rooms>,
    pub store: Arc<Store>,
    /// Connected agents, by (space, device): their peer, outbox, and the
    /// version and capabilities they said (protocol 4; version 3 until).
    agents: Mutex<HashMap<(String, String), AgentConn>>,
    /// Fetches waiting for an agent's answer: (expected agent peer, sender).
    pending: Mutex<HashMap<u64, PendingFetch>>,
    /// Browse requests waiting for an agent's answer: (expected agent peer, sender).
    browsing: Mutex<HashMap<u64, PendingBrowse>>,
    next_req: AtomicU64,
    pub(crate) rules_tick_ms: AtomicI64,
    /// Who may read and write what (the issuer's orgs).
    pub auth: crate::auth::Auth,
    /// The node's iroh endpoint for files from devices (docs/transfer.md),
    /// when it runs one.
    pub transfer: std::sync::OnceLock<Arc<crate::transfer::Transfer>>,
    /// The sandbox session, when the node runs one (sandbox.rs).
    pub sandbox: Option<Arc<Sandbox>>,
    /// Where bytes the node does not hold can be had from the devices that
    /// keep them, once something runs beside the node that can.
    pub blob_source: BlobSourceCell,
    /// The registries as those outside their orgs have them.
    outside: outside::Outside,
    /// Reads by content address that came without a sign-in.
    pub(crate) open_reads: crate::reads::counted::Counts,
    /// The share links whose holders are connected.
    guests: guests::Guests,
    pub(crate) endings: crate::share::stream::Endings,
    /// The share links' files being made ready to download.
    pub(crate) preparing: crate::share::Preparing,
}

/// What can bring the node a blob it does not hold, by its hash: the
/// agent running beside it, which asks the devices the registry says keep
/// it (over iroh, checked against the hash).
pub trait BlobSource: Send + Sync {
    /// The blob as a file on this computer, fetched if need be.
    fn get<'a>(
        &'a self,
        hash: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<std::path::PathBuf, String>>;
}

/// [`Rooms::blob_source`], set once.
pub type BlobSourceCell = Arc<std::sync::OnceLock<Arc<dyn BlobSource>>>;

/// Why a file could not be fetched from its device.
#[derive(Debug)]
pub enum FetchError {
    /// No such location in the space.
    NoLocation,
    /// The location's device has no agent connected.
    Offline(String),
    /// It did not answer in time.
    Timeout,
    /// It answered that it could not.
    Refused(String),
    /// Its agent is too old for this ask (it said what it can, and this is
    /// not among it): never sent, said at once.
    Outdated(String),
}

impl Rooms {
    pub fn new(store: Store, auth: crate::auth::Auth) -> Rooms {
        Rooms::with_sandbox(store, auth, None)
    }

    /// [`Rooms::new`] for a node that runs a sandbox session.
    pub fn with_sandbox(
        store: Store,
        auth: crate::auth::Auth,
        sandbox: Option<Arc<Sandbox>>,
    ) -> Rooms {
        let store = Arc::new(store);
        Rooms {
            auth,
            sync: Arc::new(drive_sync::Rooms::new(Arc::new(Docs(
                store.clone(),
                sandbox.clone(),
            )))),
            sandbox,
            open_reads: crate::reads::counted::Counts::new(store.clone()),
            store,
            agents: Mutex::new(HashMap::new()),
            outside: outside::Outside::default(),
            guests: guests::Guests::default(),
            pending: Mutex::new(HashMap::new()),
            browsing: Mutex::new(HashMap::new()),
            next_req: AtomicU64::new(1),
            rules_tick_ms: AtomicI64::new(0),
            transfer: std::sync::OnceLock::new(),
            blob_source: BlobSourceCell::default(),
            endings: Default::default(),
            preparing: Default::default(),
        }
    }

    /// Whether someone may read and write a document: their org's, or one
    /// of a project another org shared with one of their orgs (that org's
    /// registry, to see the project, and the project's documents).
    pub async fn may(&self, p: &crate::auth::Principal, id: &str) -> bool {
        // A sandbox guest: the sandbox's documents but its registry.
        if p.is_sandbox_guest() {
            return self
                .sandbox
                .as_ref()
                .is_some_and(|sb| sb.on() && sb.admits(id));
        }
        if p.all {
            return true;
        }
        let Some(org) = drive_proto::org_of(id) else {
            return false;
        };
        if p.member_of(org) {
            return true;
        }
        let projects = self
            .read(
                &drive_files::space_doc(org),
                drive_files::projects::projects,
            )
            .await;
        Self::lent(p, org, id, &projects)
    }

    /// Whether `org`'s `projects` (its registry's) let someone outside it
    /// see `id`: its registry, when a project is shared with one of their
    /// orgs, and that project's documents.
    fn lent(
        p: &crate::auth::Principal,
        org: &str,
        id: &str,
        projects: &[drive_files::projects::Project],
    ) -> bool {
        let mut shared = projects
            .iter()
            .filter(|pr| pr.shared_with.iter().any(|o| p.member_of(o)))
            .peekable();
        if shared.peek().is_none() {
            return false;
        }
        if id == drive_files::space_doc(org) {
            return true;
        }
        let rest = drive_proto::unqualify(org, id);
        shared.any(|pr| pr.docs.iter().any(|d| d == rest))
    }

    /// Whether someone may change a document: as [`Rooms::may`], except an
    /// org's registry, which only its members change (a project shared
    /// with another org is theirs to see, not to rewrite: the registry
    /// holds what the org lends to other orgs' projects, drive#52).
    pub async fn may_write(&self, p: &crate::auth::Principal, id: &str) -> bool {
        if p.is_sandbox_guest() {
            return self.may(p, id).await;
        }
        if p.all {
            return true;
        }
        if let Some(org) = drive_proto::org_of(id)
            && id == drive_files::space_doc(org)
        {
            return p.member_of(org);
        }
        self.may(p, id).await
    }

    /// Whether someone may read a file or folder (`path`) of a location of
    /// `space`: a member of that org may read anything of it; anyone else
    /// only what is inside a part of a project they may see (one of their
    /// orgs', or shared with one of their orgs), where the part is the
    /// org's own location or one it lends to that project
    /// ([`drive_files::projects::Lend`]). Nothing else of the org (drive#52).
    pub async fn may_read_file(
        &self,
        p: &crate::auth::Principal,
        space: &str,
        location: &str,
        path: &str,
    ) -> bool {
        use drive_files::projects::{self, Project};
        if p.member_of(space) {
            return true;
        }
        let path = path.trim_matches('/');
        if space.is_empty() || location.is_empty() || path.split('/').any(|c| c == ".." || c == ".")
        {
            return false;
        }
        let sees = |pr: &Project, org: &str| {
            p.member_of(org) || pr.shared_with.iter().any(|o| p.member_of(o))
        };
        let (own, lends) = self
            .read(&drive_files::space_doc(space), |d| {
                (projects::projects(d), projects::lends(d))
            })
            .await;
        // The org's own projects shared with one of theirs: their parts in
        // its own locations.
        let own_part = own.iter().filter(|pr| sees(pr, space)).any(|pr| {
            pr.parts.iter().any(|part| {
                part.space_in(space) == space && part.location == location && part.contains(path)
            })
        });
        if own_part {
            return true;
        }
        // What it lends to other orgs' projects they may see.
        for l in lends.iter().filter(|l| {
            l.org != space
                && l.location == location
                && (l.path.is_empty()
                    || path == l.path
                    || path.starts_with(&format!("{}/", l.path)))
        }) {
            let theirs = self
                .read(&drive_files::space_doc(&l.org), projects::projects)
                .await;
            let lent = theirs.iter().any(|pr| {
                sees(pr, &l.org) && pr.parts.iter().any(|part| l.matches(space, pr, part))
            });
            if lent {
                return true;
            }
        }
        false
    }

    fn refuse(out: &Outbox, who: &crate::auth::Principal, id: &str) {
        tracing::warn!(auth.outcome = "denied", auth.who = %who.who, doc.org = drive_proto::org_of(id).unwrap_or(""), "a document outside the person's orgs was asked for");
        // A guest is told no more than that: not a name of its own choosing back.
        let message = if who.is_sandbox_guest() {
            "not allowed".to_string()
        } else {
            format!("not allowed: {id}")
        };
        let _ = out.send(ToClient::Error { message });
    }

    /// Change a document on the node itself (a guest's comment through a
    /// share link): the edit is committed under `author`, saved, and sent
    /// to everyone who has the document open. Not one the node cannot read:
    /// nothing is changed in it.
    pub async fn edit<T>(
        &self,
        id: &str,
        author: &str,
        f: impl FnOnce(&LoroDoc) -> T,
    ) -> Result<T, drive_sync::Unreadable> {
        let out = self.sync.edit(id, author, f).await?;
        self.follow(id).await;
        Ok(out)
    }

    /// Whether `id` is the registry of an org `p` is not in: they have it
    /// as [`outside`] gives it.
    fn is_outside(p: &crate::auth::Principal, id: &str) -> bool {
        drive_proto::org_of(id)
            .is_some_and(|org| id == drive_files::space_doc(org) && !p.member_of(org))
    }

    /// Pass a registry's changes on to those outside its org who have it
    /// open.
    async fn follow(&self, id: &str) {
        if id.ends_with("/drive:space") {
            self.outside.follow(id, self).await;
        }
    }

    /// Read a document as the node holds it (loading it if needed).
    pub async fn read<T>(&self, id: &str, f: impl FnOnce(&LoroDoc) -> T) -> T {
        self.sync.read(id, f).await
    }

    /// Whether a document can be read now ([`drive_sync::Rooms::is_readable`]).
    pub async fn is_readable(&self, id: &str) -> bool {
        self.sync.is_readable(id).await
    }

    /// Read a document as [`Rooms::read`] does, except that one the store
    /// does not have is read empty and opens no room: for what anyone may
    /// ask for without signing in (a site, a share link), so made-up ids
    /// cannot fill the node's memory with rooms.
    pub async fn peek<T>(&self, id: &str, f: impl FnOnce(&LoroDoc) -> T) -> T {
        self.sync.peek(id, f).await
    }

    /// Read a document without opening a room for it: its room if it has
    /// one open, else its stored snapshot (empty when there is none).
    async fn inspect<T>(&self, id: &str, f: impl FnOnce(&LoroDoc) -> T) -> T {
        self.sync.inspect(id, f).await
    }

    /// Which devices have an agent connected in `space`.
    pub async fn agents_online(&self, space: &str) -> Vec<String> {
        self.agents
            .lock()
            .await
            .keys()
            .filter(|(s, _)| s == space)
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// What `device`'s agent in `space` said it speaks (`None`: not
    /// connected).
    pub async fn agent_speaks(&self, space: &str, device: &str) -> Option<drive_proto::Speaking> {
        self.agents
            .lock()
            .await
            .get(&(space.to_string(), device.to_string()))
            .map(|a| a.speaks.clone())
    }

    /// Every connected agent in `space` and what it speaks.
    pub async fn agents_speaking(&self, space: &str) -> Vec<(String, drive_proto::Speaking)> {
        let mut out: Vec<_> = self
            .agents
            .lock()
            .await
            .iter()
            .filter(|((s, _), _)| s == space)
            .map(|((_, d), a)| (d.clone(), a.speaks.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// An agent's connection ended, last heard at `at`: the registry says
    /// since when its device is away, unless it is back already.
    async fn agent_left(&self, space: &str, device: &str, at: i64) {
        if self.agent_online(space, device).await {
            return;
        }
        let doc = drive_files::space_doc(space);
        let is_news = |d: &LoroDoc| drive_files::space::is_seen_later(d, device, at);
        if !self.read(&doc, is_news).await {
            return;
        }
        let said = self
            .edit(&doc, "node", |d| {
                drive_files::space::set_seen(d, device, at)
            })
            .await;
        if let Err(e) = said {
            tracing::warn!(agent.device = %device, error = %e, "when an agent was last here could not be written");
        }
    }

    /// The agents connected in `space`, as `GET /status` says them.
    pub(crate) async fn agent_status(&self, space: &str) -> Vec<serde_json::Value> {
        let agents = self.agents.lock().await;
        let mut out: Vec<_> = agents
            .iter()
            .filter(|((s, _), _)| s == space)
            .map(|((_, device), a)| {
                (
                    device.clone(),
                    a.speaks.clone(),
                    a.heard_ms.load(Ordering::Relaxed),
                    a.peer,
                )
            })
            .collect();
        drop(agents);
        out.sort_by(|a, b| a.0.cmp(&b.0));
        let mut said = Vec::new();
        for (device, speaks, heard, peer) in out {
            said.push(serde_json::json!({
                "device":device, "protocol":speaks.version, "capabilities":speaks.capabilities,
                "last_heard_ms":heard, "build":self.build_of(space, peer).await
            }));
        }
        said
    }

    /// The build an agent says it is (`None`: it does not, or not yet).
    async fn build_of(&self, space: &str, agent: Peer) -> Option<String> {
        let registry = drive_files::space_doc(space);
        let json = self.sync.presence_of(&registry, agent).await?;
        let presence: serde_json::Value = serde_json::from_str(&json).ok()?;
        presence["data"]["build"].as_str().map(str::to_string)
    }

    /// Whether `device`'s agent is connected in `space`.
    pub async fn agent_online(&self, space: &str, device: &str) -> bool {
        self.agents
            .lock()
            .await
            .contains_key(&(space.to_string(), device.to_string()))
    }

    pub(crate) async fn restricted_provider(
        &self,
        space: &str,
        device: &str,
        location: Option<&str>,
    ) -> bool {
        let restricted = self
            .agent_speaks(space, device)
            .await
            .is_some_and(|s| s.can(drive_proto::cap::STAY_HOME_ONLY));
        restricted || self.protected_source(space, device, location).await
    }

    /// Check the registry as well as the connection. A provider can
    /// reconnect with an older build while its index is still published.
    pub(crate) async fn protected_source(
        &self,
        space: &str,
        device: &str,
        location: Option<&str>,
    ) -> bool {
        self.read(&drive_files::space_doc(space), |d| {
            location.is_some_and(|id| drive_files::space::stays_home(d, id))
                || drive_files::space::locations(d)
                    .iter()
                    .any(|l| l.device == device && drive_files::space::stays_home(d, &l.id))
        })
        .await
    }

    /// Ask `device`'s agent to look at its disks (docs/browse.md), and wait
    /// up to `wait` for its answer.
    pub async fn browse(
        &self,
        space: &str,
        device: &str,
        ask: drive_proto::Browse,
        wait: Duration,
    ) -> Result<drive_proto::Browsed, FetchError> {
        self.browse_checked(space, device, ask, wait, false).await
    }

    pub(crate) async fn browse_checked(
        &self,
        space: &str,
        device: &str,
        mut ask: drive_proto::Browse,
        wait: Duration,
        require_home: bool,
    ) -> Result<drive_proto::Browsed, FetchError> {
        let (agent_peer, outbox, speaking) = self
            .agents
            .lock()
            .await
            .get(&(space.to_string(), device.to_string()))
            .map(|a| (a.peer, a.out.clone(), a.speaks.clone()))
            .ok_or_else(|| FetchError::Offline(device.to_string()))?;
        use drive_proto::{Browse, Browsed, cap};
        if require_home && !speaking.can(cap::STAY_HOME_ONLY) {
            return Err(FetchError::Outdated(
                "a restricted provider is required".into(),
            ));
        }
        let location = match &ask {
            Browse::ProvideLocation { location, .. }
            | Browse::ProvideLocationFresh { location, .. } => Some(location.as_str()),
            _ => None,
        };
        let protected = speaking.can(cap::STAY_HOME_ONLY)
            || self.protected_source(space, device, location).await;
        if protected {
            if !speaking.can(cap::STAY_HOME) {
                return Err(FetchError::Outdated("update Drive on this computer".into()));
            }
            match &mut ask {
                Browse::Keep { .. } => {
                    return Err(FetchError::Refused("read-only location".into()));
                }
                Browse::Sidecars { kinds, .. } => restrict_previews(kinds)?,
                _ => {}
            }
        }
        // Never a message it cannot decode (it would wait out `wait`).
        if !speaking.may_ask(&ask) {
            return Err(FetchError::Outdated(format!(
                "its Drive (protocol {}) cannot do this ({}): update Drive on it",
                speaking.version,
                ask.needs()
            )));
        }
        let req = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.browsing.lock().await.insert(req, (agent_peer, tx));
        if outbox.send(ToClient::Browse { req, ask }).is_err() {
            self.browsing.lock().await.remove(&req);
            return Err(FetchError::Offline(device.to_string()));
        }
        let answer = tokio::time::timeout(wait, rx).await;
        self.browsing.lock().await.remove(&req);
        match answer {
            Ok(Ok(Ok(Browsed::Provided(p)))) if protected => Ok(Browsed::StreamOnly(p)),
            Ok(Ok(Ok(b))) => Ok(b),
            Ok(Ok(Err(why))) => Err(FetchError::Refused(why)),
            Ok(Err(_)) => Err(FetchError::Offline(device.to_string())),
            Err(_) => Err(FetchError::Timeout),
        }
    }

    /// Ask the device that owns `location` to put `path` on the node;
    /// returns the blob's hash.
    pub async fn fetch(
        &self,
        space: &str,
        location: &str,
        path: &str,
    ) -> Result<String, FetchError> {
        self.ask_agent(space, location, Duration::from_secs(120), |req| {
            ToClient::Fetch {
                req,
                location: location.into(),
                path: path.into(),
            }
        })
        .await
    }

    /// Ask the device that owns `location` to make sidecars of `path` and
    /// put them on the node; returns the file's content key.
    pub async fn make_sidecars(
        &self,
        space: &str,
        location: &str,
        path: &str,
        kinds: Vec<String>,
        force: bool,
    ) -> Result<String, FetchError> {
        self.ask_agent(space, location, Duration::from_secs(180), |req| {
            ToClient::Sidecars {
                req,
                location: location.into(),
                path: path.into(),
                kinds,
                force,
            }
        })
        .await
    }

    /// Send the agent of the device that owns `location` a request, and
    /// wait for its [`ToNode::Fetched`] answer.
    async fn ask_agent(
        &self,
        space: &str,
        location: &str,
        wait: Duration,
        msg: impl FnOnce(u64) -> ToClient,
    ) -> Result<String, FetchError> {
        let device = self
            .read(&drive_files::space_doc(space), |d| {
                drive_files::space::locations(d)
                    .into_iter()
                    .find(|l| l.id == location)
                    .map(|l| l.device)
            })
            .await
            .ok_or(FetchError::NoLocation)?;
        let (agent_peer, outbox, speaking) = self
            .agents
            .lock()
            .await
            .get(&(space.to_string(), device.clone()))
            .map(|a| (a.peer, a.out.clone(), a.speaks.clone()))
            .ok_or_else(|| FetchError::Offline(device.clone()))?;
        let req = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let mut message = msg(req);
        if speaking.can(drive_proto::cap::STAY_HOME_ONLY)
            || self.protected_source(space, &device, Some(location)).await
        {
            match &mut message {
                ToClient::Sidecars { kinds, .. } if speaking.can(drive_proto::cap::STAY_HOME) => {
                    restrict_previews(kinds)?
                }
                _ => {
                    return Err(FetchError::Refused(
                        "this file stays on its computer".into(),
                    ));
                }
            }
        }
        self.pending.lock().await.insert(req, (agent_peer, tx));
        if outbox.send(message).is_err() {
            self.pending.lock().await.remove(&req);
            return Err(FetchError::Offline(device));
        }
        let answer = tokio::time::timeout(wait, rx).await;
        self.pending.lock().await.remove(&req);
        match answer {
            Ok(Ok(Ok(hash))) => Ok(hash),
            Ok(Ok(Err(why))) => Err(FetchError::Refused(why)),
            Ok(Err(_)) => Err(FetchError::Offline(device)),
            Err(_) => Err(FetchError::Timeout),
        }
    }

    /// Save every changed document, every two seconds.
    pub async fn flush_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.sync.flush_now().await;
            self.sync.evict_idle(IDLE).await;
            self.sync.rejoin(drive_sync::REJOIN).await;
            // What changed without this node's hand in it (a peer's).
            for id in self.outside.open().await {
                self.outside.follow(&id, &self).await;
            }
        }
    }

    /// Let go of every room nobody has open, with nothing left to save,
    /// unused for `idle`: it is loaded again from the store when asked for.
    pub async fn evict_idle(&self, idle: Duration) {
        self.sync.evict_idle(idle).await;
    }

    /// Save every changed document now (before a backup).
    pub async fn flush_now(&self) {
        self.sync.flush_now().await;
    }

    async fn handle(
        &self,
        peer: Peer,
        name: &str,
        who: &crate::auth::Principal,
        out: &Outbox,
        joined: &mut HashSet<DocId>,
        msg: ToNode,
    ) -> Option<Ended> {
        // A sandbox guest opens a document once, and a few, before it changes it.
        if who.is_sandbox_guest() {
            let refused = match &msg {
                ToNode::Join { doc, .. } => {
                    joined.contains(doc) || joined.len() >= crate::sandbox::DOCS_PER_GUEST
                }
                ToNode::Update { doc, .. } | ToNode::Presence { doc, .. } => !joined.contains(doc),
                _ => false,
            };
            if refused {
                let _ = out.send(ToClient::Error {
                    message: "not allowed".into(),
                });
                return None;
            }
        }
        // Every document a message names must be the person's to touch.
        let named = match &msg {
            ToNode::Join { doc, .. }
            | ToNode::Update { doc, .. }
            | ToNode::Presence { doc, .. } => Some(doc.clone()),
            ToNode::Agent { space, .. } => Some(drive_files::space_doc(space)),
            _ => None,
        };
        let allowed = match (&named, &msg) {
            (Some(id), ToNode::Update { .. } | ToNode::Agent { .. }) => {
                self.may_write(who, id).await
            }
            (Some(id), _) => self.may(who, id).await,
            (None, _) => true,
        };
        if let Some(id) = named
            && !allowed
        {
            Self::refuse(out, who, &id);
            return None;
        }
        // A sandbox guest comes back with what it held before a reset: it
        // reloads instead; and the documents take only so much.
        if who.is_sandbox_guest()
            && let Some(sb) = &self.sandbox
        {
            match &msg {
                ToNode::Join {
                    doc,
                    version_vector,
                } => {
                    if !self.sync.knows(doc, version_vector).await {
                        let _ = out.send(ToClient::Error {
                            message: "sandbox reset".into(),
                        });
                        return Some(Ended::SandboxReset);
                    }
                    sb.note_doc(doc);
                }
                ToNode::Update { bytes, .. } if !sb.account(bytes.len()) => {
                    let _ = out.send(ToClient::Error {
                        message: "sandbox full".into(),
                    });
                    return Some(Ended::SandboxClosed);
                }
                _ => {}
            }
        }
        match msg {
            ToNode::Hello { .. } => {}
            ToNode::Join {
                doc: id,
                version_vector,
            } => {
                if Self::is_outside(who, &id) {
                    self.outside.join(&id, self, peer, who, out).await;
                } else {
                    // An outside vector describes a different document.
                    // Answer with the complete member copy, even on a restored node.
                    let reset = id.ends_with("/drive:space") && outside::marked(&version_vector);
                    self.sync
                        .join(peer, out, &id, if reset { &[] } else { &version_vector })
                        .await;
                }
                joined.insert(id);
            }
            ToNode::Update { doc: id, bytes } => {
                if id.ends_with("/drive:space") && outside::marked_update(&bytes) {
                    Self::refuse(out, who, &id);
                    return None;
                }
                self.sync.update(peer, Some(out), &id, &bytes).await;
                self.follow(&id).await;
            }
            ToNode::Presence { doc: id, json } => {
                if !Self::is_outside(who, &id) {
                    self.sync.presence(peer, peer, name, &id, Some(json)).await;
                }
            }
            ToNode::Agent { space, device } => {
                tracing::info!(agent.space = %space, agent.device = %device, peer, "an agent connected");
                self.agents.lock().await.insert(
                    (space.clone(), device),
                    AgentConn {
                        peer,
                        out: out.clone(),
                        speaks: drive_proto::Speaking::default(),
                        heard_ms: Arc::new(AtomicI64::new(drive_files::now_ms())),
                    },
                );
                // Its device lets this node fetch its files once the
                // registry names the node's endpoint.
                crate::transfer::publish(self, &space).await;
            }
            ToNode::Fetched { req, result } => {
                let mut map = self.pending.lock().await;
                if map.get(&req).is_some_and(|(expected, _)| *expected == peer)
                    && let Some((_, tx)) = map.remove(&req)
                {
                    let _ = tx.send(result);
                }
            }
            ToNode::Browsed { req, result } => {
                let mut map = self.browsing.lock().await;
                if map.get(&req).is_some_and(|(expected, _)| *expected == peer)
                    && let Some((_, tx)) = map.remove(&req)
                {
                    let _ = tx.send(result);
                }
            }
            ToNode::Leave { doc: id } => {
                self.leave(peer, name, &id).await;
                joined.remove(&id);
            }
            ToNode::List { prefix } => {
                let docs = self.listing(who, &prefix).await;
                let _ = out.send(ToClient::Docs { prefix, docs });
            }
            ToNode::Speaks {
                version,
                capabilities,
            } => {
                // Said after `Agent`, on the same connection.
                for ((space, device), a) in self.agents.lock().await.iter_mut() {
                    if a.peer == peer {
                        tracing::info!(agent.space = %space, agent.device = %device, agent.protocol = version, agent.capabilities = %capabilities.join(","), "an agent said what it speaks");
                        a.speaks = drive_proto::Speaking {
                            version,
                            capabilities: Some(capabilities.clone()),
                        };
                    }
                }
            }
            // A connection's live listings are its session's.
            ToNode::ListSubscribe { .. }
            | ToNode::ListUnsubscribe { .. }
            | ToNode::Titles { .. } => {}
        }
        None
    }

    /// The documents under `prefix` someone may see, by id.
    async fn listing(
        &self,
        who: &crate::auth::Principal,
        prefix: &str,
    ) -> Vec<drive_proto::DocInfo> {
        // A guest sees the sandbox's documents and asks no one else's registry.
        if who.is_sandbox_guest() {
            let mut docs = Vec::new();
            if let Some(sb) = &self.sandbox {
                for (id, bytes) in sb.list_docs() {
                    if sb.shows(&id) && drive_proto::under(prefix, &id) {
                        docs.push(drive_proto::DocInfo {
                            peers: self.sync.peers_in(&id).await as u32,
                            id,
                            bytes,
                            ..drive_proto::DocInfo::default()
                        });
                    }
                }
            }
            docs.sort_by(|a, b| a.id.cmp(&b.id));
            return docs;
        }
        let mut docs = self
            .visible(who, self.sync.list(prefix).await, |d| &d.id)
            .await;
        docs.sort_by(|a, b| a.id.cmp(&b.id));
        docs
    }

    /// Those of `items` (each naming a document by `id`) that someone may
    /// see: their orgs', and what another org's projects lend them. Each
    /// other org's registry is read once, without opening its room (a
    /// listing must not open rooms, nor change what it lists).
    async fn visible<T>(
        &self,
        who: &crate::auth::Principal,
        items: Vec<T>,
        id: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        if who.all {
            return items;
        }
        // A guest sees the sandbox's documents, and nobody's registry is read for it.
        if who.is_sandbox_guest() {
            return items
                .into_iter()
                .filter(|item| self.sandbox.as_ref().is_some_and(|sb| sb.shows(id(item))))
                .collect();
        }
        let mut registries: HashMap<String, Vec<drive_files::projects::Project>> = HashMap::new();
        let mut kept = Vec::new();
        for item in items {
            let Some(org) = drive_proto::org_of(id(&item)).map(str::to_string) else {
                continue;
            };
            if who.member_of(&org) {
                kept.push(item);
                continue;
            }
            if !registries.contains_key(&org) {
                let projects = self
                    .inspect(
                        &drive_files::space_doc(&org),
                        drive_files::projects::projects,
                    )
                    .await;
                registries.insert(org.clone(), projects);
            }
            if Self::lent(who, &org, id(&item), &registries[&org]) {
                kept.push(item);
            }
        }
        kept
    }

    /// What the documents under `prefix` someone may see are called, as far
    /// as it is known now ([`drive_sync::Rooms::titles`]): of those the
    /// listing shows them, and no other.
    async fn titles(&self, who: &crate::auth::Principal, prefix: &str) -> ToClient {
        let docs = self.listing(who, prefix).await;
        ToClient::Titles {
            prefix: prefix.to_string(),
            titles: self.sync.titles(docs.into_iter().map(|d| d.id)),
        }
    }

    /// Start or stop a connection's live listing; a new one is answered
    /// with the listing as it is now. Or say what the documents of one are
    /// called, from now on.
    async fn subscription(
        &self,
        who: &crate::auth::Principal,
        out: &Outbox,
        listings: &mut drive_sync::Listings,
        msg: ToNode,
    ) {
        match msg {
            ToNode::ListSubscribe { prefix } => {
                listings.subscribe(&self.sync, prefix.clone());
                let docs = self.listing(who, &prefix).await;
                let _ = out.send(ToClient::Docs { prefix, docs });
            }
            ToNode::ListUnsubscribe { prefix } => listings.unsubscribe(&prefix),
            ToNode::Titles { prefix } if listings.want_titles(&self.sync, &prefix) => {
                let _ = out.send(self.titles(who, &prefix).await);
            }
            _ => {}
        }
    }

    /// Pass on what a connection's live listings heard: a change to a
    /// document it may see now, or what one is called now (asked again for
    /// every change, so access lost since is respected), or every listing
    /// again when it missed some.
    async fn tell(
        &self,
        who: &crate::auth::Principal,
        out: &Outbox,
        listings: &drive_sync::Listings,
        heard: drive_sync::Heard,
    ) {
        match heard {
            drive_sync::Heard::Change(c) => {
                let deltas = listings.deltas(&c);
                if deltas.is_empty() || self.visible(who, vec![c], |c| c.id()).await.is_empty() {
                    return;
                }
                for m in deltas {
                    let _ = out.send(m);
                }
            }
            drive_sync::Heard::Titles(titles) => {
                let titles = listings.wanted(titles);
                let titles = self.visible(who, titles, |(id, _)| id).await;
                for m in listings.say(&titles) {
                    let _ = out.send(m);
                }
            }
            drive_sync::Heard::Missed => {
                for prefix in listings.prefixes() {
                    let docs = self.listing(who, prefix).await;
                    let _ = out.send(ToClient::Docs {
                        prefix: prefix.to_string(),
                        docs,
                    });
                }
                for prefix in listings.titled() {
                    let _ = out.send(self.titles(who, prefix).await);
                }
            }
        }
    }

    async fn leave(&self, peer: Peer, name: &str, id: &str) {
        self.sync.leave(peer, name, id).await;
        self.outside.leave(id, peer).await;
    }
}

/// How often a live connection's sign-in is asked about again: a token
/// that expired or was revoked, or a person who left an org, ends the
/// connection (the client reconnects, signing in afresh).
pub const RECHECK: Duration = Duration::from_secs(5 * 60);

/// When a session signed in with `token` must end: the moment its token
/// expires (`token_expiry`), on the clock of `at`, which is `now`. `None`
/// when the token does not say (the periodic re-check still ends it).
fn session_end(
    token: Option<&str>,
    now: std::time::SystemTime,
    at: tokio::time::Instant,
) -> Option<tokio::time::Instant> {
    let exp = crate::auth::token_expiry(token?)?;
    Some(at + exp.duration_since(now).unwrap_or(Duration::ZERO))
}

/// Wait until `end`, or forever when there is none.
async fn until(end: Option<tokio::time::Instant>) {
    match end {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The issuer being asked whether a connection's sign-in still holds.
type Asking = std::pin::Pin<Box<dyn Future<Output = crate::auth::Recheck> + Send>>;

/// The issuer's answer, once, when it is being asked; never otherwise.
async fn answer(asking: &mut Option<Asking>) -> crate::auth::Recheck {
    let still = match asking {
        Some(asked) => asked.await,
        None => std::future::pending().await,
    };
    *asking = None;
    still
}

/// One client's connection, from its first message to its last.
pub async fn serve(rooms: Arc<Rooms>, socket: WebSocket, local: bool) {
    serve_with(rooms, socket, local, None).await;
}

/// [`serve`], for a connection the sandbox's gate took for a guest's: its
/// place among the sockets is kept while it lasts (`slot`).
pub async fn serve_with(
    rooms: Arc<Rooms>,
    socket: WebSocket,
    local: bool,
    slot: Option<Arc<crate::sandbox::Slot>>,
) {
    let (mut sink, stream) = socket.split();
    let (out, mut outbox) = mpsc::unbounded_channel::<ToClient>();
    // What is to go out is encoded and counted as it is queued, and given
    // back as it is written: a guest that does not read is let go once what
    // waits for it passes its budget, or one write stalls, instead of
    // filling the node's memory.
    let queued = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let kill = Arc::new(tokio::sync::Notify::new());
    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guest = guests::IsGuest::default();
    let (wire, mut wired) = mpsc::unbounded_channel::<Vec<u8>>();
    let drainer = tokio::spawn({
        let (queued, kill, killed, slot) =
            (queued.clone(), kill.clone(), killed.clone(), slot.clone());
        let guest = guest.clone();
        async move {
            let mut over = false;
            while let Some(msg) = outbox.recv().await {
                if over {
                    continue;
                }
                let bytes = drive_proto::encode(&msg);
                let n = bytes.len() as u64;
                let waiting = queued.fetch_add(n, std::sync::atomic::Ordering::AcqRel) + n;
                let too_many = slot
                    .as_ref()
                    .is_some_and(|s| s.metered() && waiting > s.out_budget())
                    || (guest.is() && waiting > guests::WAITING);
                if too_many {
                    tracing::warn!(
                        conn.waiting_bytes = waiting,
                        "a guest is not reading: hung up on"
                    );
                }
                if too_many || wire.send(bytes).is_err() {
                    over = true;
                    killed.store(true, std::sync::atomic::Ordering::Release);
                    kill.notify_one();
                }
            }
        }
    });
    let writer = tokio::spawn({
        let (queued, kill, killed, slot) =
            (queued.clone(), kill.clone(), killed.clone(), slot.clone());
        let guest = guest.clone();
        async move {
            while let Some(bytes) = wired.recv().await {
                let n = bytes.len() as u64;
                let send = sink.send(Message::Binary(bytes.into()));
                let written = match slot.as_ref().filter(|s| s.metered()) {
                    Some(s) => tokio::time::timeout(s.write_timeout(), send)
                        .await
                        .is_ok_and(|r| r.is_ok()),
                    None if guest.is() => tokio::time::timeout(guests::WRITE, send)
                        .await
                        .is_ok_and(|r| r.is_ok()),
                    None => send.await.is_ok(),
                };
                queued.fetch_sub(n, std::sync::atomic::Ordering::AcqRel);
                if !written {
                    killed.store(true, std::sync::atomic::Ordering::Release);
                    kill.notify_one();
                    break;
                }
            }
        }
    });
    // The socket's own end (a read error, a close frame) is kept for the
    // connection's event: a message too big used to end it with no word.
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<String>();
    let incoming = stream
        .scan((closed_tx, slot.clone()), |(closed, slot), frame| {
            std::future::ready(match frame {
                Ok(Message::Close(c)) => {
                    let why = c.map_or("1005".into(), |c| format!("{} {}", c.code, c.reason));
                    let _ = closed.send(format!("client closed: {why}"));
                    None
                }
                // A guest sends only so many bytes, not only so many messages.
                Ok(Message::Binary(b)) if slot.as_ref().is_some_and(|s| s.metered() && !s.allow_bytes(b.len())) => {
                    let _ = closed.send("too many bytes".to_string());
                    None
                }
                Ok(m) => Some(m),
                Err(e) => {
                    let _ = closed.send(format!("read failed: {e}"));
                    None
                }
            })
        })
        .filter_map(|frame| {
            std::future::ready(match frame {
                Message::Binary(bytes) => match drive_proto::decode::<ToNode>(&bytes) {
                    Ok(m) => Some(m),
                    Err(e) => {
                        tracing::warn!(error = %e, conn.bytes = bytes.len(), "a message did not decode");
                        None
                    }
                },
                _ => None,
            })
        })
        .take_until({
            let kill = kill.clone();
            async move { kill.notified().await }
        });
    let mut end = session_for(
        rooms,
        std::pin::pin!(incoming),
        out,
        local,
        RECHECK,
        slot,
        guest,
    )
    .await;
    if let (Ended::Hangup, Ok(why)) = (&end.ended, closed_rx.try_recv()) {
        end.ended = Ended::Socket(why);
    }
    end.log();
    let _ = drainer.await;
    if killed.load(std::sync::atomic::Ordering::Acquire) {
        writer.abort();
    }
    let _ = writer.await;
}

/// Why the node ended a connection, or saw it end (`conn.end`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The client's messages stopped (it went, or the socket closed).
    Hangup,
    /// The socket said why: a close frame, a read error.
    Socket(String),
    VersionMismatch(u32),
    SignInRefused,
    SecondHello,
    AccessNarrowed,
    SignInExpired,
    /// The sandbox was reset under a guest.
    SandboxReset,
    /// The sandbox was switched off, or a guest asked too much of it.
    SandboxClosed,
}

impl Ended {
    fn kind(&self) -> &'static str {
        match self {
            Ended::Hangup => "hangup",
            Ended::Socket(_) => "socket",
            Ended::VersionMismatch(_) => "version_mismatch",
            Ended::SignInRefused => "sign_in_refused",
            Ended::SecondHello => "second_hello",
            Ended::AccessNarrowed => "access_narrowed",
            Ended::SignInExpired => "sign_in_expired",
            Ended::SandboxReset => "sandbox_reset",
            Ended::SandboxClosed => "sandbox_closed",
        }
    }

    /// The node turned this connection away (worth a warning).
    fn refused(&self) -> bool {
        !matches!(self, Ended::Hangup | Ended::Socket(_))
    }
}

/// What one connection was and did, logged once when it ends.
#[derive(Debug)]
pub(crate) struct ConnectionEnd {
    pub ended: Ended,
    pub peer: Peer,
    pub name: String,
    pub who: Option<String>,
    /// The agent this connection said it was: (space, device).
    pub agent: Option<(String, String)>,
    pub messages_in: u64,
    pub lasted: Duration,
}

impl ConnectionEnd {
    fn log(&self) {
        let (space, device) = self
            .agent
            .as_ref()
            .map_or(("", ""), |(s, d)| (s.as_str(), d.as_str()));
        let detail = match &self.ended {
            Ended::Socket(why) => why.clone(),
            Ended::VersionMismatch(v) => format!("client speaks {v}"),
            _ => String::new(),
        };
        macro_rules! event {
            ($level:ident) => {
                tracing::$level!(
                    peer = self.peer,
                    conn.name = %self.name,
                    auth.who = self.who.as_deref().unwrap_or(""),
                    agent.space = space,
                    agent.device = device,
                    conn.end = self.ended.kind(),
                    conn.error = %detail,
                    conn.messages_in = self.messages_in,
                    conn.lasted_ms = self.lasted.as_millis() as u64,
                    "a connection ended"
                )
            };
        }
        if self.ended.refused()
            || matches!(self.ended, Ended::Socket(ref w) if w.starts_with("read failed"))
        {
            event!(warn);
        } else {
            event!(info);
        }
    }
}

/// A connection's messages, whatever carries them: answered on `out`,
/// its sign-in asked about again every `recheck`, and ended when its
/// token expires. Says why it ended.
#[cfg(test)]
pub(crate) async fn session(
    rooms: Arc<Rooms>,
    incoming: impl futures::Stream<Item = ToNode> + Unpin,
    out: Outbox,
    local: bool,
    recheck: Duration,
) -> ConnectionEnd {
    session_with(rooms, incoming, out, local, recheck, None).await
}

/// Wait for the sandbox to change (a reset, or the switch), or forever
/// for a connection that is not a guest's.
async fn sandbox_changed(
    watching: &mut Option<tokio::sync::watch::Receiver<crate::sandbox::Phase>>,
) -> Option<crate::sandbox::Phase> {
    match watching {
        Some(w) => {
            w.changed().await.ok()?;
            Some(*w.borrow_and_update())
        }
        None => std::future::pending().await,
    }
}

/// [`session`] for a connection that may be a sandbox guest's: with the
/// `slot` the gate gave it.
#[cfg(test)]
pub(crate) async fn session_with(
    rooms: Arc<Rooms>,
    incoming: impl futures::Stream<Item = ToNode> + Unpin,
    out: Outbox,
    local: bool,
    recheck: Duration,
    slot: Option<Arc<crate::sandbox::Slot>>,
) -> ConnectionEnd {
    let guest = guests::IsGuest::default();
    session_for(rooms, incoming, out, local, recheck, slot, guest).await
}

/// A connection's messages, `guest` told if it turns out to be a share
/// link's holder's.
async fn session_for(
    rooms: Arc<Rooms>,
    mut incoming: impl futures::Stream<Item = ToNode> + Unpin,
    out: Outbox,
    local: bool,
    recheck: Duration,
    mut slot: Option<Arc<crate::sandbox::Slot>>,
    guest: guests::IsGuest,
) -> ConnectionEnd {
    let mut subscribed = 0usize;
    let mut before_hello = 0usize;
    // A browser that may be a sandbox guest must say who it is in time.
    let hello_by = slot
        .as_ref()
        .map(|s| tokio::time::Instant::now() + s.hello_wait());
    let mut watching: Option<tokio::sync::watch::Receiver<crate::sandbox::Phase>> = None;
    let mut _here: Option<crate::sandbox::Here> = None;
    let began = tokio::time::Instant::now();
    let peer = rooms.sync.new_peer(None);
    let mut name = String::from("Guest");
    let mut who: Option<crate::auth::Principal> = None;
    let mut token: Option<String> = None;
    let mut ends: Option<tokio::time::Instant> = None;
    let mut agent: Option<(String, String)> = None;
    let mut heard: Option<Arc<AtomicI64>> = None;
    let mut messages_in = 0u64;
    let mut joined: HashSet<DocId> = HashSet::new();
    let mut listings = drive_sync::Listings::default();
    let mut every = tokio::time::interval_at(tokio::time::Instant::now() + recheck, recheck);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The issuer being asked again. An issuer that is slow or gone is waited
    // for beside the connection: it never holds up what comes in on it.
    let mut asking: Option<Asking> = None;
    let ended = loop {
        let msg = tokio::select! {
            m = incoming.next() => match m {
                Some(m) => m,
                None => break Ended::Hangup,
            },
            _ = until(if who.is_none() { hello_by } else { None }) => {
                let _ = out.send(ToClient::Error { message: "sign in".into() });
                break Ended::SignInRefused;
            }
            _ = until(ends) => {
                let signed = who.as_ref().map(|p| p.who.as_str()).unwrap_or_default();
                tracing::info!(auth.outcome = "expired", auth.who = %signed, peer, "a connection's token expired; ending it");
                let _ = out.send(ToClient::Error {
                    message: "sign in".into(),
                });
                break Ended::SignInExpired;
            }
            changed = sandbox_changed(&mut watching) => {
                let reset = changed.is_some_and(|p| p.on);
                let message = if reset { "sandbox reset" } else { "sandbox closed" };
                let _ = out.send(ToClient::Error { message: message.into() });
                break if reset { Ended::SandboxReset } else { Ended::SandboxClosed };
            }
            heard = listings.next() => {
                if let Some(p) = &who {
                    rooms.tell(p, &out, &listings, heard).await;
                }
                continue;
            }
            _ = every.tick() => {
                let Some(old) = &who else { continue };
                // A guest has no sign-in to ask the issuer about.
                if old.is_sandbox_guest() {
                    continue;
                }
                let mut withdrawn = false;
                for id in &joined {
                    if drive_proto::org_of(id).is_some_and(|o| !old.member_of(o)) && !rooms.may(old, id).await {
                        withdrawn = true;
                        break;
                    }
                }
                if withdrawn {
                    let _ = out.send(ToClient::Error { message: "access changed: reconnect".into() });
                    break Ended::AccessNarrowed;
                }
                if asking.is_none() {
                    let (rooms, token) = (rooms.clone(), token.clone());
                    asking = Some(Box::pin(async move {
                        rooms.auth.recheck(token.as_deref(), local).await
                    }));
                }
                continue;
            }
            still = answer(&mut asking) => {
                let Some(old) = &who else { continue };
                match still {
                    crate::auth::Recheck::Still(p) => {
                        // Gaining an org is fine; losing one (or everything)
                        // ends the connection, which may hold its documents.
                        let kept = p.all || (!old.all && old.orgs.iter().all(|o| p.member_of(o)));
                        if !kept || joined.iter().any(|id| Rooms::is_outside(old, id) && p != *old) {
                            let _ = out.send(ToClient::Error {
                                message: "access changed: reconnect".into(),
                            });
                            break Ended::AccessNarrowed;
                        }
                        who = Some(p);
                    }
                    crate::auth::Recheck::Refused => {
                        let _ = out.send(ToClient::Error {
                            message: "sign in".into(),
                        });
                        break Ended::SignInExpired;
                    }
                    crate::auth::Recheck::Unknown => {}
                }
                continue;
            }
        };
        messages_in += 1;
        // The timestamp belongs to this connection, even during a reconnect
        // with the same device id. No map lock on incoming traffic.
        if let Some(at) = &heard {
            at.store(drive_files::now_ms(), Ordering::Relaxed);
        }
        // Before it has said who it is, a browser may send a few words.
        if who.is_none() && !matches!(msg, ToNode::Hello { .. }) {
            before_hello += 1;
            if slot.is_some() && before_hello > 4 {
                let _ = out.send(ToClient::Error {
                    message: "sign in".into(),
                });
                break Ended::SignInRefused;
            }
        }
        if let Some(slot) = &slot
            && who.as_ref().is_some_and(|p| p.is_sandbox_guest())
            && !slot.allow_msg()
        {
            let _ = out.send(ToClient::Error {
                message: "slow down".into(),
            });
            break Ended::SandboxClosed;
        }
        if let ToNode::Hello {
            version,
            name: n,
            token: t,
        } = &msg
        {
            if !drive_proto::speaks(*version) {
                let _ = out.send(ToClient::Error {
                    message: "protocol version mismatch".into(),
                });
                break Ended::VersionMismatch(*version);
            }
            // One sign-in per connection: a second would change who this is
            // while the documents the first could open stay joined. Clients
            // reconnect with a new token instead (drive#56).
            if who.is_some() {
                let _ = out.send(ToClient::Error {
                    message: "already signed in: reconnect".into(),
                });
                break Ended::SecondHello;
            }
            // A share link's holder, who may also be nobody signed in.
            if let Some(link) = guests::GuestLink::of(t.as_deref()) {
                guest.say();
                if let Some(slot) = slot.take() {
                    // Held to what a link lets them, not to the sandbox's budget.
                    slot.exempt();
                }
                name = "share link".into();
                let (ended, said) =
                    guests::session(&rooms, &mut incoming, &out, peer, link, recheck).await;
                messages_in += said;
                break ended;
            }
            name = n.clone();
            let known = rooms.auth.principal(t.as_deref(), local).await;
            // No sign-in at all, from a browser the gate let in, while a
            // sandbox is on: a guest of its space, and of nothing else. A
            // sign-in that is presented and refused is refused.
            let guest = match (&known, &t, &rooms.sandbox, &slot) {
                (None, None, Some(sb), Some(_)) if sb.on() => Some(sb.clone()),
                _ => None,
            };
            match (known, guest) {
                (Some(p), _) => {
                    // A person, not a guest: no place among the guests' sockets.
                    if let Some(slot) = slot.take() {
                        slot.exempt();
                    }
                    who = Some(p);
                    token = t.clone();
                    ends = session_end(
                        t.as_deref(),
                        std::time::SystemTime::now(),
                        tokio::time::Instant::now(),
                    );
                }
                (None, Some(sb)) => {
                    // Its place among the guests, or not.
                    if !slot.as_ref().is_some_and(|s| s.promote()) {
                        let _ = out.send(ToClient::Error {
                            message: "too many demo connections".into(),
                        });
                        break Ended::SandboxClosed;
                    }
                    name = name.chars().take(40).collect();
                    who = Some(crate::auth::Principal::sandbox_guest(sb.space()));
                    watching = Some(sb.watch());
                    _here = Some(sb.arrived());
                }
                (None, None) => {
                    let _ = out.send(ToClient::Error {
                        message: "sign in".into(),
                    });
                    break Ended::SignInRefused;
                }
            }
            let _ = out.send(ToClient::Welcome { peer });
            continue;
        }
        let Some(p) = &who else { continue };
        // What a guest names is small, and it only watches a few listings.
        if p.is_sandbox_guest()
            && let Some(sb) = &rooms.sandbox
        {
            if let Err(why) = sb.vet(&msg) {
                let _ = out.send(ToClient::Error {
                    message: why.into(),
                });
                continue;
            }
            if matches!(msg, ToNode::ListSubscribe { .. }) {
                subscribed += 1;
                if subscribed > 4 {
                    let _ = out.send(ToClient::Error {
                        message: "too many listings".into(),
                    });
                    continue;
                }
            }
        }
        if matches!(
            msg,
            ToNode::ListSubscribe { .. } | ToNode::ListUnsubscribe { .. } | ToNode::Titles { .. }
        ) {
            rooms.subscription(p, &out, &mut listings, msg).await;
            continue;
        }
        let says_agent = match &msg {
            ToNode::Agent { space, device } => Some((space.clone(), device.clone())),
            _ => None,
        };
        if let Some(end) = rooms.handle(peer, &name, p, &out, &mut joined, msg).await {
            break end;
        }
        if let Some(key) = says_agent
            && let Some(a) = rooms.agents.lock().await.get(&key)
            && a.peer == peer
        {
            heard = Some(a.heard_ms.clone());
            agent = Some(key);
        }
    };
    for id in joined {
        rooms.leave(peer, &name, &id).await;
    }
    rooms.agents.lock().await.retain(|_, a| a.peer != peer);
    rooms.sync.forget_peer(peer);
    if let (Some((space, device)), Some(heard)) = (&agent, &heard) {
        let at = heard.load(Ordering::Relaxed);
        rooms.agent_left(space, device, at).await;
    }
    ConnectionEnd {
        ended,
        peer,
        name,
        who: who.map(|p| p.who),
        agent,
        messages_in,
        lasted: began.elapsed(),
    }
}

#[cfg(test)]
mod session_tests;

#[cfg(test)]
mod evict_tests;

#[cfg(test)]
mod listing_tests;
