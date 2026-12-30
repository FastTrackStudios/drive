//! `drive-native`: Drive's client for native programs — the agent, servers,
//! command-line tools. The same protocol as the browser client
//! (`drive-client`), on tokio and a websocket, with each open document's
//! copy kept on disk so it opens offline and edits made offline are sent
//! on reconnect.
//!
//! ```ignore
//! let drive = Drive::connect("ws://127.0.0.1:8096/sync", "laptop", dir).await;
//! let doc = drive.open("drive:files:me").await;
//! drive.synced("drive:files:me").await;          // the node's copy is in
//! doc.get_map("x").insert("k", 1)?;
//! drive.commit("drive:files:me");                // send (and save) it
//! ```

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use drive_proto::{DocId, DocInfo, Peer, ToClient, ToNode};
use futures_util::{SinkExt, StreamExt};
pub use loro;
use loro::{ExportMode, LoroDoc, Subscription, VersionVector};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

mod connection;
pub mod copies;

/// What happened.
#[derive(Clone, Debug)]
pub enum Event {
    Online(bool),
    /// A document changed, here or elsewhere.
    Changed(DocId),
    Presence {
        doc: DocId,
        peer: Peer,
        name: String,
        json: Option<String>,
    },
    Docs {
        prefix: String,
        docs: Vec<DocInfo>,
    },
    /// The node asks this agent for a file in one of its locations; answer
    /// with [`Drive::fetched`].
    Fetch {
        req: u64,
        location: String,
        path: String,
    },
    /// The node asks this agent to make sidecars of a file in one of its
    /// locations; answer with [`Drive::fetched`] (the content key).
    Sidecars {
        req: u64,
        location: String,
        path: String,
        kinds: Vec<String>,
        force: bool,
    },
    /// The node asks to look at this device's disks (read-only); answer
    /// with [`Drive::browsed`].
    Browse {
        req: u64,
        ask: drive_proto::Browse,
    },
}

struct OpenDoc {
    // A shared registry is transient. Never save it over this device's
    // member copy or include it in the edits sent back on a later join.
    view: Option<LoroDoc>,
    doc: LoroDoc,
    /// Its copy on disk as it was when it was read into `doc`, and the
    /// version it had.
    copy: (copies::Stamp, VersionVector),
    outbox: Arc<Mutex<Vec<Vec<u8>>>>,
    _sub: Subscription,
    synced: watch::Sender<bool>,
    /// What the node said it had at its last answer to this document's
    /// join ([`Drive::held_by_node`]).
    node_vv: Option<VersionVector>,
    presence: Option<String>,
    /// Other peers' presence here: peer → (name, json).
    others: HashMap<Peer, (String, String)>,
}

struct Inner {
    name: String,
    dir: PathBuf,
    docs: Mutex<HashMap<DocId, OpenDoc>>,
    /// To the connection task, while connected.
    tx: Mutex<Option<mpsc::UnboundedSender<ToNode>>>,
    online: watch::Sender<bool>,
    events: broadcast::Sender<Event>,
    save: Notify,
    /// [`Drive::save_now`]'s asks, to the saver task.
    save_now: mpsc::UnboundedSender<Saved>,
    /// Set by [`Drive::register_agent`]; sent again on every reconnect.
    agent: Mutex<Option<AgentOf>>,
    /// The issuer's token for the handshake (a device signed in as its
    /// person); none on the node's own computer.
    token: watch::Sender<Option<String>>,
    /// Whether the node refused that token: its last word on it.
    refused: watch::Sender<bool>,
    /// Set when the last [`Drive`] handed out is dropped: the connection
    /// and saver tasks end.
    stop: watch::Sender<bool>,
}

/// A connection to a Drive node and the documents open on it.
///
/// The second field is held by every handle given to callers, not by the
/// background tasks: when the last caller's handle goes, the tasks stop
/// and the connection closes, instead of running (and holding every open
/// document) for as long as the process does (drive#63).
#[derive(Clone)]
pub struct Drive(
    Arc<Inner>,
    #[expect(dead_code, reason = "held for its Drop")] Option<Arc<Life>>,
);

/// Ends the background tasks when dropped.
struct Life(std::sync::Weak<Inner>);

impl Drop for Life {
    fn drop(&mut self) {
        if let Some(inner) = self.0.upgrade() {
            inner.stop.send_replace(true);
            *inner.tx.lock().expect("tx") = None;
        }
    }
}

/// The file a document's copy is kept in (also how `drive-client` names
/// a native app's copies): lowercase letters, digits and `-` as they are,
/// every other byte `%` and its hex, so two ids never share a file (on a
/// case-insensitive disk either).
pub fn file_name(id: &str) -> String {
    let mut name = String::with_capacity(id.len() + 5);
    for b in id.bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' {
            name.push(b as char);
        } else {
            name.push_str(&format!("%{b:02x}"));
        }
    }
    name + ".loro"
}

/// The name copies had before [`file_name`] kept ids apart: every other
/// character `_` (so `a/b`, `a:b` and `a_b` shared one file).
fn legacy_file_name(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        + ".loro"
}

/// The copy of `id` to read in `docs`: its own file, else one kept under
/// the name copies had before (written again under its own on save).
pub fn copy_path(docs: &std::path::Path, id: &str) -> PathBuf {
    let own = docs.join(file_name(id));
    let legacy = docs.join(legacy_file_name(id));
    if !own.exists() && legacy.exists() {
        legacy
    } else {
        own
    }
}

