//! Rooms: each open document, the peers that have it open, and their
//! presence.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use drive_proto::{DocId, DocInfo, Peer, ToClient};
use loro::{ExportMode, LoroDoc, LoroResult, VersionVector};
use tokio::sync::{Mutex, broadcast, mpsc};

use crate::Store;
use crate::titles::{Titled, Titles};

/// Where a connection's messages to its peer go.
pub type Outbox = mpsc::UnboundedSender<ToClient>;

/// One open document.
struct Room {
    doc: LoroDoc,
    /// Who has it open: their outbox.
    peers: HashMap<Peer, Outbox>,
    /// Their latest presence: (name, json).
    presence: HashMap<Peer, (String, String)>,
    /// Bumped on every edit/update; saved tracks the latest flushed revision.
    dirty: u64,
    saved: u64,
    /// When it was last read, changed or joined: a room nobody has open,
    /// with nothing left to save, goes once it has been idle for [`IDLE`].
    used: Instant,
    /// The size of its snapshot in the store (`None`: not stored), as a
    /// listing says it.
    stored: Option<u64>,
}

/// A change to what [`Rooms::list`] says, for live listings (drive#159).
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// A document appeared, or its entry changed (who has it open, the
    /// size of its snapshot): this is its entry now.
    Entry(DocInfo),
    /// A document is no longer listed.
    Gone(DocId),
}

impl Change {
    /// The document it is about.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Change::Entry(d) => &d.id,
            Change::Gone(id) => id,
        }
    }
}

/// A stored document that cannot be read (the store failed, or its snapshot
/// does not import). It gets no room: an empty one would be saved over what
/// is stored, and tell every peer that nothing is known of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable(pub DocId);

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} cannot be read here now: it is left as it is", self.0)
    }
}

impl std::error::Error for Unreadable {}

/// A join that waits for its document to be readable ([`Rooms::rejoin`]).
struct Waiting {
    out: Outbox,
    version_vector: Vec<u8>,
    /// When it was last tried.
    tried: Instant,
}

/// How many changes a slow listener may fall behind before it is told it
/// missed some (and lists again).
const CHANGES: usize = 1024;

/// How many documents' titles are read before they are said.
const TOGETHER: usize = 64;

/// How long a room nobody has open stays loaded after its last use.
pub const IDLE: Duration = Duration::from_secs(60);

/// How long until a join of an unreadable document is tried again.
pub const REJOIN: Duration = Duration::from_secs(30);

impl Room {
    fn from_snapshot(snapshot: Option<Vec<u8>>) -> LoroResult<Room> {
        let doc = LoroDoc::new();
        // An empty one has nothing in it to lose.
        if let Some(snapshot) = snapshot.as_ref().filter(|s| !s.is_empty()) {
            doc.import(snapshot)?;
        }
        Ok(Room {
            doc,
            peers: HashMap::new(),
            presence: HashMap::new(),
            dirty: 0,
            saved: 0,
            used: Instant::now(),
            stored: snapshot.map(|s| s.len() as u64),
        })
    }

    /// Its entry in a listing.
    fn info(&self, id: &str) -> DocInfo {
        DocInfo {
            id: id.to_string(),
            peers: self.peers.len() as u32,
            bytes: self.stored.unwrap_or(0),
            ..DocInfo::default()
        }
    }
}

/// Read a room, or an empty document where there is none to read: a reader
/// writes nothing, so it can do with nothing.
fn read_room<T>(room: Result<&mut Room, Unreadable>, f: impl FnOnce(&LoroDoc) -> T) -> T {
    crate::blocking_work(|| match room {
        Ok(room) => f(&room.doc),
        Err(_) => f(&LoroDoc::new()),
    })
}

/// What a link hears about this device's own interest in documents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Interest {
    /// A document got its first peer on this device (a window opened it).
    Opened(DocId),
    /// Its last one here left.
    Closed(DocId),
}

