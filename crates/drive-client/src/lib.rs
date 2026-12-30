//! `drive-client`: what an app embeds to use Drive — in a browser, or in a
//! native app (a desktop or phone build of the same app).
//!
//! - [`Drive::connect`] opens one connection to a node; it reconnects by
//!   itself and says so in [`Status`].
//! - [`Drive::open`] opens a document (a [`LoroDoc`]): first from this
//!   device's own copy (so it works offline), then synced live with the
//!   node. Edit it, then call [`Drive::commit`].
//! - [`Drive::set_presence`] says where you are in a document (any JSON);
//!   every peer's presence arrives as [`Event::Presence`].
//! - Everything that happens comes out of [`Drive::events`], one stream,
//!   for the UI layer to turn into its own state.
//!
//! A copy of each open document is kept here (in a browser, IndexedDB;
//! natively, a folder); edits made offline are sent when the connection
//! comes back (the join handshake exchanges version vectors, so nothing is
//! lost or repeated).
//!
//! One implementation for both: the protocol and the documents here, what
//! differs (the socket, timers, storage) in `platform`.

#[cfg(target_arch = "wasm32")]
mod idb;
pub mod kept;
mod owner;
#[cfg(all(feature = "p2p", not(target_arch = "wasm32")))]
pub mod peers;
mod platform;
mod transport;

pub use owner::{Account, Owner, server_of};
pub use transport::{Connection, MaybeSend, Transport, WebSocket, Wire};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use drive_proto::{DocId, DocInfo, Peer, ToClient, ToNode};
use futures_channel::mpsc;
pub use loro;
use loro::{ExportMode, LoroDoc, Subscription, VersionVector};

/// The stream of [`Event`]s a [`Drive`] produces.
pub type EventStream = mpsc::UnboundedReceiver<Event>;

/// Wait (a browser's timer, or Tokio's natively).
pub async fn sleep(ms: u32) {
    platform::sleep(ms).await;
}

/// Run `fut` to its end by itself, whatever becomes of who began it.
#[cfg(target_arch = "wasm32")]
pub fn spawn(fut: impl std::future::Future<Output = ()> + 'static) {
    platform::spawn(fut);
}

/// Run `fut` to its end by itself, whatever becomes of who began it.
#[cfg(not(target_arch = "wasm32"))]
pub fn spawn(fut: impl std::future::Future<Output = ()> + Send + 'static) {
    platform::spawn(fut);
}

/// Where a native build keeps its copies of documents and who it is, when
/// set before connecting (default: `DRIVE_CLIENT_DIR`, else the user's data
/// folder). A browser keeps them in its own storage.
#[cfg(not(target_arch = "wasm32"))]
pub fn set_data_dir(dir: impl Into<std::path::PathBuf>) {
    platform::set_data_dir(dir.into());
}

/// Where a native build keeps what it keeps (see [`set_data_dir`]).
#[cfg(not(target_arch = "wasm32"))]
pub fn data_dir() -> Option<std::path::PathBuf> {
    platform::dir()
}

/// Run `fut` on the client's own Tokio runtime and wait for it, from any
/// executor (a Blitz window's has no Tokio): for what needs Tokio, such as
/// an HTTP client. `None` if it panicked.
#[cfg(not(target_arch = "wasm32"))]
pub async fn on_runtime<T: Send + 'static>(
    fut: impl std::future::Future<Output = T> + Send + 'static,
) -> Option<T> {
    platform::on_runtime(fut).await
}

/// The node's HTTP address natively (`DRIVE_NODE` as http/https, without
/// `/sync`): where an app's calls to the node go.
#[cfg(not(target_arch = "wasm32"))]
pub fn node_http() -> String {
    let ws = platform::default_url();
    let base = ws.strip_suffix("/sync").unwrap_or(&ws);
    if let Some(rest) = base.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = base.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        base.to_string()
    }
}

/// The connection's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Online,
    /// Disconnected; edits stay here and are sent on reconnect.
    Offline,
}

/// What happened, for the UI.
#[derive(Clone, Debug)]
pub enum Event {
    Status(Status),
    /// A document changed (here or elsewhere).
    Changed(DocId),
    /// A peer's presence in a document; `None` when they left.
    Presence {
        doc: DocId,
        peer: Peer,
        name: String,
        json: Option<String>,
    },
    /// The documents under a prefix: the node's answer to [`Drive::list`],
    /// and a live listing ([`Drive::subscribe_list`]) whole, each time it
    /// changes, with what the documents are called ([`DocInfo::title`]) as
    /// the node says it.
    Docs {
        prefix: String,
        docs: Vec<DocInfo>,
    },
    /// Whether a document's changes made here are on the node, or kept in
    /// this device's copy, changed ([`Drive::state`]).
    State {
        doc: DocId,
        state: DocState,
    },
}

/// Whether the changes made to a document here are on the node, and kept
/// in this device's copy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocState {
    /// The node has said it has every change made here.
    Saved,
    /// Not confirmed yet: changes made here are still on their way, wait
    /// for a connection (they are kept here and sent on reconnect), or
    /// the node has not answered since the document was opened.
    Pending,
    /// The node refused this document's changes (why). They stay here,
    /// and are tried again on the next connection.
    Refused(String),
    /// This device's copy of the document could not be written (why):
    /// what changed since its last save is only in this app's memory (and
    /// on the node, if it has it), and is lost if the app quits now. The
    /// next save (the next change, or [`Drive::save_now`]) tries again,
    /// whole. Said before [`DocState::Refused`]: it is the one that loses
    /// work.
    NotKept(String),
}

/// Who this device is: a display name and a colour, kept here
/// (`localStorage` in a browser, a file natively), shared by every app on
/// the same address or machine.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Me {
    pub name: String,
    pub hue: u32,
}

struct OpenDoc {
    // A shared registry is transient. Never save it over this device's
    // member copy or include it in the edits sent back on a later join.
    view: Option<LoroDoc>,
    doc: LoroDoc,
    /// Updates made here, waiting to be sent.
    outbox: Arc<Mutex<Vec<Vec<u8>>>>,
    _sub: Subscription,
    my_presence: Option<String>,
    save_pending: bool,
    /// The node has answered this document's join at least once (its
    /// copy has arrived; says nothing about the changes made here).
    synced: bool,
    /// The node said it has every change made here: a join's answer
    /// covered this copy's version. A change made here clears it.
    on_node: bool,
    /// The node refused this document's changes (why), until it has them.
    refused: Option<String>,
    /// This device's copy was last not written (why), until a save is.
    not_kept: Option<String>,
    /// While a join waits for its answer: this copy's version when its
    /// changes were last sent on this connection, before the join went
    /// out (`Some(None)`: none were). What the answer lacks of it, the
    /// node refused.
    asked: Option<Option<VersionVector>>,
    /// This copy's version when its changes were last all sent on this
    /// connection.
    sent: Option<VersionVector>,
    /// This device's own copy has been read (found or not): until then an
    /// empty document may only be one whose copy has not arrived yet.
    restored: bool,
    /// What the copy held is in the document, or there was none. Until then
    /// (and when it can't be read) a save must not take its place.
    copy_read: bool,
    /// How many [`Drive::hold`]s are on it, and how often the count has
    /// fallen to none (a close waiting to happen checks it is still the
    /// latest).
    holders: u32,
    released: u64,
    /// What this device's copy had when it was last saved from here: the
    /// next save is what changed since (when the platform keeps copies as
    /// changes), not the whole document again.
    saved: Option<VersionVector>,
}

impl OpenDoc {
    fn state(&self) -> DocState {
        match (&self.not_kept, &self.refused) {
            (Some(why), _) => DocState::NotKept(why.clone()),
            (None, Some(why)) => DocState::Refused(why.clone()),
            (None, None) if self.on_node => DocState::Saved,
            (None, None) => DocState::Pending,
        }
    }
}

/// Import a copy: its snapshot, then each change saved after it (one that
/// does not read is skipped).
fn take_pieces(doc: &LoroDoc, pieces: &[Vec<u8>]) -> Result<(), String> {
    let (snapshot, changes) = pieces.split_first().ok_or("the copy is empty")?;
    doc.import(snapshot)
        .map_err(|why| format!("the copy on this device can't be read: {why}"))?;
    for change in changes {
        let _ = doc.import(change);
    }
    Ok(())
}

/// What a refusal says when the node gave no reason for it.
const NOT_TAKEN: &str = "the node did not take this change";

/// How long a document nobody holds stays open: moving between views
/// that show it should not leave and join it again.
const LINGER_MS: u32 = 30_000;

struct Inner {
    transport: Box<dyn Transport>,
    /// What the transport connects to, for logs.
    url: String,
    me: Mutex<Me>,
    ws: Mutex<Option<Box<dyn Connection>>>,
    status: Mutex<Status>,
    peer: Mutex<Option<Peer>>,
    docs: Mutex<HashMap<DocId, OpenDoc>>,
    events: mpsc::UnboundedSender<Event>,
    retry_ms: AtomicU32,
    /// Which socket is the current one: each opened bumps it, and what an
    /// older socket or its retry timer says is ignored.
    generation: AtomicU32,
    /// The issuer's access token, sent in the handshake (none: the node
    /// is open, or this is its own computer).
    token: Mutex<Option<String>>,
    /// Who this device's changes are by (in every change's history).
    author: Mutex<String>,
    /// The live listings asked for, by prefix: how many asked, and the
    /// listing as the node last said it.
    lists: Mutex<HashMap<String, Listing>>,
    /// What the node last refused on this connection without naming a
    /// document (`update refused: …`): the reason given for a document
    /// whose sent changes the node then turns out to lack.
    refusal: Mutex<Option<String>>,
    /// Where this client's copies are.
    copies: platform::Copies,
    /// Whose they are, when the app said so ([`Drive::connect_for`]).
    owner: Option<Owner>,
    /// Why this client opens no connection now ([`Drive::held_back`]).
    held_back: Mutex<Option<String>>,
    /// The app is done with this connection ([`Drive::retire`]).
    retired: AtomicBool,
}

