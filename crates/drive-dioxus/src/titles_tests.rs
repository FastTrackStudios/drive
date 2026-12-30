//! `use_docs` lists documents at once and says what each is called as the
//! node does (drive#277).

use std::time::Duration;

use dioxus::dioxus_core::Mutation;
use drive_client::{Connection, Transport, Wire};
use drive_proto::{ToClient, ToNode};

use super::*;

/// A node in the test: it lists one document at once, and says what it is
/// called [`READING`] later.
struct Node;

const READING: Duration = Duration::from_millis(300);

struct Open(Wire);

/// Answer on another thread: the client sends while holding its socket.
fn after(wait: Duration, wire: &Wire, answer: ToClient) {
    let wire = wire.clone();
    std::thread::spawn(move || {
        std::thread::sleep(wait);
        wire.message(&drive_proto::encode(&answer));
    });
}

impl Transport for Node {
    fn open(&self, wire: Wire) -> Option<Box<dyn Connection>> {
        let opened = wire.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            opened.opened();
        });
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
        let id = "home/meals:dinner:one".to_string();
        let soon = Duration::from_millis(5);
        match drive_proto::decode(&frame).unwrap() {
            ToNode::Hello { .. } => after(soon, &self.0, ToClient::Welcome { peer: 1 }),
            ToNode::ListSubscribe { prefix } => {
                let docs = vec![DocInfo {
                    id,
                    ..DocInfo::default()
                }];
                after(soon, &self.0, ToClient::Docs { prefix, docs });
            }
            ToNode::Titles { prefix } => {
                let titles = vec![(id, "Dinner on Friday".into())];
                after(READING, &self.0, ToClient::Titles { prefix, titles });
            }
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
    let docs = use_docs("meals:");
    let names: Vec<String> = docs().iter().map(|d| doc_name(None, d)).collect();
    let names = names.join(", ");
    rsx! { "{names}" }
}

/// Run the app a while; every text it showed, in order.
async fn shown(vdom: &mut VirtualDom, for_: Duration) -> Vec<String> {
    let until = tokio::time::Instant::now() + for_;
    let mut texts = Vec::new();
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(20), vdom.wait_for_work()).await;
        for m in vdom.render_immediate_to_vec().edits {
            if let Mutation::CreateText { value, .. } | Mutation::SetText { value, .. } = m {
                texts.push(value);
            }
        }
    }
    texts
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listed_document_goes_by_its_id_until_its_title_comes() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let mut vdom = VirtualDom::new(app);
    vdom.rebuild_in_place();
    assert_eq!(
        shown(&mut vdom, READING * 4).await,
        ["dinner · one", "Dinner on Friday"]
    );
}
