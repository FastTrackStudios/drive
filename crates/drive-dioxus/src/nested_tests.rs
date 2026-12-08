//! An edit of one document inside another document's `Doc::edit` reaches
//! the node, both of them, as a reload finds them (drive#53).

use std::sync::Mutex;
use std::time::Duration;

use dioxus::dioxus_core::NoOpMutations;
use drive_client::loro::{ExportMode, LoroDoc, ToJson, VersionVector};
use drive_client::{Connection, Transport, Wire};
use drive_proto::{ToClient, ToNode};

use super::*;

/// The node's copy of each document: what it was sent.
static NODE: Mutex<Vec<(String, LoroDoc)>> = Mutex::new(Vec::new());

fn node_doc(id: &str) -> LoroDoc {
    let mut n = NODE.lock().unwrap();
    if let Some((_, d)) = n.iter().find(|(k, _)| k == id) {
        return d.clone();
    }
    let d = LoroDoc::new();
    n.push((id.to_string(), d.clone()));
    d
}

/// A node in the test: it keeps every update and answers a join with what
/// it has.
struct Node;

struct Open(Wire);

/// Answer on another thread: the client sends while holding its socket.
fn later(wire: &Wire, f: impl FnOnce(&Wire) + Send + 'static) {
    let wire = wire.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        f(&wire);
    });
}

impl Transport for Node {
    fn open(&self, wire: Wire) -> Option<Box<dyn Connection>> {
        later(&wire, Wire::opened);
        Some(Box::new(Open(wire)))
    }
    fn describe(&self) -> String {
        "test node".into()
    }
}

impl Connection for Open {
    fn is_open(&self) -> bool {
        true
    }
    fn send(&self, frame: Vec<u8>) -> bool {
        let answer = match drive_proto::decode(&frame).unwrap() {
            ToNode::Hello { .. } => Some(ToClient::Welcome { peer: 1 }),
            ToNode::Join {
                doc,
                version_vector,
            } => {
                let d = node_doc(&doc);
                let theirs = VersionVector::decode(&version_vector).unwrap_or_default();
                Some(ToClient::Synced {
                    bytes: d.export(ExportMode::updates(&theirs)).unwrap(),
                    version_vector: d.oplog_vv().encode(),
                    doc,
                })
            }
            ToNode::Update { doc, bytes } => {
                node_doc(&doc).import(&bytes).unwrap();
                None
            }
            _ => None,
        };
        if let Some(a) = answer {
            later(&self.0, move |w| w.message(&drive_proto::encode(&a)));
        }
        true
    }
    fn close(&self) {}
}

thread_local! {
    static DOCS: RefCell<Option<(Doc, Doc)>> = const { RefCell::new(None) };
}

/// The song's owner: unknown at first (Studio learns it a moment later).
static OWNER: Mutex<&'static str> = Mutex::new("");

fn app() -> Element {
    use_context_provider(|| {
        let (drive, rx) = Drive::connect_via(Node, None);
        let ctx = DriveCtx {
            status: Signal::new(drive.status()),
            me: Signal::new(drive.me()),
            drive,
            org: "home".into(),
            who: String::new(),
            signed_in: false,
            docs: Rc::new(RefCell::new(HashMap::new())),
            lists: Rc::new(RefCell::new(HashMap::new())),
        };
        pump(ctx.clone(), rx);
        ctx
    });
    let mut tick = use_signal(|| 0u32);
    // Redraw now and then, so a changed OWNER is read.
    use_future(move || async move {
        loop {
            drive_client::sleep(20).await;
            tick += 1;
        }
    });
    let _ = tick();
    // Studio's `use_song_files(owner, id)`: the registry named in full,
    // the song's notes in its owner's org (the org here until the owner
    // is known).
    let owner = *OWNER.lock().unwrap();
    let registry = use_doc("church/drive:space");
    let meta = use_doc(drive_proto::qualify(owner, "studio:files:s"));
    DOCS.with(|d| *d.borrow_mut() = Some((registry, meta)));
    rsx! {}
}

async fn run(vdom: &mut VirtualDom, for_: Duration) {
    let until = tokio::time::Instant::now() + for_;
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(20), vdom.wait_for_work()).await;
        vdom.render_immediate(&mut NoOpMutations);
    }
}

/// What a reload finds: a fresh copy of the node's document.
fn reloaded(id: &str) -> serde_json::Value {
    let fresh = LoroDoc::new();
    fresh
        .import(&node_doc(id).export(ExportMode::Snapshot).unwrap())
        .unwrap();
    fresh.get_deep_value().to_json_value()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_nested_edit_of_another_document_reaches_the_node() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let mut vdom = VirtualDom::new(app);
    vdom.rebuild_in_place();
    run(&mut vdom, Duration::from_millis(200)).await;
    // The owner becomes known: the same component now shows its documents.
    *OWNER.lock().unwrap() = "church";
    run(&mut vdom, Duration::from_millis(300)).await;
    let (registry, meta) = DOCS.with(|d| d.borrow().clone()).unwrap();

    // registry.edit(|reg| meta.edit(|m| …)), new mergeable child maps in both.
    registry.edit(|reg| {
        reg.get_map("projects")
            .ensure_mergeable_map("p")
            .unwrap()
            .insert("part", "x")
            .unwrap();
        meta.edit(|m| {
            let links = m.get_map("links").ensure_mergeable_map("part").unwrap();
            links.insert("kind", "chart").unwrap();
        });
        reg.get_map("projects")
            .ensure_mergeable_map("p")
            .unwrap()
            .insert("after", "inner")
            .unwrap();
    });
    // And the same document nested in itself: one commit, all of it sent.
    meta.edit(|m| {
        m.get_map("org").insert("a", 1).unwrap();
        meta.edit(|m| m.get_map("org").insert("b", 2).unwrap());
        m.get_map("org").insert("c", 3).unwrap();
    });
    run(&mut vdom, Duration::from_millis(100)).await;

    // What a reload of the song's documents finds on the node.
    let reg = reloaded("church/drive:space");
    assert_eq!(
        reg["projects"]["p"],
        serde_json::json!({ "part": "x", "after": "inner" }),
        "the outer document's edit: {reg}"
    );
    let m = reloaded("church/studio:files:s");
    assert_eq!(
        m["links"]["part"],
        serde_json::json!({ "kind": "chart" }),
        "the inner document's edit: {m}"
    );
    assert_eq!(m["org"], serde_json::json!({ "a": 1, "b": 2, "c": 3 }));
}
