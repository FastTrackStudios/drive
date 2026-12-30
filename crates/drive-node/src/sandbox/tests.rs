//! The sandbox session: a public space that is a volatile, shared fork of
//! one real setlist, reset on a clock, and closed to everything else.
//! Guests are real sync sessions and real HTTP requests through the node's
//! own router; the "real" org is a stored org whose bytes are checked
//! before and after.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use drive_files::blob::BlobStore;
use drive_files::storage::StorageConfig;
use drive_files::tree;
use drive_proto::{ToClient, ToNode};
use loro::{ExportMode, LoroDoc};
use tokio::sync::mpsc;
use tower::ServiceExt;

use super::{Class, Config, Sandbox, classify, setlist_names, song_id, song_ids};
use crate::Options;
use crate::auth::Principal;
use crate::rooms::{Ended, Rooms, session_with};

const SETLIST: &str = "version 1\nid recital\nname \"Demo Recital\"\nkind show\nentries (\n    {id 1, section \"Act I: the song list\"}\n    {id 2, song fire, title \"Fire\"}\n    {id 3, song hey, title \"Hey!\"}\n)\n";

fn song(id: &str) -> String {
    format!("// A song\nversion 1\nid {id}\ntitle \"{id}\"\n")
}

const AUDIO: &[u8] = b"RIFF....pretend this is the reference mix";

const FORK: &str = "demo";
const REAL: &str = "real";

/// A node with a sandbox, and the real org it forks.
struct World {
    rooms: Arc<Rooms>,
    app: Router,
    sb: Arc<Sandbox>,
    main: BlobStore,
    dir: tempfile::TempDir,
    audio: String,
    other_song: String,
    setlist: String,
}

fn config() -> Config {
    let mut cfg = Config::new(FORK, REAL, "recital");
    cfg.include = vec!["Studio/Lighting".into()];
    cfg
}

async fn world_with(cfg: Config) -> World {
    let dir = tempfile::tempdir().unwrap();
    let blobs_dir = dir.path().join("blobs");
    std::fs::create_dir_all(&blobs_dir).unwrap();
    let main = StorageConfig::Fs {
        root: blobs_dir.to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let opts = Options {
        issuer: Some("http://127.0.0.1:9".into()),
        no_iroh: true,
        no_backfill: true,
        sandbox: Some(cfg),
        ..Options::default()
    };
    // The node as the infra container runs it: an empty app at `/demo`, so
    // its routes are also under `/demo/api`.
    let app_dir = dir.path().join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let (app, rooms) = crate::build(dir.path(), vec![("/demo".to_string(), app_dir)], opts).await;
    let sb = rooms.sandbox.clone().expect("the node has a sandbox");
    let setlist = main.put(SETLIST.as_bytes().to_vec()).await.unwrap();
    let fire = main.put(song("fire").into_bytes()).await.unwrap();
    let hey = main.put(song("hey").into_bytes()).await.unwrap();
    let other_song = main.put(song("other").into_bytes()).await.unwrap();
    let session = main.put(b"session text".to_vec()).await.unwrap();
    let audio = main.put(AUDIO.to_vec()).await.unwrap();
    let looks = main.put(b"{\"looks\":[]}".to_vec()).await.unwrap();
    let sample = main.put(b"a sample library file".to_vec()).await.unwrap();
    rooms
        .edit(&drive_files::files_doc(REAL), "test", |d| {
            for (path, hash) in [
                ("Studio/Setlists/Demo Recital.setlist", &setlist),
                ("Studio/Songs/Fire/Fire.song", &fire),
                ("Studio/Songs/Fire/Fire.session", &session),
                ("Studio/Songs/Fire/Media/ref.wav", &audio),
                ("Studio/Songs/Hey/Hey.song", &hey),
                ("Studio/Songs/Hey/Hey.session", &session),
                ("Studio/Songs/Other/Other.song", &other_song),
                ("Studio/Lighting/looks.json", &looks),
                ("Studio/Libraries/Samples/one.wav", &sample),
            ] {
                put(d, path, hash);
            }
        })
        .await
        .unwrap();
    rooms.flush_now().await;
    sb.reset(&rooms).await.expect("the setlist forks");
    World {
        rooms,
        app,
        sb,
        main,
        dir,
        audio,
        other_song,
        setlist,
    }
}

async fn world() -> World {
    world_with(config()).await
}

/// `path` as a file named by `hash`, its folders made on the way.
fn put(d: &LoroDoc, path: &str, hash: &str) {
    let mut parent = None;
    let parts: Vec<&str> = path.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            let id = tree::create_file(d, parent, part).unwrap();
            tree::set_content(d, id, 1, hash).unwrap();
        } else {
            parent = Some(match tree::lookup(d, parent, part) {
                Some(e) => e.id,
                None => tree::mkdir(d, parent, part).unwrap(),
            });
        }
    }
}

fn paths(d: &LoroDoc) -> Vec<String> {
    tree::files(d).into_iter().map(|(p, _)| p).collect()
}

// ---- guests, as sync sessions ----

struct Incoming(mpsc::UnboundedReceiver<ToNode>);

impl futures::Stream for Incoming {
    type Item = ToNode;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<ToNode>> {
        self.0.poll_recv(cx)
    }
}

struct Guest {
    send: mpsc::UnboundedSender<ToNode>,
    recv: mpsc::UnboundedReceiver<ToClient>,
    done: tokio::task::JoinHandle<crate::rooms::ConnectionEnd>,
    doc: LoroDoc,
}

impl Guest {
    async fn connect(w: &World, ip: &str, token: Option<&str>) -> Guest {
        let slot =
            w.sb.pending(ip.parse().unwrap())
                .expect("a place for the guest");
        Guest::connect_with(&w.rooms, Some(slot), token).await
    }

    async fn connect_with(
        rooms: &Arc<Rooms>,
        slot: Option<Arc<super::Slot>>,
        token: Option<&str>,
    ) -> Guest {
        let (send, rx) = mpsc::unbounded_channel();
        let (out, recv) = mpsc::unbounded_channel();
        let done = tokio::spawn(session_with(
            rooms.clone(),
            Incoming(rx),
            out,
            false,
            Duration::from_secs(300),
            slot,
        ));
        let g = Guest {
            send,
            recv,
            done,
            doc: LoroDoc::new(),
        };
        g.send(ToNode::Hello {
            version: drive_proto::VERSION,
            name: "visitor".into(),
            token: token.map(str::to_string),
        });
        g
    }

    fn send(&self, m: ToNode) {
        self.send.send(m).unwrap();
    }

    async fn next(&mut self) -> ToClient {
        tokio::time::timeout(Duration::from_secs(5), self.recv.recv())
            .await
            .expect("an answer in time")
            .expect("the session is still sending")
    }

    async fn welcomed(&mut self) {
        assert!(matches!(self.next().await, ToClient::Welcome { .. }));
    }

    /// Open `id`, holding what this guest already holds of it.
    async fn join(&mut self, id: &str) {
        self.send(ToNode::Join {
            doc: id.into(),
            version_vector: self.doc.oplog_vv().encode(),
        });
        match self.next().await {
            ToClient::Synced { bytes, .. } => {
                self.doc.import(&bytes).unwrap();
            }
            other => panic!("expected the document, got {other:?}"),
        }
    }

    /// What this guest changes in its copy, sent as an update.
    fn edit(&self, id: &str, f: impl FnOnce(&LoroDoc)) {
        let before = self.doc.oplog_vv();
        f(&self.doc);
        self.doc.commit();
        let bytes = self.doc.export(ExportMode::updates(&before)).unwrap();
        self.send(ToNode::Update {
            doc: id.into(),
            bytes,
        });
    }

    /// The next update someone else sent, imported.
    async fn hears(&mut self) {
        loop {
            match self.next().await {
                ToClient::Update { bytes, .. } => {
                    self.doc.import(&bytes).unwrap();
                    return;
                }
                ToClient::Presence { .. } => {}
                other => panic!("expected an update, got {other:?}"),
            }
        }
    }

    async fn told(&mut self, why: &str) {
        loop {
            match self.next().await {
                ToClient::Error { message } if message == why => return,
                ToClient::Error { message } => panic!("expected {why}, got {message}"),
                _ => {}
            }
        }
    }

    async fn ended(self) -> Ended {
        tokio::time::timeout(Duration::from_secs(5), self.done)
            .await
            .expect("the session ended")
            .unwrap()
            .ended
    }
}

fn files_id() -> String {
    drive_files::files_doc(FORK)
}

// ---- guests, as HTTP ----

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
    headers: axum::http::HeaderMap,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_default()
    }
}

