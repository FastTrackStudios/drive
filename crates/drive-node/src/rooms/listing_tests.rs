//! Live listings (drive#159): a subscriber hears documents under its
//! prefix appear, change and go, only those it may see, until it stops
//! listening; a client of version 2 still lists by asking.

use std::sync::Arc;
use std::time::Duration;

use drive_proto::{DocInfo, ToClient, ToNode};
use tokio::sync::mpsc;

use super::{Rooms, session};
use crate::auth::{Auth, Principal};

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

const QUIET: Duration = Duration::from_millis(150);

async fn rooms(dir: &std::path::Path) -> Arc<Rooms> {
    let store = crate::store::Store::open(&dir.join("drive.db"))
        .await
        .unwrap();
    // An issuer nobody reaches: every token is one remembered here.
    Arc::new(Rooms::new(
        store,
        Auth::new(Some("http://127.0.0.1:9".into())),
    ))
}

struct Client {
    send: mpsc::UnboundedSender<ToNode>,
    recv: mpsc::UnboundedReceiver<ToClient>,
    done: tokio::task::JoinHandle<super::ConnectionEnd>,
}

impl Client {
    async fn connect(rooms: &Arc<Rooms>, who: &str, orgs: &[&str], version: u32) -> Client {
        let token = format!("token-{who}");
        let p = Principal {
            who: who.into(),
            orgs: orgs.iter().map(|o| o.to_string()).collect(),
            all: false,
        };
        rooms.auth.remember(&token, p).await;
        let (send, rx) = mpsc::unbounded_channel();
        let (out, recv) = mpsc::unbounded_channel();
        let recheck = Duration::from_secs(3600);
        let done = tokio::spawn(session(rooms.clone(), Incoming(rx), out, false, recheck));
        let mut c = Client { send, recv, done };
        c.send(ToNode::Hello {
            version,
            name: who.into(),
            token: Some(token),
        });
        assert!(matches!(c.next().await, Some(ToClient::Welcome { .. })));
        c
    }

    fn send(&self, m: ToNode) {
        self.send.send(m).unwrap();
    }

    /// The next message, if one comes soon.
    async fn next(&mut self) -> Option<ToClient> {
        tokio::time::timeout(Duration::from_secs(2), self.recv.recv())
            .await
            .ok()
            .flatten()
    }

    async fn join(&mut self, doc: &str) {
        self.send(ToNode::Join {
            doc: doc.into(),
            version_vector: Vec::new(),
        });
        assert!(matches!(self.next().await, Some(ToClient::Synced { .. })));
    }

    /// Subscribe, and the listing it is answered with.
    async fn subscribe(&mut self, prefix: &str) -> Vec<DocInfo> {
        self.send(ToNode::ListSubscribe {
            prefix: prefix.into(),
        });
        match self.listings().await.as_slice() {
            [ToClient::Docs { docs, .. }] => docs.clone(),
            other => panic!("one listing first: {other:?}"),
        }
    }

    /// Every listing message that arrives until it is quiet.
    async fn listings(&mut self) -> Vec<ToClient> {
        let mut out = Vec::new();
        while let Ok(Some(m)) = tokio::time::timeout(QUIET, self.recv.recv()).await {
            if matches!(m, ToClient::Docs { .. } | ToClient::Listed { .. }) {
                out.push(m);
            }
        }
        out
    }

    /// Ask what the documents of a listing it follows are called.
    fn ask_titles(&self, prefix: &str) {
        self.send(ToNode::Titles {
            prefix: prefix.into(),
        });
    }

    /// The titles that arrive until it is quiet, by document.
    async fn titles(&mut self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(Some(m)) = tokio::time::timeout(QUIET, self.recv.recv()).await {
            if let ToClient::Titles { titles, .. } = m {
                out.extend(titles);
            }
        }
        out.sort();
        out
    }
}

/// The ids a run of deltas named: (entries, removed), each in order.
fn named(deltas: &[ToClient]) -> (Vec<String>, Vec<String>) {
    let mut entries = Vec::new();
    let mut removed = Vec::new();
    for m in deltas {
        let ToClient::Listed {
            docs, removed: r, ..
        } = m
        else {
            panic!("only deltas after the listing: {m:?}");
        };
        entries.extend(docs.iter().map(|d| d.id.clone()));
        removed.extend(r.iter().cloned());
    }
    entries.dedup();
    (entries, removed)
}

