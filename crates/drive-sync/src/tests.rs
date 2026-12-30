//! Peers in one process, linked over channels: what every transport
//! carries, without one.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use drive_proto::{DocId, ToClient, ToNode};
use loro::{ExportMode, LoroDoc};
use tokio::sync::mpsc;

use crate::{Access, BoxFuture, Hello, MemStore, Rooms, Store, Titled, Unreadable, link, serve};

use crate::frames::Rx;

fn rooms() -> Arc<Rooms> {
    Arc::new(Rooms::new(Arc::new(MemStore::default())))
}

fn all() -> Access {
    Arc::new(|_, _| true)
}

/// A window on `rooms`: the client side of [`serve`], by hand.
struct Window {
    to: mpsc::UnboundedSender<ToNode>,
    from: mpsc::UnboundedReceiver<ToClient>,
    doc: LoroDoc,
}

impl Window {
    async fn open(rooms: &Arc<Rooms>, id: &str) -> Window {
        let (to, rx) = mpsc::unbounded_channel();
        let (out, from) = mpsc::unbounded_channel();
        tokio::spawn(serve(rooms.clone(), Rx(rx), out, None, all()));
        let mut w = Window {
            to,
            from,
            doc: LoroDoc::new(),
        };
        w.send(ToNode::Hello {
            version: drive_proto::VERSION,
            name: "w".into(),
            token: None,
        });
        w.send(ToNode::Join {
            doc: id.into(),
            version_vector: w.doc.oplog_vv().encode(),
        });
        w.pump().await;
        w
    }

    fn send(&self, m: ToNode) {
        self.to.send(m).unwrap();
    }

    /// Take in what has arrived.
    async fn pump(&mut self) {
        tokio::time::sleep(Duration::from_millis(30)).await;
        while let Ok(m) = self.from.try_recv() {
            if let ToClient::Synced { bytes, .. } | ToClient::Update { bytes, .. } = m
                && !bytes.is_empty()
            {
                self.doc.import(&bytes).unwrap();
            }
        }
    }

    /// Set `key` in the document's map and send the edit.
    fn edit(&self, id: &str, key: &str, value: &str) {
        self.change(id, |doc| doc.get_map("m").insert(key, value).unwrap());
    }

    /// Name the document and send the edit.
    fn name(&self, id: &str, title: &str) {
        self.change(id, |doc| drive_spine::schema::set_title(doc, title));
    }

    fn change(&self, id: &str, f: impl FnOnce(&LoroDoc)) {
        let before = self.doc.oplog_vv();
        f(&self.doc);
        self.doc.commit();
        let bytes = self.doc.export(ExportMode::updates(&before)).unwrap();
        self.send(ToNode::Update {
            doc: id.into(),
            bytes,
        });
    }

    fn get(&self, key: &str) -> Option<String> {
        value(&self.doc, key)
    }
}

/// What `key` is in a document's map.
fn value(doc: &LoroDoc, key: &str) -> Option<String> {
    doc.get_map("m")
        .get(key)
        .and_then(|v| v.into_value().ok())
        .and_then(|v| v.into_string().ok())
        .map(|s| s.to_string())
}

/// A document with `key` set in its map.
fn doc_with(key: &str, value: &str) -> LoroDoc {
    let doc = LoroDoc::new();
    doc.get_map("m").insert(key, value).unwrap();
    doc.commit();
    doc
}

/// A store that can be out of reach: its disk is busy, or gone.
#[derive(Default)]
struct Flaky {
    docs: MemStore,
    out: AtomicBool,
}

impl Store for Flaky {
    fn load<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, String>> {
        if self.out.load(Ordering::Relaxed) {
            return Box::pin(async { Err("out of reach".to_string()) });
        }
        self.docs.load(id)
    }
    fn save<'a>(&'a self, id: &'a str, snapshot: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        self.docs.save(id, snapshot)
    }
    fn list(&self) -> BoxFuture<'_, Result<Vec<(DocId, u64)>, String>> {
        self.docs.list()
    }
}

