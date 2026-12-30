//! `tags::TagsPanel` in an app (drive#24): a tag put on the open document
//! is the one Drive's own inspector shows for it; nothing is said of the
//! tags before they have arrived, unless there is nobody to wait for; and
//! someone who may not read them sees no panel.

use std::sync::Mutex;
use std::time::Duration;

use dioxus::dioxus_core::Mutation;
use drive_client::loro::{ExportMode, LoroDoc, VersionVector};
use drive_client::{Connection, Transport, Wire};
use drive_proto::{ToClient, ToNode};
use drive_spine::tags::{Library, TAGS, Target};

use super::*;
use crate::tags::{Choice, TagsPanel, Thing, of_doc, put};

/// The node's copy of each document. Each test has an org of its own.
static KEPT: Mutex<Vec<(String, LoroDoc)>> = Mutex::new(Vec::new());

fn node_doc(id: &str) -> LoroDoc {
    let mut kept = KEPT.lock().unwrap();
    if let Some((_, d)) = kept.iter().find(|(k, _)| k == id) {
        return d.clone();
    }
    let d = LoroDoc::new();
    kept.push((id.to_string(), d.clone()));
    d
}

/// Join answers [`Node::Holds`] keeps back until [`release`].
static HELD: Mutex<Vec<(Wire, ToClient)>> = Mutex::new(Vec::new());

fn release() {
    for (wire, answer) in HELD.lock().unwrap().drain(..) {
        later(&wire, move |w| w.message(&drive_proto::encode(&answer)));
    }
}

/// Answer on another thread: the client sends while holding its socket.
fn later(wire: &Wire, f: impl FnOnce(&Wire) + Send + 'static) {
    let wire = wire.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(5));
        f(&wire);
    });
}

/// What the test's node does.
#[derive(Clone, Copy, PartialEq)]
enum Node {
    /// Answers a join with what it has, and keeps what it is sent.
    Keeps,
    /// The same, but answers no join before it is told to.
    Holds,
    /// Lets nobody at the org's tags.
    Refuses,
    /// There is none.
    Gone,
}

struct Open(Wire, Node);

impl Transport for Node {
    fn open(&self, wire: Wire) -> Option<Box<dyn Connection>> {
        if *self == Node::Gone {
            later(&wire, Wire::closed);
        } else {
            later(&wire, Wire::opened);
        }
        Some(Box::new(Open(wire, *self)))
    }
    fn describe(&self) -> String {
        "test node".into()
    }
}

impl Connection for Open {
    fn is_open(&self) -> bool {
        self.1 != Node::Gone
    }
    fn send(&self, frame: Vec<u8>) -> bool {
        let Open(wire, node) = self;
        let answer = match drive_proto::decode(&frame).unwrap() {
            ToNode::Hello { .. } => ToClient::Welcome { peer: 1 },
            ToNode::Join { doc, .. } if *node == Node::Refuses && doc.ends_with(TAGS) => {
                ToClient::Error {
                    message: format!("not allowed: {doc}"),
                }
            }
            ToNode::Join {
                doc,
                version_vector,
            } => {
                let d = node_doc(&doc);
                let theirs = VersionVector::decode(&version_vector).unwrap_or_default();
                let answer = ToClient::Synced {
                    bytes: d.export(ExportMode::updates(&theirs)).unwrap(),
                    version_vector: d.oplog_vv().encode(),
                    doc,
                };
                if *node == Node::Holds {
                    HELD.lock().unwrap().push((wire.clone(), answer));
                    return true;
                }
                answer
            }
            ToNode::Update { doc, bytes } => {
                node_doc(&doc).import(&bytes).unwrap();
                return true;
            }
            _ => return true,
        };
        later(wire, move |w| w.message(&drive_proto::encode(&answer)));
        true
    }
    fn close(&self) {}
}

thread_local! {
    /// The org's tags, as the app has them open.
    static ORG_TAGS: RefCell<Option<Doc>> = const { RefCell::new(None) };
}

#[derive(Props, Clone, PartialEq)]
struct Setup {
    org: &'static str,
    node: Node,
}