#[tokio::test]
async fn a_subscriber_hears_documents_appear_change_and_go_under_its_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path()).await;
    let mut alice = Client::connect(&rooms, "alice", &["a"], drive_proto::VERSION).await;
    let mut bob = Client::connect(&rooms, "bob", &["a"], drive_proto::VERSION).await;
    assert!(alice.subscribe("a/studio:").await.is_empty());

    // Made under the prefix: heard, with who has it open.
    bob.join("a/studio:song:x").await;
    let heard = alice.listings().await;
    assert_eq!(named(&heard), (vec!["a/studio:song:x".into()], vec![]));
    let ToClient::Listed { docs, .. } = heard.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(docs[0].peers, 1);

    // Outside it: nothing.
    bob.join("a/canvas:board").await;
    bob.join("a/studio2:x").await;
    assert!(alice.listings().await.is_empty());

    // Saved: its size is heard.
    let doc = loro::LoroDoc::new();
    doc.get_map("m").insert("k", "v").unwrap();
    doc.commit();
    bob.send(ToNode::Update {
        doc: "a/studio:song:x".into(),
        bytes: doc.export(loro::ExportMode::all_updates()).unwrap(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    rooms.flush_now().await;
    let heard = alice.listings().await;
    let ToClient::Listed { docs, .. } = heard.last().expect("the save is heard") else {
        panic!("{heard:?}")
    };
    assert!(docs[0].bytes > 0);

    // Closed: nobody has it open; a stored one stays listed.
    bob.send(ToNode::Leave {
        doc: "a/studio:song:x".into(),
    });
    let heard = alice.listings().await;
    let ToClient::Listed { docs, .. } = heard.last().expect("the close is heard") else {
        panic!("{heard:?}")
    };
    assert_eq!(docs[0].peers, 0);
    rooms.evict_idle(Duration::ZERO).await;
    assert!(
        alice.listings().await.is_empty(),
        "still stored, still listed"
    );

    // One never saved goes once nobody has it open.
    bob.join("a/studio:draft").await;
    bob.send(ToNode::Leave {
        doc: "a/studio:draft".into(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    rooms.evict_idle(Duration::ZERO).await;
    let (_, removed) = named(&alice.listings().await);
    assert_eq!(removed, ["a/studio:draft"]);
    // The listing as it now is agrees with every delta applied.
    let mut by_deltas = vec![];
    drive_proto::apply_listed(
        &mut by_deltas,
        rooms
            .listing(&crate::auth::Principal::everyone("t"), "a/studio:")
            .await,
        &[],
    );
    assert_eq!(
        by_deltas.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
        ["a/studio:song:x"]
    );
}

#[tokio::test]
async fn a_subscriber_hears_only_what_it_may_see() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path()).await;
    // Church lends one song to band's members.
    rooms
        .edit(&drive_files::space_doc("church"), "t", |d| {
            let p = drive_files::projects::add_project(d, "Sunday", "Event").unwrap();
            drive_files::projects::link_doc(d, &p, "studio:song:lent", true).unwrap();
            drive_files::projects::share_with_org(d, &p, "band", true).unwrap();
        })
        .await
        .unwrap();
    rooms.flush_now().await;
    let mut carol = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
    let mut pastor = Client::connect(&rooms, "pastor", &["church"], drive_proto::VERSION).await;
    assert!(carol.subscribe("*/studio:").await.is_empty());

    pastor.join("church/studio:song:private").await;
    pastor.join("church/studio:song:lent").await;
    // Not his org: refused, and so never made.
    pastor.send(ToNode::Join {
        doc: "band/studio:song:theirs".into(),
        version_vector: Vec::new(),
    });
    assert!(matches!(pastor.next().await, Some(ToClient::Error { .. })));
    let (entries, _) = named(&carol.listings().await);
    assert_eq!(entries, ["church/studio:song:lent"]);

    // Asked again per delta: the lend withdrawn, its changes are not heard.
    rooms
        .edit(&drive_files::space_doc("church"), "t", |d| {
            let p = drive_files::projects::projects(d)[0].id.clone();
            drive_files::projects::share_with_org(d, &p, "band", false).unwrap();
        })
        .await
        .unwrap();
    let _ = carol.listings().await;
    pastor.send(ToNode::Leave {
        doc: "church/studio:song:lent".into(),
    });
    assert!(carol.listings().await.is_empty());
}

/// What documents are called (drive#277) is said only of what the listing
/// shows: a member of another org hears it of the song they are lent, and
/// never of the org's other songs.
#[tokio::test]
async fn titles_are_said_only_of_what_the_listing_shows() {
    const LENT: &str = "church/studio:song:lent";
    const PRIVATE: &str = "church/studio:song:private";
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path()).await;
    let registry = drive_files::space_doc("church");
    rooms
        .edit(&registry, "t", |d| {
            let p = drive_files::projects::add_project(d, "Sunday", "Event").unwrap();
            drive_files::projects::link_doc(d, &p, "studio:song:lent", true).unwrap();
            drive_files::projects::share_with_org(d, &p, "band", true).unwrap();
        })
        .await;
    let name = async |lent: &str, private: &str| {
        for (id, title) in [(LENT, lent), (PRIVATE, private)] {
            rooms
                .edit(id, "t", |d| drive_spine::schema::set_title(d, title))
                .await;
        }
        rooms.flush_now().await;
    };
    let called = |id: &str, title: &str| (id.to_string(), title.to_string());
    name("An opening song", "A surprise").await;

    let mut carol = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
    let mut pastor = Client::connect(&rooms, "pastor", &["church"], drive_proto::VERSION).await;
    carol.subscribe("*/studio:").await;
    carol.ask_titles("*/studio:");
    pastor.subscribe("church/studio:").await;
    pastor.ask_titles("church/studio:");
    assert_eq!(carol.titles().await, [called(LENT, "An opening song")]);
    assert_eq!(
        pastor.titles().await,
        [
            called(LENT, "An opening song"),
            called(PRIVATE, "A surprise")
        ]
    );

    // Renamed while they list them.
    name("A closing song", "Still a surprise").await;
    assert_eq!(carol.titles().await, [called(LENT, "A closing song")]);
    assert_eq!(
        pastor.titles().await,
        [
            called(LENT, "A closing song"),
            called(PRIVATE, "Still a surprise")
        ]
    );

    // Titles of a listing it does not follow are not said.
    carol.ask_titles("church/");
    assert!(carol.titles().await.is_empty());

    // The lend withdrawn, a new name is not heard.
    rooms
        .edit(&registry, "t", |d| {
            let p = drive_files::projects::projects(d)[0].id.clone();
            drive_files::projects::share_with_org(d, &p, "band", false).unwrap();
        })
        .await;
    name("A song of ours", "A surprise").await;
    assert!(carol.titles().await.is_empty());
    assert_eq!(pastor.titles().await.len(), 2);
}

#[tokio::test]
async fn unsubscribing_or_disconnecting_stops_the_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path()).await;
    let mut alice = Client::connect(&rooms, "alice", &["a"], drive_proto::VERSION).await;
    let mut bob = Client::connect(&rooms, "bob", &["a"], drive_proto::VERSION).await;
    alice.subscribe("a/").await;
    assert_eq!(rooms.sync.listening(), 1);

    // A prefix changed: the old one is dropped, the new one listed.
    alice.send(ToNode::ListUnsubscribe {
        prefix: "a/".into(),
    });
    assert!(alice.subscribe("a/canvas:").await.is_empty());
    bob.join("a/studio:x").await;
    assert!(
        alice.listings().await.is_empty(),
        "not under the new prefix"
    );
    alice.send(ToNode::ListUnsubscribe {
        prefix: "a/canvas:".into(),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        rooms.sync.listening(),
        0,
        "listing nothing, hearing nothing"
    );
    bob.join("a/canvas:y").await;
    assert!(alice.listings().await.is_empty());

    // A connection that ends lets go of its listings.
    alice.subscribe("a/").await;
    assert_eq!(rooms.sync.listening(), 1);
    drop(alice.send);
    tokio::time::timeout(Duration::from_secs(2), alice.done)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rooms.sync.listening(), 0);
}