/// Link `a` to `b` (as `a`'s client of `b`) over channels; aborting the
/// returned task ends the link.
fn connect(
    a: &Arc<Rooms>,
    a_name: &str,
    b: &Arc<Rooms>,
    b_name: &str,
) -> tokio::task::JoinHandle<()> {
    let (up, up_rx) = mpsc::unbounded_channel::<ToNode>();
    let (down, down_rx) = mpsc::unbounded_channel::<ToClient>();
    // Ending the link drops `up`: the serving side sees its input end,
    // as it would a dropped connection.
    tokio::spawn(serve(
        b.clone(),
        Rx(up_rx),
        down,
        Some(a_name.into()),
        all(),
    ));
    tokio::spawn(link(
        a.clone(),
        b_name.into(),
        Hello {
            name: a_name.into(),
            token: None,
        },
        Rx(down_rx),
        up,
    ))
}

async fn until(what: &str, mut f: impl AsyncFnMut() -> bool) {
    for _ in 0..100 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

#[tokio::test]
async fn two_devices_linked_see_each_others_edits_live() {
    let (a, b) = (rooms(), rooms());
    let id = "home/test:doc";
    let mut wa = Window::open(&a, id).await;
    let mut wb = Window::open(&b, id).await;
    let _l = connect(&a, "A", &b, "B");

    wa.edit(id, "k", "from a");
    until("b sees a's edit", async || {
        wb.pump().await;
        wb.get("k").as_deref() == Some("from a")
    })
    .await;
    wb.edit(id, "j", "from b");
    until("a sees b's edit", async || {
        wa.pump().await;
        wa.get("j").as_deref() == Some("from b")
    })
    .await;
}

#[tokio::test]
async fn edits_made_apart_converge_when_linked() {
    let (a, b) = (rooms(), rooms());
    let id = "home/test:apart";
    let mut wa = Window::open(&a, id).await;
    let mut wb = Window::open(&b, id).await;
    wa.edit(id, "a", "1");
    wb.edit(id, "b", "2");
    wa.pump().await;
    wb.pump().await;
    assert_eq!(wa.get("b"), None, "not linked yet");

    let link = connect(&a, "A", &b, "B");
    until("both have both", async || {
        wa.pump().await;
        wb.pump().await;
        wa.get("b").as_deref() == Some("2") && wb.get("a").as_deref() == Some("1")
    })
    .await;

    // Apart again, then back.
    link.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    wa.edit(id, "a", "3");
    wb.edit(id, "b", "4");
    wa.pump().await;
    wb.pump().await;
    assert_eq!(wa.get("b").as_deref(), Some("2"), "apart");
    let _l = connect(&a, "A", &b, "B");
    until("converged again", async || {
        wa.pump().await;
        wb.pump().await;
        wa.get("b").as_deref() == Some("4") && wb.get("a").as_deref() == Some("3")
    })
    .await;
}

#[tokio::test]
async fn devices_linked_both_ways_in_a_ring_settle() {
    // Three devices, each linked to the others both ways: an update must
    // reach everyone and then stop (no echo round for ever).
    let (a, b, c) = (rooms(), rooms(), rooms());
    let id = "home/test:ring";
    let mut wa = Window::open(&a, id).await;
    let mut wc = Window::open(&c, id).await;
    let _wb = Window::open(&b, id).await;
    let _links = [
        connect(&a, "A", &b, "B"),
        connect(&b, "B", &a, "A"),
        connect(&b, "B", &c, "C"),
        connect(&c, "C", &b, "B"),
        connect(&c, "C", &a, "A"),
        connect(&a, "A", &c, "C"),
    ];
    tokio::time::sleep(Duration::from_millis(100)).await;
    wa.pump().await;
    wc.pump().await;
    wa.edit(id, "k", "v");
    until("c sees it", async || {
        wc.pump().await;
        wc.get("k").as_deref() == Some("v")
    })
    .await;
    // Settled: nothing more arrives.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while wc.from.try_recv().is_ok() {}
    while wa.from.try_recv().is_ok() {}
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(wc.from.try_recv().is_err(), "c hears nothing more");
    assert!(wa.from.try_recv().is_err(), "a hears nothing more");
}

#[tokio::test]
async fn presence_crosses_a_link_and_goes_when_it_ends() {
    let (a, b) = (rooms(), rooms());
    let id = "home/test:here";
    let wa = Window::open(&a, id).await;
    let mut wb = Window::open(&b, id).await;
    let l = connect(&a, "A", &b, "B");
    tokio::time::sleep(Duration::from_millis(50)).await;
    wa.send(ToNode::Presence {
        doc: id.into(),
        json: "{\"at\":1}".into(),
    });
    let mut seen = None;
    until("b sees a's presence", async || {
        while let Ok(m) = wb.from.try_recv() {
            if let ToClient::Presence { json, .. } = m {
                seen = Some(json);
            }
        }
        seen.as_ref()
            .is_some_and(|j| j.as_deref() == Some("{\"at\":1}"))
    })
    .await;
    l.abort();
    until("a's presence goes from b", async || {
        while let Ok(m) = wb.from.try_recv() {
            if let ToClient::Presence { json, .. } = m {
                seen = Some(json);
            }
        }
        seen == Some(None)
    })
    .await;
}

#[tokio::test]
async fn a_peer_refused_a_document_gets_nothing_of_it() {
    let a = rooms();
    a.edit("home/test:secret", "me", |d| {
        d.get_map("m").insert("k", "v").unwrap();
    })
    .await
    .unwrap();
    let (to, rx) = mpsc::unbounded_channel();
    let (out, mut from) = mpsc::unbounded_channel();
    let only_mine: Access = Arc::new(|id, _| id.starts_with("mine/"));
    tokio::spawn(serve(a.clone(), Rx(rx), out, Some("X".into()), only_mine));
    to.send(ToNode::Hello {
        version: drive_proto::VERSION,
        name: "x".into(),
        token: None,
    })
    .unwrap();
    to.send(ToNode::Join {
        doc: "home/test:secret".into(),
        version_vector: LoroDoc::new().oplog_vv().encode(),
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut got = Vec::new();
    while let Ok(m) = from.try_recv() {
        got.push(m);
    }
    assert!(matches!(got[0], ToClient::Welcome { .. }));
    assert!(
        matches!(&got[1], ToClient::Error { message } if message.contains("not allowed")),
        "{got:?}"
    );
    assert_eq!(got.len(), 2);
}

/// A document the store could not read opened as an empty room, and the
/// next flush wrote that over what is stored. Now the join is refused, what
/// is stored stays, and the peer is in once it can be read.
#[tokio::test]
async fn a_document_that_cannot_be_read_is_refused_until_it_can() {
    let id = "home/test:kept";
    let store = Arc::new(Flaky::default());
    let kept = doc_with("theirs", "kept")
        .export(ExportMode::Snapshot)
        .unwrap();
    store.save(id, kept.clone()).await.unwrap();
    store.out.store(true, Ordering::Relaxed);
    let r = Rooms::new(store.clone());
    let peer = r.new_peer(None);
    let (out, mut got) = mpsc::unbounded_channel();
    let mine = doc_with("mine", "made here");
    let bytes = mine.export(ExportMode::all_updates()).unwrap();

    r.join(peer, &out, id, &mine.oplog_vv().encode()).await;
    assert!(!r.update(peer, Some(&out), id, &bytes).await);
    for _ in 0..2 {
        let m = got.try_recv().unwrap();
        assert!(
            matches!(&m, ToClient::Error { message } if message.contains(id)),
            "{m:?}"
        );
    }
    let edited = r.edit(id, "me", |d| d.get_map("m").insert("k", "v").unwrap());
    assert_eq!(edited.await, Err(Unreadable(id.to_string())));
    assert!(!r.knows(id, &mine.oplog_vv().encode()).await);
    assert_eq!(r.loaded().await, 0);
    r.flush_now().await;
    store.out.store(false, Ordering::Relaxed);
    assert_eq!(store.load(id).await.unwrap(), Some(kept));

    r.rejoin(Duration::ZERO).await;
    let m = got.try_recv().unwrap();
    let ToClient::Synced { bytes: theirs, .. } = m else {
        panic!("not joined: {m:?}");
    };
    mine.import(&theirs).unwrap();
    assert_eq!(value(&mine, "theirs").as_deref(), Some("kept"));
    assert!(r.update(peer, Some(&out), id, &bytes).await);
    assert_eq!(r.peers_in(id).await, 1);
}

/// A peer that closed the document, or is gone, does not get in later.
#[tokio::test]
async fn a_refused_join_ends_with_its_peer() {
    let id = "home/test:left";
    let store = Arc::new(Flaky::default());
    store.out.store(true, Ordering::Relaxed);
    let r = Rooms::new(store.clone());
    let (left, gone) = (r.new_peer(None), r.new_peer(None));
    let (out, mut got) = mpsc::unbounded_channel();
    r.join(left, &out, id, &[]).await;
    r.leave(left, "w", id).await;
    let (closed, _) = mpsc::unbounded_channel();
    r.join(gone, &closed, id, &[]).await;
    store.out.store(false, Ordering::Relaxed);
    r.rejoin(Duration::ZERO).await;
    assert!(matches!(got.try_recv(), Ok(ToClient::Error { .. })));
    assert!(got.try_recv().is_err());
    assert_eq!(r.peers_in(id).await, 0);
}

#[tokio::test]
async fn a_snapshot_that_does_not_import_is_never_saved_over() {
    let id = "home/test:broken";
    let store = Arc::new(MemStore::default());
    store.save(id, b"not a snapshot".to_vec()).await.unwrap();
    let r = Rooms::new(store.clone());
    let set = |d: &LoroDoc| d.get_map("m").insert("k", "v").unwrap();
    assert!(r.edit(id, "me", set).await.is_err());
    assert_eq!(r.read(id, |d| value(d, "k")).await, None);
    assert_eq!(r.peek(id, |d| value(d, "k")).await, None);
    assert_eq!(r.inspect(id, |d| value(d, "k")).await, None);
    r.flush_now().await;
    let stored = store.load(id).await.unwrap();
    assert_eq!(stored.as_deref(), Some(b"not a snapshot".as_slice()));
    // One with no bytes at all has nothing in it to lose.
    store.save(id, Vec::new()).await.unwrap();
    r.edit(id, "me", set).await.unwrap();
    assert_eq!(r.read(id, |d| value(d, "k")).await.as_deref(), Some("v"));
}

/// The first milestone: two devices in one process, each with its own
/// rooms, over iroh (direct addresses, no relay), no node anywhere.
#[cfg(feature = "iroh")]
#[tokio::test(flavor = "multi_thread")]
async fn two_devices_sync_over_iroh_with_no_node() {
    use crate::net::{Net, Options, SecretKey, Settings};

    let local = Settings {
        relay: None,
        local_only: true,
    };
    let start = async |rooms: &Arc<Rooms>, name: &str| {
        Net::start(
            rooms.clone(),
            Options {
                key: SecretKey::generate(),
                settings: local.clone(),
                mdns: false,
                allow: Arc::new(|_| true),
                door: None,
                access: all(),
                hello: Hello {
                    name: name.into(),
                    token: None,
                },
                protocols: Vec::new(),
            },
        )
        .await
        .unwrap()
    };
    let (a, b) = (rooms(), rooms());
    let id = "home/test:iroh";
    let mut wa = Window::open(&a, id).await;
    let mut wb = Window::open(&b, id).await;
    wa.edit(id, "before", "made apart");
    let (na, nb) = (start(&a, "A").await, start(&b, "B").await);
    na.dial(nb.addr());

    until("b has what a made before they met", async || {
        wb.pump().await;
        wb.get("before").as_deref() == Some("made apart")
    })
    .await;
    wb.edit(id, "live", "from b");
    until("a sees b's edit live", async || {
        wa.pump().await;
        wa.get("live").as_deref() == Some("from b")
    })
    .await;
    assert_eq!(nb.connected(), vec![na.id()]);
    na.shutdown().await;
    nb.shutdown().await;
}

/// A device `allow` does not let in gets nothing.
#[cfg(feature = "iroh")]
#[tokio::test(flavor = "multi_thread")]
async fn a_device_not_allowed_is_refused() {
    use crate::net::{Net, Options, SecretKey, Settings};

    let local = Settings {
        relay: None,
        local_only: true,
    };
    let (a, b) = (rooms(), rooms());
    let id = "home/test:closed";
    b.edit(id, "me", |d| {
        d.get_map("m").insert("k", "secret").unwrap();
    })
    .await
    .unwrap();
    let mut wa = Window::open(&a, id).await;
    let opts = |allow: crate::net::Allow| Options {
        key: SecretKey::generate(),
        settings: local.clone(),
        mdns: false,
        allow,
        door: None,
        access: all(),
        hello: Hello::default(),
        protocols: Vec::new(),
    };
    let na = Net::start(a.clone(), opts(Arc::new(|_| true)))
        .await
        .unwrap();
    let nb = Net::start(b.clone(), opts(Arc::new(|_| false)))
        .await
        .unwrap();
    na.dial(nb.addr());
    tokio::time::sleep(Duration::from_millis(800)).await;
    wa.pump().await;
    assert_eq!(wa.get("k"), None);
    assert!(nb.connected().is_empty());
    na.shutdown().await;
    nb.shutdown().await;
}

#[cfg(feature = "iroh")]
mod another_protocol {
    use super::*;

    /// Another protocol beside documents: an echo, behind the same door.
    #[derive(Debug)]
    struct Echo;

    impl iroh::protocol::ProtocolHandler for Echo {
        async fn accept(
            &self,
            conn: iroh::endpoint::Connection,
        ) -> Result<(), iroh::protocol::AcceptError> {
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let got = recv.read_to_end(1024).await.unwrap_or_default();
                let _ = send.write_all(&got).await;
                let _ = send.finish();
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn another_protocol_is_spoken_behind_the_same_door() {
        use crate::net::{Net, Options, SecretKey, Settings};
        const ECHO: &[u8] = b"test/echo/1";
        let local = Settings {
            relay: None,
            local_only: true,
        };
        let allowed = SecretKey::generate();
        let allowed_id = allowed.public();
        let opts = Options {
            key: SecretKey::generate(),
            settings: local.clone(),
            mdns: false,
            allow: Arc::new(move |id| *id == allowed_id),
            door: None,
            access: all(),
            hello: Hello::default(),
            protocols: vec![(
                ECHO.to_vec(),
                Box::new(Echo) as Box<dyn iroh::protocol::DynProtocolHandler>,
            )],
        };
        let net = Net::start(rooms(), opts).await.unwrap();
        let ask = async |key: SecretKey| -> Result<Vec<u8>, String> {
            let ep = drive_net::endpoint(key, &local, vec![]).await?;
            let conn = ep
                .connect(net.addr(), ECHO)
                .await
                .map_err(|e| e.to_string())?;
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
            send.write_all(b"hello").await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            recv.read_to_end(1024).await.map_err(|e| e.to_string())
        };
        assert_eq!(ask(allowed).await.unwrap(), b"hello");
        assert!(
            ask(SecretKey::generate()).await.is_err(),
            "refused at the door"
        );
        net.shutdown().await;
    }
}

/// What a window that subscribed to a listing hears next, within a while.
async fn next_listing(from: &mut mpsc::UnboundedReceiver<ToClient>) -> ToClient {
    loop {
        let m = tokio::time::timeout(Duration::from_secs(2), from.recv())
            .await
            .expect("a listing in time")
            .expect("the connection is open");
        if matches!(m, ToClient::Docs { .. } | ToClient::Listed { .. }) {
            return m;
        }
    }
}

/// An app as its own peer: a window's live listing hears documents
/// appear, change and go under its prefix, and nothing outside it or
/// that it may not have, until it unsubscribes (drive#159).
#[tokio::test]
async fn a_live_listing_hears_what_changes_under_its_prefix() {
    let r = rooms();
    let (to, rx) = mpsc::unbounded_channel();
    let (out, mut from) = mpsc::unbounded_channel();
    let access: Access = Arc::new(|id, _| !id.contains("secret"));
    tokio::spawn(serve(r.clone(), Rx(rx), out, None, access));
    to.send(ToNode::Hello {
        version: drive_proto::VERSION,
        name: "w".into(),
        token: None,
    })
    .unwrap();
    let ToClient::Welcome { .. } = from.recv().await.unwrap() else {
        panic!("welcome first");
    };
    let mine = Window::open(&r, "home/studio:a").await;
    to.send(ToNode::ListSubscribe {
        prefix: "home/studio:".into(),
    })
    .unwrap();
    let ToClient::Docs { docs, .. } = next_listing(&mut from).await else {
        panic!("the listing first");
    };
    assert_eq!(docs.len(), 1);
    assert_eq!((docs[0].id.as_str(), docs[0].peers), ("home/studio:a", 1));

    // A document made under the prefix is heard; one outside it, or one
    // this connection may not have, is not.
    let _outside = Window::open(&r, "home/canvas:b").await;
    let _secret = Window::open(&r, "home/studio:secret").await;
    let _new = Window::open(&r, "home/studio:c").await;
    let mut heard = Vec::new();
    while let Ok(m) =
        tokio::time::timeout(Duration::from_millis(200), next_listing(&mut from)).await
    {
        heard.push(m);
    }
    assert!(!heard.is_empty());
    for m in &heard {
        let ToClient::Listed {
            prefix,
            docs,
            removed,
        } = m
        else {
            panic!("only deltas: {m:?}");
        };
        assert_eq!(prefix, "home/studio:");
        assert!(removed.is_empty());
        assert!(docs.iter().all(|d| d.id == "home/studio:c"), "{docs:?}");
    }

    // Closing it changes who has it open; once evicted it is gone.
    drop(_new);
    tokio::time::sleep(Duration::from_millis(50)).await;
    r.evict_idle(Duration::ZERO).await;
    let mut gone = false;
    while let Ok(m) =
        tokio::time::timeout(Duration::from_millis(200), next_listing(&mut from)).await
    {
        if let ToClient::Listed { removed, .. } = m {
            gone |= removed == ["home/studio:c"];
        }
    }
    assert!(
        gone,
        "an unsaved document nobody has open is no longer listed"
    );

    // Unsubscribed: nothing more.
    to.send(ToNode::ListUnsubscribe {
        prefix: "home/studio:".into(),
    })
    .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _later = Window::open(&r, "home/studio:d").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), next_listing(&mut from))
            .await
            .is_err()
    );
    drop(mine);
}

/// A store that keeps which documents were loaded, in order.
#[derive(Default)]
struct Watched {
    docs: MemStore,
    loads: std::sync::Mutex<Vec<String>>,
}

impl Watched {
    fn loaded(&self, id: &str) -> usize {
        let loads = self.loads.lock().unwrap();
        loads.iter().filter(|l| *l == id).count()
    }
}

impl Store for Watched {
    fn load<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<Option<Vec<u8>>, String>> {
        self.loads.lock().unwrap().push(id.to_string());
        self.docs.load(id)
    }
    fn save<'a>(&'a self, id: &'a str, snapshot: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        self.docs.save(id, snapshot)
    }
    fn list(&self) -> BoxFuture<'_, Result<Vec<(String, u64)>, String>> {
        self.docs.list()
    }
}

