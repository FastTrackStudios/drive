//! Three Drives in one process, no node anywhere: each a server's rooms
//! shared on its own endpoint behind the device door, over iroh (direct
//! addresses only), against a stand-in issuer.

use std::sync::Arc;
use std::time::Duration;

use drive_files::space;
use drive_node::auth::device::Verifier;
use drive_node::auth::device::stand_in::StandIn;
use drive_sync::net::{Net, Slot};
use drive_sync::{MemStore, Rooms};
use drive_transfer::{Provider, Settings};
use loro::LoroDoc;
use tokio::sync::mpsc;

use crate::vouch::{Door, Gate};

const SPACE: &str = "church";
const NOTES: &str = "church/test:notes";
const REGISTRY: &str = "church/drive:space";

/// One Drive: its rooms (as its server keeps them), its door, endpoint
/// and Net. `_open` holds the documents open, as its agent does.
struct Drive {
    _dir: tempfile::TempDir,
    rooms: Arc<Rooms>,
    p: Provider,
    net: Net,
    _open: Vec<mpsc::UnboundedReceiver<drive_sync::ToClient>>,
}

impl Drive {
    async fn new(issuer: &StandIn, sub: &str, orgs: &[&str]) -> Drive {
        let dir = tempfile::tempdir().unwrap();
        let verifier = Verifier::new(&issuer.url, Some(dir.path().join(crate::vouch::KEYS_FILE)))
            .refetch_every(Duration::ZERO);
        let door = Door::new(dir.path(), LoroDoc::new(), SPACE, Some(verifier));
        let slot = Slot::default();
        let gate: Arc<dyn drive_transfer::Door> = Arc::new(Gate { door: door.clone() });
        let p = Provider::start_door(
            &dir.path().join("transfer"),
            &Settings {
                relay: None,
                local_only: true,
            },
            gate,
            vec![slot.protocol()],
        )
        .await
        .unwrap();
        let orgs: Vec<String> = orgs.iter().map(|o| o.to_string()).collect();
        let s = issuer.statement(p.id().as_bytes(), sub, &orgs, 3600);
        door.hold(&p.id(), s).await.unwrap();
        let rooms = Arc::new(Rooms::new(Arc::new(MemStore::default())));
        let mut open = Vec::new();
        for id in [REGISTRY, NOTES] {
            let (tx, rx) = mpsc::unbounded_channel();
            let peer = rooms.new_peer(None);
            rooms
                .join(peer, &tx, id, &LoroDoc::new().oplog_vv().encode())
                .await;
            std::mem::forget(tx);
            open.push(rx);
        }
        let net = super::share(p.endpoint().clone(), &slot, rooms.clone(), door, SPACE, sub);
        Drive {
            _dir: dir,
            rooms,
            p,
            net,
            _open: open,
        }
    }

    async fn set(&self, key: &str, value: &str) {
        self.rooms
            .edit(NOTES, "test", |d| {
                d.get_map("m").insert(key, value).unwrap();
            })
            .await
            .unwrap();
    }

    async fn get(&self, key: &str) -> Option<String> {
        self.rooms
            .read(NOTES, |d| {
                d.get_map("m")
                    .get(key)
                    .and_then(|v| v.into_value().ok())
                    .and_then(|v| v.into_string().ok())
                    .map(|s| s.to_string())
            })
            .await
    }

    async fn has(&self, key: &str, value: &str) -> bool {
        self.get(key).await.as_deref() == Some(value)
    }
}

async fn until(what: &str, mut f: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never: {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edit_on_a_reaches_c_through_b_with_no_node() {
    let i = StandIn::start().await;
    let a = Drive::new(&i, "u-1", &[]).await;
    let b = Drive::new(&i, "u-1", &[]).await;
    let c = Drive::new(&i, "u-1", &[]).await;
    // A knows only B, C knows only B.
    a.net.dial(b.p.addr());
    c.net.dial(b.p.addr());
    a.set("from", "a").await;
    until("c has a's edit, through b", async || {
        c.has("from", "a").await
    })
    .await;
    c.set("back", "c").await;
    until("a has c's edit, through b", async || {
        a.has("back", "c").await
    })
    .await;
    assert!(b.has("from", "a").await && b.has("back", "c").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partition_heals_and_both_sides_merge() {
    let i = StandIn::start().await;
    // Two accounts of the space's org.
    let a = Drive::new(&i, "u-1", &["church"]).await;
    let b = Drive::new(&i, "u-2", &["church"]).await;
    a.net.dial(b.p.addr());
    a.set("before", "1").await;
    until("b has it", async || b.has("before", "1").await).await;

    // Cut: neither redials.
    a.net.drop_peer(&b.p.id());
    b.net.drop_peer(&a.p.id());
    until("apart", async || {
        a.net.connected().is_empty() && b.net.connected().is_empty()
    })
    .await;
    a.set("left", "a").await;
    b.set("right", "b").await;
    b.set("before", "2").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!a.has("right", "b").await, "nothing crosses while apart");

    // Healed: each gets what the other made apart.
    b.net.dial(a.p.addr());
    until("merged", async || {
        a.has("right", "b").await
            && b.has("left", "a").await
            && a.get("before").await == b.get("before").await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_of_another_account_cannot_join() {
    let i = StandIn::start().await;
    let b = Drive::new(&i, "u-1", &["church"]).await;
    b.set("secret", "yes").await;
    let stranger = Drive::new(&i, "u-9", &["band"]).await;
    stranger.set("planted", "x").await;
    stranger.net.dial(b.p.addr());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(stranger.get("secret").await.is_none(), "it gets nothing");
    assert!(b.get("planted").await.is_none(), "and changes nothing");
    assert!(b.net.connected().is_empty());
    // And B, dialing it, refuses it too.
    b.net.dial(stranger.p.addr());
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(stranger.get("secret").await.is_none());
}

#[test]
fn peers_come_from_the_registry() {
    let doc = LoroDoc::new();
    let key = |n: u8| iroh::SecretKey::from_bytes(&[n; 32]).public().to_string();
    let (me, peer, old, denied) = (key(1), key(2), key(3), key(4));
    for (dev, id, caps) in [
        ("me", &me, vec!["peer-sync"]),
        ("pc", &peer, vec!["browse", "peer-sync"]),
        ("old", &old, vec!["browse"]),
        ("lost", &denied, vec!["peer-sync"]),
    ] {
        space::set_endpoint(&doc, dev, id, "").unwrap();
        space::set_capabilities(&doc, dev, &caps).unwrap();
    }
    space::deny_endpoint(&doc, &denied, "lost", "me", 1).unwrap();
    let got: Vec<String> = super::from_registry(&doc, &me)
        .into_iter()
        .map(|a| a.id.to_string())
        .collect();
    assert_eq!(
        got,
        vec![peer],
        "not itself, not an older Drive, not a denied key"
    );
    let access = super::access(SPACE);
    assert!(access(NOTES, true));
    assert!(!access("band/test:notes", false));
    // A space whose name is no org opens nothing, not even unscoped ids.
    let none = super::access("not:an-org");
    assert!(!none("not:an-org/test:notes", false));
    assert!(!none("test:notes", false));
}
