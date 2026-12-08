//! `ui::DocStatus` says whether a document's edits are saved, live, from
//! `Doc::state` (drive#273).

use std::sync::Mutex;
use std::time::Duration;

use dioxus::dioxus_core::Mutation;
use drive_client::{Connection, Transport, Wire};
use drive_proto::{ToClient, ToNode};

use super::*;
use crate::ui::{DocStatus, doc_status};

/// Join answers the test node holds back until the test lets them go.
static HELD: Mutex<Vec<(Wire, ToClient)>> = Mutex::new(Vec::new());

/// A node in the test: it welcomes at once, and answers a join (it has
/// everything it was sent) only when [`release`] says so.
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
    for (wire, answer) in HELD.lock().unwrap().drain(..) {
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
            } => HELD.lock().unwrap().push((
                self.0.clone(),
                ToClient::Synced {
                    doc,
                    bytes: Vec::new(),
                    version_vector,
                },
            )),
            _ => {}
        }
        true
    }
    fn close(&self) {}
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
    let doc = use_doc("test:status");
    rsx! {
        DocStatus { doc }
    }
}

/// Run the app a while; the text it shows last.
async fn shown(vdom: &mut VirtualDom, for_: Duration, text: &mut String) {
    let until = tokio::time::Instant::now() + for_;
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(20), vdom.wait_for_work()).await;
        for m in vdom.render_immediate_to_vec().edits {
            if let Mutation::CreateText { value, .. } | Mutation::SetText { value, .. } = m {
                *text = value;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_status_says_saving_then_saved() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let mut vdom = VirtualDom::new(app);
    let mut text = String::new();
    for m in vdom.rebuild_to_vec().edits {
        if let Mutation::CreateText { value, .. } = m {
            text = value;
        }
    }
    shown(&mut vdom, Duration::from_millis(300), &mut text).await;
    assert_eq!(text, "Saving…", "online, the node has not answered yet");

    release();
    shown(&mut vdom, Duration::from_millis(300), &mut text).await;
    assert_eq!(text, "Saved", "the node has everything made here");
}

#[test]
fn the_status_says_why_an_edit_is_not_saved() {
    assert_eq!(
        doc_status(Status::Offline, &DocState::Pending).1,
        "Kept here · sends when online"
    );
    assert_eq!(
        doc_status(
            Status::Online,
            &DocState::Refused("update refused: bad".into())
        )
        .1,
        "Not saved: update refused: bad"
    );
    let (_, not_kept) = doc_status(Status::Online, &DocState::NotKept("disk full".into()));
    assert!(not_kept.starts_with("Not saved:"), "{not_kept}");
    assert!(not_kept.contains("disk full"), "{not_kept}");
}