/// One live listing ([`Drive::subscribe_list`]).
#[derive(Default)]
struct Listing {
    holders: u32,
    /// `None` until the node has answered.
    docs: Option<Vec<DocInfo>>,
    /// What the node has said documents are called, those with a title. A
    /// node from before titles says nothing, and they stay without.
    titles: HashMap<DocId, String>,
}

impl Listing {
    /// `docs` as the node listed them, with what they are called.
    fn titled(&self, mut docs: Vec<DocInfo>) -> Vec<DocInfo> {
        for d in &mut docs {
            d.title = self.titles.get(&d.id).cloned().unwrap_or_default();
        }
        docs
    }

    /// What some documents are called now, listed yet or not.
    fn called(&mut self, titles: Vec<(DocId, String)>) {
        self.titles.extend(titles);
        self.titles.retain(|_, title| !title.is_empty());
        self.docs = self.docs.take().map(|docs| self.titled(docs));
    }
}

/// A lock that a panic elsewhere did not poison for good.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection to a Drive node, and the documents open on it.
#[derive(Clone)]
pub struct Drive(Arc<Inner>);

impl PartialEq for Drive {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Drive {
    /// Connect to the node at `url` (`wss://host/sync`); `None` connects to
    /// the page's own host in a browser, natively to `DRIVE_NODE` (default
    /// `ws://127.0.0.1:8096/sync`, this computer's node). Returns the
    /// client and its event stream.
    pub fn connect(url: Option<String>) -> (Drive, mpsc::UnboundedReceiver<Event>) {
        Drive::connect_with(url, None)
    }

    /// [`Drive::connect`], signed in from the first handshake on.
    pub fn connect_with(
        url: Option<String>,
        token: Option<String>,
    ) -> (Drive, mpsc::UnboundedReceiver<Event>) {
        let transport = match url {
            Some(u) => WebSocket::new(u),
            None => WebSocket::default_node(),
        };
        Drive::connect_via(transport, token)
    }

    /// Connect as `owner`: the copies are kept in a place of their own, and
    /// only a connection to that owner's server with that owner's token is
    /// opened (see [`Drive::held_back`]). Without one the documents open from
    /// the copies here, as they do offline.
    pub fn connect_for(
        url: Option<String>,
        token: Option<String>,
        owner: Owner,
    ) -> (Drive, mpsc::UnboundedReceiver<Event>) {
        let transport = match url {
            Some(u) => WebSocket::new(u),
            None => WebSocket::default_node(),
        };
        Drive::connect_via_for(transport, token, owner)
    }

    /// [`Drive::connect_for`], through any [`Transport`]; the server is what
    /// it says it connects to ([`Transport::describe`]).
    pub fn connect_via_for(
        transport: impl Transport,
        token: Option<String>,
        owner: Owner,
    ) -> (Drive, mpsc::UnboundedReceiver<Event>) {
        let (copies, refused) = match platform::Copies::of(&owner) {
            Ok(copies) => (copies, None),
            Err(why) => (platform::Copies::Nowhere, Some(why)),
        };
        Drive::start(transport, token, copies, Some(owner), refused)
    }

    /// Connect through any [`Transport`]: a node's [`WebSocket`], or
    /// (natively, with the `p2p` feature) this device's own peers
    /// ([`Drive::peer_to_peer`]).
    pub fn connect_via(
        transport: impl Transport,
        token: Option<String>,
    ) -> (Drive, mpsc::UnboundedReceiver<Event>) {
        Drive::start(transport, token, platform::Copies::App, None, None)
    }

    fn start(
        transport: impl Transport,
        token: Option<String>,
        copies: platform::Copies,
        owner: Option<Owner>,
        held_back: Option<String>,
    ) -> (Drive, mpsc::UnboundedReceiver<Event>) {
        let url = transport.describe();
        let (tx, rx) = mpsc::unbounded();
        let me = platform::load_me()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_else(|| Me {
                name: guest_name(),
                hue: (platform::random() * 360.0) as u32,
            });
        // On wasm the transport is not Send (one thread), but native needs the Arc.
        #[cfg_attr(target_arch = "wasm32", allow(clippy::arc_with_non_send_sync))]
        let drive = Drive(Arc::new(Inner {
            transport: Box::new(transport),
            url,
            me: Mutex::new(me),
            ws: Mutex::new(None),
            status: Mutex::new(Status::Connecting),
            peer: Mutex::new(None),
            docs: Mutex::new(HashMap::new()),
            events: tx,
            retry_ms: AtomicU32::new(500),
            generation: AtomicU32::new(0),
            token: Mutex::new(token),
            author: Mutex::new(String::new()),
            lists: Mutex::new(HashMap::new()),
            refusal: Mutex::new(None),
            copies,
            owner,
            held_back: Mutex::new(held_back),
            retired: AtomicBool::new(false),
        }));
        drive.save_me();
        // An owner's app looks after what is there from before itself.
        if drive.0.owner.is_none() {
            platform::drop_old_copies();
        }
        drive.open_socket();
        {
            // A page being hidden may be closed next: save what is not yet.
            let me = drive.clone();
            platform::on_hide(move || me.save_now());
            let me = drive.clone();
            platform::on_network(move |up| me.network(up));
        }
        (drive, rx)
    }

    /// Use this access token from the next handshake on (a fresh one
    /// after a refresh reconnects, so the node sees it).
    pub fn set_token(&self, token: Option<String>) {
        let changed = {
            let mut t = lock(&self.0.token);
            let changed = *t != token;
            *t = token;
            changed
        };
        if !changed {
            return;
        }
        let waiting = {
            let ws = lock(&self.0.ws);
            if let Some(ws) = ws.as_ref() {
                ws.close();
            }
            ws.is_none()
        };
        // Held back until now: nothing else would try again.
        if waiting && self.held_back().is_some() {
            self.open_socket();
        }
    }

    /// Why this client exchanges nothing with the node: the copies here, the
    /// address and the token are not one owner's, for the person. `None` for
    /// a client that may, or was not told an owner.
    pub fn held_back(&self) -> Option<String> {
        lock(&self.0.held_back).clone()
    }

    /// Whether what changes here is kept on this device. `false` when its
    /// copies are not this owner's to use: [`Drive::held_back`] says why, and
    /// an app should too, for its edits are gone when it closes.
    pub fn keeps_copies(&self) -> bool {
        !matches!(self.0.copies, platform::Copies::Nowhere)
    }

    /// Whether this client may talk to its node with `token`, and why not.
    fn may_connect(&self, token: Option<&str>) -> bool {
        // Not this owner's copies, or nobody's: another token changes nothing.
        if matches!(self.0.copies, platform::Copies::Nowhere) {
            return false;
        }
        let Some(owner) = &self.0.owner else {
            return true;
        };
        let answer = owner.admits(&self.0.url, token);
        if let Err(why) = &answer {
            tracing::info!(drive.url = %self.0.url, error = %why, "not connecting");
        }
        let may = answer.is_ok();
        *lock(&self.0.held_back) = answer.err();
        may
    }

    /// Be done with this connection: what changed is saved here and the
    /// socket closes for good. The documents can still be read, and an edit
    /// already under way is still kept.
    pub fn retire(&self) {
        self.0.retired.store(true, Ordering::SeqCst);
        self.save_now();
        self.0.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(ws) = lock(&self.0.ws).take() {
            ws.close();
        }
        *lock(&self.0.peer) = None;
        self.set_status(Status::Offline);
    }

    /// Where a native client keeps this owner's copies: a folder an app may
    /// keep its own things about them in, too.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn copies_dir(&self) -> Option<std::path::PathBuf> {
        self.0.copies.dir()
    }

    /// Who the changes made here are by: the signed-in person's email, or
    /// this device's name.
    pub fn set_author(&self, who: &str) {
        *lock(&self.0.author) = who.to_string();
        for d in lock(&self.0.docs).values() {
            d.doc.set_next_commit_message(who);
        }
    }

    fn author(&self) -> String {
        let a = lock(&self.0.author).clone();
        if a.is_empty() {
            lock(&self.0.me).name.clone()
        } else {
            a
        }
    }

    pub fn status(&self) -> Status {
        *lock(&self.0.status)
    }

    /// This connection's peer number, once the node has said it.
    pub fn peer(&self) -> Option<Peer> {
        *lock(&self.0.peer)
    }

    pub fn me(&self) -> Me {
        lock(&self.0.me).clone()
    }

    /// Change your display name and colour (every app on this address).
    pub fn set_me(&self, me: Me) {
        *lock(&self.0.me) = me;
        self.save_me();
        // A new name reaches the node on the next connection.
        if let Some(ws) = lock(&self.0.ws).as_ref() {
            ws.close();
        }
    }

    fn save_me(&self) {
        let json = serde_json::to_string(&*lock(&self.0.me));
        if let Ok(j) = json {
            platform::save_me(&j);
        }
    }