/// An app with a document open, beside Drive's inspector on that document.
fn app(Setup { org, node }: Setup) -> Element {
    use_context_provider(|| {
        let (drive, rx) = Drive::connect_via(node, None);
        let ctx = DriveCtx {
            status: Signal::new(drive.status()),
            me: Signal::new(drive.me()),
            drive,
            org: org.into(),
            who: String::new(),
            signed_in: false,
            docs: Rc::new(RefCell::new(HashMap::new())),
            lists: Rc::new(RefCell::new(HashMap::new())),
        };
        pump(ctx.clone(), rx);
        ctx
    });
    let doc = use_doc("meals:plan");
    let org_tags = use_doc(TAGS);
    ORG_TAGS.with(|t| *t.borrow_mut() = Some(org_tags));
    // The inspector knows a document by the id its listing gives.
    let listed = drive_proto::unqualify(org, &doc.id).to_string();
    rsx! {
        TagsPanel { target: of_doc(&doc) }
        TagsPanel {
            target: Thing::in_org(org, Target::Doc(listed)),
            on_open: |_: String| {},
        }
    }
}

fn texts(edits: Vec<Mutation>, drawn: &mut Vec<String>) {
    for m in edits {
        if let Mutation::CreateText { value } | Mutation::SetText { value } = m
            && !value.is_empty()
        {
            drawn.push(value);
        }
    }
}

/// Run the app a while; every text it drew meanwhile.
async fn drawn(vdom: &mut VirtualDom, ms: u64) -> Vec<String> {
    let mut drawn = Vec::new();
    let until = tokio::time::Instant::now() + Duration::from_millis(ms);
    while tokio::time::Instant::now() < until {
        let _ = tokio::time::timeout(Duration::from_millis(20), vdom.wait_for_work()).await;
        texts(vdom.render_immediate_to_vec().edits, &mut drawn);
    }
    drawn
}

/// Start the app and run it a while; every text it drew, the first frame's
/// among them.
async fn started(org: &'static str, node: Node) -> (VirtualDom, Vec<String>) {
    let mut vdom = VirtualDom::new_with_props(app, Setup { org, node });
    let mut all = Vec::new();
    texts(vdom.rebuild_to_vec().edits, &mut all);
    all.extend(drawn(&mut vdom, 300).await);
    (vdom, all)
}

fn times(drawn: &[String], text: &str) -> usize {
    drawn.iter().filter(|t| t.as_str() == text).count()
}

fn plan() -> Target {
    Target::Doc("meals:plan".into())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tag_put_on_in_an_app_is_the_one_drives_inspector_shows() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let (mut vdom, drew) = started("kitchen", Node::Keeps).await;
    assert!(
        times(&drew, "+ Tag") > 0,
        "no tags yet, and known: {drew:?}"
    );

    // What Enter does in the app's panel, for a name no tag has.
    let target = crate::tags::of_doc_id("kitchen/meals:plan").target;
    let dinner = Choice::Create("Dinner".into());
    let tags = ORG_TAGS.with(|t| t.borrow().clone()).unwrap();
    tags.edit(|d| put(d, &target, &dinner, "a cook", 1))
        .unwrap();
    let drew = drawn(&mut vdom, 200).await;
    assert_eq!(times(&drew, "Dinner"), 2, "in both panels: {drew:?}");

    // On the node, under the key everything else in Drive reads.
    let lib = Library::load(&node_doc("kitchen/drive:tags"));
    let on = lib.on(&plan()).tags;
    assert_eq!(on.len(), 1);
    assert_eq!(lib.label(&on[0].tag), "Dinner");
    assert_eq!(on[0].by, "a cook");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_said_before_the_orgs_tags_arrive() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let kept = node_doc("pantry/drive:tags");
    put(
        &kept,
        &plan(),
        &Choice::Create("Weekday".into()),
        "a cook",
        1,
    )
    .unwrap();

    let (mut vdom, drew) = started("pantry", Node::Holds).await;
    assert!(drew.is_empty(), "not even \"+ Tag\": {drew:?}");

    release();
    let drew = drawn(&mut vdom, 300).await;
    assert_eq!(times(&drew, "Weekday"), 2, "{drew:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_a_tag_can_be_put_on_all_the_same() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let (mut vdom, drew) = started("cabin", Node::Gone).await;
    assert!(times(&drew, "+ Tag") > 0, "{drew:?}");

    let tags = ORG_TAGS.with(|t| t.borrow().clone()).unwrap();
    let late = Choice::Create("Late".into());
    tags.edit(|d| put(d, &plan(), &late, "a cook", 1)).unwrap();
    let drew = drawn(&mut vdom, 200).await;
    assert_eq!(times(&drew, "Late"), 2, "{drew:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_who_may_not_read_the_tags_sees_no_panel() {
    let dir = tempfile::tempdir().unwrap();
    drive_client::set_data_dir(dir.path());
    let (mut vdom, drew) = started("next-door", Node::Refuses).await;
    assert!(drew.is_empty(), "{drew:?}");
    assert!(drawn(&mut vdom, 200).await.is_empty());
}