async fn http(
    app: &Router,
    method: Method,
    uri: &str,
    from: &str,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    if !headers.iter().any(|(k, _)| *k == "host") {
        req = req.header("host", "demo.example");
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(Body::from(body)).unwrap();
    let addr = SocketAddr::new(from.parse().unwrap(), 40000);
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(addr));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = axum::body::to_bytes(res.into_body(), 64 << 20)
        .await
        .unwrap()
        .to_vec();
    Reply {
        status,
        body,
        headers,
    }
}

const GUEST_IP: &str = "203.0.113.7";

async fn get(w: &World, uri: &str) -> Reply {
    http(&w.app, Method::GET, uri, GUEST_IP, &[], Vec::new()).await
}

/// A digest of everything the real org owns: its documents and its blobs.
async fn real_digest(w: &World) -> (Vec<u8>, Vec<String>, Vec<String>) {
    let tree = w
        .rooms
        .store
        .load(&drive_files::files_doc(REAL))
        .await
        .unwrap()
        .expect("the real tree is stored");
    let mut blobs = w.main.list().await.unwrap();
    blobs.sort();
    let mut ids = w.rooms.store.ids().await.unwrap();
    ids.sort();
    (tree, blobs, ids)
}

// ---- tests ----

#[tokio::test]
async fn two_guests_share_a_live_edit() {
    let w = world().await;
    let (mut a, mut b) = (
        Guest::connect(&w, "198.51.100.1", None).await,
        Guest::connect(&w, "198.51.100.2", None).await,
    );
    a.welcomed().await;
    b.welcomed().await;
    a.join(&files_id()).await;
    b.join(&files_id()).await;
    assert!(
        paths(&a.doc).contains(&"Studio/Songs/Fire/Fire.song".to_string()),
        "the fork is the real setlist's songs"
    );
    assert_eq!(w.sb.here(), 2);
    // A renames a song's file; B sees it.
    a.edit(&files_id(), |d| {
        let e = tree::resolve(d, "Studio/Songs/Fire/Fire.session")
            .flatten()
            .unwrap();
        tree::rename(d, e.id, tree::parent_of(d, e.id), "Fire (renamed).session").unwrap();
    });
    b.hears().await;
    assert!(paths(&b.doc).contains(&"Studio/Songs/Fire/Fire (renamed).session".to_string()));
    assert!(!paths(&b.doc).contains(&"Studio/Songs/Fire/Fire.session".to_string()));
    // And B's answer reaches A.
    b.edit(&files_id(), |d| {
        let dir = tree::resolve(d, "Studio/Songs/Hey").flatten().unwrap();
        tree::create_file(d, Some(dir.id), "notes.txt").unwrap();
    });
    a.hears().await;
    assert!(paths(&a.doc).contains(&"Studio/Songs/Hey/notes.txt".to_string()));
}

#[tokio::test]
async fn the_fork_is_the_setlist_its_songs_and_what_is_included() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    let mut got = paths(&g.doc);
    got.sort();
    assert_eq!(
        got,
        vec![
            "Studio/Lighting/looks.json",
            "Studio/Setlists/Demo Recital.setlist",
            "Studio/Songs/Fire/Fire.session",
            "Studio/Songs/Fire/Fire.song",
            "Studio/Songs/Fire/Media/ref.wav",
            "Studio/Songs/Hey/Hey.session",
            "Studio/Songs/Hey/Hey.song",
        ]
    );
    // The same blobs, not copies.
    let wav = tree::resolve(&g.doc, "Studio/Songs/Fire/Media/ref.wav")
        .flatten()
        .unwrap();
    assert_eq!(wav.hash, w.audio);
    assert!(w.sb.allows_hash(&w.audio) && !w.sb.allows_hash(&w.other_song));
}

/// A node that holds the tree but not a setlist's bytes (the VPS) brings
/// the text from the keepers, keeps it, and so can fork.
#[tokio::test]
async fn a_setlist_the_node_holds_no_bytes_of_is_read_from_its_keepers() {
    struct Keepers(std::path::PathBuf);
    impl crate::rooms::BlobSource for Keepers {
        fn get<'a>(
            &'a self,
            _hash: &'a str,
        ) -> futures::future::BoxFuture<'a, Result<std::path::PathBuf, String>> {
            Box::pin(async move { Ok(self.0.clone()) })
        }
    }
    let w = world().await;
    w.main.delete(&w.setlist).await.unwrap();
    let held = super::read_text(&w.main, &w.rooms, &w.setlist).await;
    assert!(held.is_err(), "nothing to read it from: {held:?}");
    let elsewhere = w.dir.path().join("keepers-copy");
    std::fs::write(&elsewhere, SETLIST).unwrap();
    assert!(
        w.rooms
            .blob_source
            .set(Arc::new(Keepers(elsewhere)))
            .is_ok()
    );
    let text = super::read_text(&w.main, &w.rooms, &w.setlist)
        .await
        .unwrap();
    assert_eq!(text, SETLIST);
    assert!(w.main.has(&w.setlist).await.unwrap(), "kept for the guests");
}

#[tokio::test]
async fn a_file_past_the_cap_is_not_in_the_fork_and_cannot_be_asked_for() {
    let mut cfg = config();
    cfg.max_file_bytes = 1_000_000;
    let w = world_with(cfg).await;
    // The song's audio is a multitrack: 10 MB, past the cap; the session is small.
    let audio = w.audio.clone();
    w.rooms
        .edit(&drive_files::files_doc(REAL), "test", |d| {
            let e = tree::resolve(d, "Studio/Songs/Fire/Media/ref.wav")
                .flatten()
                .unwrap();
            tree::set_content(d, e.id, 10_000_000, &audio).unwrap();
        })
        .await
        .unwrap();
    w.sb.reset(&w.rooms).await.unwrap();
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    let got = paths(&g.doc);
    assert!(
        !got.contains(&"Studio/Songs/Fire/Media/ref.wav".to_string()),
        "{got:?}"
    );
    assert!(got.contains(&"Studio/Songs/Fire/Fire.session".to_string()));
    assert!(!w.sb.allows_hash(&w.audio), "a guest cannot have it signed");
}

#[tokio::test]
async fn a_setlist_whose_file_cannot_be_read_does_not_stop_another_from_forking() {
    let w = world().await;
    // A setlist of the real org whose bytes this node does not have.
    w.rooms
        .edit(&drive_files::files_doc(REAL), "test", |d| {
            put(d, "Studio/Setlists/Away.setlist", &"ab".repeat(32));
        })
        .await
        .unwrap();
    w.sb.reset(&w.rooms)
        .await
        .expect("the readable setlist still forks");
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    assert!(paths(&g.doc).contains(&"Studio/Setlists/Demo Recital.setlist".to_string()));
}

#[tokio::test]
async fn a_fork_that_never_works_is_tried_less_and_less_and_not_while_off() {
    let mut cfg = config();
    cfg.setlist = "nothing-by-this-name".into();
    let dir = tempfile::tempdir().unwrap();
    let opts = Options {
        issuer: Some("http://127.0.0.1:9".into()),
        no_iroh: true,
        no_backfill: true,
        sandbox: Some(cfg),
        ..Options::default()
    };
    let (_app, rooms) = crate::build(dir.path(), vec![], opts).await;
    let sb = rooms.sandbox.clone().unwrap();
    let blobs = StorageConfig::Memory.blobs().unwrap();
    let _ = sb.main_blobs.set(blobs);
    let behind = || {
        *sb.last_reset.lock().unwrap() = Instant::now() - Duration::from_secs(60);
    };
    for _ in 0..5 {
        behind();
        sb.tick(&rooms).await;
    }
    assert_eq!(
        sb.fails.load(std::sync::atomic::Ordering::Acquire),
        1,
        "tried once; then it waits"
    );
    // Its pause is over: tried again, and the next pause is longer.
    *sb.retry_at.lock().unwrap() = Instant::now();
    behind();
    sb.tick(&rooms).await;
    assert_eq!(sb.fails.load(std::sync::atomic::Ordering::Acquire), 2);
    let pause = sb
        .retry_at
        .lock()
        .unwrap()
        .saturating_duration_since(Instant::now());
    assert!(pause > Duration::from_secs(10), "{pause:?}");
    // With the switch thrown it is not tried at all.
    std::fs::write(dir.path().join("sandbox.off"), b"").unwrap();
    sb.refresh();
    *sb.retry_at.lock().unwrap() = Instant::now();
    behind();
    sb.tick(&rooms).await;
    assert_eq!(sb.fails.load(std::sync::atomic::Ordering::Acquire), 2);
}