    /// Open a document: this device's copy now, the node's as it arrives.
    pub fn open(&self, id: &str) -> LoroDoc {
        if let Some(d) = lock(&self.0.docs).get(id) {
            return d.view.as_ref().unwrap_or(&d.doc).clone();
        }
        let doc = LoroDoc::new();
        drive_spine::history::prepare(&doc, &self.author());
        let outbox = Arc::new(Mutex::new(Vec::new()));
        let ob = outbox.clone();
        let sub = doc.subscribe_local_update(Box::new(move |bytes| {
            if let Ok(mut o) = ob.lock() {
                o.push(bytes.clone());
            }
            true
        }));
        lock(&self.0.docs).insert(
            id.to_string(),
            OpenDoc {
                view: None,
                doc: doc.clone(),
                outbox,
                _sub: sub,
                my_presence: None,
                save_pending: false,
                synced: false,
                on_node: false,
                refused: None,
                not_kept: None,
                asked: None,
                sent: None,
                restored: false,
                copy_read: false,
                holders: 0,
                released: 0,
                saved: None,
            },
        );
        // This device's copy arrives a moment later (storage is async); it
        // merges with whatever the node has sent by then. Spawned only once
        // the document is in `docs`, or a quick load finds nothing to mark.
        {
            let me = self.clone();
            let id = id.to_string();
            platform::spawn(async move { me.read_copy(&id).await });
        }
        if self.status() == Status::Online {
            self.join(id);
        }
        doc
    }

    /// Take this device's copy of an open document in. One that can't be
    /// read stays as it is: the document says so ([`DocState::NotKept`]), and
    /// is merged into it once it can.
    async fn read_copy(&self, id: &str) {
        let saved = platform::load_saved(&self.0.copies, id).await;
        let imported = self.restate(id, |d| {
            d.restored = true;
            let taken = match saved {
                Ok(Some(pieces)) if !kept::only_shown(id, &pieces) => {
                    take_pieces(&d.doc, &pieces).map(|()| true)
                }
                Ok(_) => Ok(false),
                Err(why) => Err(why),
            };
            d.copy_read = taken.is_ok();
            taken.unwrap_or_else(|why| {
                tracing::warn!(doc.id = %id, error = %why, "a document's copy was not read");
                d.not_kept = Some(why);
                false
            })
        });
        let Some(imported) = imported else { return };
        // Edits made offline last time: join again so the node says what it
        // lacks and they are sent.
        if imported && self.status() == Status::Online {
            self.join(id);
        }
        // Said either way: found or not, the copy is in.
        self.emit(Event::Changed(id.to_string()));
    }

    /// Say something shows `id` ([`Drive::open`] it first). Once every
    /// hold is let go ([`Drive::let_go`]) and a while has passed, the
    /// document closes; without holds it stays open, as before.
    pub fn hold(&self, id: &str) {
        if let Some(d) = lock(&self.0.docs).get_mut(id) {
            d.holders += 1;
        }
    }

    /// One [`Drive::hold`] of `id` is over.
    pub fn let_go(&self, id: &str) {
        self.let_go_after(id, LINGER_MS);
    }

    fn let_go_after(&self, id: &str, ms: u32) {
        let stamp = {
            let mut docs = lock(&self.0.docs);
            let Some(d) = docs.get_mut(id) else { return };
            d.holders = d.holders.saturating_sub(1);
            if d.holders > 0 {
                return;
            }
            d.released += 1;
            d.released
        };
        let me = self.clone();
        let id = id.to_string();
        platform::after(ms, move || {
            let idle = lock(&me.0.docs)
                .get(&id)
                .is_some_and(|d| d.holders == 0 && d.released == stamp);
            if idle {
                me.close(&id);
            }
        });
    }

    /// Close a document (it stays saved here: a save still waiting is
    /// written first).
    pub fn close(&self, id: &str) {
        self.save_local(id);
        let gone = lock(&self.0.docs).remove(id).is_some();
        if gone {
            self.send(&ToNode::Leave {
                doc: id.to_string(),
            });
        }
    }

    /// Commit the edits made to a document and send them. What the socket
    /// does not take stays queued for the next commit (a reconnect's join
    /// sends whatever the node lacks either way).
    pub fn commit(&self, id: &str) {
        let author = self.author();
        let outbox = {
            let docs = lock(&self.0.docs);
            let Some(d) = docs.get(id) else { return };
            drive_spine::history::commit(&d.doc, &author);
            d.outbox.clone()
        };
        let (pending, all_sent) = {
            let mut o = lock(&outbox);
            o.retain(|u| !u.is_empty());
            let any = !o.is_empty();
            let mut all_sent = false;
            if any && self.status() == Status::Online {
                let sent = o
                    .iter()
                    .take_while(|bytes| {
                        self.send(&ToNode::Update {
                            doc: id.to_string(),
                            bytes: bytes.to_vec(),
                        })
                    })
                    .count();
                all_sent = sent == o.len();
                o.drain(..sent);
            }
            (any, all_sent)
        };
        if pending {
            self.made_here(id, all_sent);
            self.changed(id);
        }
    }