/// Who each peer is: which other device its connection is with (none:
/// this device, a window of the app), and which are links.
#[derive(Default)]
struct Book {
    via: HashMap<Peer, String>,
    links: HashSet<Peer>,
    watchers: Vec<mpsc::UnboundedSender<Interest>>,
}

impl Book {
    fn local(&self, p: Peer) -> bool {
        !self.via.contains_key(&p) && !self.links.contains(&p)
    }

    fn tell(&mut self, i: Interest) {
        self.watchers.retain(|w| w.send(i.clone()).is_ok());
    }
}

pub struct Rooms {
    rooms: Mutex<HashMap<DocId, Room>>,
    /// Joins of unreadable documents. Locked before `rooms`, never after.
    waiting: Mutex<HashMap<(Peer, DocId), Waiting>>,
    /// Serialises flushes so an older snapshot never overwrites a newer one.
    flushing: Mutex<()>,
    store: Arc<dyn Store>,
    next_peer: AtomicU64,
    book: std::sync::Mutex<Book>,
    /// What changes in listings, for whoever listens.
    changes: broadcast::Sender<Change>,
    /// What the documents are called.
    titles: Titles,
}

impl Rooms {
    pub fn new(store: Arc<dyn Store>) -> Rooms {
        Rooms {
            rooms: Mutex::new(HashMap::new()),
            waiting: Mutex::new(HashMap::new()),
            flushing: Mutex::new(()),
            store,
            next_peer: AtomicU64::new(1),
            book: std::sync::Mutex::new(Book::default()),
            changes: broadcast::channel(CHANGES).0,
            titles: Titles::default(),
        }
    }

    /// Hear every change to what [`Rooms::list`] says from now on.
    pub fn changes(&self) -> broadcast::Receiver<Change> {
        self.changes.subscribe()
    }

    /// How many listen to changes now (a connection's live listings each
    /// hold one while they list anything).
    #[must_use]
    pub fn listening(&self) -> usize {
        self.changes.receiver_count()
    }

    fn changed(&self, c: Change) {
        // Nobody listening is fine.
        let _ = self.changes.send(c);
    }

    pub fn store(&self) -> &Arc<dyn Store> {
        &self.store
    }

    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new connection's peer number. `via`: the other device it is with
    /// (its endpoint id), when it is not a window on this one.
    pub fn new_peer(&self, via: Option<&str>) -> Peer {
        let p = self.next_peer.fetch_add(1, Ordering::Relaxed);
        if let Some(v) = via {
            self.book().via.insert(p, v.to_string());
        }
        p
    }

    /// A link's peer number (it stands for `via` in every room it joins).
    pub(crate) fn new_link(&self, via: &str) -> Peer {
        let p = self.new_peer(Some(via));
        self.book().links.insert(p);
        p
    }

    /// A connection is over: forget who it was.
    pub fn forget_peer(&self, p: Peer) {
        let mut b = self.book();
        b.via.remove(&p);
        b.links.remove(&p);
    }