/// A connection that lists `home/meals:` and wants the titles.
struct Lister {
    to: mpsc::UnboundedSender<ToNode>,
    from: mpsc::UnboundedReceiver<ToClient>,
}

impl Lister {
    fn open(rooms: &Arc<Rooms>, access: Access) -> Lister {
        let (to, rx) = mpsc::unbounded_channel();
        let (out, from) = mpsc::unbounded_channel();
        tokio::spawn(serve(rooms.clone(), Rx(rx), out, None, access));
        let prefix = String::from("home/meals:");
        for m in [
            ToNode::Hello {
                version: drive_proto::VERSION,
                name: "l".into(),
                token: None,
            },
            ToNode::ListSubscribe {
                prefix: prefix.clone(),
            },
            ToNode::Titles { prefix },
        ] {
            to.send(m).unwrap();
        }
        Lister { to, from }
    }

    /// The titles it is told until it is quiet, in order.
    async fn told(&mut self) -> Titled {
        let mut told = Vec::new();
        let quiet = Duration::from_millis(200);
        while let Ok(Some(m)) = tokio::time::timeout(quiet, self.from.recv()).await {
            if let ToClient::Titles { prefix, titles } = m {
                assert_eq!(prefix, "home/meals:");
                told.extend(titles);
            }
        }
        told
    }
}