/// What a save wrote.
struct Written {
    /// The version the copy on disk now has.
    vv: VersionVector,
    /// The copy had changes of another process, now in the document too:
    /// the document's version before them.
    learned: Option<VersionVector>,
}

/// Save `doc` with `writer`: what changed since `vv`, appended to its log
/// ([`copies`]), or a fresh snapshot (the first save in this process, once
/// the log has grown, and when another process wrote the copy). A document
/// that did not change is never written again (drive#218: every one was
/// snapshotted whole after any change).
fn save_copy(
    doc: &LoroDoc,
    vv: &VersionVector,
    mut writer: copies::Writer,
) -> (Result<Written, String>, copies::Writer) {
    let now = doc.oplog_vv();
    let export = |mode| doc.export(mode).map_err(|e| e.to_string());
    let appended = !writer.wants_snapshot()
        && export(ExportMode::updates(vv)).is_ok_and(|update| writer.append(&update).is_ok());
    if appended {
        let written = Written {
            vv: now,
            learned: None,
        };
        return (Ok(written), writer);
    }
    let snapshot = match export(ExportMode::Snapshot) {
        Ok(s) => s,
        Err(e) => return (Err(e), writer),
    };
    if let Err(e) = writer.snapshot(&snapshot) {
        return (Err(e.to_string()), writer);
    }
    let ahead = writer.ahead().cloned();
    let written = match ahead.filter(|_| copies::import(doc, writer.path())) {
        Some(vv) => {
            writer.caught_up();
            Written {
                vv,
                learned: Some(now),
            }
        }
        None => Written {
            vv: now,
            learned: None,
        },
    };
    (Ok(written), writer)
}

/// Told once every changed copy is on the disk, or why one is not.
type Saved = oneshot::Sender<Result<(), String>>;

/// What the saver knows of each copy: what it last saved, and its writer.
type Copies = HashMap<DocId, (VersionVector, copies::Writer)>;

/// How long after a change its copy is saved (the changes made meanwhile
/// go in the same save).
const SAVE_AFTER: Duration = Duration::from_millis(400);

/// How long after a save that failed (a full disk) it is tried again.
const SAVE_AGAIN: Duration = Duration::from_secs(10);

impl Drive {
    /// Connect (and keep reconnecting) to the node at `url`
    /// (`ws://host:port/sync`). Documents' copies live under `dir`.
    pub async fn connect(url: &str, name: &str, dir: impl Into<PathBuf>) -> Drive {
        Drive::connect_with(url, name, dir, None).await
    }