#[tokio::test]
async fn a_version_2_client_still_lists_by_asking_and_is_sent_no_deltas() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path()).await;
    let mut old = Client::connect(&rooms, "old", &["a"], 2).await;
    let mut bob = Client::connect(&rooms, "bob", &["a"], drive_proto::VERSION).await;
    bob.join("a/studio:x").await;
    old.send(ToNode::List {
        prefix: "a/studio:".into(),
    });
    let heard = old.listings().await;
    let [ToClient::Docs { docs, .. }] = heard.as_slice() else {
        panic!("{heard:?}")
    };
    assert_eq!(docs.len(), 1);
    bob.join("a/studio:y").await;
    assert!(
        old.listings().await.is_empty(),
        "nothing it did not ask for"
    );
    // A version from before 2 is still refused.
    let (send, rx) = mpsc::unbounded_channel();
    let (out, mut recv) = mpsc::unbounded_channel();
    tokio::spawn(session(rooms.clone(), Incoming(rx), out, true, QUIET));
    send.send(ToNode::Hello {
        version: 1,
        name: "older".into(),
        token: None,
    })
    .unwrap();
    assert!(matches!(
        recv.recv().await,
        Some(ToClient::Error { message }) if message == "protocol version mismatch"
    ));
}

/// Every change in what a client was sent of a document, as text.
fn told(said: &[ToClient]) -> String {
    let d = loro::LoroDoc::new();
    for m in said {
        if let ToClient::Synced { bytes, .. } | ToClient::Update { bytes, .. } = m {
            assert!(d.import(bytes).unwrap().pending.is_none());
        }
    }
    let all = d.export_json_updates(&Default::default(), &d.oplog_vv());
    serde_json::to_string(&all.unwrap()).unwrap()
}

