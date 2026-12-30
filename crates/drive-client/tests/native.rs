//! The client in a native app: two of them on a node in this process, an
//! edit made by one arriving at the other, and the copy kept on disk.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use drive_client::{Connection, DocState, Drive, Event, Status, Transport, WebSocket, Wire};
use drive_proto::ToNode;
use futures_util::StreamExt;

/// The copies' folder, one for every test here (it is process-wide).
fn copies() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| tempfile::tempdir().unwrap()).path();
    drive_client::set_data_dir(dir);
    dir
}

async fn node() -> (String, tempfile::TempDir) {
    node_at("127.0.0.1:0").await
}

async fn node_at(addr: &str) -> (String, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        no_backfill: true,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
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

/// Wait for an event that matches, up to a few seconds.
async fn until(rx: &mut drive_client::EventStream, want: impl Fn(&Event) -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(e) = rx.next().await {
            if want(&e) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_reaches_the_other_app_and_is_kept_here() {
    let (url, _data) = node().await;
    let copies = copies();

    let (a, mut a_events) = Drive::connect(Some(url.clone()));
    let (b, mut b_events) = Drive::connect(Some(url));
    assert!(
        until(&mut a_events, |e| matches!(
            e,
            Event::Status(Status::Online)
        ))
        .await
    );
    assert!(
        until(&mut b_events, |e| matches!(
            e,
            Event::Status(Status::Online)
        ))
        .await
    );

    let id = "home/test:doc";
    let doc_b = b.open(id);
    let doc_a = a.open(id);
    assert!(until(&mut a_events, |e| matches!(e, Event::Changed(d) if d == id)).await);
    doc_a.get_map("song").insert("title", "Know Me").unwrap();
    a.commit(id);

    let arrived = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if doc_b.get_map("song").get("title").is_some() {
                return true;
            }
            if b_events.next().await.is_none() {
                return false;
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(arrived, "b sees a's edit");
    // The node answered `a` before that, and `a` may hear it after `b` does.
    let answered = tokio::time::timeout(Duration::from_secs(10), async {
        while !a.is_synced(id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    assert!(answered.await.is_ok(), "the node answered a's join");

    // The copy is saved here a moment after a change.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let file = copies.join("docs").join(drive_native::file_name(id));
    assert!(file.exists(), "{} is kept", file.display());
    assert!(!a.me().name.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_made_offline_is_sent_when_the_node_comes() {
    copies();
    // Nothing listens there yet.
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let (a, _a_events) = Drive::connect(Some(format!("ws://{addr}/sync")));
    let id = "home/test:offline";
    let doc_a = a.open(id);
    doc_a.get_map("song").insert("title", "Offline").unwrap();
    a.commit(id);
    assert_ne!(a.status(), Status::Online);

    let (url, _data) = node_at(&addr.to_string()).await;
    let (b, mut b_events) = Drive::connect(Some(url));
    let doc_b = b.open(id);
    let arrived = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if doc_b.get_map("song").get("title").is_some() {
                return true;
            }
            if b_events.next().await.is_none() {
                return false;
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(arrived, "b sees the edit a made offline");
}

#[tokio::test(flavor = "multi_thread")]
async fn save_now_keeps_the_copy_at_once() {
    let copies = copies();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let (a, _a_events) = Drive::connect(Some(format!("ws://{addr}/sync")));
    let id = "home/test:save-now";
    let doc = a.open(id);
    doc.get_map("song").insert("title", "Quick").unwrap();
    a.commit(id);
    a.save_now();

    // Well before the usual save a moment later.
    let file = copies.join("docs").join(drive_native::file_name(id));
    let mut kept = false;
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if file.exists() {
            kept = true;
            break;
        }
    }
    assert!(kept, "{} is kept at once", file.display());
}

/// A [`WebSocket`] to a node that a test can take down (its connection
/// closed, and no new one until it is up again) and make spoil the edits
/// it carries (the node then refuses them).
#[derive(Clone)]
struct Flaky {
    ws: Arc<WebSocket>,
    down: Arc<AtomicBool>,
    spoil: Arc<AtomicBool>,
    current: Arc<Mutex<Option<Arc<dyn Connection>>>>,
}

impl Flaky {
    fn new(url: String) -> Flaky {
        Flaky {
            ws: Arc::new(WebSocket::new(url)),
            down: Arc::default(),
            spoil: Arc::default(),
            current: Arc::default(),
        }
    }

    fn take_down(&self) {
        self.down.store(true, Ordering::SeqCst);
        if let Some(c) = self.current.lock().unwrap().take() {
            c.close();
        }
    }

    fn bring_up(&self) {
        self.down.store(false, Ordering::SeqCst);
    }
}

struct FlakyConnection {
    inner: Arc<dyn Connection>,
    spoil: Arc<AtomicBool>,
}

impl Connection for FlakyConnection {
    fn is_open(&self) -> bool {
        self.inner.is_open()
    }
    fn send(&self, frame: Vec<u8>) -> bool {
        let frame = match drive_proto::decode::<ToNode>(&frame) {
            Ok(ToNode::Update { doc, .. }) if self.spoil.load(Ordering::SeqCst) => {
                drive_proto::encode(&ToNode::Update {
                    doc,
                    bytes: b"not a loro update".to_vec(),
                })
            }
            _ => frame,
        };
        self.inner.send(frame)
    }
    fn close(&self) {
        self.inner.close();
    }
}

impl Transport for Flaky {
    fn open(&self, wire: Wire) -> Option<Box<dyn Connection>> {
        if self.down.load(Ordering::SeqCst) {
            return None;
        }
        let inner: Arc<dyn Connection> = Arc::from(self.ws.open(wire)?);
        *self.current.lock().unwrap() = Some(inner.clone());
        Some(Box::new(FlakyConnection {
            inner,
            spoil: self.spoil.clone(),
        }))
    }
    fn describe(&self) -> String {
        self.ws.describe()
    }
}

/// Wait until `drive` says `id` is in a state `want` accepts (a few
/// seconds at most); the state it is in then.
async fn state_becomes(drive: &Drive, id: &str, want: impl Fn(&DocState) -> bool) -> DocState {
    for _ in 0..200 {
        let s = drive.state(id);
        if want(&s) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drive.state(id)
}

/// drive#273: an edit is saved only once the node has it. One made while
/// the connection is down is pending (not "saved") until it reconnects
/// and the node says it has it.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_is_saved_only_once_the_node_has_it() {
    copies();
    let (url, _data) = node().await;
    let link = Flaky::new(url.clone());
    let (a, mut a_events) = Drive::connect_via(link.clone(), None);
    let id = "home/test:saved";
    let doc = a.open(id);
    doc.get_map("song").insert("title", "Online").unwrap();
    a.commit(id);
    assert_eq!(
        state_becomes(&a, id, |s| *s == DocState::Saved).await,
        DocState::Saved,
        "an edit the node has is saved"
    );
    assert!(
        until(&mut a_events, |e| matches!(
            e,
            Event::State { doc, state: DocState::Saved } if doc == id
        ))
        .await,
        "and said so"
    );

    link.take_down();
    for _ in 0..100 {
        if a.status() != Status::Online {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_ne!(a.status(), Status::Online);
    doc.get_map("song").insert("title", "Offline").unwrap();
    a.commit(id);
    assert_eq!(a.state(id), DocState::Pending, "not on the node yet");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.state(id), DocState::Pending, "still not, while down");

    link.bring_up();
    assert_eq!(
        state_becomes(&a, id, |s| *s == DocState::Saved).await,
        DocState::Saved,
        "saved once the node has it"
    );
    let (b, _b_events) = Drive::connect(Some(url));
    let doc_b = b.open(id);
    let title = || {
        doc_b
            .get_map("song")
            .get("title")
            .and_then(|v| v.into_value().ok())
            .and_then(|v| v.into_string().ok())
            .map(|s| s.to_string())
    };
    for _ in 0..200 {
        if title().as_deref() == Some("Offline") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        title().as_deref(),
        Some("Offline"),
        "the node really has it"
    );
}

/// drive#273: an edit the node refuses is said to be refused, with the
/// node's reason, not saved; once the node takes it again it is saved.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_the_node_refuses_is_said_to_be_refused() {
    copies();
    let (url, _data) = node().await;
    let link = Flaky::new(url);
    let (a, mut a_events) = Drive::connect_via(link.clone(), None);
    let id = "home/test:refused";
    let doc = a.open(id);
    assert!(
        until(&mut a_events, |e| matches!(
            e,
            Event::Status(Status::Online)
        ))
        .await
    );
    assert_eq!(
        state_becomes(&a, id, |s| *s == DocState::Saved).await,
        DocState::Saved
    );

    link.spoil.store(true, Ordering::SeqCst);
    doc.get_map("song").insert("title", "Spoiled").unwrap();
    a.commit(id);
    let state = state_becomes(&a, id, |s| matches!(s, DocState::Refused(_))).await;
    let DocState::Refused(why) = state else {
        panic!("refused, not {state:?}");
    };
    assert!(
        why.starts_with("update refused"),
        "the node's reason: {why}"
    );
    assert!(
        until(&mut a_events, |e| matches!(
            e,
            Event::State { doc, state: DocState::Refused(_) } if doc == id
        ))
        .await,
        "and said so"
    );
    // Not sent again and again on the same connection.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(a.state(id), DocState::Refused(_)));

    // A new connection tries again; taken, it is saved.
    link.spoil.store(false, Ordering::SeqCst);
    link.take_down();
    link.bring_up();
    assert_eq!(
        state_becomes(&a, id, |s| *s == DocState::Saved).await,
        DocState::Saved,
        "taken on the next connection"
    );
}

/// drive#273: a copy that could not be written here is said, even of an
/// edit the node has (it would be lost here, offline, after a restart);
/// the next save writes the copy whole, and it is saved again.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_could_not_be_written_is_said() {
    let copies = copies();
    let (url, _data) = node().await;
    let (a, mut a_events) = Drive::connect(Some(url));
    let id = "home/test:not-kept";
    // Something in the copy's place that a file cannot replace.
    let file = copies.join("docs").join(drive_native::file_name(id));
    std::fs::create_dir_all(&file).unwrap();
    std::fs::write(file.join("in the way"), b"x").unwrap();

    let doc = a.open(id);
    doc.get_map("song").insert("title", "First").unwrap();
    a.commit(id);
    a.save_now();
    let state = state_becomes(&a, id, |s| matches!(s, DocState::NotKept(_))).await;
    assert!(
        matches!(state, DocState::NotKept(_)),
        "not kept, not {state:?}"
    );
    assert!(
        until(&mut a_events, |e| matches!(
            e,
            Event::State { doc, state: DocState::NotKept(_) } if doc == id
        ))
        .await,
        "and said so"
    );
    // The node having it does not make it saved.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(matches!(a.state(id), DocState::NotKept(_)));

    // Room again: the next save writes the copy whole.
    std::fs::remove_dir_all(&file).unwrap();
    doc.get_map("song").insert("artist", "Second").unwrap();
    a.commit(id);
    a.save_now();
    assert_eq!(
        state_becomes(&a, id, |s| *s == DocState::Saved).await,
        DocState::Saved,
        "kept here and on the node"
    );
    let back = drive_client::loro::LoroDoc::new();
    assert!(drive_native::copies::import(&back, &file));
    let song = back.get_map("song");
    assert!(song.get("title").is_some(), "the first edit is in the copy");
    assert!(song.get("artist").is_some(), "and the second");
}