    /// Save this device's copy of every document changed since it was last
    /// saved, now rather than a moment later: before an app quits (a
    /// browser page does it itself when it is hidden).
    pub fn save_now(&self) {
        let ids: Vec<DocId> = lock(&self.0.docs)
            .iter()
            .filter(|(_, d)| d.save_pending)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.save_local(&id);
        }
    }

    /// Whether the node has answered this document's join yet (so an empty
    /// document is really empty, not just not arrived).
    /// Whether the changes made here are on the node is [`Drive::state`].
    pub fn is_synced(&self, id: &str) -> bool {
        lock(&self.0.docs).get(id).is_some_and(|d| d.synced)
    }

    /// Whether the changes made to a document here are on the node, were
    /// refused, or are not confirmed yet ([`DocState::Pending`], also for
    /// a document not open here). Each change comes as [`Event::State`].
    pub fn state(&self, id: &str) -> DocState {
        lock(&self.0.docs)
            .get(id)
            .map_or(DocState::Pending, OpenDoc::state)
    }

    /// Whether this device's own copy of the document has been read, found
    /// or not (it loads a moment after [`Drive::open`]). Offline, an empty
    /// document that is restored is really empty here; one that is not may
    /// only be waiting for its copy. An [`Event::Changed`] says when.
    pub fn is_restored(&self, id: &str) -> bool {
        lock(&self.0.docs).get(id).is_some_and(|d| d.restored)
    }

    /// Merge exported Loro bytes made elsewhere (a template, a file) into a
    /// document, and send them, as if they were edits made here.
    pub fn import_local(&self, id: &str, bytes: &[u8]) {
        let ok = lock(&self.0.docs)
            .get(id)
            .map(|d| d.doc.import(bytes).is_ok());
        if ok == Some(true) {
            let sent = self.send(&ToNode::Update {
                doc: id.to_string(),
                bytes: bytes.to_vec(),
            });
            self.made_here(id, sent);
            self.changed(id);
        }
    }

    /// Say you are here, unless you already said something more: opening
    /// a document from a second component must not wipe your cursor.
    pub fn announce(&self, id: &str, json: String) {
        let fresh = lock(&self.0.docs)
            .get(id)
            .is_some_and(|d| d.my_presence.is_none());
        if fresh {
            self.set_presence(id, json);
        }
    }

    /// Say where you are in a document. Never stored; others see it live.
    pub fn set_presence(&self, id: &str, json: String) {
        if let Some(d) = lock(&self.0.docs).get_mut(id) {
            d.my_presence = Some(json.clone());
        }
        self.send(&ToNode::Presence {
            doc: id.to_string(),
            json,
        });
    }

    /// Ask the node once which documents it holds under a prefix; the
    /// answer comes as [`Event::Docs`]. To follow a listing, use
    /// [`Drive::subscribe_list`].
    pub fn list(&self, prefix: &str) {
        self.send(&ToNode::List {
            prefix: prefix.to_string(),
        });
    }

    /// Follow the documents under a prefix: the listing comes as
    /// [`Event::Docs`] now (when it is known) and again whole each time the
    /// node says it changed, also after a reconnect. Each call is undone
    /// by one [`Drive::unsubscribe_list`]; the node is told once.
    pub fn subscribe_list(&self, prefix: &str) {
        let (first, known) = {
            let mut lists = lock(&self.0.lists);
            let l = lists.entry(prefix.to_string()).or_default();
            l.holders += 1;
            (l.holders == 1, l.docs.clone())
        };
        // Offline, the next welcome subscribes.
        if first && self.is_welcomed() {
            self.follow(prefix);
        } else if let Some(docs) = known {
            // Asked already: the listing as it is (one still coming is
            // told to everyone who asked).
            self.emit(Event::Docs {
                prefix: prefix.to_string(),
                docs,
            });
        }
    }

    /// Undo one [`Drive::subscribe_list`]; the last tells the node to stop.
    pub fn unsubscribe_list(&self, prefix: &str) {
        let last = {
            let mut lists = lock(&self.0.lists);
            let Some(l) = lists.get_mut(prefix) else {
                return;
            };
            l.holders = l.holders.saturating_sub(1);
            let last = l.holders == 0;
            if last {
                lists.remove(prefix);
            }
            last
        };
        if last && self.is_welcomed() {
            self.send(&ToNode::ListUnsubscribe {
                prefix: prefix.to_string(),
            });
        }
    }

    /// Tell the node to follow a prefix, and to say what its documents are
    /// called: asked apart, so a node that does not know that question
    /// still lists.
    fn follow(&self, prefix: &str) {
        let prefix = prefix.to_string();
        self.send(&ToNode::ListSubscribe {
            prefix: prefix.clone(),
        });
        self.send(&ToNode::Titles { prefix });
    }

    /// Whether the node has answered a listing being followed
    /// ([`Drive::subscribe_list`]): only then is an empty one really empty.
    pub fn is_listed(&self, prefix: &str) -> bool {
        lock(&self.0.lists)
            .get(prefix)
            .is_some_and(|l| l.docs.is_some())
    }

    /// Whether the node has welcomed this connection (what is sent before
    /// is sent again on the welcome, or not needed).
    fn is_welcomed(&self) -> bool {
        lock(&self.0.peer).is_some()
    }

    /// The prefixes followed now.
    fn followed(&self) -> Vec<String> {
        lock(&self.0.lists).keys().cloned().collect()
    }

    /// A listing from the node: kept when it is followed, and told.
    fn listed(&self, prefix: String, docs: Vec<DocInfo>, removed: Option<Vec<DocId>>) {
        let docs = {
            let mut lists = lock(&self.0.lists);
            match (lists.get_mut(&prefix), removed) {
                (Some(l), None) => {
                    let docs = l.titled(docs);
                    l.docs = Some(docs.clone());
                    docs
                }
                (Some(l), Some(removed)) => {
                    l.titles.retain(|id, _| !removed.contains(id));
                    let docs = l.titled(docs);
                    let list = l.docs.get_or_insert_with(Vec::new);
                    drive_proto::apply_listed(list, docs, &removed);
                    list.clone()
                }
                // A delta for a listing no longer followed.
                (None, Some(_)) => return,
                (None, None) => docs,
            }
        };
        self.emit(Event::Docs { prefix, docs });
    }

    /// What some of a followed listing's documents are called: the listing
    /// told again, when it has come.
    fn called(&self, prefix: String, titles: Vec<(DocId, String)>) {
        let docs = lock(&self.0.lists).get_mut(&prefix).and_then(|l| {
            let before = l.docs.clone();
            l.called(titles);
            l.docs.clone().filter(|_| l.docs != before)
        });
        if let Some(docs) = docs {
            self.emit(Event::Docs { prefix, docs });
        }
    }

    // ── internals ───────────────────────────────────────────────────────

    fn emit(&self, e: Event) {
        let _ = self.0.events.unbounded_send(e);
    }

    fn set_status(&self, s: Status) {
        let changed = {
            let mut st = lock(&self.0.status);
            let changed = *st != s;
            *st = s;
            changed
        };
        if changed {
            self.emit(Event::Status(s));
        }
    }

    /// Send a message; `false` when the socket is not open or refused it.
    fn send(&self, msg: &ToNode) -> bool {
        match lock(&self.0.ws).as_ref() {
            Some(ws) if ws.is_open() => ws.send(drive_proto::encode(msg)),
            _ => false,
        }
    }

    /// Ask the node for what this copy lacks; its answer
    /// ([`ToClient::Synced`]) also says which of the changes sent from here
    /// it has.
    fn join(&self, id: &str) {
        let vv = {
            let mut docs = lock(&self.0.docs);
            let Some(d) = docs.get_mut(id) else { return };
            d.asked = Some(d.sent.clone());
            d.view.as_ref().unwrap_or(&d.doc).oplog_vv().encode()
        };
        let sent = self.send(&ToNode::Join {
            doc: id.to_string(),
            version_vector: vv,
        });
        if !sent && let Some(d) = lock(&self.0.docs).get_mut(id) {
            d.asked = None;
        }
    }

    /// Change a document's bookkeeping, and say so when that changed its
    /// [`DocState`]. `None` when it is not open.
    fn restate<T>(&self, id: &str, f: impl FnOnce(&mut OpenDoc) -> T) -> Option<T> {
        let (out, changed) = {
            let mut docs = lock(&self.0.docs);
            let d = docs.get_mut(id)?;
            let before = d.state();
            let out = f(d);
            let after = d.state();
            (out, (after != before).then_some(after))
        };
        if let Some(state) = changed {
            tracing::debug!(doc.id = %id, doc.state = ?state, "a document's saved state changed");
            self.emit(Event::State {
                doc: id.to_string(),
                state,
            });
        }
        Some(out)
    }

    /// Changes were made here: not on the node until it says so. When
    /// they were all `sent`, ask it (one question at a time per document:
    /// the answer to one already out asks again for what it lacks).
    fn made_here(&self, id: &str, sent: bool) {
        let ask = self
            .restate(id, |d| {
                d.on_node = false;
                if sent {
                    d.sent = Some(d.doc.oplog_vv());
                }
                sent && d.asked.is_none()
            })
            .unwrap_or(false);
        if ask && self.status() == Status::Online {
            self.join(id);
        }
    }

    /// A document changed: tell the UI, and save this device's copy soon.
    fn changed(&self, id: &str) {
        self.emit(Event::Changed(id.to_string()));
        let schedule = {
            let mut docs = lock(&self.0.docs);
            match docs.get_mut(id) {
                Some(d) if !d.save_pending => {
                    d.save_pending = true;
                    true
                }
                _ => false,
            }
        };
        if schedule {
            let me = self.clone();
            let id = id.to_string();
            platform::after(600, move || me.save_local(&id));
        }
    }

    /// Save this device's copy: what changed since its last save from
    /// here, after it, or (the first time, on a platform that keeps copies
    /// whole, or once the changes have grown) the whole document.
    ///
    /// Until the copy that is there was read, what it holds may be nowhere
    /// else: a save is merged into it then.
    fn save_local(&self, id: &str) {
        /// How a save goes with what is in the copy.
        enum How {
            After,
            Over,
            Into,
        }
        let save = {
            let mut docs = lock(&self.0.docs);
            let Some(d) = docs.get_mut(id) else { return };
            if !d.save_pending {
                return;
            }
            d.save_pending = false;
            let now = d.doc.oplog_vv();
            let save = match &d.saved {
                Some(vv) if *vv == now => return,
                Some(vv)
                    if d.copy_read
                        && platform::APPENDS
                        && !platform::wants_snapshot(&self.0.copies, id) =>
                {
                    d.doc
                        .export(ExportMode::updates(vv))
                        .ok()
                        .map(|b| (How::After, b))
                }
                _ => {
                    let how = if d.copy_read { How::Over } else { How::Into };
                    d.doc.export(ExportMode::Snapshot).ok().map(|b| (how, b))
                }
            };
            if save.is_some() {
                d.saved = Some(now);
            }
            save
        };
        let Some((how, bytes)) = save else { return };
        let kept: platform::Kept = {
            let me = self.clone();
            let id = id.to_string();
            Box::new(move |written| me.kept_here(&id, written))
        };
        match how {
            How::After => platform::append_doc(&self.0.copies, id, bytes, kept),
            How::Over => platform::save_doc(&self.0.copies, id, bytes, kept),
            How::Into => platform::merge_doc(&self.0.copies, id, bytes, kept),
        }
    }

    /// Whether a save of this device's copy was written. One that was not
    /// makes the document [`DocState::NotKept`], and its next save whole
    /// (what this one held is in no copy here), until a save is written.
    fn kept_here(&self, id: &str, written: Result<(), String>) {
        if let Err(why) = &written {
            tracing::warn!(doc.id = %id, error = %why, "a document's copy was not saved");
        }
        let unread = self.restate(id, |d| match written {
            Ok(()) => {
                d.not_kept = None;
                d.restored && !d.copy_read
            }
            Err(why) => {
                d.not_kept = Some(why);
                d.saved = None;
                false
            }
        });
        // The copy could not be read before, and can now: what it held is
        // shown, too.
        if unread == Some(true) {
            let (me, id) = (self.clone(), id.to_string());
            platform::spawn(async move { me.read_copy(&id).await });
        }
    }

    /// The network went (offline from now, not when the socket gives up) or
    /// may be back (tried at once, not after the wait).
    fn network(&self, up: bool) {
        let status = *lock(&self.0.status);
        if up {
            if status == Status::Offline {
                self.0.retry_ms.store(500, Ordering::Relaxed);
                self.open_socket();
            }
        } else if status != Status::Offline {
            self.socket_closed(self.0.generation.load(Ordering::SeqCst));
        }
    }

    /// Open a socket in place of the current one (closed, its callbacks
    /// and pending retry ignored from now on).
    fn open_socket(&self) {
        if self.0.retired.load(Ordering::SeqCst) {
            return;
        }
        let token = lock(&self.0.token).clone();
        if !self.may_connect(token.as_deref()) {
            self.0.generation.fetch_add(1, Ordering::SeqCst);
            if let Some(old) = lock(&self.0.ws).take() {
                old.close();
            }
            self.set_status(Status::Offline);
            return;
        }
        let generation = self
            .0
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        self.set_status(Status::Connecting);
        let mut ws = lock(&self.0.ws);
        if let Some(old) = ws.take() {
            old.close();
        }
        let wire = Wire {
            drive: self.clone(),
            generation,
        };
        match self.0.transport.open(wire) {
            Some(s) => *ws = Some(s),
            None => {
                drop(ws);
                self.retry(generation);
            }
        }
    }

    /// Whether `generation` is the current socket's.
    fn is_current(&self, generation: u32) -> bool {
        self.0.generation.load(Ordering::SeqCst) == generation
    }

    /// The socket opened: say who this is.
    pub(crate) fn socket_opened(&self, generation: u32) {
        if !self.is_current(generation) {
            return;
        }
        // The wait before a retry restarts only once the node lets this
        // connection in (Welcome): a socket that opens and is refused at
        // once (a token the node no longer takes) keeps backing off,
        // instead of redialling every half second.
        // The token may have changed since the socket was asked for, and may
        // again before it is sent: the one looked at is the one sent.
        let token = lock(&self.0.token).clone();
        if !self.may_connect(token.as_deref()) {
            self.open_socket();
            return;
        }
        let name = lock(&self.0.me).name.clone();
        self.send(&ToNode::Hello {
            version: drive_proto::HELLO,
            name,
            token,
        });
    }

    /// The socket closed (or never opened): offline, and try again.
    pub(crate) fn socket_closed(&self, generation: u32) {
        if !self.is_current(generation) {
            return;
        }
        *lock(&self.0.peer) = None;
        // What was sent on it and not confirmed is sent again on the next
        // connection; no answer comes to a join it carried.
        for d in lock(&self.0.docs).values_mut() {
            d.asked = None;
            d.sent = None;
        }
        self.set_status(Status::Offline);
        self.retry(generation);
    }

    /// A message from the node, as bytes off the socket.
    pub(crate) fn socket_message(&self, generation: u32, bytes: &[u8]) {
        if !self.is_current(generation) {
            return;
        }
        if let Ok(msg) = drive_proto::decode::<ToClient>(bytes) {
            self.receive(msg);
        }
    }

    /// Open a new socket a while after `generation`'s closed, unless another
    /// was opened meanwhile.
    fn retry(&self, generation: u32) {
        let ms = self.0.retry_ms.load(Ordering::Relaxed);
        self.0.retry_ms.store((ms * 2).min(8000), Ordering::Relaxed);
        let me = self.clone();
        platform::after(ms, move || {
            if me.is_current(generation) {
                me.open_socket();
            }
        });
    }

    fn receive(&self, msg: ToClient) {
        match msg {
            ToClient::Welcome { peer } => {
                self.0.retry_ms.store(500, Ordering::Relaxed);
                *lock(&self.0.peer) = Some(peer);
                *lock(&self.0.refusal) = None;
                self.set_status(Status::Online);
                let ids: Vec<DocId> = lock(&self.0.docs).keys().cloned().collect();
                for id in ids {
                    // A new connection: what was refused is tried again.
                    self.restate(&id, |d| {
                        d.refused = None;
                        d.asked = None;
                        d.sent = None;
                    });
                    self.join(&id);
                }
                // A new connection follows nothing yet: what changed while
                // offline comes in each listing as it is now.
                for prefix in self.followed() {
                    self.follow(&prefix);
                }
            }
            ToClient::Synced {
                doc: id,
                bytes,
                version_vector,
            } => {
                let theirs = VersionVector::decode(&version_vector).unwrap_or_default();
                if id.ends_with("/drive:space") && theirs.contains_key(&drive_proto::OUTSIDE) {
                    let view = LoroDoc::new();
                    if view.import(&bytes).is_err() || view.oplog_vv() != theirs {
                        return;
                    }
                    self.restate(&id, |d| {
                        d.view = Some(view);
                        d.synced = true;
                        d.on_node = true;
                        d.asked = None;
                        d.refused = None;
                    });
                    self.emit(Event::Changed(id));
                    return;
                }
                let refusal = lock(&self.0.refusal).clone();
                let Some(answer) =
                    self.restate(&id, |d| Self::answered(d, &bytes, &theirs, refusal))
                else {
                    return;
                };
                if let Some(ours) = answer.send {
                    let sent = self.send(&ToNode::Update {
                        doc: id.clone(),
                        bytes: ours,
                    });
                    if sent && let Some(d) = lock(&self.0.docs).get_mut(&id) {
                        d.sent = Some(answer.version);
                    }
                }
                if answer.ask_again {
                    self.join(&id);
                }
                if let Some(json) = answer.presence {
                    self.send(&ToNode::Presence {
                        doc: id.clone(),
                        json,
                    });
                }
                if let Some(why) = answer.refused {
                    tracing::warn!(drive.url = %self.0.url, doc.id = %id, error = %why, "the node refused this document's changes");
                }
                if answer.first || answer.grew {
                    self.changed(&id);
                }
            }
            ToClient::Update { doc: id, bytes } => {
                let ok = lock(&self.0.docs)
                    .get(&id)
                    .map(|d| d.doc.import(&bytes).is_ok());
                if ok == Some(true) {
                    self.changed(&id);
                }
            }
            ToClient::Presence {
                doc,
                peer,
                name,
                json,
            } => {
                self.emit(Event::Presence {
                    doc,
                    peer,
                    name,
                    json,
                });
            }
            ToClient::Docs { prefix, docs } => self.listed(prefix, docs, None),
            ToClient::Listed {
                prefix,
                docs,
                removed,
            } => self.listed(prefix, docs, Some(removed)),
            ToClient::Titles { prefix, titles } => self.called(prefix, titles),
            // What the node refused (a document outside your orgs, an
            // update it could not import): nothing to undo here, but said.
            ToClient::Error { message } => {
                tracing::warn!(drive.url = %self.0.url, error = %message, "the node refused a message");
                self.refused(message);
            }
            ToClient::Fetch { .. } | ToClient::Sidecars { .. } | ToClient::Browse { .. } => {}
        }
    }
}