#[tokio::test]
async fn a_registry_reaches_another_orgs_people_without_the_orgs_own() {
    use drive_files::projects;
    const TOKEN: &str = "7b0c5b0e-6f0e-4c3a-9f5e-1d2c3b4a5968";
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path()).await;
    let church = drive_files::space_doc("church");
    let project = rooms
        .edit(&church, "t", |d| {
            let p = projects::add_project(d, "Sunday", "Event").unwrap();
            projects::share_with_org(d, &p, "band", true).unwrap();
            projects::add_share(d, TOKEN, &p, &[], "Pastor").unwrap();
            p
        })
        .await
        .unwrap();
    let mut carol = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
    let mut pastor = Client::connect(&rooms, "pastor", &["church"], drive_proto::VERSION).await;
    let join = |id: &str| ToNode::Join {
        doc: id.into(),
        version_vector: Vec::new(),
    };
    pastor.send(join(&church));
    let whole = told(&[pastor.next().await.unwrap()]);
    assert!(whole.contains(TOKEN) && whole.contains("Sunday"));
    carol.send(join(&church));
    let mut heard = vec![carol.next().await.unwrap()];
    assert!(!told(&heard).contains(TOKEN) && told(&heard).contains("Sunday"));

    // What changes later reaches them too: from the node, and from one of
    // the org's own.
    let second = TOKEN.replace('7', "8");
    rooms
        .edit(&church, "t", |d| {
            projects::remove_share(d, TOKEN).unwrap();
            projects::add_share(d, &second, &project, &[], "Pastor").unwrap();
            projects::rename_project(d, &project, "Monday").unwrap();
        })
        .await
        .unwrap();
    heard.push(carol.next().await.unwrap());
    let theirs = loro::LoroDoc::new();
    let now = rooms
        .read(&church, |d| d.export(loro::ExportMode::Snapshot).unwrap())
        .await;
    theirs.import(&now).unwrap();
    projects::rename_project(&theirs, &project, "Tuesday").unwrap();
    projects::add_share(&theirs, &TOKEN.replace('7', "9"), &project, &[], "Pastor").unwrap();
    theirs.commit();
    pastor.send(ToNode::Update {
        doc: church.clone(),
        bytes: theirs.export(loro::ExportMode::all_updates()).unwrap(),
    });
    heard.push(carol.next().await.unwrap());
    let all = heard
        .iter()
        .map(|m| told(std::slice::from_ref(m)))
        .collect::<String>();
    assert!(all.contains("Monday") && all.contains("Tuesday"));
    assert!(!all.contains("Pastor") && !all.contains(&TOKEN[1..]));

    // They still change nothing in it.
    carol.send(ToNode::Update {
        doc: church.clone(),
        bytes: theirs.export(loro::ExportMode::all_updates()).unwrap(),
    });
    assert!(matches!(carol.next().await, Some(ToClient::Error { .. })));
}
mod registry_views {
    use super::*;
    use drive_files::projects;
    use loro::{ExportMode, LoroDoc};