    /// Hear when this device's own interest in a document starts and ends.
    pub(crate) fn watch(&self) -> mpsc::UnboundedReceiver<Interest> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.book().watchers.push(tx);
        rx
    }

    /// Send `msg` from `from` to everyone else in `room`: once per other
    /// device, never back to the device it came from.
    fn fan(book: &Book, room: &Room, from: Peer, msg: &ToClient) {
        let source = book.via.get(&from);
        let mut sent: HashSet<&String> = HashSet::new();
        for (p, o) in &room.peers {
            if *p == from {
                continue;
            }
            if let Some(v) = book.via.get(p)
                && (Some(v) == source || !sent.insert(v))
            {
                continue;
            }
            let _ = o.send(msg.clone());
        }
    }

    /// A document's room as the store has it: empty when it has none.
    async fn load(&self, id: &str) -> Result<Room, Unreadable> {
        let snapshot = self.store.load(id).await;
        snapshot
            .and_then(|s| {
                crate::blocking_work(|| Room::from_snapshot(s)).map_err(|e| e.to_string())
            })
            .map_err(|e| {
                tracing::warn!(doc.id = %id, error = %e, "a stored document could not be read");
                Unreadable(id.to_string())
            })
    }

    /// The room for a document, loaded from the store the first time.
    async fn ensure<'a>(
        &self,
        rooms: &'a mut HashMap<DocId, Room>,
        id: &str,
    ) -> Result<&'a mut Room, Unreadable> {
        if !rooms.contains_key(id) {
            let room = self.load(id).await?;
            // A stored document was listed already; a new one is listed
            // from now on (open, not yet saved).
            if room.stored.is_none() {
                self.changed(Change::Entry(room.info(id)));
            }
            rooms.insert(id.to_string(), room);
        }
        let room = rooms.get_mut(id).expect("just inserted");
        room.used = Instant::now();
        Ok(room)
    }

    /// `peer` is in the room now; tell links if it is the first from here.
    fn enter(&self, room: &mut Room, peer: Peer, out: &Outbox, id: &str) {
        let mut book = self.book();
        let first_here = book.local(peer) && !room.peers.keys().any(|p| book.local(*p));
        let new = room.peers.insert(peer, out.clone()).is_none();
        if first_here {
            book.tell(Interest::Opened(id.to_string()));
        }
        drop(book);
        if new {
            self.changed(Change::Entry(room.info(id)));
        }
    }

    /// Open a document for `peer`, which has `version_vector` of it: it is
    /// sent what it lacks and this room's version
    /// ([`ToClient::Synced`]), then everyone's presence. A document that
    /// cannot be read is refused, and joined once it can ([`Rooms::rejoin`]).
    pub async fn join(&self, peer: Peer, out: &Outbox, id: &str, version_vector: &[u8]) {
        let Err(refused) = self.answer_join(peer, out, id, version_vector).await else {
            return;
        };
        let _ = out.send(ToClient::Error {
            message: refused.to_string(),
        });
        let wait = Waiting {
            out: out.clone(),
            version_vector: version_vector.to_vec(),
            tried: Instant::now(),
        };
        self.waiting.lock().await.insert((peer, refused.0), wait);
    }

    /// Try again the joins refused because their document could not be
    /// read, `after` that long.
    pub async fn rejoin(&self, after: Duration) {
        let mut waiting = self.waiting.lock().await;
        let due: Vec<(Peer, DocId)> = waiting
            .iter()
            .filter(|(_, w)| w.tried.elapsed() >= after)
            .map(|(k, _)| k.clone())
            .collect();
        for key in due {
            let Some(w) = waiting.get_mut(&key) else {
                continue;
            };
            w.tried = Instant::now();
            let (peer, id) = &key;
            let over = w.out.is_closed()
                || self
                    .answer_join(*peer, &w.out, id, &w.version_vector)
                    .await
                    .is_ok();
            if over {
                waiting.remove(&key);
            }
        }
    }

    async fn answer_join(
        &self,
        peer: Peer,
        out: &Outbox,
        id: &str,
        version_vector: &[u8],
    ) -> Result<(), Unreadable> {
        let mut rooms = self.rooms.lock().await;
        let room = self.ensure(&mut rooms, id).await?;
        let theirs = VersionVector::decode(version_vector).unwrap_or_default();
        // A full registry snapshot includes history and is already understood
        // by installed clients. Encoding all changes as updates can be much
        // larger. Keep incremental joins on the ordinary delta path.
        let mode = if id.ends_with("/drive:space") && theirs.is_empty() {
            ExportMode::Snapshot
        } else {
            ExportMode::updates(&theirs)
        };
        let bytes = crate::blocking_work(|| room.doc.export(mode))
            .map_err(|_| Unreadable(id.to_string()))?;
        let _ = out.send(ToClient::Synced {
            doc: id.to_string(),
            bytes,
            version_vector: room.doc.oplog_vv().encode(),
        });
        for (p, (n, json)) in &room.presence {
            let _ = out.send(ToClient::Presence {
                doc: id.to_string(),
                peer: *p,
                name: n.clone(),
                json: Some(json.clone()),
            });
        }
        self.enter(room, peer, out, id);
        Ok(())
    }

    /// A link's side of a join: it is in the room (and hears its updates)
    /// from now on; the answer is the room's version, for the link to ask
    /// its peer for what this room lacks (`None`: it cannot be read here,
    /// so there is nothing to join with).
    pub(crate) async fn attach(&self, peer: Peer, out: &Outbox, id: &str) -> Option<Vec<u8>> {
        let mut rooms = self.rooms.lock().await;
        let room = self.ensure(&mut rooms, id).await.ok()?;
        if room.peers.insert(peer, out.clone()).is_none() {
            self.changed(Change::Entry(room.info(id)));
        }
        Some(room.doc.oplog_vv().encode())
    }

    /// What a room has that a peer with `version_vector` lacks (`None`:
    /// nothing).
    pub(crate) async fn since(&self, id: &str, version_vector: &[u8]) -> Option<Vec<u8>> {
        let theirs = VersionVector::decode(version_vector).unwrap_or_default();
        let mut rooms = self.rooms.lock().await;
        let room = self.ensure(&mut rooms, id).await.ok()?;
        if theirs.includes_vv(&room.doc.oplog_vv()) {
            return None;
        }
        crate::blocking_work(|| room.doc.export(ExportMode::updates(&theirs))).ok()
    }

    /// Whether `p` is a window on this device (not another device's peer,
    /// nor a link).
    pub(crate) fn is_local(&self, p: Peer) -> bool {
        self.book().local(p)
    }

    /// Updates from `peer`: merged, and what was new here passed on to
    /// everyone else. One that does not import, or is to a document that
    /// cannot be read, is refused on `out`. Whether anything was new.
    pub async fn update(&self, peer: Peer, out: Option<&Outbox>, id: &str, bytes: &[u8]) -> bool {
        let refuse = |why: &dyn std::fmt::Display| {
            if let Some(out) = out {
                let _ = out.send(ToClient::Error {
                    message: format!("update refused: {why}"),
                });
            }
        };
        let mut rooms = self.rooms.lock().await;
        let room = match self.ensure(&mut rooms, id).await {
            Ok(room) => room,
            Err(e) => {
                refuse(&e);
                return false;
            }
        };
        let before = room.doc.oplog_vv();
        match crate::blocking_work(|| room.doc.import(bytes)) {
            Ok(_) => {
                let new = crate::blocking_work(|| room.doc.export(ExportMode::updates(&before)))
                    .unwrap_or_default();
                if room.doc.oplog_vv() == before {
                    return false;
                }
                room.dirty += 1;
                let book = self.book();
                Self::fan(
                    &book,
                    room,
                    peer,
                    &ToClient::Update {
                        doc: id.to_string(),
                        bytes: new,
                    },
                );
                true
            }
            Err(e) => {
                tracing::warn!(doc.id = %id, peer, error = %e, "an update did not import");
                refuse(&e);
                false
            }
        }
    }

    /// `who`'s presence in a document (`None`: gone), from the connection
    /// `conn` (the same peer, or a link passing on a peer of another
    /// device's), which must have it open.
    pub async fn presence(
        &self,
        conn: Peer,
        who: Peer,
        name: &str,
        id: &str,
        json: Option<String>,
    ) {
        let mut rooms = self.rooms.lock().await;
        let Some(room) = rooms.get_mut(id) else {
            return;
        };
        if !room.peers.contains_key(&conn) {
            return;
        }
        match &json {
            Some(j) => {
                room.presence.insert(who, (name.to_string(), j.clone()));
            }
            None => {
                if room.presence.remove(&who).is_none() {
                    return;
                }
            }
        }
        let book = self.book();
        Self::fan(
            &book,
            room,
            conn,
            &ToClient::Presence {
                doc: id.to_string(),
                peer: who,
                name: name.to_string(),
                json,
            },
        );
    }

    /// `peer` closed a document: its presence goes, and links hear when
    /// it was the last one here.
    pub async fn leave(&self, peer: Peer, name: &str, id: &str) {
        self.waiting.lock().await.remove(&(peer, id.to_string()));
        let mut rooms = self.rooms.lock().await;
        let Some(room) = rooms.get_mut(id) else {
            return;
        };
        if room.peers.remove(&peer).is_some() {
            self.changed(Change::Entry(room.info(id)));
        }
        let mut book = self.book();
        if room.presence.remove(&peer).is_some() {
            Self::fan(
                &book,
                room,
                peer,
                &ToClient::Presence {
                    doc: id.to_string(),
                    peer,
                    name: name.to_string(),
                    json: None,
                },
            );
        }
        if book.local(peer) && !room.peers.keys().any(|p| book.local(*p)) {
            book.tell(Interest::Closed(id.to_string()));
        }
    }

    /// The documents a window on this device has open.
    pub(crate) async fn open_here(&self) -> Vec<DocId> {
        let rooms = self.rooms.lock().await;
        let book = self.book();
        rooms
            .iter()
            .filter(|(_, r)| r.peers.keys().any(|p| book.local(*p)))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The presence windows on this device have set in a document.
    pub(crate) async fn presence_here(&self, id: &str) -> Vec<String> {
        let rooms = self.rooms.lock().await;
        let book = self.book();
        rooms.get(id).map_or_else(Vec::new, |r| {
            r.presence
                .iter()
                .filter(|(p, _)| book.local(**p))
                .map(|(_, (_, j))| j.clone())
                .collect()
        })
    }

    /// What `peer` last said of itself in a document (its presence, JSON).
    pub async fn presence_of(&self, id: &str, peer: Peer) -> Option<String> {
        let rooms = self.rooms.lock().await;
        let (_, json) = rooms.get(id)?.presence.get(&peer)?;
        Some(json.clone())
    }

    /// Which documents are stored or open whose id starts with `prefix`
    /// (`*/studio:` lists that prefix in every org), by id.
    pub async fn list(&self, prefix: &str) -> Vec<DocInfo> {
        let open: HashMap<DocId, u32> = {
            let rooms = self.rooms.lock().await;
            rooms
                .iter()
                .map(|(id, r)| (id.clone(), r.peers.len() as u32))
                .collect()
        };
        let matches = |id: &str| drive_proto::under(prefix, id);
        let mut docs: Vec<DocInfo> = match self.store.list().await {
            Ok(list) => list
                .iter()
                .filter(|(id, _)| matches(id))
                .map(|(id, bytes)| DocInfo {
                    peers: open.get(id).copied().unwrap_or(0),
                    id: id.clone(),
                    bytes: *bytes,
                    ..DocInfo::default()
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        for (id, peers) in open {
            if matches(&id) && !docs.iter().any(|d| d.id == id) {
                docs.push(DocInfo {
                    id,
                    peers,
                    ..DocInfo::default()
                });
            }
        }
        docs.sort_by(|a, b| a.id.cmp(&b.id));
        docs
    }

    /// Hear what documents are called, as it is learnt and as it changes.
    pub fn titled(&self) -> broadcast::Receiver<Titled> {
        self.titles.hear()
    }

    /// What `ids` are called, as far as it is known now. The rest are read
    /// in the background, each once, and said to whoever listens
    /// ([`Rooms::titled`]: listen before asking). Drive's own documents and
    /// comments have no title and are left out.
    pub fn titles(self: &Arc<Self>, ids: impl IntoIterator<Item = DocId>) -> Titled {
        let (known, unread) = self.titles.part(ids);
        if !unread.is_empty() {
            let rooms = self.clone();
            tokio::spawn(async move { rooms.read_titles(&unread).await });
        }
        known
    }

    /// Read what `ids` are called and say it, some at a time.
    async fn read_titles(&self, ids: &[DocId]) {
        for some in ids.chunks(TOGETHER) {
            for id in some {
                self.read_title(id).await;
            }
            self.titles.say(some);
        }
    }

    /// Read what a document is called, unless that is known by now.
    async fn read_title(&self, id: &str) {
        // Nothing is saved or discarded meanwhile, so what is read here
        // never replaces something newer.
        let _still = self.flushing.lock().await;
        // One that cannot be read now is asked for again the next time.
        if !self.titles.knows(id)
            && let Ok(doc) = self.look(id).await
        {
            self.titles.keep(id, &doc);
        }
    }

    /// Change a document here (a guest's comment through a share link):
    /// the edit is committed under `author`, saved, and sent to everyone
    /// who has the document open. `f` is not run on one that cannot be read.
    pub async fn edit<T>(
        &self,
        id: &str,
        author: &str,
        f: impl FnOnce(&LoroDoc) -> T,
    ) -> Result<T, Unreadable> {
        let mut rooms = self.rooms.lock().await;
        let room = self.ensure(&mut rooms, id).await?;
        let before = room.doc.oplog_vv();
        drive_spine::history::prepare(&room.doc, author);
        let out = f(&room.doc);
        drive_spine::history::commit(&room.doc, author);
        if let Ok(bytes) = room.doc.export(ExportMode::updates(&before))
            && !bytes.is_empty()
        {
            room.dirty += 1;
            for o in room.peers.values() {
                let _ = o.send(ToClient::Update {
                    doc: id.to_string(),
                    bytes: bytes.clone(),
                });
            }
        }
        Ok(out)
    }

    /// Read a document as it is here (loading it if needed); one that
    /// cannot be read is read empty.
    pub async fn read<T>(&self, id: &str, f: impl FnOnce(&LoroDoc) -> T) -> T {
        let mut rooms = self.rooms.lock().await;
        read_room(self.ensure(&mut rooms, id).await, f)
    }

    /// Whether a document can be read now (it is opened): one that cannot
    /// reads as empty, which is not to be taken for "nothing in it".
    pub async fn is_readable(&self, id: &str) -> bool {
        let mut rooms = self.rooms.lock().await;
        self.ensure(&mut rooms, id).await.is_ok()
    }

    /// Read a document as [`Rooms::read`] does, except that one the store
    /// does not have is read empty and opens no room: for what anyone may
    /// ask for without signing in, so made-up ids cannot fill memory.
    pub async fn peek<T>(&self, id: &str, f: impl FnOnce(&LoroDoc) -> T) -> T {
        let mut rooms = self.rooms.lock().await;
        if !rooms.contains_key(id) {
            match self.load(id).await {
                Ok(room) if room.stored.is_some() => {
                    rooms.insert(id.to_string(), room);
                }
                _ => return f(&LoroDoc::new()),
            }
        }
        read_room(self.ensure(&mut rooms, id).await, f)
    }

    /// The version of each document open here now whose id ends in
    /// `suffix`. It loads none and keeps none loaded.
    pub async fn versions(&self, suffix: &str) -> Vec<(DocId, VersionVector)> {
        let rooms = self.rooms.lock().await;
        rooms
            .iter()
            .filter(|(id, _)| id.ends_with(suffix))
            .map(|(id, r)| (id.clone(), r.doc.oplog_vv()))
            .collect()
    }

    /// Read a document without opening a room for it: its room if it has
    /// one open, else its stored snapshot (empty when there is none).
    pub async fn inspect<T>(&self, id: &str, f: impl FnOnce(&LoroDoc) -> T) -> T {
        match self.look(id).await {
            Ok(doc) => f(&doc),
            Err(_) => f(&LoroDoc::new()),
        }
    }

    /// The document of a room that is open, else as it is stored.
    async fn look(&self, id: &str) -> Result<LoroDoc, Unreadable> {
        if let Some(room) = self.rooms.lock().await.get(id) {
            return Ok(room.doc.clone());
        }
        self.load(id).await.map(|room| room.doc)
    }

    /// How many connections have a document open here.
    pub async fn peers_in(&self, id: &str) -> usize {
        self.rooms.lock().await.get(id).map_or(0, |r| r.peers.len())
    }

    /// How many rooms are loaded.
    pub async fn loaded(&self) -> usize {
        self.rooms.lock().await.len()
    }

    /// Save every changed document, every two seconds.
    pub async fn flush_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.flush().await;
            self.evict_idle(IDLE).await;
            self.rejoin(REJOIN).await;
        }
    }

    /// Let go of every room nobody has open, with nothing left to save,
    /// unused for `idle`: it is loaded again from the store when asked for.
    pub async fn evict_idle(&self, idle: Duration) {
        let mut gone = Vec::new();
        self.rooms.lock().await.retain(|id, r| {
            let keep = !r.peers.is_empty() || r.dirty > r.saved || r.used.elapsed() < idle;
            // One never stored was listed only while it was open.
            if !keep && r.stored.is_none() {
                gone.push(id.clone());
            }
            keep
        });
        for id in gone {
            self.titles.forget(&id);
            self.changed(Change::Gone(id));
        }
    }

    /// Let go of every room whose id starts with `prefix`, peers or not and
    /// saved or not (nothing is written: what they held is thrown away),
    /// then run `then` while no room can be opened, so the store can be
    /// swapped under them before anyone loads a document again. A flush
    /// in progress finishes first and none starts meanwhile. The peers
    /// that had them are the caller's to disconnect. How many rooms went.
    pub async fn discard_prefix(&self, prefix: &str, then: impl FnOnce()) -> usize {
        let _flushing = self.flushing.lock().await;
        let mut rooms = self.rooms.lock().await;
        let gone: Vec<DocId> = rooms
            .keys()
            .filter(|id| id.starts_with(prefix))
            .cloned()
            .collect();
        for id in &gone {
            rooms.remove(id);
        }
        self.titles.forget_under(prefix);
        then();
        drop(rooms);
        for id in &gone {
            self.changed(Change::Gone(id.clone()));
        }
        gone.len()
    }

    /// Whether this room has every operation `version_vector` names (so a
    /// peer holding it holds nothing this node lacks).
    pub async fn knows(&self, id: &str, version_vector: &[u8]) -> bool {
        let theirs = VersionVector::decode(version_vector).unwrap_or_default();
        let mut rooms = self.rooms.lock().await;
        self.ensure(&mut rooms, id)
            .await
            .is_ok_and(|room| room.doc.oplog_vv().includes_vv(&theirs))
    }

    /// Save every changed document now (before a backup, before quitting).
    /// Whether all of them are on the disk.
    pub async fn flush_now(&self) -> bool {
        self.flush().await
    }

    async fn flush(&self) -> bool {
        self.flush_selected(None).await
    }

    /// Wait for this document's current edits to reach the store, without
    /// making the caller depend on unrelated pending documents.
    pub async fn flush_document(&self, id: &str) -> bool {
        self.flush_selected(Some(id)).await
    }

    async fn flush_selected(&self, only: Option<&str>) -> bool {
        let _guard = self.flushing.lock().await;
        let mut all = true;
        let dirty: Vec<(DocId, u64, Vec<u8>)> = {
            let rooms = self.rooms.lock().await;
            rooms
                .iter()
                .filter(|(id, r)| {
                    only.is_none_or(|wanted| wanted == id.as_str()) && r.dirty > r.saved
                })
                .filter_map(|(id, r)| {
                    match crate::blocking_work(|| r.doc.export(ExportMode::Snapshot)) {
                        Ok(s) => Some((id.clone(), r.dirty, s)),
                        Err(_) => {
                            all = false;
                            None
                        }
                    }
                })
                .collect()
        };
        for (id, rev, snapshot) in dirty {
            let size = snapshot.len() as u64;
            match self.store.save(&id, snapshot).await {
                Ok(()) => {
                    if let Some(r) = self.rooms.lock().await.get_mut(&id) {
                        r.saved = r.saved.max(rev);
                        if r.stored.replace(size) != Some(size) {
                            self.changed(Change::Entry(r.info(&id)));
                        }
                        self.titles.learn(&id, &r.doc);
                    }
                }
                Err(e) => {
                    all = false;
                    tracing::warn!(doc.id = %id, error = %e, "a document did not save");
                }
            }
        }
        all
    }
}