#[tokio::test]
async fn a_reset_goes_back_to_the_original_and_tells_everyone() {
    let w = world().await;
    let mut a = Guest::connect(&w, "198.51.100.1", None).await;
    a.welcomed().await;
    a.join(&files_id()).await;
    a.edit(&files_id(), |d| {
        tree::create_file(d, None, "graffiti.txt").unwrap();
    });
    // The node has it (a second guest reads it from the room).
    let mut b = Guest::connect(&w, "198.51.100.2", None).await;
    b.welcomed().await;
    b.join(&files_id()).await;
    assert!(paths(&b.doc).contains(&"graffiti.txt".to_string()));
    let epoch = w.sb.epoch();
    let new = w.sb.reset(&w.rooms).await.unwrap();
    assert_eq!(new, epoch + 1);
    a.told("sandbox reset").await;
    assert_eq!(a.ended().await, Ended::SandboxReset);
    b.told("sandbox reset").await;
    assert_eq!(b.ended().await, Ended::SandboxReset);
    // Everyone who comes back finds the original.
    let mut c = Guest::connect(&w, "198.51.100.3", None).await;
    c.welcomed().await;
    c.join(&files_id()).await;
    assert!(!paths(&c.doc).contains(&"graffiti.txt".to_string()));
    assert!(paths(&c.doc).contains(&"Studio/Setlists/Demo Recital.setlist".to_string()));
    assert_eq!(w.sb.status()["epoch"], new);
}

#[tokio::test]
async fn a_guest_that_comes_back_with_what_it_made_before_a_reset_is_refused() {
    let w = world().await;
    let mut a = Guest::connect(&w, "198.51.100.1", None).await;
    a.welcomed().await;
    a.join(&files_id()).await;
    a.edit(&files_id(), |d| {
        tree::create_file(d, None, "old-edit.txt").unwrap();
    });
    let old = a.doc.export(ExportMode::Snapshot).unwrap();
    w.sb.reset(&w.rooms).await.unwrap();
    a.told("sandbox reset").await;
    a.ended().await;
    // A page that kept its copy and reconnects.
    let mut back = Guest::connect(&w, "198.51.100.1", None).await;
    back.doc.import(&old).unwrap();
    back.welcomed().await;
    back.send(ToNode::Join {
        doc: files_id(),
        version_vector: back.doc.oplog_vv().encode(),
    });
    back.told("sandbox reset").await;
    assert_eq!(back.ended().await, Ended::SandboxReset);
}

#[tokio::test]
async fn the_real_documents_and_blobs_are_byte_identical_after_edits_and_resets() {
    let w = world().await;
    let before = real_digest(&w).await;
    let mut a = Guest::connect(&w, "198.51.100.1", None).await;
    a.welcomed().await;
    a.join(&files_id()).await;
    // Edits, a new blob, a reset, more edits.
    a.edit(&files_id(), |d| {
        let e = tree::resolve(d, "Studio/Songs/Fire/Fire.song")
            .flatten()
            .unwrap();
        tree::rename(d, e.id, tree::parent_of(d, e.id), "Gone.song").unwrap();
    });
    let bytes = b"a guest's new session text".to_vec();
    let hash = drive_files::hash::of_bytes(&bytes);
    let put = http(
        &w.app,
        Method::PUT,
        &format!("/blobs/{hash}"),
        GUEST_IP,
        &[],
        bytes.clone(),
    )
    .await;
    assert_eq!(put.status, StatusCode::CREATED);
    assert!(
        !w.main.has(&hash).await.unwrap(),
        "a guest's blob never reaches the disk"
    );
    let read = get(&w, &format!("/blobs/{hash}")).await;
    assert_eq!((read.status, read.body), (StatusCode::OK, bytes));
    w.rooms.flush_now().await;
    w.sb.reset(&w.rooms).await.unwrap();
    assert_eq!(
        get(&w, &format!("/blobs/{hash}")).await.status,
        StatusCode::NOT_FOUND,
        "a reset drops the guests' blobs"
    );
    w.rooms.flush_now().await;
    assert_eq!(
        real_digest(&w).await,
        before,
        "the real tree, blobs and documents are as they were"
    );
    assert!(
        before.2.iter().all(|id| !id.starts_with("demo/")),
        "nothing of the sandbox is ever stored"
    );
    // The database holds nothing of it either, after a restart's worth of flushes.
    let stored = w.rooms.store.list().await.unwrap();
    assert!(stored.iter().all(|(id, _)| !id.starts_with("demo/")));
}