fn titled(id: &str, title: &str) -> Titled {
    vec![(id.into(), title.into())]
}

/// What listed documents are called (drive#277): one nobody has open is
/// read for it once, however many ask; a new name is said to whoever
/// asked; and one a connection may not have is never read for it, nor its
/// name said.
#[tokio::test]
async fn titles_are_read_once_and_said_as_they_change() {
    const PLAN: &str = "home/meals:plan";
    const SECRET: &str = "home/meals:secret";
    let store = Arc::new(Watched::default());
    for (id, title) in [(PLAN, "This week"), (SECRET, "A surprise")] {
        let doc = LoroDoc::new();
        drive_spine::schema::set_title(&doc, title);
        doc.commit();
        let snapshot = doc.export(ExportMode::Snapshot).unwrap();
        store.docs.save(id, snapshot).await.unwrap();
    }
    let r = Arc::new(Rooms::new(store.clone()));
    let most: Access = Arc::new(|id, _| !id.contains("secret"));

    let mut first = Lister::open(&r, most.clone());
    assert_eq!(first.told().await, titled(PLAN, "This week"));
    let mut second = Lister::open(&r, most);
    assert_eq!(second.told().await, titled(PLAN, "This week"));
    assert_eq!(store.loaded(PLAN), 1, "read once for both");
    assert_eq!(store.loaded(SECRET), 0, "nobody who may see it asked");
    assert_eq!(r.loaded().await, 0, "no room was opened to read it");

    // Renamed while the lists are open.
    for (id, title) in [(PLAN, "Next week"), (SECRET, "Still a surprise")] {
        let window = Window::open(&r, id).await;
        window.name(id, title);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    r.flush_now().await;
    assert_eq!(first.told().await, titled(PLAN, "Next week"));
    assert_eq!(second.told().await, titled(PLAN, "Next week"));

    // One that stopped listing hears no more names.
    second
        .to
        .send(ToNode::ListUnsubscribe {
            prefix: "home/meals:".into(),
        })
        .unwrap();
    assert!(second.told().await.is_empty());
    let window = Window::open(&r, PLAN).await;
    window.name(PLAN, "");
    tokio::time::sleep(Duration::from_millis(50)).await;
    r.flush_now().await;
    assert_eq!(first.told().await, titled(PLAN, ""), "it has no name now");
    assert!(second.told().await.is_empty());
}

/// A document that cannot be read for a while is not taken for one without
/// a name.
#[tokio::test]
async fn a_title_that_cannot_be_read_now_is_read_later() {
    const PLAN: &str = "home/meals:plan";
    let store = Arc::new(Flaky::default());
    let doc = LoroDoc::new();
    drive_spine::schema::set_title(&doc, "This week");
    doc.commit();
    let snapshot = doc.export(ExportMode::Snapshot).unwrap();
    store.docs.save(PLAN, snapshot).await.unwrap();
    let r = Arc::new(Rooms::new(store.clone()));

    store.out.store(true, Ordering::Relaxed);
    assert!(Lister::open(&r, all()).told().await.is_empty());
    store.out.store(false, Ordering::Relaxed);
    let told = Lister::open(&r, all()).told().await;
    assert_eq!(told, titled(PLAN, "This week"));
}

#[tokio::test]
async fn registry_first_join_and_returning_peer_exchange_history() {
    let r = rooms();
    let id = "fixture/drive:space";
    let base = doc_with("base", "shared");
    let common = base.oplog_vv();
    let offline = base.fork();
    offline.get_map("m").insert("local", "unsent").unwrap();
    base.get_map("m").insert("remote", "later").unwrap();
    let peer = r.new_peer(None);
    assert!(
        r.update(
            peer,
            None,
            id,
            &base.export(ExportMode::all_updates()).unwrap()
        )
        .await
    );
    let (out, mut rx) = mpsc::unbounded_channel();
    let empty = LoroDoc::new();
    r.join(peer, &out, id, &empty.oplog_vv().encode()).await;
    let ToClient::Synced { bytes, .. } = rx.recv().await.unwrap() else {
        panic!()
    };
    assert_eq!(
        LoroDoc::decode_import_blob_meta(&bytes, true).unwrap().mode,
        loro::EncodedBlobMode::Snapshot
    );
    empty.import(&bytes).unwrap();
    assert_eq!(empty.get_deep_value(), base.get_deep_value());
    assert_eq!(empty.oplog_vv(), base.oplog_vv());
    assert!(empty.shallow_since_frontiers().is_empty());
    let back = r.new_peer(None);
    r.join(back, &out, id, &offline.oplog_vv().encode()).await;
    let ToClient::Synced { bytes, .. } = rx.recv().await.unwrap() else {
        panic!()
    };
    assert_eq!(
        LoroDoc::decode_import_blob_meta(&bytes, true).unwrap().mode,
        loro::EncodedBlobMode::Updates
    );
    offline.import(&bytes).unwrap();
    empty
        .import(&offline.export(ExportMode::updates(&common)).unwrap())
        .unwrap();
    assert_eq!(empty.get_deep_value(), offline.get_deep_value());
    assert_eq!(value(&empty, "local").as_deref(), Some("unsent"));
    assert_eq!(value(&empty, "remote").as_deref(), Some("later"));
}