    /// [`Drive::connect`], signed in: `token` goes in every handshake.
    pub async fn connect_with(
        url: &str,
        name: &str,
        dir: impl Into<PathBuf>,
        token: Option<String>,
    ) -> Drive {
        let dir = dir.into();
        let _ = tokio::fs::create_dir_all(dir.join("docs")).await;
        let (events, _) = broadcast::channel(1024);
        let (save_now, asked) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            name: name.to_string(),
            dir,
            docs: Mutex::new(HashMap::new()),
            tx: Mutex::new(None),
            online: watch::channel(false).0,
            events,
            save: Notify::new(),
            save_now,
            agent: Mutex::new(None),
            token: watch::channel(token).0,
            refused: watch::channel(false).0,
            stop: watch::channel(false).0,
        });
        let tasks = Drive(inner.clone(), None);
        tokio::spawn(tasks.clone().run(url.to_string()));
        tokio::spawn(tasks.saver(asked));
        let life = Arc::new(Life(Arc::downgrade(&inner)));
        Drive(inner, Some(life))
    }

    /// Reconnect with a replacement session, even during a sign-in backoff.
    pub fn replace_session(&self, token: Option<String>) {
        self.0.token.send_replace(token);
        self.0.refused.send_replace(false);
    }

    /// Wait until another session takes this one's place.
    pub async fn session_replaced(&self) {
        let _ = self.0.token.subscribe().changed().await;
    }

    /// Whether the node refused this device's session when it last
    /// connected with it (it asks for a sign-in).
    pub fn is_refused(&self) -> bool {
        *self.0.refused.borrow()
    }

    /// Wait until the node refuses this device's session.
    pub async fn refused(&self) {
        let mut rx = self.0.refused.subscribe();
        let _ = rx.wait_for(|r| *r).await;
    }

    /// Until the last caller's handle is dropped.
    async fn stopped(&self) {
        let mut rx = self.0.stop.subscribe();
        let _ = rx.wait_for(|s| *s).await;
    }

    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    pub fn is_online(&self) -> bool {
        *self.0.online.borrow()
    }

    /// Wait until connected.
    pub async fn online(&self) {
        let mut rx = self.0.online.subscribe();
        let _ = rx.wait_for(|o| *o).await;
    }

    /// Open a document: its copy on disk now, the node's as it arrives.
    pub async fn open(&self, id: &str) -> LoroDoc {
        if let Some(d) = self.0.docs.lock().expect("docs").get(id) {
            return d.view.as_ref().unwrap_or(&d.doc).clone();
        }
        let folder = self.0.dir.join("docs");
        let registry = id.ends_with("/drive:space");
        let (own, path) = (folder.join(file_name(id)), copy_path(&folder, id));
        let (copy, pieces) = tokio::task::spawn_blocking(move || {
            let stamp = copies::Stamp::of(&own);
            let pieces = copies::read(&path);
            // What an earlier Drive saved of a registry that was only shared
            // with this account is not the registry: kept, but not read.
            if registry && pieces.as_ref().is_ok_and(|p| is_outside(p)) {
                let gone = copies::put_aside(&path);
                return (copies::Stamp::of(&own), gone.map(|()| Vec::new()));
            }
            (stamp, pieces)
        })
        .await
        .unwrap_or_else(|e| (Default::default(), Err(std::io::Error::other(e))));
        let mut docs = self.0.docs.lock().expect("docs");
        // Another open of the same id may have finished while this one
        // read the copy: both get its document, not one each (drive#63).
        if let Some(d) = docs.get(id) {
            return d.view.as_ref().unwrap_or(&d.doc).clone();
        }
        let doc = LoroDoc::new();
        drive_spine::history::prepare(&doc, &self.0.name);
        // A copy that is there and could not be read (too many open files, a
        // failing disk) is not written over later: with no stamp, the first
        // save is merged with it.
        let copy = match pieces {
            // One read under its earlier name is still to be written under
            // its own.
            Ok(pieces) if copies::import_pieces(&doc, &pieces) && copy.is_there() => {
                (copy, doc.oplog_vv())
            }
            Ok(_) => Default::default(),
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(doc.id = %id, error = %e, "a document's copy could not be read");
                }
                Default::default()
            }
        };
        let outbox = Arc::new(Mutex::new(Vec::new()));
        let ob = outbox.clone();
        let sub = doc.subscribe_local_update(Box::new(move |b| {
            if let Ok(mut o) = ob.lock() {
                o.push(b.clone());
            }
            true
        }));
        let vv = doc.oplog_vv().encode();
        docs.insert(
            id.to_string(),
            OpenDoc {
                view: None,
                doc: doc.clone(),
                copy,
                outbox,
                _sub: sub,
                synced: watch::channel(false).0,
                node_vv: None,
                presence: None,
                others: HashMap::new(),
            },
        );
        drop(docs);
        self.send(ToNode::Join {
            doc: id.to_string(),
            version_vector: vv,
        });
        doc
    }

    /// Wait until the node has answered this document's join (so it holds
    /// everything the node has).
    pub async fn synced(&self, id: &str) {
        let rx = self
            .0
            .docs
            .lock()
            .expect("docs")
            .get(id)
            .map(|d| d.synced.subscribe());
        if let Some(mut rx) = rx {
            let _ = rx.wait_for(|s| *s).await;
        }
    }

    /// Whether the node holds everything this device has of `id`, within
    /// `within`: the document is joined again (as a reconnect does) and the
    /// node's answer says what it has, which includes what was sent on this
    /// connection before it. Nothing of the document is downloaded beyond
    /// what this device lacks, so a registry of any size is as quick as a
    /// small one. False: offline, or the node refused the change (it is
    /// sent again each time, and refused again).
    pub async fn held_by_node(&self, id: &str, within: Duration) -> bool {
        let asking = async {
            loop {
                let Some(vv) = self
                    .0
                    .docs
                    .lock()
                    .expect("docs")
                    .get(id)
                    .map(|d| d.view.as_ref().unwrap_or(&d.doc).oplog_vv())
                else {
                    return false;
                };
                // The answer to this ask, not an earlier one.
                if let Some(d) = self.0.docs.lock().expect("docs").get_mut(id) {
                    d.node_vv = None;
                }
                self.send(ToNode::Join {
                    doc: id.to_string(),
                    version_vector: vv.encode(),
                });
                for _ in 0..10 {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let held = self.0.docs.lock().expect("docs").get(id).and_then(|d| {
                        d.node_vv.as_ref().map(|theirs| {
                            theirs.includes_vv(&d.view.as_ref().unwrap_or(&d.doc).oplog_vv())
                        })
                    });
                    if held == Some(true) {
                        return true;
                    }
                }
            }
        };
        tokio::time::timeout(within, asking).await.unwrap_or(false)
    }

    /// Commit a document's edits, send them, and save its copy soon. With
    /// none, nothing happens.
    pub fn commit(&self, id: &str) {
        let pending = {
            let docs = self.0.docs.lock().expect("docs");
            let Some(d) = docs.get(id) else { return };
            drive_spine::history::commit(&d.doc, &self.0.name);
            d.outbox
                .lock()
                .map(|mut o| std::mem::take(&mut *o))
                .unwrap_or_default()
        };
        let mut changed = false;
        for bytes in pending.into_iter().filter(|b| !b.is_empty()) {
            changed = true;
            self.send(ToNode::Update {
                doc: id.to_string(),
                bytes,
            });
        }
        // Nothing was edited: nobody is told of a change (a working copy's
        // pass, told of its own commit, ran again every few seconds).
        if changed {
            let _ = self.0.events.send(Event::Changed(id.to_string()));
            self.0.save.notify_one();
        }
    }

    /// Edits brought into a document that were not made in it (merged on a
    /// fork, as a file saved on disk is): sent and saved as [`Drive::commit`]
    /// does with its own. `before`: the document's version without them.
    pub fn commit_imported(&self, id: &str, before: &VersionVector) {
        self.commit(id);
        let Some((doc, _)) = self.open_doc(id) else {
            return;
        };
        if doc.oplog_vv() == *before {
            return;
        }
        self.tell_node(id, before);
        let _ = self.0.events.send(Event::Changed(id.to_string()));
        self.0.save.notify_one();
    }

    pub fn set_presence(&self, id: &str, json: String) {
        if let Some(d) = self.0.docs.lock().expect("docs").get_mut(id) {
            d.presence = Some(json.clone());
        }
        self.send(ToNode::Presence {
            doc: id.to_string(),
            json,
        });
    }

    /// Say this connection is `device`'s agent in `space`, so the node may
    /// ask it for files in its locations ([`Event::Fetch`]).
    pub fn register_agent(&self, space: &str, device: &str) {
        self.register_agent_as(space, device, drive_proto::CAPABILITIES);
    }

    /// [`Drive::register_agent`] for one that can do these alone.
    pub fn register_agent_as(&self, space: &str, device: &str, capabilities: &[&str]) {
        let agent = AgentOf {
            space: space.to_string(),
            device: device.to_string(),
            capabilities: capabilities.iter().map(|c| c.to_string()).collect(),
        };
        *self.0.agent.lock().expect("agent") = Some(agent.clone());
        for said in agent.says() {
            self.send(said);
        }
    }

    /// Answer a [`Event::Fetch`]: the blob's hash on the node, or why not.
    pub fn fetched(&self, req: u64, result: Result<String, String>) {
        self.send(ToNode::Fetched { req, result });
    }

    /// Answer a [`Event::Browse`].
    pub fn browsed(&self, req: u64, result: Result<drive_proto::Browsed, String>) {
        self.send(ToNode::Browsed { req, result });
    }

    /// Who else has a document open, with their presence: (peer, name, json).
    pub fn others(&self, id: &str) -> Vec<(Peer, String, String)> {
        self.0
            .docs
            .lock()
            .expect("docs")
            .get(id)
            .map(|d| {
                d.others
                    .iter()
                    .map(|(p, (n, j))| (*p, n.clone(), j.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn list(&self, prefix: &str) {
        self.send(ToNode::List {
            prefix: prefix.to_string(),
        });
    }

    fn send(&self, msg: ToNode) {
        if let Some(tx) = self.0.tx.lock().expect("tx").as_ref() {
            let _ = tx.send(msg);
        }
    }

    /// Every open document as it is now, on this disk before this returns:
    /// what was committed before the call survives a crash after it. For a
    /// caller about to record elsewhere that a change was made (a working
    /// copy's last-sync view): recorded without this, a power cut could
    /// keep the record and lose the change. `Err`: not saved (a full disk).
    pub async fn save_now(&self) -> Result<(), String> {
        let (saved, done) = oneshot::channel();
        self.0
            .save_now
            .send(saved)
            .map_err(|_| "this connection is closing".to_string())?;
        done.await
            .map_err(|_| "this connection is closing".to_string())?
    }

    /// Whether the node has answered this document's join on the current
    /// connection: this copy has everything the node had then.
    pub fn is_synced(&self, id: &str) -> bool {
        self.0
            .docs
            .lock()
            .expect("docs")
            .get(id)
            .is_some_and(|d| *d.synced.borrow())
    }

    /// Save each open document's copy that changed, a moment after
    /// changes (at once for [`Drive::save_now`]), and once more when the
    /// last handle goes. A save that failed is tried again.
    async fn saver(self, mut asked: mpsc::UnboundedReceiver<Saved>) {
        let mut copies = Copies::new();
        let mut again = false;
        loop {
            let mut waiting: Vec<Saved> = Vec::new();
            let mut last = false;
            tokio::select! {
                _ = self.0.save.notified() => tokio::select! {
                    _ = tokio::time::sleep(SAVE_AFTER) => {}
                    Some(w) = asked.recv() => waiting.push(w),
                    _ = self.stopped() => last = true,
                },
                Some(w) = asked.recv() => waiting.push(w),
                _ = tokio::time::sleep(SAVE_AGAIN), if again => {}
                _ = self.stopped() => last = true,
            }
            while let Ok(w) = asked.try_recv() {
                waiting.push(w);
            }
            let saved = self.save_changed(&mut copies).await;
            again = saved.is_err();
            for w in waiting {
                let _ = w.send(saved.clone());
            }
            if last {
                return;
            }
        }
    }

    /// Save every copy that changed since it was last saved. The first that
    /// could not be written is the error; the others still are written.
    async fn save_changed(&self, copies: &mut Copies) -> Result<(), String> {
        let ids: Vec<DocId> = self.0.docs.lock().expect("docs").keys().cloned().collect();
        let mut failed = Ok(());
        for id in ids {
            let Some((doc, (stamp, read))) = self.open_doc(&id) else {
                continue;
            };
            let (vv, writer) = copies.remove(&id).unwrap_or_else(|| {
                let path = self.0.dir.join("docs").join(file_name(&id));
                (read, copies::Writer::after(path, stamp))
            });
            if vv == doc.oplog_vv() {
                copies.insert(id, (vv, writer));
                continue;
            }
            match tokio::task::spawn_blocking(move || save_copy(&doc, &vv, writer)).await {
                Ok((Ok(saved), writer)) => {
                    if let Some(before) = &saved.learned {
                        self.tell_node(&id, before);
                        let _ = self.0.events.send(Event::Changed(id.clone()));
                    }
                    copies.insert(id, (saved.vv, writer));
                }
                Ok((Err(e), writer)) => {
                    // Its next save is a snapshot (what a writer that failed
                    // wants), so nothing is left out.
                    tracing::warn!(doc.id = %id, error = %e, "a document's copy was not saved");
                    if failed.is_ok() {
                        failed = Err(format!("{id} was not saved: {e}"));
                    }
                    copies.insert(id, (VersionVector::default(), writer));
                }
                Err(e) => failed = failed.and(Err(format!("{id} was not saved: {e}"))),
            }
        }
        failed
    }

    fn open_doc(&self, id: &str) -> Option<(LoroDoc, (copies::Stamp, VersionVector))> {
        let docs = self.0.docs.lock().expect("docs");
        docs.get(id).map(|d| (d.doc.clone(), d.copy.clone()))
    }

    /// Changes another process here made (it may have been offline), which
    /// this document did not have at `before`: sent on, as if made in this
    /// one. The node takes what it has already as nothing new.
    fn tell_node(&self, id: &str, before: &VersionVector) {
        let Some((doc, _)) = self.open_doc(id) else {
            return;
        };
        if let Ok(bytes) = doc.export(ExportMode::updates(before))
            && !bytes.is_empty()
        {
            self.send(ToNode::Update {
                doc: id.to_string(),
                bytes,
            });
        }
    }

    /// The connection, reconnecting with a capped, jittered backoff. Each
    /// connection leaves one event saying why it ended (drive#172).
    async fn run(self, url: String) {
        let mut backoff = connection::Backoff::default();
        let mut token = self.0.token.subscribe();
        loop {
            // wss:// to a node behind TLS (the tailnet, a domain): rustls
            // has two crypto backends compiled in here, so name one.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            let connected = tokio::select! {
                c = tokio_tungstenite::connect_async_with_config(
                    url.as_str(),
                    Some(connection::ws_config()),
                    false,
                ) => c,
                _ = self.stopped() => return,
            };
            let mut summary = connection::Summary::default();
            let (ended, lasted) = match connected {
                Ok((ws, _)) => {
                    let opened = tokio::time::Instant::now();
                    let ended = tokio::select! {
                        e = self.session(ws, &mut summary, &mut token) => e,
                        _ = self.stopped() => {
                            *self.0.tx.lock().expect("tx") = None;
                            return;
                        }
                    };
                    (ended, opened.elapsed())
                }
                Err(e) => (
                    connection::Ended::ConnectFailed(e.to_string()),
                    Duration::ZERO,
                ),
            };
            self.went_offline();
            let wait = if summary.refused.as_deref() == Some("sign in") {
                Duration::from_secs(600)
            } else {
                backoff.next(lasted, connection::jitter())
            };
            connection::log_ended(&url, &ended, &summary, lasted, wait);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = token.changed() => {}
                _ = self.stopped() => return,
            }
        }
    }

    /// The connection is gone: nothing is synced until the next one.
    fn went_offline(&self) {
        *self.0.tx.lock().expect("tx") = None;
        self.0.online.send_replace(false);
        let _ = self.0.events.send(Event::Online(false));
        for d in self.0.docs.lock().expect("docs").values_mut() {
            d.synced.send_replace(false);
            d.others.clear();
        }
    }

    /// One connection, from the handshake until it ends: why it ended,
    /// with what it did in `summary`.
    async fn session(
        &self,
        ws: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        summary: &mut connection::Summary,
        token: &mut watch::Receiver<Option<String>>,
    ) -> connection::Ended {
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<ToNode>();
        // This computer's own agent needs no token; an agent elsewhere
        // signs in (`drive sign-in`) and sends its token.
        let hello = ToNode::Hello {
            version: drive_proto::HELLO,
            name: self.0.name.clone(),
            token: token.borrow_and_update().clone(),
        };
        if let Err(e) = sink
            .send(Message::Binary(drive_proto::encode(&hello).into()))
            .await
        {
            return connection::Ended::HelloFailed(e.to_string());
        }
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink
                    .send(Message::Binary(drive_proto::encode(&m).into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        *self.0.tx.lock().expect("tx") = Some(tx);
        let ended = loop {
            let next = tokio::select! {
                frame = stream.next() => frame,
                _ = token.changed() => {
                    // Wake the outer retry loop as well, without a backoff.
                    token.mark_changed();
                    break connection::Ended::Hangup;
                }
            };
            let frame = match next {
                None => break connection::Ended::Hangup,
                Some(Err(e)) => break connection::Ended::ReadFailed(e.to_string()),
                Some(Ok(Message::Close(close))) => {
                    break connection::Ended::NodeClosed {
                        code: close.as_ref().map_or(1005, |c| u16::from(c.code)),
                        reason: close.map(|c| c.reason.to_string()).unwrap_or_default(),
                    };
                }
                Some(Ok(Message::Binary(bytes))) => bytes,
                Some(Ok(_)) => continue,
            };
            summary.received(frame.len());
            let Ok(msg) = drive_proto::decode::<ToClient>(&frame) else {
                summary.undecoded += 1;
                continue;
            };
            match &msg {
                ToClient::Welcome { .. } => {
                    summary.welcomed = true;
                    self.0.refused.send_replace(false);
                }
                ToClient::Error { message } => {
                    // Not of a session replaced since this connection began.
                    if message == "sign in" && !token.has_changed().unwrap_or(false) {
                        self.0.refused.send_replace(true);
                    }
                    summary.refused = Some(message.clone());
                }
                _ => {}
            }
            self.receive(msg);
        };
        *self.0.tx.lock().expect("tx") = None;
        writer.abort();
        ended
    }

    fn receive(&self, msg: ToClient) {
        match msg {
            ToClient::Welcome { .. } => {
                self.0.online.send_replace(true);
                let _ = self.0.events.send(Event::Online(true));
                let joins: Vec<ToNode> = self
                    .0
                    .docs
                    .lock()
                    .expect("docs")
                    .iter()
                    .map(|(id, d)| ToNode::Join {
                        doc: id.clone(),
                        version_vector: d.view.as_ref().unwrap_or(&d.doc).oplog_vv().encode(),
                    })
                    .collect();
                for j in joins {
                    self.send(j);
                }
                let agent = self.0.agent.lock().expect("agent").clone();
                for said in agent.iter().flat_map(AgentOf::says) {
                    self.send(said);
                }
            }
            ToClient::Synced {
                doc: id,
                bytes,
                version_vector,
            } => {
                let (ours, presence) = {
                    let mut docs = self.0.docs.lock().expect("docs");
                    let Some(d) = docs.get_mut(&id) else { return };
                    let theirs = VersionVector::decode(&version_vector).unwrap_or_default();
                    if id.ends_with("/drive:space") && theirs.contains_key(&drive_proto::OUTSIDE) {
                        let view = LoroDoc::new();
                        if view.import(&bytes).is_err() || view.oplog_vv() != theirs {
                            return;
                        }
                        d.view = Some(view);
                        d.node_vv = Some(theirs);
                        d.synced.send_replace(true);
                        drop(docs);
                        let _ = self.0.events.send(Event::Changed(id));
                        return;
                    }
                    d.view = None;
                    if !bytes.is_empty() {
                        let _ = d.doc.import(&bytes);
                    }
                    let ours = d
                        .doc
                        .export(ExportMode::updates(&theirs))
                        .unwrap_or_default();
                    if let Ok(mut o) = d.outbox.lock() {
                        o.clear();
                    }
                    d.node_vv = Some(theirs);
                    d.synced.send_replace(true);
                    (ours, d.presence.clone())
                };
                if !ours.is_empty() {
                    self.send(ToNode::Update {
                        doc: id.clone(),
                        bytes: ours,
                    });
                }
                if let Some(json) = presence {
                    self.send(ToNode::Presence {
                        doc: id.clone(),
                        json,
                    });
                }
                let _ = self.0.events.send(Event::Changed(id));
                self.0.save.notify_one();
            }
            ToClient::Update { doc: id, bytes } => {
                let ok = self
                    .0
                    .docs
                    .lock()
                    .expect("docs")
                    .get(&id)
                    .map(|d| d.doc.import(&bytes).is_ok());
                if ok == Some(true) {
                    let _ = self.0.events.send(Event::Changed(id));
                    self.0.save.notify_one();
                }
            }
            ToClient::Presence {
                doc,
                peer,
                name,
                json,
            } => {
                if let Some(d) = self.0.docs.lock().expect("docs").get_mut(&doc) {
                    match &json {
                        Some(j) => d.others.insert(peer, (name.clone(), j.clone())),
                        None => d.others.remove(&peer),
                    };
                }
                let _ = self.0.events.send(Event::Presence {
                    doc,
                    peer,
                    name,
                    json,
                });
            }
            ToClient::Docs { prefix, docs } => {
                let _ = self.0.events.send(Event::Docs { prefix, docs });
            }
            ToClient::Fetch {
                req,
                location,
                path,
            } => {
                let _ = self.0.events.send(Event::Fetch {
                    req,
                    location,
                    path,
                });
            }
            ToClient::Sidecars {
                req,
                location,
                path,
                kinds,
                force,
            } => {
                let _ = self.0.events.send(Event::Sidecars {
                    req,
                    location,
                    path,
                    kinds,
                    force,
                });
            }
            ToClient::Browse { req, ask } => {
                let _ = self.0.events.send(Event::Browse { req, ask });
            }
            ToClient::Error { message } if message == "sign in" => {
                tracing::warn!(drive.error = %message, "the node asks this device to sign in: run `drive sign-in`")
            }
            ToClient::Error { message } => {
                tracing::warn!(drive.error = %message, "the node refused something")
            }
            // Only for live listings, which this client does not ask for.
            ToClient::Listed { .. } | ToClient::Titles { .. } => {}
        }
    }
}

/// Whether these are of a registry as somebody outside its space sees it.
fn is_outside(pieces: &[Vec<u8>]) -> bool {
    pieces.iter().any(|b| {
        LoroDoc::decode_import_blob_meta(b, true)
            .is_ok_and(|m| m.partial_end_vv.contains_key(&drive_proto::OUTSIDE))
    })
}

/// Whose agent this connection is, and what it can do.
#[derive(Clone)]
struct AgentOf {
    space: String,
    device: String,
    capabilities: Vec<String>,
}

impl AgentOf {
    /// What it says of itself on every connection: who it is, then
    /// (protocol 4; a node of version 3 skips it) its version and
    /// capabilities.
    fn says(&self) -> [ToNode; 2] {
        [
            ToNode::Agent {
                space: self.space.clone(),
                device: self.device.clone(),
            },
            ToNode::Speaks {
                version: drive_proto::VERSION,
                capabilities: self.capabilities.clone(),
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn registry_view_is_replaced_when_accounts_change() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::connect("ws://127.0.0.1:0/sync", "one", dir.path()).await;
        let id = "viewer/drive:space";
        let member = drive.open(id).await;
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
            let visible = drive.open(id).await;
            assert!(visible.get_map("private").is_empty());
            assert!(visible.get_map("projects").get(name).is_some());
            assert_eq!(visible.get_map("projects").len(), 1);
        }
        sync(&member);
        let visible = drive.open(id).await;
        assert!(visible.get_map("private").get("saved").is_some());
        assert!(!visible.oplog_vv().contains_key(&drive_proto::OUTSIDE));
    }

    #[tokio::test]
    async fn a_saved_registry_view_is_not_read_and_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let id = "viewer/drive:space";
        let view = LoroDoc::new();
        view.set_peer_id(drive_proto::OUTSIDE).unwrap();
        view.get_map("projects").insert("lent", true).unwrap();
        view.commit();
        let docs = dir.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let bytes = view.export(ExportMode::Snapshot).unwrap();
        std::fs::write(docs.join(file_name(id)), &bytes).unwrap();

        let drive = Drive::connect("ws://127.0.0.1:0/sync", "one", dir.path()).await;
        let doc = drive.open(id).await;
        assert!(doc.get_map("projects").is_empty());
        doc.get_map("mine").insert("a", true).unwrap();
        doc.commit();
        drive.save_now().await.unwrap();
        // Neither back in what was saved, nor gone from the disk.
        let again = LoroDoc::new();
        copies::import(&again, &docs.join(file_name(id)));
        assert!(again.get_map("projects").is_empty());
        assert!(again.get_map("mine").get("a").is_some());
        let kept = std::fs::read_dir(&docs).unwrap().flatten();
        assert!(
            kept.into_iter()
                .any(|f| std::fs::read(f.path()).is_ok_and(|b| b == bytes))
        );
    }

    #[tokio::test]
    async fn replacing_the_session_wakes_a_refused_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/sync", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::connect_with(&url, "test", dir.path(), Some("first".into())).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            for expected in ["first", "next"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                let frame = socket.next().await.unwrap().unwrap().into_data();
                let ToNode::Hello { token, .. } = drive_proto::decode(&frame).unwrap() else {
                    panic!("expected hello")
                };
                assert!(token.as_deref() == Some(expected));
                if expected == "first" {
                    let refusal = ToClient::Error {
                        message: "sign in".into(),
                    };
                    socket
                        .send(Message::Binary(drive_proto::encode(&refusal).into()))
                        .await
                        .unwrap();
                    socket.close(None).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    drive.replace_session(Some("next".into()));
                }
            }
        })
        .await
        .unwrap();
    }

    /// A refused session is said to be, until another replaces it or the
    /// node takes it after all.
    #[tokio::test]
    async fn a_refusal_is_known_until_a_session_is_taken() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/sync", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::connect_with(&url, "test", dir.path(), Some("first".into())).await;
        let answer = async |said: ToClient| {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            socket.next().await.unwrap().unwrap();
            let said = Message::Binary(drive_proto::encode(&said).into());
            socket.send(said).await.unwrap();
            socket
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            assert!(!drive.is_refused());
            let mut socket = answer(ToClient::Error {
                message: "sign in".into(),
            })
            .await;
            drive.refused().await;
            socket.close(None).await.unwrap();
            drive.replace_session(Some("next".into()));
            assert!(!drive.is_refused(), "the next one is not refused yet");
            let _taken = answer(ToClient::Welcome { peer: 1 }).await;
            drive.online().await;
            assert!(!drive.is_refused());
        })
        .await
        .unwrap();
    }

    #[test]
    fn ids_that_differ_keep_copies_apart() {
        let ids = [
            "a/b",
            "a:b",
            "a_b",
            "a.b",
            "A_b",
            "a%2fb",
            "home/drive:files",
        ];
        let names: std::collections::HashSet<String> = ids.iter().map(|i| file_name(i)).collect();
        assert_eq!(names.len(), ids.len(), "{names:?}");
        // Case-insensitive disks (macOS, Windows) too.
        let lower: std::collections::HashSet<String> =
            names.iter().map(|n| n.to_lowercase()).collect();
        assert_eq!(lower.len(), ids.len());
        assert!(
            names
                .iter()
                .all(|n| n.ends_with(".loro") && !n.contains('/'))
        );
    }

    #[test]
    fn a_copy_under_the_old_name_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let id = "home/drive:files";
        std::fs::write(dir.path().join("home_drive_files.loro"), b"old").unwrap();
        assert_eq!(std::fs::read(copy_path(dir.path(), id)).unwrap(), b"old");
        std::fs::write(dir.path().join(file_name(id)), b"new").unwrap();
        assert_eq!(std::fs::read(copy_path(dir.path(), id)).unwrap(), b"new");
    }

    #[tokio::test]
    async fn opening_one_id_twice_at_once_gives_one_document() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::connect("ws://127.0.0.1:1/sync", "t", dir.path()).await;
        let (a, b) = tokio::join!(drive.open("me/x"), drive.open("me/x"));
        a.get_map("m").insert("k", 1).unwrap();
        drive.commit("me/x");
        assert!(
            b.get_map("m").get("k").is_some(),
            "both opens share the document"
        );
    }

    /// The saver writes a snapshot first, then only what changed, and
    /// only for the document that changed; a new connection reads it all.
    #[tokio::test(flavor = "multi_thread")]
    async fn saves_are_the_changes_and_only_of_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let docs = dir.path().join("docs");
        let drive = Drive::connect("ws://127.0.0.1:1/sync", "t", dir.path()).await;
        let (space, other) = ("me/drive:space", "me/drive:files");
        let doc = drive.open(space).await;
        let quiet = drive.open(other).await;
        quiet.get_map("m").insert("k", 1).unwrap();
        drive.commit(other);
        let pieces = |id: &str| copies::read(&docs.join(file_name(id))).map_or(0, |p| p.len());
        let wait = |id: &'static str, n: usize| {
            let docs = docs.clone();
            async move {
                for _ in 0..200 {
                    if copies::read(&docs.join(file_name(id))).map_or(0, |p| p.len()) >= n {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                panic!("{id}: {n} pieces never saved");
            }
        };
        wait(other, 1).await;
        for i in 0..5i64 {
            doc.get_map("held").insert(&format!("blob{i}"), i).unwrap();
            drive.commit(space);
            wait(space, i as usize + 1).await;
        }
        assert_eq!(pieces(space), 5, "a snapshot and 4 changes");
        assert_eq!(pieces(other), 1, "the unchanged one is not written again");
        assert!(!copies::log_path(&docs.join(file_name(other))).exists());
        drop(drive);

        let again = Drive::connect("ws://127.0.0.1:1/sync", "t", dir.path()).await;
        let back = again.open(space).await;
        assert_eq!(back.get_map("held").len(), 5);
        assert_eq!(back.oplog_vv(), doc.oplog_vv());
    }

    /// [`Drive::save_now`] has the change on the disk when it returns, says
    /// so when it could not, and a failed save is made good later.
    #[tokio::test(flavor = "multi_thread")]
    async fn save_now_is_on_the_disk_when_it_returns_or_says_it_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::connect("ws://127.0.0.1:1/sync", "t", dir.path()).await;
        let doc = drive.open("me/x").await;
        let on_disk = || {
            let back = LoroDoc::new();
            copies::import(&back, &dir.path().join("docs").join(file_name("me/x")));
            back.oplog_vv()
        };
        for i in 0..3i64 {
            doc.get_map("m").insert("k", i).unwrap();
            drive.commit("me/x");
            drive.save_now().await.unwrap();
            assert_eq!(on_disk(), doc.oplog_vv(), "save {i}");
        }
        // The folder cannot be written (as a full disk).
        let (docs, away) = (dir.path().join("docs"), dir.path().join("away"));
        std::fs::rename(&docs, &away).unwrap();
        std::fs::write(&docs, b"in the way").unwrap();
        doc.get_map("m").insert("k", 9i64).unwrap();
        drive.commit("me/x");
        assert!(drive.save_now().await.is_err(), "it was not saved");
        std::fs::remove_file(&docs).unwrap();
        std::fs::rename(&away, &docs).unwrap();
        drive.save_now().await.unwrap();
        assert_eq!(on_disk(), doc.oplog_vv());
    }

    /// The agent and a command share a folder of copies and neither
    /// reaches the node: what each changed is in the other's document, and
    /// in the copy at the next start.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_processes_offline_on_one_folder_keep_each_others_changes() {
        let dir = tempfile::tempdir().unwrap();
        let open = || async {
            let d = Drive::connect("ws://127.0.0.1:1/sync", "t", dir.path()).await;
            let doc = d.open("me/x").await;
            (d, doc)
        };
        let set = |(d, doc): &(Drive, LoroDoc), k: &str| {
            doc.get_map("m").insert(k, 1).unwrap();
            d.commit("me/x");
        };
        let agent = open().await;
        set(&agent, "agent before");
        agent.0.save_now().await.unwrap();
        let command = open().await;
        set(&agent, "agent meanwhile");
        agent.0.save_now().await.unwrap();
        set(&command, "command");
        command.0.save_now().await.unwrap();
        drop(command);
        set(&agent, "agent after");
        agent.0.save_now().await.unwrap();
        assert!(agent.1.get_map("m").get("command").is_some());
        set(&agent, "agent last");
        agent.0.save_now().await.unwrap();
        let again = open().await;
        for k in [
            "agent before",
            "agent meanwhile",
            "command",
            "agent after",
            "agent last",
        ] {
            assert!(again.1.get_map("m").get(k).is_some(), "{k} is gone");
        }
    }

    #[tokio::test]
    async fn dropping_the_last_handle_stops_the_background_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let drive = Drive::connect("ws://127.0.0.1:1/sync", "t", dir.path()).await;
        let other = drive.clone();
        let inner = Arc::downgrade(&drive.0);
        drop(drive);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(inner.upgrade().is_some(), "a handle is still held");
        drop(other);
        for _ in 0..100 {
            if inner.upgrade().is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the connection and saver tasks kept the drive alive");
    }
}