/// What a join's answer means for a document, to act on once its lock is
/// let go.
struct Answer {
    /// The first answer since it was opened.
    first: bool,
    /// The answer brought changes made elsewhere.
    grew: bool,
    /// What the node lacks and was not sent on this connection.
    send: Option<Vec<u8>>,
    /// This copy's version as of `send`.
    version: VersionVector,
    /// Ask again: the node lacks changes made here.
    ask_again: bool,
    presence: Option<String>,
    /// The node lacks changes sent before the join: refused, why.
    refused: Option<String>,
}

impl Drive {
    /// A join's answer for `d`: the node's changes merged in, and whether
    /// it has every change made here.
    ///
    /// - It has them: [`DocState::Saved`].
    /// - It lacks some that were sent before the join, on the same
    ///   connection (which keeps order and loses nothing): it refused them
    ///   ([`DocState::Refused`], with the reason it last gave); they are
    ///   not sent again until the next connection.
    /// - Otherwise they are on their way, or were never sent: what was
    ///   not is sent, and the node is asked again.
    fn answered(
        d: &mut OpenDoc,
        bytes: &[u8],
        theirs: &VersionVector,
        refusal: Option<String>,
    ) -> Answer {
        let first = d.view.take().is_some() || !d.synced;
        d.synced = true;
        let before = d.doc.oplog_vv();
        if !bytes.is_empty() {
            let _ = d.doc.import(bytes);
        }
        let ours = d.doc.oplog_vv();
        let asked = d.asked.take();
        let mut answer = Answer {
            first,
            grew: ours != before,
            send: None,
            version: ours.clone(),
            ask_again: false,
            presence: d.my_presence.clone(),
            refused: None,
        };
        if theirs.includes_vv(&ours) {
            d.on_node = true;
            d.refused = None;
            lock(&d.outbox).clear();
        } else if let Some(Some(sent)) = &asked
            && !theirs.includes_vv(sent)
        {
            let why = refusal.unwrap_or_else(|| NOT_TAKEN.to_string());
            answer.refused = Some(why.clone());
            d.refused = Some(why);
        } else if d.refused.is_none() {
            // Whatever was made here (offline too) that the node lacks,
            // unless it is already on its way.
            let on_its_way = d.sent.as_ref().is_some_and(|s| s.includes_vv(&ours));
            if !on_its_way {
                answer.send = d.doc.export(ExportMode::updates(theirs)).ok();
                lock(&d.outbox).clear();
            }
            answer.ask_again = true;
        }
        answer
    }

    /// The node refused something: a document it names (`not allowed:
    /// <id>`) is refused now; otherwise the reason is kept for the
    /// document whose sent changes the node turns out to lack.
    fn refused(&self, message: String) {
        let named = message
            .strip_prefix("not allowed: ")
            .filter(|id| lock(&self.0.docs).contains_key(*id))
            .map(str::to_string);
        match named {
            Some(id) => {
                self.restate(&id, |d| {
                    // No answer comes to a refused join.
                    d.asked = None;
                    d.refused = Some(message);
                });
            }
            None => *lock(&self.0.refusal) = Some(message),
        }
    }
}