    const TOKEN: &str = "7b0c5b0e-6f0e-4c3a-9f5e-1d2c3b4a5968";

    async fn lent(rooms: &Arc<Rooms>) -> (String, String) {
        let church = drive_files::space_doc("church");
        let p = rooms
            .edit(&church, "t", |d| {
                let p = projects::add_project(d, "Sunday", "Event").unwrap();
                projects::share_with_org(d, &p, "band", true).unwrap();
                projects::add_share(d, TOKEN, &p, &[], "Pastor").unwrap();
                p
            })
            .await
            .unwrap();
        (church, p)
    }

    fn take(d: &LoroDoc, m: ToClient) {
        if let ToClient::Synced { bytes, .. } | ToClient::Update { bytes, .. } = m {
            d.import(&bytes).unwrap();
        }
    }

    #[tokio::test]
    async fn somebody_outside_who_becomes_a_member_gets_the_links() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, p) = lent(&rooms).await;
        let mine = LoroDoc::new();
        let mut c = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
        c.send(ToNode::Join {
            doc: church.clone(),
            version_vector: Vec::new(),
        });
        take(&mine, c.next().await.unwrap());
        assert_eq!(projects::shares(&mine, &p).len(), 0);
        // Now of both orgs, on the same device, with the copy it kept.
        let mut c =
            Client::connect(&rooms, "carol2", &["band", "church"], drive_proto::VERSION).await;
        c.send(ToNode::Join {
            doc: church.clone(),
            version_vector: mine.oplog_vv().encode(),
        });
        let mine = LoroDoc::new();
        take(&mine, c.next().await.unwrap());
        assert_eq!(
            projects::shares(&mine, &p).len(),
            1,
            "the link is not on their device"
        );
    }

    #[tokio::test]
    async fn a_copy_from_outside_does_not_blank_an_older_registry() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, p) = lent(&rooms).await;
        let mut c = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
        c.send(ToNode::Join {
            doc: church.clone(),
            version_vector: Vec::new(),
        });
        let outside = LoroDoc::new();
        take(&outside, c.next().await.unwrap());
        assert!(outside.oplog_vv().contains_key(&drive_proto::OUTSIDE));
        let whole = rooms
            .read(&church, |d| d.export(ExportMode::all_updates()).unwrap())
            .await;
        let backup = tempfile::tempdir().unwrap();
        let restored = super::rooms(backup.path()).await;
        restored
            .edit(&church, "t", |d| {
                projects::add_project(d, "Earlier", "Event").unwrap()
            })
            .await
            .unwrap();
        let mut member = Client::connect(&restored, "one", &["church"], drive_proto::VERSION).await;
        member.join(&church).await;
        member.send(ToNode::Update {
            doc: church.clone(),
            bytes: outside.export(ExportMode::all_updates()).unwrap(),
        });
        assert!(matches!(member.next().await, Some(ToClient::Error { .. })));
        let mut second = Client::connect(&restored, "two", &["church"], drive_proto::VERSION).await;
        second.join(&church).await;
        second.send(ToNode::Update {
            doc: church.clone(),
            bytes: whole,
        });
        let result = LoroDoc::new();
        take(&result, member.next().await.unwrap());
        assert_eq!(projects::shares(&result, &p).len(), 1);
        restored
            .read(&church, |d| {
                assert!(!d.oplog_vv().contains_key(&drive_proto::OUTSIDE));
                assert_eq!(projects::projects(d).len(), 2);
                assert_eq!(projects::shares(d, &p).len(), 1);
            })
            .await;
    }

    #[tokio::test]
    async fn project_and_location_names_follow_the_viewer() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, p) = lent(&rooms).await;
        rooms
            .edit(&church, "writer", |d| {
                let other = projects::add_project(d, "Elsewhere", "Event").unwrap();
                projects::share_with_org(d, &other, "other", true).unwrap();
                projects::add_part(d, &p, "Clips", "one", "allowed").unwrap();
                for id in ["one", "two"] {
                    let m = d.get_map("locations").ensure_mergeable_map(id).unwrap();
                    m.insert("id", id).unwrap();
                    m.insert("name", if id == "one" { "Visible" } else { "Elsewhere" })
                        .unwrap();
                    m.insert("path", "LocalRoot").unwrap();
                }
                d.get_map("devices").insert("device", "Personal").unwrap();
            })
            .await
            .unwrap();
        for (org, yes, no) in [
            ("band", "Visible", "Elsewhere"),
            ("other", "Elsewhere", "Visible"),
        ] {
            let mut c = Client::connect(&rooms, org, &[org], drive_proto::VERSION).await;
            c.send(ToNode::Join {
                doc: church.clone(),
                version_vector: vec![],
            });
            let body = told(&[c.next().await.unwrap()]);
            assert!(body.contains(yes));
            for word in [no, "LocalRoot", "Personal", TOKEN, "writer"] {
                assert!(!body.contains(word));
            }
        }
    }

    #[tokio::test]
    async fn a_project_no_longer_shared_ends_what_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, p) = lent(&rooms).await;
        let p2 = Principal {
            who: "carol".into(),
            orgs: vec!["band".into()],
            all: false,
        };
        rooms.auth.remember("tc", p2).await;
        let (send, rx) = mpsc::unbounded_channel();
        let (out, mut recv) = mpsc::unbounded_channel();
        tokio::spawn(session(
            rooms.clone(),
            Incoming(rx),
            out,
            false,
            Duration::from_millis(50),
        ));
        send.send(ToNode::Hello {
            version: drive_proto::VERSION,
            name: "c".into(),
            token: Some("tc".into()),
        })
        .unwrap();
        send.send(ToNode::Join {
            doc: church.clone(),
            version_vector: Vec::new(),
        })
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        rooms
            .edit(&church, "t", |d| {
                projects::share_with_org(d, &p, "band", false).unwrap()
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        rooms
            .edit(&church, "t", |d| {
                projects::rename_project(d, &p, "AfterTheEnd").unwrap()
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut ended = false;
        while let Ok(m) = recv.try_recv() {
            if let ToClient::Error { message } = &m {
                ended |= message == "access changed: reconnect";
            }
            assert!(!told(&[m]).contains("AfterTheEnd"));
        }
        assert!(ended);
    }

    #[tokio::test]
    async fn who_wrote_the_orgs_own_is_not_said() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, p) = lent(&rooms).await;
        rooms
            .edit(&church, "Quiet Member", |d| {
                projects::add_share(d, &TOKEN.replace('7', "8"), &p, &[], "Pastor").unwrap();
            })
            .await
            .unwrap();
        let mut c = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
        c.send(ToNode::Join {
            doc: church.clone(),
            version_vector: Vec::new(),
        });
        assert!(!told(&[c.next().await.unwrap()]).contains("Quiet Member"));
    }

    #[tokio::test]
    async fn an_outsiders_presence_and_leaving_stay_outside() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, _) = lent(&rooms).await;
        let mut c = Client::connect(&rooms, "carol", &["band"], drive_proto::VERSION).await;
        let mut m = Client::connect(&rooms, "pastor", &["church"], drive_proto::VERSION).await;
        c.join(&church).await;
        m.join(&church).await;
        m.send(ToNode::Presence {
            doc: church.clone(),
            json: "{\"at\":\"private\"}".into(),
        });
        assert!(c.next().await.is_none(), "a member's presence reached them");
        c.send(ToNode::Leave {
            doc: church.clone(),
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        rooms
            .edit(&church, "t", |d| {
                projects::add_project(d, "Later", "x").unwrap()
            })
            .await
            .unwrap();
        let m = c.next().await;
        assert!(m.is_none(), "still told after leaving: {m:?}");
    }
}