#[tokio::test]
async fn a_guest_has_the_sandbox_and_nothing_else() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    // Another org's documents, the sandbox's own registry, an agent's say.
    for id in [
        drive_files::files_doc(REAL),
        drive_files::space_doc(REAL),
        drive_files::space_doc(FORK),
        format!("{FORK}/project:x"),
    ] {
        g.send(ToNode::Join {
            doc: id.clone(),
            version_vector: Vec::new(),
        });
        if id.ends_with("project:x") {
            // Any other document of the sandbox's space is open to a guest: it is theirs.
            assert!(matches!(g.next().await, ToClient::Synced { .. }));
        } else {
            g.told("not allowed").await;
        }
    }
    // A share link or project made in the registry: refused, and the registry stays empty.
    let registry = LoroDoc::new();
    drive_files::projects::add_project(&registry, "Mine", "MusicRecording").unwrap();
    registry.commit();
    g.send(ToNode::Update {
        doc: drive_files::space_doc(FORK),
        bytes: registry.export(ExportMode::Snapshot).unwrap(),
    });
    g.told("not allowed").await;
    let projects = w
        .rooms
        .sync
        .inspect(
            &drive_files::space_doc(FORK),
            drive_files::projects::projects,
        )
        .await;
    assert!(projects.is_empty());
    g.send(ToNode::Agent {
        space: FORK.into(),
        device: "pc".into(),
    });
    g.told("not allowed").await;
    // What a guest may list is the sandbox's.
    g.send(ToNode::List {
        prefix: String::new(),
    });
    match g.next().await {
        ToClient::Docs { docs, .. } => assert!(
            docs.iter()
                .all(|d| d.id.starts_with("demo/") && !d.id.ends_with("drive:space")),
            "{docs:?}"
        ),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_guest_without_a_slot_is_not_a_guest() {
    // Only the gate hands out a place: a device or agent with no sign-in is refused.
    let w = world().await;
    let mut g = Guest::connect_with(&w.rooms, None, None).await;
    g.told("sign in").await;
    assert_eq!(g.ended().await, Ended::SignInRefused);
}

#[tokio::test]
async fn a_guest_reads_the_fork_over_http_and_only_that() {
    let w = world().await;
    // The orgs it is told: the sandbox, signed out.
    let orgs = get(&w, "/orgs").await;
    assert_eq!(orgs.status, StatusCode::OK);
    let j = orgs.json();
    assert_eq!(
        (
            j["signed_in"].clone(),
            j["sandbox"].clone(),
            j["orgs"].clone()
        ),
        (false.into(), FORK.into(), serde_json::json!([FORK]))
    );
    // Its tree, and a file of it, from the real blobs.
    let listing = get(&w, "/tree?space=demo&path=Studio/Songs").await;
    assert_eq!(listing.status, StatusCode::OK);
    let names: Vec<String> = listing.json()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["Fire", "Hey"],
        "the song the setlist does not name is not forked"
    );
    let file = get(
        &w,
        "/tree/file?space=demo&path=Studio/Setlists/Demo%20Recital.setlist",
    )
    .await;
    assert_eq!(
        (file.status, String::from_utf8(file.body).unwrap()),
        (StatusCode::OK, SETLIST.to_string())
    );
    assert_eq!(
        file.headers
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-cache"),
        "a file by its path is read again each time: it changes under the same address"
    );
    // Audio: signed for the forked hash, played through the signed URL.
    let sign = |hash: &str| {
        let body = serde_json::json!({ "hash": hash }).to_string().into_bytes();
        let app = w.app.clone();
        let hash = hash.to_string();
        async move {
            let _ = hash;
            http(
                &app,
                Method::POST,
                "/media/sign?space=demo",
                GUEST_IP,
                &[("content-type", "application/json")],
                body,
            )
            .await
        }
    };
    let signed = sign(&w.audio).await;
    assert_eq!(signed.status, StatusCode::OK);
    let url = signed.json()["url"].as_str().unwrap().to_string();
    let played = get(&w, &url).await;
    assert_eq!(
        (played.status, played.body),
        (StatusCode::OK, AUDIO.to_vec())
    );
    // Not a blob the fork does not name, though it is on the node.
    assert_eq!(sign(&w.other_song).await.status, StatusCode::FORBIDDEN);
    // Not by location and path either.
    let by_path = serde_json::json!({ "location": "pc", "path": "x" })
        .to_string()
        .into_bytes();
    let r = http(
        &w.app,
        Method::POST,
        "/media/sign?space=demo",
        GUEST_IP,
        &[("content-type", "application/json")],
        by_path,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn every_other_route_is_closed_to_a_guest() {
    let w = world().await;
    let hash = &w.setlist;
    for (method, uri) in [
        (Method::GET, "/tree?space=real&path=Studio".to_string()),
        (
            Method::GET,
            "/tree/file?space=real&path=Studio/Setlists/Demo%20Recital.setlist".to_string(),
        ),
        (Method::POST, "/media/sign?space=real".to_string()),
        (Method::GET, "/list?space=demo&location=x".to_string()),
        (Method::GET, "/search?space=demo&q=a".to_string()),
        (Method::GET, "/fetch/demo/x?path=a".to_string()),
        (Method::PUT, "/index/demo/x".to_string()),
        (Method::GET, "/stats?space=demo".to_string()),
        (Method::GET, "/shared?org=demo".to_string()),
        (Method::GET, "/orgs/demo/members".to_string()),
        (Method::GET, "/browse/demo/pc/roots".to_string()),
        (Method::PUT, format!("/media/{hash}?space=demo")),
        (Method::POST, format!("/pdf/edit/{hash}")),
        (Method::POST, "/sidecars/purge".to_string()),
        (Method::PUT, format!("/sidecar/{hash}/thumb")),
        (Method::POST, "/orgs".to_string()),
        (Method::DELETE, format!("/blobs/{hash}")),
    ] {
        let r = http(&w.app, method.clone(), &uri, GUEST_IP, &[], b"x".to_vec()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {uri}");
    }
    // A page's own traces are taken and dropped, not an error in its console.
    let r = http(
        &w.app,
        Method::POST,
        "/otlp/v1/traces",
        GUEST_IP,
        &[],
        b"x".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    // A route nobody needs a sign-in for is as it was.
    assert_eq!(get(&w, "/health").await.status, StatusCode::OK);
    // The real blobs stay readable by their hash, as everyone's always were.
    assert_eq!(
        get(&w, &format!("/blobs/{hash}")).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_routes_work_under_a_prefix_as_the_infra_container_serves_them() {
    let w = world().await;
    let status = get(&w, "/demo/api/sandbox/status").await;
    assert_eq!(
        (status.status, status.json()["on"].clone()),
        (StatusCode::OK, true.into())
    );
    let orgs = get(&w, "/demo/api/orgs").await;
    assert_eq!(orgs.json()["sandbox"], FORK);
    let tree = get(&w, "/demo/api/tree?space=demo&path=Studio/Setlists").await;
    assert_eq!(tree.status, StatusCode::OK);
    assert_eq!(
        get(&w, "/demo/api/tree?space=real&path=Studio")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    // The sync socket's gate sees `/sync` under the prefix too: a held place turns it away.
    let _held: Vec<_> = (0..16)
        .filter_map(|_| w.sb.pending("198.51.100.4".parse().unwrap()))
        .collect();
    let r = http(
        &w.app,
        Method::GET,
        "/demo/api/sync",
        "198.51.100.4",
        &[("origin", "https://demo.example")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    // The reset, as the container's timer asks: from inside, no forwarded headers.
    let r = http(
        &w.app,
        Method::POST,
        "/sandbox/reset",
        "127.0.0.1",
        &[("host", "127.0.0.1:8096")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = http(
        &w.app,
        Method::POST,
        "/demo/api/sandbox/reset",
        "203.0.113.5",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_setlist_is_found_by_id_name_or_file_name() {
    let w = world().await;
    for asked in ["recital", "Demo Recital"] {
        let mut cfg = config();
        cfg.setlist = asked.into();
        let sb = Sandbox::new(cfg, w.dir.path()).unwrap();
        let _ = sb.main_blobs.set(w.main.clone());
        assert!(
            super::seed(sb.config(), &w.rooms, &w.main).await.is_ok(),
            "{asked}"
        );
    }
    let mut none = config();
    none.setlist = "no such set".into();
    let err = super::seed(&none, &w.rooms, &w.main).await.unwrap_err();
    assert!(err.contains("no setlist"), "{err}");
}

#[tokio::test]
async fn a_signed_in_person_is_not_a_guest() {
    let w = world().await;
    w.rooms
        .auth
        .remember(
            "tok",
            Principal {
                who: "someone".into(),
                orgs: vec![REAL.into()],
                all: false,
            },
        )
        .await;
    let auth = [("authorization", "Bearer tok")];
    let r = http(
        &w.app,
        Method::GET,
        "/tree?space=real&path=Studio/Setlists",
        GUEST_IP,
        &auth,
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "their own org opens as always");
    let r = http(
        &w.app,
        Method::GET,
        "/tree?space=demo&path=Studio",
        GUEST_IP,
        &auth,
        Vec::new(),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "the sandbox is not theirs unless they are a guest"
    );
    let orgs = http(&w.app, Method::GET, "/orgs", GUEST_IP, &auth, Vec::new())
        .await
        .json();
    assert_eq!(
        (orgs["signed_in"].clone(), orgs.get("sandbox").cloned()),
        (true.into(), None)
    );
    // A real person's blob goes to the disk, not the sandbox.
    let bytes = b"a member's blob".to_vec();
    let hash = drive_files::hash::of_bytes(&bytes);
    let r = http(
        &w.app,
        Method::PUT,
        &format!("/blobs/{hash}"),
        GUEST_IP,
        &auth,
        bytes,
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert!(w.main.has(&hash).await.unwrap());
}

#[tokio::test]
async fn blobs_are_capped_and_checked() {
    let mut cfg = config();
    cfg.max_blob_bytes = 64;
    cfg.max_total_bytes = 100;
    let w = world_with(cfg).await;
    let put = |bytes: Vec<u8>, hash: Option<String>| {
        let hash = hash.unwrap_or_else(|| drive_files::hash::of_bytes(&bytes));
        let app = w.app.clone();
        async move {
            http(
                &app,
                Method::PUT,
                &format!("/blobs/{hash}"),
                GUEST_IP,
                &[],
                bytes,
            )
            .await
            .status
        }
    };
    assert_eq!(put(vec![1; 40], None).await, StatusCode::CREATED);
    assert_eq!(
        put(vec![1; 40], None).await,
        StatusCode::CREATED,
        "the same blob again costs nothing"
    );
    assert_eq!(put(vec![2; 65], None).await, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(put(vec![3; 40], None).await, StatusCode::CREATED);
    assert_eq!(
        put(vec![4; 40], None).await,
        StatusCode::INSUFFICIENT_STORAGE,
        "past the total until the reset"
    );
    assert_eq!(
        put(vec![5; 10], Some(drive_files::hash::of_bytes(b"other"))).await,
        StatusCode::BAD_REQUEST,
        "bytes must be their hash's"
    );
    w.sb.reset(&w.rooms).await.unwrap();
    assert_eq!(
        put(vec![4; 40], None).await,
        StatusCode::CREATED,
        "a reset empties the allowance"
    );
}

#[tokio::test]
async fn the_documents_grow_only_so_far() {
    let mut cfg = config();
    cfg.max_doc_bytes = 2_000;
    let w = world_with(cfg).await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    g.edit(&files_id(), |d| {
        for i in 0..200 {
            tree::create_file(d, None, &format!("filler-{i}.txt")).unwrap();
        }
    });
    g.told("sandbox full").await;
    assert_eq!(g.ended().await, Ended::SandboxClosed);
}

#[tokio::test]
async fn one_step_switches_the_sandbox_off() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    assert!(w.sb.on() && get(&w, "/sandbox/status").await.json()["on"] == true);
    std::fs::write(w.dir.path().join("sandbox.off"), b"").unwrap();
    assert!(!w.sb.refresh());
    // Guests are refused, and the connected one is told.
    assert_eq!(
        get(&w, "/tree?space=demo&path=Studio").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(get(&w, "/sandbox/status").await.json()["on"], false);
    w.sb.tick(&w.rooms).await;
    g.told("sandbox closed").await;
    assert_eq!(g.ended().await, Ended::SandboxClosed);
    let mut late = Guest::connect(&w, "198.51.100.9", None).await;
    late.told("sign in").await;
    assert_eq!(late.ended().await, Ended::SignInRefused);
    // Taking the file away turns it back on, with the same fork.
    std::fs::remove_file(w.dir.path().join("sandbox.off")).unwrap();
    assert!(w.sb.refresh());
    assert_eq!(
        get(&w, "/tree?space=demo&path=Studio").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_address_that_asks_too_much_is_told_to_wait() {
    let mut cfg = config();
    cfg.http_burst = 3.0;
    cfg.http_per_s = 0.001;
    cfg.sockets_per_ip = 1;
    cfg.sockets_total = 2;
    let w = world_with(cfg).await;
    for _ in 0..3 {
        assert_eq!(get(&w, "/orgs").await.status, StatusCode::OK);
    }
    let slow = get(&w, "/orgs").await;
    assert_eq!(slow.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(slow.headers.contains_key("retry-after"));
    // Another address has its own allowance.
    let other = http(
        &w.app,
        Method::GET,
        "/orgs",
        "198.51.100.77",
        &[],
        Vec::new(),
    )
    .await;
    assert_eq!(other.status, StatusCode::OK);
    // The proxy's word counts when the peer is the proxy on this computer.
    let behind = http(
        &w.app,
        Method::GET,
        "/orgs",
        "127.0.0.1",
        &[("x-forwarded-for", "9.9.9.9, 198.51.100.55")],
        Vec::new(),
    )
    .await;
    assert_eq!(behind.status, StatusCode::OK);
    // Sockets: one per address, two in all.
    let a = w.sb.slot("198.51.100.1".parse().unwrap()).unwrap();
    assert!(w.sb.slot("198.51.100.1".parse().unwrap()).is_none());
    let _b = w.sb.slot("198.51.100.2".parse().unwrap()).unwrap();
    assert!(
        w.sb.slot("198.51.100.3".parse().unwrap()).is_none(),
        "the node is full"
    );
    drop(a);
    assert!(
        w.sb.slot("198.51.100.3".parse().unwrap()).is_some(),
        "a place given back is free"
    );
    // Places among the sockets not yet heard from run out too, and turn the request away.
    let _held: Vec<_> = (0..16)
        .filter_map(|_| w.sb.pending("198.51.100.4".parse().unwrap()))
        .collect();
    let r = http(
        &w.app,
        Method::GET,
        "/sync",
        "198.51.100.4",
        &[("origin", "https://demo.example")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_guests_sync_messages_are_rate_limited_too() {
    let mut cfg = config();
    cfg.msg_burst = 5.0;
    cfg.msg_per_s = 0.001;
    let w = world_with(cfg).await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    for _ in 0..10 {
        g.send(ToNode::List {
            prefix: String::new(),
        });
    }
    g.told("slow down").await;
    assert_eq!(g.ended().await, Ended::SandboxClosed);
}

#[tokio::test]
async fn a_reset_is_this_computers_to_ask_for() {
    let w = world().await;
    let epoch = w.sb.epoch();
    // Through a proxy (it says so in its headers), or from another computer: no.
    for (from, headers) in [
        ("127.0.0.1", vec![("x-forwarded-for", "203.0.113.9")]),
        ("203.0.113.9", vec![]),
    ] {
        let mut hs = vec![("host", "127.0.0.1:8096")];
        hs.extend(headers);
        let r = http(
            &w.app,
            Method::POST,
            "/sandbox/reset",
            from,
            &hs,
            Vec::new(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "from {from}");
    }
    assert_eq!(w.sb.epoch(), epoch);
    // The timer's curl: from inside, to the node's own address, no forwarded headers.
    let r = http(
        &w.app,
        Method::POST,
        "/sandbox/reset",
        "127.0.0.1",
        &[("host", "127.0.0.1:8096")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json()["epoch"], epoch + 1);
}

#[tokio::test]
async fn the_status_names_the_next_reset_on_the_clock() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    let s = get(&w, "/sandbox/status").await;
    assert_eq!(s.headers.get("cache-control").unwrap(), "no-store");
    let j = s.json();
    let (now, at, every) = (
        j["now"].as_i64().unwrap(),
        j["resets_at"].as_i64().unwrap(),
        j["every_s"].as_i64().unwrap() * 1000,
    );
    assert!(
        at > now && at - now <= every && at % every == 0,
        "the next multiple of {every}: {at} after {now}"
    );
    assert_eq!(
        (j["on"].clone(), j["space"].clone(), j["here"].clone()),
        (true.into(), FORK.into(), 1.into())
    );
    drop(g);
}

#[tokio::test]
async fn a_node_makes_up_a_reset_its_timer_missed() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    let epoch = w.sb.epoch();
    w.sb.tick(&w.rooms).await;
    assert_eq!(w.sb.epoch(), epoch, "on time: nothing to make up");
    *w.sb.last_reset.lock().unwrap() = Instant::now()
        .checked_sub(Duration::from_secs(400))
        .unwrap();
    w.sb.tick(&w.rooms).await;
    assert_eq!(w.sb.epoch(), epoch + 1);
    g.told("sandbox reset").await;
}

#[tokio::test]
async fn a_fork_that_fails_goes_back_to_the_last_good_one() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    // The real setlist goes away: the sandbox keeps what it last forked.
    w.rooms
        .edit(&drive_files::files_doc(REAL), "test", |d| {
            let e = tree::resolve(d, "Studio/Setlists/Demo Recital.setlist")
                .flatten()
                .unwrap();
            tree::trash(d, e.id).unwrap();
        })
        .await
        .unwrap();
    assert!(w.sb.reset(&w.rooms).await.is_ok());
    let mut h = Guest::connect(&w, "198.51.100.8", None).await;
    h.welcomed().await;
    h.join(&files_id()).await;
    assert!(paths(&h.doc).contains(&"Studio/Setlists/Demo Recital.setlist".to_string()));
}

#[tokio::test]
async fn a_sandbox_over_a_space_that_is_stored_is_off_and_the_node_runs_on() {
    let dir = tempfile::tempdir().unwrap();
    {
        let store = crate::store::Store::open(&dir.path().join("drive.db"))
            .await
            .unwrap();
        store
            .save(
                &drive_files::files_doc(FORK),
                LoroDoc::new().export(ExportMode::Snapshot).unwrap(),
            )
            .await
            .unwrap();
    }
    let opts = Options {
        no_iroh: true,
        no_backfill: true,
        sandbox: Some(config()),
        ..Options::default()
    };
    let (_router, rooms) = crate::build(dir.path(), Vec::new(), opts).await;
    assert!(
        rooms.sandbox.is_none(),
        "the sandbox is off, never over a stored space"
    );
}

#[test]
fn a_config_must_name_a_space_of_its_own() {
    assert!(config().check().is_ok());
    let mut same = config();
    same.space = same.from.clone();
    assert!(
        same.check()
            .unwrap_err()
            .contains("write to the real documents")
    );
    for bad in ["", "a/b", "a b"] {
        let mut c = config();
        c.space = bad.into();
        assert!(c.check().is_err(), "{bad:?}");
    }
    let mut zero = config();
    zero.every_s = 0;
    assert!(zero.check().is_err());
    let read: Config = serde_json::from_str(
        r#"{"space":"demo","from":"fts","setlist":"S","include":["Studio/Lighting"]}"#,
    )
    .unwrap();
    assert_eq!(
        (read.every_s, read.max_blob_bytes, read.max_total_bytes),
        (300, 16 << 20, 256 << 20)
    );
    assert!(Sandbox::refuse_if_persisted(&config(), &["demo/drive:files".into()]).is_err());
    assert!(
        Sandbox::refuse_if_persisted(&config(), &["real/drive:files".into(), "demo2/x".into()])
            .is_ok()
    );
}

#[test]
fn a_setlist_names_its_songs_and_a_song_its_id() {
    assert_eq!(
        song_ids(SETLIST),
        ["fire", "hey"].iter().map(|s| s.to_string()).collect()
    );
    assert_eq!(song_id(&song("fire")).as_deref(), Some("fire"));
    assert_eq!(song_id("title \"x\"\n"), None);
    assert_eq!(
        setlist_names(SETLIST),
        (Some("recital".into()), Some("Demo Recital".into()))
    );
}

#[test]
fn routes_are_classed_for_a_guest() {
    use Class::*;
    let class = |m: Method, p: &str| classify(&m, p);
    assert_eq!(class(Method::GET, "/orgs"), Allowed);
    assert_eq!(class(Method::GET, "/tree"), Space);
    assert_eq!(class(Method::POST, "/media/sign"), Space);
    assert_eq!(class(Method::PUT, "/blobs/abc"), Allowed);
    assert_eq!(class(Method::DELETE, "/blobs/abc"), Deny);
    assert_eq!(class(Method::GET, "/sync"), Sync);
    assert_eq!(class(Method::GET, "/sandbox/status"), Open);
    assert_eq!(class(Method::GET, "/s/demo/token/file"), Open);
    assert_eq!(class(Method::GET, "/sites/demo/x/"), Open);
    assert_eq!(class(Method::GET, "/sidecar/key/waveform"), Open);
    assert_eq!(class(Method::GET, "/fetch/demo/x"), Deny);
    assert_eq!(class(Method::GET, "/list"), Deny);
    assert_eq!(class(Method::GET, "/recent"), Deny);
    assert_eq!(class(Method::GET, "/only-on"), Deny);
}

/// A browser's websocket to the node, behind a proxy that says who it is for.
type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn browser(
    addr: SocketAddr,
    prefix: &str,
    from: &str,
) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{addr}{prefix}/sync")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("origin", "https://demo.example".parse().unwrap());
    req.headers_mut()
        .insert("x-forwarded-for", from.parse().unwrap());
    tokio_tungstenite::connect_async(req)
        .await
        .map(|(socket, _)| socket)
}

/// Whether the node closes this socket (whatever it says first).
async fn closed(socket: &mut Socket) -> bool {
    while heard(socket).await.is_some() {}
    true
}

async fn say(socket: &mut Socket, m: ToNode) {
    use futures::SinkExt;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Binary(
            drive_proto::encode(&m).into(),
        ))
        .await
        .unwrap();
}

async fn heard(socket: &mut Socket) -> Option<ToClient> {
    use futures::StreamExt;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("an answer in time")?;
        match frame {
            Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes)) => {
                return Some(drive_proto::decode::<ToClient>(&bytes).unwrap());
            }
            Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

#[tokio::test]
async fn browsers_with_no_sign_in_share_the_session_over_real_sockets() {
    let w = world().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    // Through the `/demo/api` prefix, as the apps reach it, each from its own address.
    let mut a = browser(addr, "/demo/api", "198.51.100.1").await.unwrap();
    let mut b = browser(addr, "/demo/api", "198.51.100.2").await.unwrap();
    let doc_a = LoroDoc::new();
    let doc_b = LoroDoc::new();
    for (socket, doc) in [(&mut a, &doc_a), (&mut b, &doc_b)] {
        say(
            socket,
            ToNode::Hello {
                version: drive_proto::VERSION,
                name: "visitor".into(),
                token: None,
            },
        )
        .await;
        assert!(matches!(
            heard(socket).await,
            Some(ToClient::Welcome { .. })
        ));
        say(
            socket,
            ToNode::Join {
                doc: files_id(),
                version_vector: Vec::new(),
            },
        )
        .await;
        match heard(socket).await {
            Some(ToClient::Synced { bytes, .. }) => {
                doc.import(&bytes).unwrap();
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(w.sb.here(), 2);
    // A moves a lighting file; B sees it live.
    let before = doc_a.oplog_vv();
    let e = tree::resolve(&doc_a, "Studio/Lighting/looks.json")
        .flatten()
        .unwrap();
    tree::rename(&doc_a, e.id, tree::parent_of(&doc_a, e.id), "moved.json").unwrap();
    doc_a.commit();
    say(
        &mut a,
        ToNode::Update {
            doc: files_id(),
            bytes: doc_a.export(ExportMode::updates(&before)).unwrap(),
        },
    )
    .await;
    loop {
        match heard(&mut b).await {
            Some(ToClient::Update { bytes, .. }) => {
                doc_b.import(&bytes).unwrap();
                break;
            }
            Some(ToClient::Presence { .. }) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(paths(&doc_b).contains(&"Studio/Lighting/moved.json".to_string()));
    // The registry and the real org are closed to them, as sockets too.
    say(
        &mut a,
        ToNode::Join {
            doc: drive_files::space_doc(FORK),
            version_vector: Vec::new(),
        },
    )
    .await;
    assert!(matches!(heard(&mut a).await, Some(ToClient::Error { .. })));
    // A reset: both are told and hung up on; a fresh page finds the original.
    w.sb.reset(&w.rooms).await.unwrap();
    for socket in [&mut a, &mut b] {
        assert!(
            matches!(heard(socket).await, Some(ToClient::Error { message }) if message == "sandbox reset")
        );
    }
    let mut c = browser(addr, "/demo/api", "198.51.100.3").await.unwrap();
    say(
        &mut c,
        ToNode::Hello {
            version: drive_proto::VERSION,
            name: "visitor".into(),
            token: None,
        },
    )
    .await;
    assert!(matches!(
        heard(&mut c).await,
        Some(ToClient::Welcome { .. })
    ));
    say(
        &mut c,
        ToNode::Join {
            doc: files_id(),
            version_vector: Vec::new(),
        },
    )
    .await;
    let Some(ToClient::Synced { bytes, .. }) = heard(&mut c).await else {
        panic!("no document")
    };
    let fresh = LoroDoc::new();
    fresh.import(&bytes).unwrap();
    assert!(
        paths(&fresh).contains(&"Studio/Lighting/looks.json".to_string())
            && !paths(&fresh).iter().any(|p| p.contains("moved"))
    );
    // A device with no origin and no sign-in is no guest.
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut plain = format!("ws://{addr}/sync").into_client_request().unwrap();
    plain
        .headers_mut()
        .insert("x-forwarded-for", "198.51.100.9".parse().unwrap());
    let (mut socket, _) = tokio_tungstenite::connect_async(plain).await.unwrap();
    say(
        &mut socket,
        ToNode::Hello {
            version: drive_proto::VERSION,
            name: "device".into(),
            token: None,
        },
    )
    .await;
    assert!(
        matches!(heard(&mut socket).await, Some(ToClient::Error { message }) if message == "sign in")
    );
}

// ======== the review's findings: each test first failed against the code it fixes ========

async fn serve_on_loopback(w: &World) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    addr
}

async fn hello(socket: &mut Socket, token: Option<&str>) {
    say(
        socket,
        ToNode::Hello {
            version: drive_proto::VERSION,
            name: "visitor".into(),
            token: token.map(str::to_string),
        },
    )
    .await;
}

/// C1: a second `space`, spelled any way, never moves a guest to another org.
#[tokio::test]
async fn a_second_space_key_in_any_spelling_cannot_move_a_guest_to_another_org() {
    let w = world().await;
    let json = [("content-type", "application/json")];
    let hash = serde_json::json!({ "hash": w.audio })
        .to_string()
        .into_bytes();
    for uri in [
        "/tree?space=demo&sp%61ce=real&path=Studio",
        "/tree?sp%61ce=real&space=demo&path=Studio",
        "/tree?space=demo&space=real&path=Studio",
        "/tree?space=real&space=demo&path=Studio",
        "/tree?space=demo&Space=real&path=Studio",
        "/tree?space=demo&SPACE=real&path=Studio",
        "/tree?space=demo&org=real&path=Studio",
        "/tree?space=demo&%6frg=real&path=Studio",
        "/tree/file?space=demo&sp%61ce=real&path=Studio/Setlists/Demo%20Recital.setlist",
    ] {
        let r = get(&w, uri).await;
        assert!(
            r.status == StatusCode::BAD_REQUEST || r.status == StatusCode::FORBIDDEN,
            "{uri}: {}",
            r.status
        );
        assert!(
            !String::from_utf8_lossy(&r.body).contains("Libraries"),
            "{uri} listed the real org"
        );
    }
    for uri in [
        "/media/sign?space=demo&sp%61ce=real",
        "/media/sign?space=demo&space=real",
        "/media/sign?sp%61ce=real&space=demo",
    ] {
        let r = http(&w.app, Method::POST, uri, GUEST_IP, &json, hash.clone()).await;
        assert!(
            r.status == StatusCode::BAD_REQUEST || r.status == StatusCode::FORBIDDEN,
            "{uri}: {}",
            r.status
        );
    }
    // And a plain one still works, `+` and escapes in the value included.
    assert_eq!(
        get(&w, "/tree?space=Demo&path=Studio").await.status,
        StatusCode::FORBIDDEN,
        "a lookalike is not the space"
    );
    assert_eq!(
        get(&w, "/tree?space=%64emo&path=Studio").await.status,
        StatusCode::OK
    );
}

/// H1: a guest that does not read is hung up on once its queue is over budget.
#[tokio::test]
async fn a_guest_that_does_not_read_is_hung_up_on_before_it_eats_the_node() {
    let mut cfg = config();
    cfg.out_budget_bytes = 1 << 20;
    cfg.max_doc_bytes = 1 << 30;
    cfg.byte_burst = 1e12;
    cfg.msg_burst = 1e6;
    let w = world_with(cfg).await;
    let addr = serve_on_loopback(&w).await;
    let mut slow = browser(addr, "", "198.51.100.1").await.unwrap();
    let mut loud = browser(addr, "", "198.51.100.2").await.unwrap();
    for socket in [&mut slow, &mut loud] {
        hello(socket, None).await;
        assert!(matches!(
            heard(socket).await,
            Some(ToClient::Welcome { .. })
        ));
        say(
            socket,
            ToNode::Join {
                doc: files_id(),
                version_vector: Vec::new(),
            },
        )
        .await;
        assert!(matches!(heard(socket).await, Some(ToClient::Synced { .. })));
    }
    let doc = LoroDoc::new();
    for i in 0..48 {
        let before = doc.oplog_vv();
        tree::create_file(&doc, None, &format!("{i}-{}", "x".repeat(400 * 1024))).unwrap();
        doc.commit();
        say(
            &mut loud,
            ToNode::Update {
                doc: files_id(),
                bytes: doc.export(ExportMode::updates(&before)).unwrap(),
            },
        )
        .await;
    }
    // `slow` never read a byte: it is let go, `loud` stays.
    tokio::time::timeout(Duration::from_secs(20), async {
        while w.sb.here() != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the guest that does not read was hung up on");
}

/// H1: a guest may only send so many bytes, not only so many messages.
#[tokio::test]
async fn a_guest_may_send_only_so_many_bytes() {
    let mut cfg = config();
    cfg.byte_burst = 100_000.0;
    cfg.byte_per_s = 0.001;
    let w = world_with(cfg).await;
    let addr = serve_on_loopback(&w).await;
    let mut b = browser(addr, "", "198.51.100.2").await.unwrap();
    hello(&mut b, None).await;
    assert!(matches!(
        heard(&mut b).await,
        Some(ToClient::Welcome { .. })
    ));
    say(
        &mut b,
        ToNode::Join {
            doc: files_id(),
            version_vector: Vec::new(),
        },
    )
    .await;
    assert!(matches!(heard(&mut b).await, Some(ToClient::Synced { .. })));
    let doc = LoroDoc::new();
    for i in 0..4 {
        let before = doc.oplog_vv();
        tree::create_file(&doc, None, &format!("{i}-{}", "y".repeat(60_000))).unwrap();
        doc.commit();
        say(
            &mut b,
            ToNode::Update {
                doc: files_id(),
                bytes: doc.export(ExportMode::updates(&before)).unwrap(),
            },
        )
        .await;
    }
    assert!(
        heard(&mut b).await.is_none(),
        "the socket was closed on the byte budget"
    );
}

/// H1: what a guest names is small; an oversized name is not echoed back.
#[tokio::test]
async fn a_guests_names_and_prefixes_are_small() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    let big = "z".repeat(5_000);
    for m in [
        ToNode::Join {
            doc: format!("demo/{big}"),
            version_vector: Vec::new(),
        },
        ToNode::Join {
            doc: big.clone(),
            version_vector: Vec::new(),
        },
        ToNode::List {
            prefix: big.clone(),
        },
        ToNode::ListSubscribe {
            prefix: big.clone(),
        },
        ToNode::Titles {
            prefix: big.clone(),
        },
        ToNode::Presence {
            doc: files_id(),
            json: big.clone(),
        },
    ] {
        g.send(m);
        match g.next().await {
            ToClient::Error { message } => assert!(
                message.len() < 200 && !message.contains("zzzz"),
                "echoed: {}",
                message.len()
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}

/// M3: a guest opens a document before it changes it, opens it once, and only a few.
#[tokio::test]
async fn a_guest_opens_a_document_before_changing_it_once_and_only_a_few() {
    let w = world().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    let bytes = {
        let d = LoroDoc::new();
        tree::create_file(&d, None, "a.txt").unwrap();
        d.commit();
        d.export(ExportMode::Snapshot).unwrap()
    };
    g.send(ToNode::Update {
        doc: files_id(),
        bytes: bytes.clone(),
    });
    assert!(
        matches!(g.next().await, ToClient::Error { .. }),
        "not open yet"
    );
    g.join(&files_id()).await;
    g.send(ToNode::Join {
        doc: files_id(),
        version_vector: Vec::new(),
    });
    assert!(
        matches!(g.next().await, ToClient::Error { .. }),
        "already open"
    );
    let mut opened = 1;
    for n in 0..20 {
        g.send(ToNode::Join {
            doc: format!("demo/extra:{n}"),
            version_vector: Vec::new(),
        });
        match g.next().await {
            ToClient::Synced { .. } => opened += 1,
            ToClient::Error { .. } => break,
            other => panic!("{other:?}"),
        }
    }
    assert!(opened <= 8, "{opened} documents open at once");
}

/// H2: a guest's body is read only up to a few KB where the route takes little.
#[tokio::test]
async fn a_guests_media_sign_body_is_small() {
    let w = world().await;
    let big = format!(
        "{{\"hash\":\"{}\",\"pad\":\"{}\"}}",
        w.audio,
        " ".repeat(1 << 20)
    )
    .into_bytes();
    let r = http(
        &w.app,
        Method::POST,
        "/media/sign?space=demo",
        GUEST_IP,
        &[("content-type", "application/json")],
        big,
    )
    .await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
}

/// H3: an upload is counted against the total as it streams, and stops there.
#[tokio::test]
async fn an_upload_over_the_total_stops_as_it_streams_and_uploads_at_once_are_few() {
    use futures::StreamExt;
    let mut cfg = config();
    cfg.max_total_bytes = 100;
    cfg.max_blob_bytes = 1000;
    cfg.uploads_at_once = 2;
    let w = world_with(cfg).await;
    // 200 bytes, then a body that never ends: refused at the first piece, not at the end.
    let stalled = |first: usize| {
        let pieces = futures::stream::once(async move {
            Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![7u8; first]))
        })
        .chain(futures::stream::pending());
        Body::from_stream(pieces)
    };
    let hash = drive_files::hash::of_bytes(&[7u8; 200]);
    let r = tokio::time::timeout(
        Duration::from_secs(3),
        http_body(
            &w.app,
            Method::PUT,
            &format!("/blobs/{hash}"),
            GUEST_IP,
            stalled(200),
        ),
    )
    .await
    .expect("refused without waiting for the rest of the body");
    assert_eq!(r.status, StatusCode::INSUFFICIENT_STORAGE);
    // Two uploads that stall use the two places; a third is told to wait.
    let mut held = Vec::new();
    for n in 0..2u8 {
        let app = w.app.clone();
        let h = drive_files::hash::of_bytes(&[n; 50]);
        held.push(tokio::spawn(async move {
            http_body(
                &app,
                Method::PUT,
                &format!("/blobs/{h}"),
                GUEST_IP,
                stalled(10),
            )
            .await
        }));
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while w.sb.uploading() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("two uploads under way");
    let third = http(
        &w.app,
        Method::PUT,
        &format!("/blobs/{}", drive_files::hash::of_bytes(b"c")),
        GUEST_IP,
        &[],
        b"c".to_vec(),
    )
    .await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS);
    for h in held {
        h.abort();
    }
    // A body that says it is too big is refused before it is read.
    let big = http(
        &w.app,
        Method::PUT,
        &format!("/blobs/{hash}"),
        GUEST_IP,
        &[("content-length", "100000")],
        Vec::new(),
    )
    .await;
    assert_eq!(big.status, StatusCode::PAYLOAD_TOO_LARGE);
}

async fn http_body(app: &Router, method: Method, uri: &str, from: &str, body: Body) -> Reply {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "demo.example")
        .body(body)
        .unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::new(
            from.parse().unwrap(),
            40000,
        )));
    let res = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    Reply {
        status,
        headers,
        body: axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap_or_default()
            .to_vec(),
    }
}

/// H4: sockets that have not said who they are take no guest's place, and do not stay.
#[tokio::test]
async fn idle_sockets_do_not_lock_real_people_out_and_do_not_stay() {
    let mut cfg = config();
    cfg.sockets_total = 2;
    cfg.sockets_per_ip = 2;
    cfg.hello_wait_ms = 300;
    let w = world_with(cfg).await;
    w.rooms
        .auth
        .remember(
            "tok",
            Principal {
                who: "someone".into(),
                orgs: vec![REAL.into()],
                all: false,
            },
        )
        .await;
    let addr = serve_on_loopback(&w).await;
    let mut idle = Vec::new();
    for n in 1..=5 {
        idle.push(
            browser(addr, "", &format!("198.51.100.{n}"))
                .await
                .expect("an idle socket is let in"),
        );
    }
    // A real person whose token is in their Hello is not turned away.
    let mut person = browser(addr, "", "203.0.113.50")
        .await
        .expect("a real person's socket is let in");
    hello(&mut person, Some("tok")).await;
    assert!(matches!(
        heard(&mut person).await,
        Some(ToClient::Welcome { .. })
    ));
    // The ones that never said a word are hung up on.
    for socket in &mut idle {
        assert!(closed(socket).await, "an idle socket was closed");
    }
}

/// H4: a socket that sends before it says who it is is hung up on.
#[tokio::test]
async fn a_socket_that_chatters_before_it_says_who_it_is_is_hung_up_on() {
    let w = world().await;
    let addr = serve_on_loopback(&w).await;
    let mut s = browser(addr, "", "198.51.100.1").await.unwrap();
    for _ in 0..12 {
        say(
            &mut s,
            ToNode::List {
                prefix: String::new(),
            },
        )
        .await;
    }
    assert!(closed(&mut s).await);
}

/// H6: a sign-in that is presented and refused is not a guest's.
#[tokio::test]
async fn a_refused_sign_in_is_refused_not_taken_for_a_guest() {
    let w = world().await;
    let junk = [("authorization", "Bearer not-a-token")];
    let r = http(
        &w.app,
        Method::GET,
        "/tree?space=demo&path=Studio",
        GUEST_IP,
        &junk,
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let bytes = b"a real client's blob".to_vec();
    let hash = drive_files::hash::of_bytes(&bytes);
    let r = http(
        &w.app,
        Method::PUT,
        &format!("/blobs/{hash}"),
        GUEST_IP,
        &junk,
        bytes,
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(
        w.sb.volatile_with(&hash).await.is_none(),
        "not swallowed into the sandbox"
    );
    let cookie = [("cookie", "drive_token=stale")];
    let r = http(
        &w.app,
        Method::GET,
        "/tree?space=demo&path=Studio",
        GUEST_IP,
        &cookie,
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // The same over the socket: a Hello with a token the node refuses is turned away.
    let mut g = Guest::connect(&w, GUEST_IP, Some("not-a-token")).await;
    g.told("sign in").await;
    assert_eq!(g.ended().await, Ended::SignInRefused);
}

/// M1: a flood of presented sign-ins from one address is capped.
#[tokio::test]
async fn presented_sign_ins_from_one_address_are_capped() {
    let mut cfg = config();
    cfg.cred_burst = 3.0;
    cfg.cred_per_s = 0.001;
    let w = world_with(cfg).await;
    let junk = [("authorization", "Bearer not-a-token")];
    for _ in 0..3 {
        assert_eq!(
            http(
                &w.app,
                Method::GET,
                "/tree?space=demo&path=a",
                GUEST_IP,
                &junk,
                Vec::new()
            )
            .await
            .status,
            StatusCode::UNAUTHORIZED
        );
    }
    let r = http(
        &w.app,
        Method::GET,
        "/tree?space=demo&path=a",
        GUEST_IP,
        &junk,
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

/// The reset is this computer's: no forwarding header, and no `Connection:` that names one, makes a request look local.
#[tokio::test]
async fn a_reset_is_refused_for_every_proxy_style_header_set() {
    let w = world().await;
    let epoch = w.sb.epoch();
    for headers in [
        vec![("x-forwarded-for", "203.0.113.9")],
        vec![("forwarded", "for=203.0.113.9")],
        vec![("x-real-ip", "203.0.113.9")],
        vec![("x-forwarded-host", "demo.example")],
        vec![("tailscale-user-login", "someone")],
        vec![("connection", "X-Forwarded-For")],
        vec![("connection", "close, x-real-ip")],
    ] {
        let mut hs = vec![("host", "127.0.0.1:8096")];
        hs.extend(headers.clone());
        let r = http(
            &w.app,
            Method::POST,
            "/sandbox/reset",
            "127.0.0.1",
            &hs,
            Vec::new(),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{headers:?}");
    }
    assert_eq!(w.sb.epoch(), epoch);
    // Keep-alive is no proxy.
    let r = http(
        &w.app,
        Method::POST,
        "/sandbox/reset",
        "127.0.0.1",
        &[("host", "127.0.0.1:8096"), ("connection", "keep-alive")],
        Vec::new(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

/// H5: an IPv6 network is one address to the limits.
#[tokio::test]
async fn a_whole_ipv6_network_shares_one_allowance() {
    let mut cfg = config();
    cfg.http_burst = 2.0;
    cfg.http_per_s = 0.001;
    let w = world_with(cfg).await;
    assert_eq!(
        http(
            &w.app,
            Method::GET,
            "/orgs",
            "2001:db8:1:2::1",
            &[],
            Vec::new()
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        http(
            &w.app,
            Method::GET,
            "/orgs",
            "2001:db8:1:2:aaaa::2",
            &[],
            Vec::new()
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        http(
            &w.app,
            Method::GET,
            "/orgs",
            "2001:db8:1:2:bbbb::3",
            &[],
            Vec::new()
        )
        .await
        .status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        http(
            &w.app,
            Method::GET,
            "/orgs",
            "2001:db8:1:3::1",
            &[],
            Vec::new()
        )
        .await
        .status,
        StatusCode::OK,
        "another /64 has its own"
    );
}

#[test]
fn the_limits_keep_a_bounded_table_and_count_a_network_once() {
    use super::{Buckets, net_of};
    let ip = |n: u8| format!("198.51.100.{n}").parse().unwrap();
    let b = Buckets::new(4);
    for n in 1..=4 {
        assert!(b.take(ip(n), 1.0, 1.0, 0.0));
    }
    assert!(
        !b.take(ip(5), 1.0, 1.0, 0.0),
        "a full table makes a new address wait, with no search"
    );
    assert!(
        !b.take(ip(1), 1.0, 1.0, 0.0),
        "and a known one keeps its own count"
    );
    b.prune(Duration::ZERO);
    assert!(b.take(ip(5), 1.0, 1.0, 0.0), "pruned: room again");
    assert_eq!(
        net_of("2001:db8:1:2:3:4:5:6".parse().unwrap()),
        "2001:db8:1:2::".parse::<std::net::IpAddr>().unwrap()
    );
    assert_eq!(
        net_of("::ffff:198.51.100.9".parse().unwrap()),
        "198.51.100.9".parse::<std::net::IpAddr>().unwrap()
    );
}

/// A guest hears what the sandbox's documents are called, and never what
/// the real org calls one of its own, also when it is lent to the sandbox's
/// name (drive#277).
#[tokio::test]
async fn a_guest_hears_what_only_the_sandboxs_documents_are_called() {
    use drive_spine::schema::set_title;
    let w = world().await;
    let (real, own) = (format!("{REAL}/meals:plan"), format!("{FORK}/meals:plan"));
    w.rooms
        .edit(&drive_files::space_doc(REAL), "test", |d| {
            let p = drive_files::projects::add_project(d, "Shared", "Event").unwrap();
            drive_files::projects::link_doc(d, &p, "meals:plan", true).unwrap();
            drive_files::projects::share_with_org(d, &p, FORK, true).unwrap();
        })
        .await;
    w.rooms
        .edit(&real, "test", |d| set_title(d, "A private dinner"))
        .await;
    w.rooms.flush_now().await;
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&own).await;
    g.send(ToNode::ListSubscribe {
        prefix: String::new(),
    });
    g.send(ToNode::Titles {
        prefix: String::new(),
    });
    g.edit(&own, |d| set_title(d, "A public dinner"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    w.rooms
        .edit(&real, "test", |d| set_title(d, "Still private"))
        .await;
    w.rooms.flush_now().await;
    let mut told = Vec::new();
    while let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(300), g.recv.recv()).await {
        if let ToClient::Titles { titles, .. } = m {
            told.extend(titles);
        }
    }
    assert_eq!(told, [(own, "A public dinner".to_string())]);
}

/// M2: what the real org lends to the sandbox's name is not the sandbox's to list or open.
#[tokio::test]
async fn a_guest_lists_only_the_sandboxs_documents_even_when_the_real_org_lends_to_its_name() {
    let w = world().await;
    w.rooms
        .edit(&drive_files::space_doc(REAL), "test", |d| {
            let p = drive_files::projects::add_project(d, "Shared", "MusicRecording").unwrap();
            drive_files::projects::share_with_org(d, &p, FORK, true).unwrap();
        })
        .await
        .unwrap();
    let mut g = Guest::connect(&w, GUEST_IP, None).await;
    g.welcomed().await;
    g.join(&files_id()).await;
    g.send(ToNode::List {
        prefix: String::new(),
    });
    match g.next().await {
        ToClient::Docs { docs, .. } => {
            assert!(docs.iter().all(|d| d.id.starts_with("demo/")), "{docs:?}")
        }
        other => panic!("{other:?}"),
    }
    g.send(ToNode::Join {
        doc: drive_files::space_doc(REAL),
        version_vector: Vec::new(),
    });
    g.told("not allowed").await;
}