fn guest_name() -> String {
    const N: [&str; 12] = [
        "Otter", "Heron", "Lynx", "Robin", "Maple", "Comet", "Pike", "Wren", "Fern", "Juniper",
        "Basil", "Sage",
    ];
    let i = (platform::random() * N.len() as f64) as usize % N.len();
    format!("Guest {}", N[i])
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn registry_view_is_replaced_when_accounts_change() {
        copies();
        let (drive, _events) = Drive::connect(Some("ws://127.0.0.1:0/sync".into()));
        let id = "viewer/drive:space";
        let member = drive.open(id);
        member.get_map("private").insert("saved", true).unwrap();
        member.commit();
        let sync = |doc: &LoroDoc| {
            drive.receive(ToClient::Synced {
                doc: id.into(),
                bytes: doc.export(ExportMode::all_updates()).unwrap(),
                version_vector: doc.oplog_vv().encode(),
            })
        };
        for name in ["a", "b"] {
            let view = LoroDoc::new();
            view.set_peer_id(drive_proto::OUTSIDE).unwrap();
            view.get_map("projects").insert(name, true).unwrap();
            view.commit();
            sync(&view);
            let visible = drive.open(id);
            assert!(visible.get_map("private").is_empty());
            assert!(visible.get_map("projects").get(name).is_some());
            assert_eq!(visible.get_map("projects").len(), 1);
        }
        sync(&member);
        let visible = drive.open(id);
        assert!(visible.get_map("private").get("saved").is_some());
        assert!(!visible.oplog_vv().contains_key(&drive_proto::OUTSIDE));
    }

    /// The copies' folder, one for every test here (it is process-wide).
    pub(crate) fn copies() -> &'static std::path::Path {
        static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| tempfile::tempdir().unwrap()).path();
        set_data_dir(dir);
        dir
    }

    fn pending(drive: &Drive, id: &str) -> usize {
        lock(&drive.0.docs)
            .get(id)
            .map_or(0, |d| lock(&d.outbox).len())
    }

    /// A socket that opens but whose sign-in the node refuses keeps
    /// backing off; only the node letting it in starts the waits over.
    #[test]
    fn the_retry_wait_restarts_only_once_the_node_lets_the_connection_in() {
        copies();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (drive, _events) = Drive::connect(Some(format!("ws://127.0.0.1:{port}/sync")));
        let wait = || drive.0.retry_ms.load(Ordering::Relaxed);
        drive.0.retry_ms.store(4000, Ordering::Relaxed);
        let generation = drive.0.generation.load(Ordering::SeqCst);
        drive.socket_opened(generation);
        assert_eq!(wait(), 4000, "an open socket alone is not let in");
        drive.receive(ToClient::Error {
            message: "sign in".into(),
        });
        assert_eq!(wait(), 4000, "a refused sign-in keeps the wait");
        drive.receive(ToClient::Welcome { peer: 7 });
        assert_eq!(wait(), 500, "let in: the waits start over");
    }

    #[test]
    fn an_edit_made_offline_stays_queued() {
        copies();
        // Nothing listens here, so the client stays offline.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (drive, _events) = Drive::connect(Some(format!("ws://127.0.0.1:{port}/sync")));
        let id = "home/test:doc";
        let doc = drive.open(id);
        doc.get_map("song").insert("title", "Know Me").unwrap();
        drive.commit(id);
        assert_eq!(pending(&drive, id), 1, "the update waits to be sent");
    }

    pub(crate) async fn node() -> (String, tempfile::TempDir) {
        let data = tempfile::tempdir().unwrap();
        let opts = drive_node::Options {
            no_backfill: true,
            ..Default::default()
        };
        let app = drive_node::router(data.path(), Vec::new(), opts).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap()
        });
        (format!("ws://{addr}/sync"), data)
    }

    async fn online(drive: &Drive) {
        for _ in 0..100 {
            if drive.status() == Status::Online {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("never online");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_superseded_socket_closing_leaves_the_connection_alone() {
        copies();
        let (url, _data) = node().await;
        let (drive, _events) = Drive::connect(Some(url));
        online(&drive).await;
        let peer = drive.peer();

        // A socket from before this one says it closed.
        let current = drive.0.generation.load(Ordering::SeqCst);
        drive.socket_closed(current.wrapping_sub(1));
        assert_eq!(drive.status(), Status::Online);
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert_eq!(drive.peer(), peer, "no second socket was opened");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saves_made_together_leave_the_newest_whole() {
        let dir = copies();
        let id = "home/test:saves";
        let copies: Vec<Vec<u8>> = (0..40u8)
            .map(|i| vec![i; 200_000 + usize::from(i) * 997])
            .collect();
        for bytes in &copies {
            platform::save_doc(&platform::Copies::App, id, bytes.clone(), Box::new(|_| {}));
        }
        let docs = dir.join("docs");
        let file = docs.join(drive_native::file_name(id));
        let mut kept = Vec::new();
        for _ in 0..100 {
            kept = std::fs::read(&file).unwrap_or_default();
            if kept == *copies.last().unwrap() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(
            &kept,
            copies.last().unwrap(),
            "the newest copy is kept whole"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let stray: Vec<_> = std::fs::read_dir(&docs)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(stray.is_empty(), "no temporary files are left");
    }

    /// After the first save, each save is what changed, appended to the
    /// copy's log; a new connection reads the snapshot and every change.
    #[tokio::test(flavor = "multi_thread")]
    async fn saves_after_the_first_are_the_changes_and_reload_whole() {
        let copies = copies();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("ws://127.0.0.1:{port}/sync");
        let id = "home/test:incremental";
        let file = copies.join("docs").join(drive_native::file_name(id));
        let (drive, _events) = Drive::connect(Some(url.clone()));
        let doc = drive.open(id);
        restored(&drive, id).await;
        let pieces = || drive_native::copies::read(&file).map_or(0, |p| p.len());
        for i in 0..30i64 {
            doc.get_map("held").insert(&format!("blob{i}"), i).unwrap();
            drive.commit(id);
            drive.save_now();
            // The first save (a snapshot) is written before the next is
            // asked, so the next can be a change after it
            // (the client knows a moment after the file is there).
            for _ in 0..500 {
                if pieces() == i as usize + 1 && !platform::wants_snapshot(&drive.0.copies, id) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        assert_eq!(pieces(), 30, "a snapshot and 29 changes");
        let snapshot = std::fs::metadata(&file).unwrap().len();
        let log = drive_native::copies::read_log(&file).unwrap().len() as u64;
        assert!(log / 29 < snapshot, "a change is smaller than the whole");
        // Saving with nothing changed writes nothing.
        drive.save_now();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(pieces(), 30);

        let (again, _events) = Drive::connect(Some(url));
        let back = again.open("home/test:incremental");
        restored(&again, id).await;
        assert_eq!(back.get_map("held").len(), 30);
        assert_eq!(back.oplog_vv(), doc.oplog_vv());
    }

    #[test]
    fn an_error_from_the_node_is_logged() {
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                lock(&self.0).extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        copies();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (drive, _events) = Drive::connect(Some(format!("ws://127.0.0.1:{port}/sync")));
        let buf = Buf::default();
        let out = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || out.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            drive.receive(ToClient::Error {
                message: "not allowed: other/x:doc".into(),
            });
        });
        let logged = String::from_utf8(lock(&buf.0).clone()).unwrap();
        assert!(
            logged.contains("not allowed: other/x:doc"),
            "logged: {logged:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_document_nobody_holds_closes_after_a_while_and_is_saved() {
        let copies = copies();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (drive, _events) = Drive::connect(Some(format!("ws://127.0.0.1:{port}/sync")));
        let open = |id: &str| lock(&drive.0.docs).contains_key(id);

        let id = "home/test:held";
        let doc = drive.open(id);
        drive.hold(id);
        drive.hold(id);
        doc.get_map("song").insert("title", "Kept").unwrap();
        drive.commit(id);
        drive.let_go_after(id, 20);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(open(id), "still held once");

        drive.let_go_after(id, 20);
        // Held again before the linger ends: stays open.
        drive.hold(id);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(open(id), "held again in time");

        drive.let_go_after(id, 20);
        let file = copies.join("docs").join(drive_native::file_name(id));
        for _ in 0..50 {
            if !open(id) && file.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("closed: {}, copy saved: {}", !open(id), file.exists());
    }

    /// A token for the account `subject`.
    fn token(subject: &str) -> String {
        fn part(text: &str) -> String {
            const SIX: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            text.as_bytes()
                .chunks(3)
                .flat_map(|c| {
                    let bits = c
                        .iter()
                        .enumerate()
                        .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
                    (0..=c.len()).map(move |i| SIX[(bits >> (18 - 6 * i)) as usize & 63] as char)
                })
                .collect()
        }
        let claims = format!(r#"{{"iss":"https://issuer.example","sub":"{subject}"}}"#);
        format!("e30.{}.c2ln", part(&claims))
    }

    fn write(drive: &Drive, id: &str, key: &str) {
        drive.open(id).get_map("m").insert(key, key).unwrap();
        drive.commit(id);
    }

    async fn saved(drive: &Drive, id: &str) {
        for _ in 0..200 {
            if drive.state(id) == DocState::Saved {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{id} never reached the node: {:?}", drive.state(id));
    }

    /// Two servers with a document of the same name: what is written for
    /// one, offline, stays here for it, and is sent when it is back.
    #[tokio::test(flavor = "multi_thread")]
    async fn copies_are_kept_per_server_and_account() {
        copies();
        let (one, _one) = node().await;
        let (two, _two) = node().await;
        let id = "home/test:per-owner";
        let ana = token("per-owner-ana");
        let owner = |url: &str| Owner::new(url, Account::in_token(&ana).unwrap());

        // Written for the first server while signed out of it: kept back.
        let (drive, _events) = Drive::connect_for(Some(one.clone()), None, owner(&one));
        restored_open(&drive, id).await;
        write(&drive, id, "first");
        assert!(drive.held_back().is_some(), "no token, no connection");
        assert_eq!(drive.status(), Status::Offline);
        drive.retire();

        // The same document on the second server has none of it.
        let (other, _events) =
            Drive::connect_for(Some(two.clone()), Some(ana.clone()), owner(&two));
        restored_open(&other, id).await;
        online(&other).await;
        write(&other, id, "second");
        saved(&other, id).await;
        assert!(other.open(id).get_map("m").get("first").is_none());
        other.retire();

        // Back on the first: still here, and it is sent.
        let (back, _events) = Drive::connect_for(Some(one.clone()), Some(ana.clone()), owner(&one));
        restored_open(&back, id).await;
        let doc = back.open(id);
        assert!(doc.get_map("m").get("first").is_some());
        assert!(doc.get_map("m").get("second").is_none());
        saved(&back, id).await;
        let (reader, _events) = Drive::connect(Some(one));
        online(&reader).await;
        let seen = reader.open("home/test:per-owner");
        for _ in 0..200 {
            if seen.get_map("m").get("first").is_some() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the first server never had it");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_token_of_another_account_opens_no_connection() {
        copies();
        let (url, _data) = node().await;
        let owner = Owner::new(&url, Account::in_token(&token("held-ana")).unwrap());
        let (drive, _events) =
            Drive::connect_for(Some(url), Some(token("held-ben")), owner.clone());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(drive.status(), Status::Offline);
        assert!(drive.held_back().unwrap().contains("another account"));
        // The right one, later, does.
        drive.set_token(Some(token("held-ana")));
        online(&drive).await;
        assert_eq!(drive.held_back(), None);
        // And the wrong one ends it.
        drive.set_token(Some(token("held-ben")));
        for _ in 0..200 {
            if drive.held_back().is_some() {
                assert_eq!(drive.status(), Status::Offline);
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("still connected with another account's token");
    }

    /// Copies marked as somebody else's, or not marked at all, are neither
    /// read, sent nor written over.
    #[tokio::test(flavor = "multi_thread")]
    async fn copies_marked_for_another_are_left_alone() {
        let root = copies();
        let id = "home/test:marked";
        let (url, _data) = node().await;
        for (subject, mark) in [("mark-ana", Some("mark-ben")), ("mark-cleo", None)] {
            let account = |s: &str| Account::in_token(&token(s)).unwrap();
            let owner = Owner::new(&url, account(subject));
            let [server, place] = owner.place();
            let dir = root.join("accounts").join(server).join(place);
            std::fs::create_dir_all(dir.join("docs")).unwrap();
            if let Some(mark) = mark {
                let other = Owner::new(&url, account(mark));
                std::fs::write(dir.join("owner.json"), serde_json::to_vec(&other).unwrap())
                    .unwrap();
            }
            let file = dir.join("docs").join(drive_native::file_name(id));
            let made = LoroDoc::new();
            made.get_map("m").insert("theirs", true).unwrap();
            let bytes = made.export(ExportMode::Snapshot).unwrap();
            std::fs::write(&file, &bytes).unwrap();

            let (drive, _events) =
                Drive::connect_for(Some(url.clone()), Some(token(subject)), owner);
            restored_open(&drive, id).await;
            write(&drive, id, "mine");
            drive.save_now();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert!(drive.open(id).get_map("m").get("theirs").is_none());
            let why = drive.held_back().expect(subject);
            assert_eq!(why.contains("another account"), mark.is_some(), "{why}");
            assert!(!drive.keeps_copies());
            assert_eq!(drive.status(), Status::Offline);
            assert!(matches!(drive.state(id), DocState::NotKept(_)));
            assert_eq!(std::fs::read(&file).unwrap(), bytes, "{subject}");
        }
    }

    /// A client put away and opened again at once has the last edit: what
    /// it reads is what was asked to be saved, written yet or not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_opened_right_after_another_has_its_last_edit() {
        copies();
        let id = "home/test:right-after";
        let ana = token("right-after");
        let owner = Owner::new("ws://127.0.0.1:9", Account::in_token(&ana).unwrap());
        let long = "x".repeat(200_000);
        for round in 0..30usize {
            let url = Some("ws://127.0.0.1:9/sync".to_string());
            let (drive, _events) = Drive::connect_for(url, None, owner.clone());
            restored_open(&drive, id).await;
            let doc = drive.open(id);
            assert_eq!(doc.get_map("m").len(), round);
            doc.get_map("m")
                .insert(&format!("k{round}"), format!("{round}{long}"))
                .unwrap();
            drive.commit(id);
            // One that has no file yet is in the list at once, too.
            let new = format!("{id}:{round}");
            drive.open(&new).get_map("m").insert("new", true).unwrap();
            drive.commit(&new);
            drive.retire();
            let ids = kept::ids(Some(&owner)).await.unwrap();
            assert!(ids.contains(&new), "{ids:?}");
        }
    }

    /// The same when nobody waits for the copy to be read: what is saved
    /// then is merged with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_made_before_the_copy_is_read_keeps_what_is_in_it() {
        copies();
        let id = "home/test:before-read";
        let owner = Owner::new(
            "ws://127.0.0.1:9",
            Account::in_token(&token("before-read")).unwrap(),
        );
        let long = "x".repeat(200_000);
        for round in 0..30 {
            let url = Some("ws://127.0.0.1:9/sync".to_string());
            let (drive, _events) = Drive::connect_for(url, None, owner.clone());
            let doc = drive.open(id);
            doc.get_map("m")
                .insert(&format!("k{round}"), format!("{round}{long}"))
                .unwrap();
            drive.commit(id);
            drive.retire();
        }
        let doc = kept::read(Some(&owner), id).await.unwrap().unwrap();
        assert_eq!(doc.get_map("m").len(), 30);
    }

    /// A copy that can't be read is said, and never written over; once it
    /// can be, what it holds and what was made meanwhile are both there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_that_could_not_be_read_once_is_kept() {
        let root = copies();
        let id = "home/test:unreadable-once";
        let owner = Owner::new(
            "ws://127.0.0.1:9",
            Account::in_token(&token("unreadable-once")).unwrap(),
        );
        kept::add(&owner, id, &made("old")).await.unwrap();
        let [server, place] = owner.place();
        let docs = root.join("accounts").join(server).join(place).join("docs");
        let file = docs.join(drive_native::file_name(id));
        let before = std::fs::read(&file).unwrap();
        let log = drive_native::copies::log_path(&file);
        let _ = std::fs::remove_file(&log);
        std::fs::create_dir(&log).unwrap();

        let url = Some("ws://127.0.0.1:9/sync".to_string());
        let (drive, _events) = Drive::connect_for(url, None, owner.clone());
        restored_open(&drive, id).await;
        assert!(matches!(drive.state(id), DocState::NotKept(_)));
        let doc = drive.open(id);
        for key in ["new", "newer"] {
            doc.get_map("m").insert(key, true).unwrap();
            drive.commit(id);
            drive.save_now();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(matches!(drive.state(id), DocState::NotKept(_)), "{key}");
            assert_eq!(std::fs::read(&file).unwrap(), before, "{key}");
        }

        std::fs::remove_dir(&log).unwrap();
        doc.get_map("m").insert("last", true).unwrap();
        drive.commit(id);
        drive.save_now();
        for _ in 0..500 {
            if doc.get_map("m").len() == 4 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(doc.get_map("m").len(), 4, "the old is shown again");
        assert!(!matches!(drive.state(id), DocState::NotKept(_)));
        let copy = kept::read(Some(&owner), id).await.unwrap().unwrap();
        assert_eq!(copy.get_map("m").len(), 4);
    }

    /// A document with `key` in it, exported.
    fn made(key: &str) -> Vec<u8> {
        let doc = LoroDoc::new();
        doc.get_map("m").insert(key, true).unwrap();
        doc.export(ExportMode::Snapshot).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_that_cannot_be_read_is_not_an_empty_one() {
        let root = copies();
        let id = "home/test:kept:unreadable";
        let ana = Account::in_token(&token("kept-unreadable")).unwrap();
        let owner = Owner::new("https://kept.example", ana);
        assert_eq!(kept::ids(Some(&owner)).await.unwrap(), Vec::<String>::new());
        let [server, place] = owner.place();
        let dir = root.join("accounts").join(server).join(place);
        assert!(!dir.exists(), "asking makes nothing");

        kept::add(&owner, id, &made("a")).await.unwrap();
        let file = dir.join("docs").join(drive_native::file_name(id));
        let before = std::fs::read(&file).unwrap();
        // Its log can't be read: a folder is in its place.
        let log = drive_native::copies::log_path(&file);
        let _ = std::fs::remove_file(&log);
        std::fs::create_dir(&log).unwrap();
        assert!(kept::read(Some(&owner), id).await.is_err());
        assert!(kept::add(&owner, id, &made("b")).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        // It can again: nothing was lost.
        std::fs::remove_dir(&log).unwrap();
        kept::add(&owner, id, &made("b")).await.unwrap();
        let doc = kept::read(Some(&owner), id).await.unwrap().unwrap();
        assert_eq!(doc.get_map("m").len(), 2);

        // The same for the list of them.
        let docs = dir.join("docs");
        std::fs::rename(&docs, dir.join("away")).unwrap();
        std::fs::write(&docs, "not a folder").unwrap();
        assert!(kept::ids(Some(&owner)).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_that_are_added_at_once_are_both_there() {
        copies();
        let id = "home/test:kept:at-once";
        let ana = Account::in_token(&token("kept-at-once")).unwrap();
        let owner = Owner::new("https://kept.example", ana);
        let adds = (0..24).map(|i| {
            let (owner, bytes) = (owner.clone(), made(&format!("k{i}")));
            tokio::spawn(async move { kept::add(&owner, id, &bytes).await })
        });
        for add in adds.collect::<Vec<_>>() {
            add.await.unwrap().unwrap();
        }
        let doc = kept::read(Some(&owner), id).await.unwrap().unwrap();
        assert_eq!(doc.get_map("m").len(), 24);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_registry_only_shown_to_an_outsider_is_nobodys_copy() {
        copies();
        let id = "home/drive:space";
        let ana = Account::in_token(&token("kept-outside")).unwrap();
        let owner = Owner::new("https://kept.example", ana);
        let shown = LoroDoc::new();
        shown.set_peer_id(drive_proto::OUTSIDE).unwrap();
        shown.get_map("m").insert("shown", true).unwrap();
        let shown = shown.export(ExportMode::Snapshot).unwrap();
        assert!(kept::add(&owner, id, &shown).await.is_err());
        assert!(kept::read(Some(&owner), id).await.unwrap().is_none());
        // One that is there from before is not read as theirs.
        let place = platform::Copies::of(&owner).unwrap();
        let (tell, told) = futures_channel::oneshot::channel();
        platform::save_doc(
            &place,
            id,
            shown,
            Box::new(move |written| {
                let _ = tell.send(written);
            }),
        );
        told.await.unwrap().unwrap();
        assert!(kept::read(Some(&owner), id).await.unwrap().is_none());
        // It counts as none: their own takes its place.
        kept::add(&owner, id, &made("b")).await.unwrap();
        let own = kept::read(Some(&owner), id).await.unwrap().unwrap();
        assert_eq!(own.get_map("m").len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_copy_is_read_and_merged_with_no_connection() {
        copies();
        let id = "home/test:kept:a_B";
        let owner = |s: &str| {
            Owner::new(
                "https://kept.example",
                Account::in_token(&token(s)).unwrap(),
            )
        };
        let (from, to) = (owner("kept-one"), owner("kept-two"));
        assert_eq!(kept::ids(Some(&from)).await.unwrap(), Vec::<String>::new());
        assert!(kept::read(Some(&from), id).await.unwrap().is_none());
        for (owner, key) in [(&from, "a"), (&to, "b")] {
            let made = LoroDoc::new();
            made.get_map("m").insert(key, true).unwrap();
            let bytes = made.export(ExportMode::Snapshot).unwrap();
            kept::add(owner, id, &bytes).await.unwrap();
        }
        assert_eq!(kept::ids(Some(&from)).await.unwrap(), [id]);
        let everybody = kept::owners().await;
        assert!(everybody.contains(&from) && everybody.contains(&to));
        let one = kept::read(Some(&from), id).await.unwrap().unwrap();
        kept::add(&to, id, &one.export(ExportMode::Snapshot).unwrap())
            .await
            .unwrap();
        let both = kept::read(Some(&to), id).await.unwrap().unwrap();
        assert_eq!(both.get_map("m").len(), 2);
        let still = kept::read(Some(&from), id).await.unwrap().unwrap();
        assert_eq!(
            still.get_map("m").len(),
            1,
            "what it was read from is as it was"
        );
    }

    async fn restored_open(drive: &Drive, id: &str) {
        drive.open(id);
        restored(drive, id).await;
    }

    /// Wait until this device's copy of `id` has loaded (or was found
    /// missing).
    async fn restored(drive: &Drive, id: &str) {
        for _ in 0..100 {
            if drive.is_restored(id) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("{id}: this device's copy never finished loading");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_document_says_when_this_devices_copy_has_loaded() {
        copies();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("ws://127.0.0.1:{port}/sync");

        // Nothing stored: restored, and really empty.
        let (drive, _events) = Drive::connect(Some(url.clone()));
        let fresh = "home/test:restored-none";
        let doc = drive.open(fresh);
        restored(&drive, fresh).await;
        assert!(doc.get_map("household").is_empty());
        assert!(!drive.is_restored("home/test:never-opened"));

        // A stored copy: once restored, it is in the document.
        let kept = "home/test:restored-kept";
        let made = LoroDoc::new();
        made.get_map("household").insert("name", "Ours").unwrap();
        platform::save_doc(
            &platform::Copies::App,
            kept,
            made.export(ExportMode::Snapshot).unwrap(),
            Box::new(|_| {}),
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let (drive, _events) = Drive::connect(Some(url));
        let doc = drive.open(kept);
        restored(&drive, kept).await;
        assert_eq!(
            doc.get_map("household")
                .get("name")
                .and_then(|v| v.into_value().ok())
                .and_then(|v| v.into_string().ok())
                .map(|s| s.to_string()),
            Some("Ours".to_string()),
            "the stored copy is in the document once it is restored"
        );
    }

    /// The next listing of `prefix` in `events` that `ok` accepts, within
    /// `within` (and nothing asked for in between).
    async fn listing(
        events: &mut EventStream,
        prefix: &str,
        within: std::time::Duration,
        ok: impl Fn(&[DocInfo]) -> bool,
    ) -> Option<Vec<DocInfo>> {
        use futures_util::StreamExt;
        tokio::time::timeout(within, async {
            while let Some(e) = events.next().await {
                if let Event::Docs { prefix: p, docs } = e
                    && p == prefix
                    && ok(&docs)
                {
                    return Some(docs);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    /// A followed listing is pushed by the node as documents come and go
    /// (drive#159): no asking again, before or after a reconnect.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_followed_listing_is_pushed_not_polled() {
        copies();
        let (url, _data) = node().await;
        let prefix = "home/test:live:";
        let (watcher, mut events) = Drive::connect(Some(url.clone()));
        let (maker, _maker_events) = Drive::connect(Some(url));
        watcher.subscribe_list(prefix);
        watcher.subscribe_list(prefix); // a second view of it: one listing
        online(&watcher).await;
        online(&maker).await;
        let quick = std::time::Duration::from_millis(1500);
        assert!(
            listing(&mut events, prefix, quick, <[_]>::is_empty)
                .await
                .is_some()
        );

        // Made elsewhere: heard well before a poll would have asked.
        let _a = maker.open("home/test:live:a");
        let has = |id: &'static str| move |d: &[DocInfo]| d.iter().any(|x| x.id == id);
        assert!(
            listing(&mut events, prefix, quick, has("home/test:live:a"))
                .await
                .is_some(),
            "a document made under the prefix is pushed"
        );

        // Reconnected (a new token closes the socket): followed again.
        watcher.set_token(Some("t".into()));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        online(&watcher).await;
        let _b = maker.open("home/test:live:b");
        let docs = listing(&mut events, prefix, quick, has("home/test:live:b"))
            .await
            .expect("still followed after a reconnect");
        assert!(docs.iter().any(|d| d.id == "home/test:live:a"), "{docs:?}");

        // Let go by both views: nothing more.
        watcher.unsubscribe_list(prefix);
        watcher.unsubscribe_list(prefix);
        // What was already on its way still arrives; then nothing.
        let settle = std::time::Duration::from_millis(300);
        while listing(&mut events, prefix, settle, |_| true)
            .await
            .is_some()
        {}
        let _c = maker.open("home/test:live:c");
        assert!(
            listing(
                &mut events,
                prefix,
                std::time::Duration::from_millis(500),
                |_| true
            )
            .await
            .is_none()
        );
    }

    /// A listing says what its documents are called, and again when one is
    /// renamed while it is followed (drive#277).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_followed_listing_says_what_its_documents_are_called() {
        copies();
        let (url, _data) = node().await;
        let prefix = "home/test:titled:";
        let id = "home/test:titled:a";
        let (watcher, mut events) = Drive::connect(Some(url.clone()));
        let (maker, _maker_events) = Drive::connect(Some(url));
        watcher.subscribe_list(prefix);
        online(&watcher).await;
        online(&maker).await;
        let doc = maker.open(id);
        // The node reads it as it saves, every two seconds.
        let a_while = std::time::Duration::from_secs(8);
        for title in ["Dinner on Friday", "Dinner on Saturday"] {
            drive_spine::schema::set_title(&doc, title);
            maker.commit(id);
            let named = |d: &[DocInfo]| d.iter().any(|x| x.id == id && x.title == title);
            assert!(
                listing(&mut events, prefix, a_while, named).await.is_some(),
                "never called {title}"
            );
        }
    }

    /// Titles come apart from the listing, in any order; a node that says
    /// none leaves them empty and holds nothing up.
    #[test]
    fn titles_are_put_on_the_listing_whenever_they_come() {
        copies();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (drive, _events) = Drive::connect(Some(format!("ws://127.0.0.1:{port}/sync")));
        const PREFIX: &str = "home/meals:";
        drive.subscribe_list(PREFIX);
        let entries = |ids: &[&str]| -> Vec<DocInfo> {
            ids.iter()
                .map(|id| DocInfo {
                    id: format!("{PREFIX}{id}"),
                    ..DocInfo::default()
                })
                .collect()
        };
        let listed = |ids: &[&str], removed: &[&str]| ToClient::Listed {
            prefix: PREFIX.into(),
            docs: entries(ids),
            removed: removed.iter().map(|id| format!("{PREFIX}{id}")).collect(),
        };
        let called = |id: &str, title: &str| ToClient::Titles {
            prefix: PREFIX.into(),
            titles: vec![(format!("{PREFIX}{id}"), title.into())],
        };
        let shown = || -> Vec<String> {
            let lists = lock(&drive.0.lists);
            let docs = lists[PREFIX].docs.as_ref().unwrap();
            docs.iter().map(|d| d.title.clone()).collect()
        };
        let whole = ToClient::Docs {
            prefix: PREFIX.into(),
            docs: entries(&["a", "b"]),
        };
        drive.receive(whole.clone());
        assert_eq!(shown(), ["", ""], "listed before anything is said");
        drive.receive(called("b", "Dinner"));
        assert_eq!(shown(), ["", "Dinner"]);
        // Kept when its entry changes, and when all is listed again (a
        // reconnect).
        drive.receive(listed(&["b"], &[]));
        drive.receive(whole);
        assert_eq!(shown(), ["", "Dinner"]);
        drive.receive(called("b", ""));
        assert_eq!(shown(), ["", ""], "it has no name any more");

        // Said before its document is listed; and gone with it.
        drive.receive(called("c", "Lunch"));
        drive.receive(listed(&["c"], &[]));
        assert_eq!(shown(), ["", "", "Lunch"]);
        drive.receive(listed(&[], &["c"]));
        drive.receive(listed(&["c"], &[]));
        assert_eq!(shown(), ["", "", ""]);
    }
}