mod subscriptions {
    use super::*;
    use drive_files::projects;
    use loro::LoroDoc;

    fn synced(m: Option<ToClient>) -> Option<(Vec<u8>, Vec<u8>)> {
        match m {
            Some(ToClient::Synced {
                bytes,
                version_vector,
                ..
            }) => Some((bytes, version_vector)),
            _ => None,
        }
    }

    async fn many(rooms: &Arc<Rooms>) -> (String, Vec<String>) {
        let church = drive_files::space_doc("church");
        let ps = rooms
            .edit(&church, "t", |d| {
                (0..12)
                    .map(|i| {
                        let p = projects::add_project(d, &format!("P{i}"), "Event").unwrap();
                        projects::share_with_org(d, &p, "band", true).unwrap();
                        for j in 0..6 {
                            projects::add_part(d, &p, "Same", &format!("l{j}"), &format!("x{j}"))
                                .unwrap();
                        }
                        p
                    })
                    .collect()
            })
            .await
            .unwrap();
        (church, ps)
    }

    #[tokio::test]
    async fn an_unchanged_view_is_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, _) = many(&rooms).await;
        let mut c = Client::connect(&rooms, "c", &["band"], drive_proto::VERSION).await;
        c.join(&church).await;
        for _ in 0..20 {
            rooms.follow(&church).await;
        }
        // Something of the org's own changes: not theirs to hear of.
        rooms
            .edit(&church, "t", |d| {
                projects::add_project(d, "Own", "x").unwrap()
            })
            .await
            .unwrap();
        assert!(
            c.next().await.is_none(),
            "sent again though nothing changed"
        );
    }

    #[tokio::test]
    async fn one_of_several_no_longer_shared_goes_and_the_rest_stays() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, ps) = many(&rooms).await;
        let mut c = Client::connect(&rooms, "c", &["band"], drive_proto::VERSION).await;
        c.join(&church).await;
        rooms
            .edit(&church, "t", |d| {
                projects::share_with_org(d, &ps[3], "band", false).unwrap()
            })
            .await
            .unwrap();
        let (bytes, _) = synced(c.next().await).unwrap();
        let v = LoroDoc::new();
        v.import(&bytes).unwrap();
        let ids: Vec<String> = projects::projects(&v).into_iter().map(|p| p.id).collect();
        assert!(ids.len() == 11 && !ids.contains(&ps[3]));
    }

    /// What tells an app that a file can be had now: its computer is on.
    #[tokio::test]
    async fn a_shared_files_computer_is_known_to_be_on() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, p) = {
            let (c, ps) = many(&rooms).await;
            (c, ps[0].clone())
        };
        rooms
            .edit(&church, "t", |d| {
                let m = d.get_map("locations").ensure_mergeable_map("l0").unwrap();
                m.insert("id", "l0").unwrap();
                m.insert("name", "Files").unwrap();
                m.insert("device", "pc").unwrap();
            })
            .await
            .unwrap();
        let _ = p;
        let mut agent = Client::connect(&rooms, "pc", &["church"], drive_proto::VERSION).await;
        agent.join(&church).await;
        agent.send(ToNode::Agent {
            space: "church".into(),
            device: "pc".into(),
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut c = Client::connect(&rooms, "c", &["band"], drive_proto::VERSION).await;
        c.send(ToNode::Join {
            doc: church.clone(),
            version_vector: vec![],
        });
        let v = LoroDoc::new();
        v.import(&synced(c.next().await).unwrap().0).unwrap();
        let l = &drive_files::space::locations(&v)[0];
        assert!(l.device.is_empty());
        assert!(drive_files::space::location_online(&v, l, &[]));
        drop(agent);
        tokio::time::timeout(Duration::from_secs(3), async {
            while !rooms.agents_online("church").await.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        rooms.follow(&church).await;
        let offline = LoroDoc::new();
        offline.import(&synced(c.next().await).unwrap().0).unwrap();
        assert!(!drive_files::space::location_online(&offline, l, &[]));
    }

    #[tokio::test]
    async fn two_apps_of_one_person_and_a_rejoin() {
        let dir = tempfile::tempdir().unwrap();
        let rooms = rooms(dir.path()).await;
        let (church, ps) = many(&rooms).await;
        let mut a = Client::connect(&rooms, "a", &["band"], drive_proto::VERSION).await;
        let mut b = Client::connect(&rooms, "b", &["band"], drive_proto::VERSION).await;
        a.join(&church).await;
        b.join(&church).await;
        // Asked again on the same connection (the app does): answered again.
        a.join(&church).await;
        a.send(ToNode::Leave {
            doc: church.clone(),
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        rooms
            .edit(&church, "t", |d| {
                projects::rename_project(d, &ps[0], "New").unwrap()
            })
            .await
            .unwrap();
        assert!(synced(b.next().await).is_some());
        assert!(a.next().await.is_none());
    }
}
