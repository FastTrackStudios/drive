//! `DriveProvider`'s `kinds` are registered in the spine once the node has
//! said what it holds, and never written again (drive#277).

use std::sync::Mutex;
use std::time::Duration;

use dioxus::dioxus_core::NoOpMutations;
use drive_client::loro::{ExportMode, LoroDoc, VersionVector};
use drive_client::{Connection, Transport, Wire};
use drive_proto::{ToClient, ToNode};
use drive_spine::kinds::registered;

use super::*;

const SPINE: &str = "home/drive:spine";

/// The node's copy of the spine, and how many updates of it were sent.
static NODE: Mutex<Option<(LoroDoc, usize)>> = Mutex::new(None);

/// What the node does with its copy.
fn node<R>(f: impl FnOnce(&mut (LoroDoc, usize)) -> R) -> R {
    f(NODE
        .lock()
        .unwrap()
        .get_or_insert_with(|| (LoroDoc::new(), 0)))
}

/// Joins the test node has not answered yet: whose, and what they have.
static HELD: Mutex<Vec<(Wire, Vec<u8>)>> = Mutex::new(Vec::new());

/// A node in the test: it welcomes at once, keeps every update of the
/// spine, and answers a join of it only when [`release`] says so.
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

fn release() {
    for (wire, theirs) in HELD.lock().unwrap().drain(..) {
        let theirs = VersionVector::decode(&theirs).unwrap_or_default();
        let answer = node(|(doc, _)| ToClient::Synced {
            doc: SPINE.into(),
            bytes: doc.export(ExportMode::updates(&theirs)).unwrap(),
            version_vector: doc.oplog_vv().encode(),
        });
        later(&wire, move |w| w.message(&drive_proto::encode(&answer)));
    }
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
        match drive_proto::decode(&frame).unwrap() {
            ToNode::Hello { .. } => {
                let welcome = ToClient::Welcome { peer: 1 };
                later(&self.0, move |w| w.message(&drive_proto::encode(&welcome)));
            }
            ToNode::Join {
                doc,
                version_vector,
            } if doc == SPINE => HELD.lock().unwrap().push((self.0.clone(), version_vector)),
            ToNode::Update { doc, bytes } if doc == SPINE => node(|(copy, updates)| {
                copy.import(&bytes).unwrap();
                *updates += 1;
            }),
            _ => {}
        }
        true
    }
    fn close(&self) {}
}

fn dinner() -> Kind {
    Kind {
        id: "meals.dinner".into(),
        name: "Dinner".into(),
        app: "meals".into(),
        doc_prefix: "meals:dinner:".into(),
        open_native: "meals://open/{org}/{id}".into(),
        ..Kind::default()
    }
}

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
    rsx! {
        kinds::AppKinds { kinds: vec![dinner()] }
    }
}

async fn run(vdom: &mut VirtualDom, for_: Duration) {
    let until = tokio::time::Instant::now() + for_;
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(20), vdom.wait_for_work()).await;
        vdom.render_immediate(&mut NoOpMutations);
    }
}

/// Start the app on a device that has no copies, and let the node answer
/// after a while: how many updates had come before it did.
async fn started() -> usize {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let mut vdom = VirtualDom::new(app);
    vdom.rebuild_in_place();
    run(&mut vdom, Duration::from_millis(300)).await;
    let before = node(|(_, updates)| *updates);
    release();
    run(&mut vdom, Duration::from_millis(300)).await;
    before
}

#[tokio::test(flavor = "multi_thread")]
async fn kinds_are_registered_once_the_spine_is_known_and_only_when_new() {
    // This device's copy (none) is read at once, but the node could be
    // asked: nothing is written before it answers.
    assert_eq!(started().await, 0, "written before the node answered");
    node(|(doc, updates)| {
        assert_eq!(registered(doc), [dinner()]);
        assert_eq!(*updates, 1, "one edit registers them all");
    });

    // The app starts again on another device: the kind looks new there
    // until the node says it is not, and nothing is written.
    assert_eq!(started().await, 1);
    node(|(doc, updates)| {
        assert_eq!(registered(doc), [dinner()]);
        assert_eq!(*updates, 1, "nothing new, so nothing written");
    });
}
