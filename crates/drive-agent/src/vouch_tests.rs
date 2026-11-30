//! Devices letting each other in by account-vouched keys, end to end over
//! iroh (direct addresses only), against a stand-in issuer.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use drive_files::space;
use drive_node::auth::device::Verifier;
use drive_node::auth::device::stand_in::StandIn;
use drive_transfer::{Provider, Settings};
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, DynProtocolHandler, ProtocolHandler};
use loro::LoroDoc;

use super::{Door, Facts, Gate, Held, Policy, Verdict, decide};

const ECHO: &[u8] = b"test/echo";

#[derive(Debug)]
struct Echo;

impl ProtocolHandler for Echo {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        if let Ok((mut send, mut recv)) = conn.accept_bi().await
            && let Ok(b) = recv.read_to_end(64).await
        {
            let _ = send.write_all(&b).await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        }
        Ok(())
    }
}

fn local() -> Settings {
    Settings {
        relay: None,
        local_only: true,
    }
}

/// One Drive: its folder, registry, door and endpoint (an echo behind it).
struct Drive {
    _dir: tempfile::TempDir,
    space: LoroDoc,
    door: Arc<Door>,
    p: Provider,
}

impl Drive {
    async fn new(issuer: &StandIn, org: &str) -> Drive {
        let dir = tempfile::tempdir().unwrap();
        let space = LoroDoc::new();
        let verifier = Verifier::new(&issuer.url, Some(dir.path().join(super::KEYS_FILE)))
            .refetch_every(Duration::ZERO);
        let door = Door::new(dir.path(), space.clone(), org, Some(verifier));
        Drive::on(dir, space, door).await
    }

    async fn on(dir: tempfile::TempDir, space: LoroDoc, door: Arc<Door>) -> Drive {
        let gate: Arc<dyn drive_transfer::Door> = Arc::new(Gate { door: door.clone() });
        let echo = (ECHO.to_vec(), Box::new(Echo) as Box<dyn DynProtocolHandler>);
        let p = Provider::start_door(&dir.path().join("transfer"), &local(), gate, vec![echo])
            .await
            .unwrap();
        Drive {
            _dir: dir,
            space,
            door,
            p,
        }
    }

    /// An older Drive: no statements, let in by id only (the old check).
    async fn old(space: LoroDoc) -> Provider {
        let dir = tempfile::tempdir().unwrap();
        let doc = space.clone();
        let allow: drive_transfer::Allow =
            Arc::new(move |id| space::allowed_endpoints(&doc).contains(&id.to_string()));
        let echo = (ECHO.to_vec(), Box::new(Echo) as Box<dyn DynProtocolHandler>);
        let p = Provider::start_with(&dir.path().join("transfer"), &local(), allow, vec![echo])
            .await
            .unwrap();
        std::mem::forget(dir);
        p
    }

    fn id(&self) -> drive_transfer::EndpointId {
        self.p.id()
    }

    /// Hold a statement the issuer signs for this Drive's key.
    async fn vouch(&self, issuer: &StandIn, sub: &str, orgs: &[&str], life: i64) {
        let orgs: Vec<String> = orgs.iter().map(|o| o.to_string()).collect();
        let s = issuer.statement(self.id().as_bytes(), sub, &orgs, life);
        self.door.hold(&self.id(), s).await.unwrap();
    }

    /// List `other` in this Drive's registry (its device's endpoint), with
    /// the capabilities it published.
    fn list(&self, device: &str, other: &drive_transfer::EndpointId, caps: &[&str]) {
        space::set_endpoint(&self.space, device, &other.to_string(), "").unwrap();
        space::set_capabilities(&self.space, device, caps).unwrap();
        self.space.commit();
    }
}

/// Whether `from` gets an answer from `to`'s echo (behind its door).
async fn reaches(from: &Provider, to: &Provider) -> bool {
    let go = async {
        let conn = from.endpoint().connect(to.addr(), ECHO).await.ok()?;
        let (mut send, mut recv) = conn.open_bi().await.ok()?;
        send.write_all(b"hi").await.ok()?;
        send.finish().ok()?;
        let b = recv.read_to_end(64).await.ok()?;
        conn.close(0u32.into(), b"done");
        (b == b"hi").then_some(())
    };
    tokio::time::timeout(Duration::from_secs(15), go)
        .await
        .ok()
        .flatten()
        .is_some()
}

#[tokio::test]
async fn a_device_of_the_same_account_is_let_in_by_its_statement_alone() {
    let i = StandIn::start().await;
    let (a, b) = (
        Drive::new(&i, "church").await,
        Drive::new(&i, "church").await,
    );
    a.vouch(&i, "u-1", &[], 3600).await;
    b.vouch(&i, "u-1", &[], 3600).await;
    // Neither is in the other's registry: only the statements let them in.
    assert!(reaches(&a.p, &b.p).await, "a reaches b");
    assert!(reaches(&b.p, &a.p).await, "and b reaches a");
}

#[tokio::test]
async fn a_member_of_the_spaces_org_is_let_in_and_another_account_is_not() {
    let i = StandIn::start().await;
    let b = Drive::new(&i, "church").await;
    b.vouch(&i, "u-1", &["church"], 3600).await;
    let member = Drive::new(&i, "church").await;
    member.vouch(&i, "u-2", &["church"], 3600).await;
    assert!(reaches(&member.p, &b.p).await);
    let stranger = Drive::new(&i, "band").await;
    stranger.vouch(&i, "u-3", &["band"], 3600).await;
    assert!(
        !reaches(&stranger.p, &b.p).await,
        "another account outside the org is refused"
    );
}

#[tokio::test]
async fn a_statement_for_another_key_or_expired_is_refused() {
    let i = StandIn::start().await;
    let b = Drive::new(&i, "church").await;
    b.vouch(&i, "u-1", &[], 3600).await;

    // A holds a valid statement, but for C's key.
    let (a, c) = (
        Drive::new(&i, "church").await,
        Drive::new(&i, "church").await,
    );
    let theirs = i.statement(c.id().as_bytes(), "u-1", &[], 3600);
    a.door.force(Held {
        statement: theirs,
        key: a.id().to_string(),
        sub: "u-1".into(),
        orgs: vec![],
        iat: 0,
        exp: u64::MAX,
    });
    assert!(
        !reaches(&a.p, &b.p).await,
        "a statement for another key is refused"
    );

    let d = Drive::new(&i, "church").await;
    let expired = i.statement(d.id().as_bytes(), "u-1", &[], -3600);
    d.door.force(Held {
        statement: expired,
        key: d.id().to_string(),
        sub: "u-1".into(),
        orgs: vec![],
        iat: 0,
        exp: u64::MAX,
    });
    assert!(
        !reaches(&d.p, &b.p).await,
        "an expired statement is refused"
    );
}

#[tokio::test]
async fn a_denied_key_is_refused_even_with_a_valid_statement() {
    let i = StandIn::start().await;
    let (a, b) = (
        Drive::new(&i, "church").await,
        Drive::new(&i, "church").await,
    );
    a.vouch(&i, "u-1", &[], 3600).await;
    b.vouch(&i, "u-1", &[], 3600).await;
    b.list("laptop", &a.id(), &["device-statement"]);
    space::deny_endpoint(&b.space, &a.id().to_string(), "laptop", "pc", 1).unwrap();
    b.space.commit();
    assert!(!reaches(&a.p, &b.p).await);
    assert!(!space::allowed_endpoints(&b.space).contains(&a.id().to_string()));
}

#[tokio::test]
async fn with_the_issuer_unreachable_a_still_valid_statement_works() {
    let i = StandIn::start().await;
    let (a, b) = (
        Drive::new(&i, "church").await,
        Drive::new(&i, "church").await,
    );
    a.vouch(&i, "u-1", &[], 3600).await;
    b.vouch(&i, "u-1", &[], 3600).await;
    i.up.store(false, Ordering::SeqCst);
    assert!(reaches(&a.p, &b.p).await);
    // A Drive started with the issuer down checks with the keys it kept.
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(
        b._dir.path().join(super::KEYS_FILE),
        dir.path().join(super::KEYS_FILE),
    )
    .unwrap();
    let verifier = Verifier::new(&i.url, Some(dir.path().join(super::KEYS_FILE)));
    let door = Door::new(dir.path(), LoroDoc::new(), "church", Some(verifier));
    let fresh = Drive::on(dir, LoroDoc::new(), door).await;
    let mine = i.statement(fresh.id().as_bytes(), "u-1", &[], 3600);
    fresh.door.hold(&fresh.id(), mine).await.unwrap();
    assert!(reaches(&a.p, &fresh.p).await);
}

#[tokio::test]
async fn an_older_drive_is_let_in_by_id_until_its_device_says_it_holds_a_statement() {
    let i = StandIn::start().await;
    let b = Drive::new(&i, "church").await;
    b.vouch(&i, "u-1", &[], 3600).await;
    let old = Drive::old(b.space.clone()).await;
    assert!(!reaches(&old, &b.p).await, "not in the registry: refused");
    b.list("old-pc", &old.id(), &["browse", "provide"]);
    assert!(
        reaches(&old, &b.p).await,
        "registered, speaks no statements: by id"
    );
    b.list("old-pc", &old.id(), &["browse", "device-statement"]);
    assert!(
        !reaches(&old, &b.p).await,
        "its device holds one now: strict"
    );
    // And the new Drive reaches the old one, which knows it by id.
    space::set_endpoint(&b.space, "b", &b.id().to_string(), "").unwrap();
    b.space.commit();
    assert!(reaches(&b.p, &old).await);
}

#[tokio::test]
async fn the_statement_is_renewed_from_the_issuer_and_kept_while_it_is_down() {
    let i = StandIn::start().await;
    i.account("session-1", "u-1", &["church"]);
    let a = Drive::new(&i, "church").await;
    let http = reqwest::Client::new();
    let h = a.door.renew(&http, "session-1", &a.id()).await.unwrap();
    assert_eq!(h.sub, "u-1");
    assert!(h.renew_at() > h.iat && h.renew_at() < h.exp);
    assert_eq!(
        Held::load(a._dir.path()),
        Some(h.clone()),
        "kept beside the config"
    );
    assert!(a.door.renew(&http, "someone-else", &a.id()).await.is_err());
    i.up.store(false, Ordering::SeqCst);
    assert!(a.door.renew(&http, "session-1", &a.id()).await.is_err());
    assert_eq!(
        a.door.held(&a.id()),
        Some(h),
        "the last one is still presented"
    );
    assert_eq!(i.signed.load(Ordering::SeqCst), 1);
}

#[test]
fn what_decides() {
    let v = drive_node::auth::device::Vouched {
        sub: "u-1".into(),
        orgs: vec!["church".into()],
        key: [7; 32],
        iat: 100,
        exp: 200,
    };
    let policy = Policy {
        sub: Some("u-9".into()),
        org: Some("church".into()),
    };
    let f = |vouched, denied, strict, listed, now| {
        decide(&Facts {
            key: [7; 32],
            vouched,
            policy: &policy,
            denied,
            strict,
            listed,
            now,
        })
    };
    assert_eq!(f(Some(&v), false, false, false, 150), Verdict::Vouched);
    assert!(matches!(
        f(Some(&v), true, false, true, 150),
        Verdict::Refused(_)
    ));
    assert!(matches!(
        f(Some(&v), false, false, true, 500),
        Verdict::Refused(_)
    ));
    assert_eq!(f(None, false, false, true, 150), Verdict::ById);
    assert!(matches!(
        f(None, false, true, true, 150),
        Verdict::Refused(_)
    ));
    assert!(matches!(
        f(None, false, false, false, 150),
        Verdict::Refused(_)
    ));
    let other = drive_node::auth::device::Vouched {
        key: [8; 32],
        ..v.clone()
    };
    assert!(matches!(
        f(Some(&other), false, false, true, 150),
        Verdict::Refused(_)
    ));
}

fn statement_of(sub: &str, orgs: &[&str]) -> drive_node::auth::device::Vouched {
    drive_node::auth::device::Vouched {
        sub: sub.into(),
        orgs: orgs.iter().map(|o| o.to_string()).collect(),
        key: [7; 32],
        iat: 100,
        exp: 200,
    }
}

/// The node of a store at `dir`, checking nobody with an issuer (only the
/// rules that decide who may use a space matter here).
async fn node_rooms(dir: &std::path::Path) -> drive_node::rooms::Rooms {
    let store = drive_node::store::Store::open(&dir.join("drive.db"))
        .await
        .unwrap();
    drive_node::rooms::Rooms::new(store, drive_node::auth::Auth::new(None))
}

/// Device trust and sign-in can never disagree: for every space, another
/// account's device is let in exactly when a person of the same orgs may
/// read and change that space's registry on the node.
#[tokio::test]
async fn the_door_lets_in_whom_the_node_lets_use_the_space() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = node_rooms(dir.path()).await;
    let orgs: [&[&str]; 5] = [
        &["codywright"],
        &["cody"],
        &["church"],
        &["church", "codywright"],
        &[],
    ];
    for space in ["codywright", "cody", "church", "not:an-org"] {
        let door = Door::new(dir.path(), LoroDoc::new(), space, None);
        for o in orgs {
            let person = drive_node::auth::Principal {
                who: "someone".into(),
                orgs: o.iter().map(|x| x.to_string()).collect(),
                all: false,
            };
            let registry = drive_files::space_doc(space);
            let node = rooms.may(&person, &registry).await;
            assert_eq!(node, rooms.may_write(&person, &registry).await);
            let device = door.policy().admits(&statement_of("u-other", o));
            assert_eq!(
                device, node,
                "space {space}, orgs {o:?}: the door and the node disagree"
            );
        }
    }
}

/// `--space-org cody=codywright`: the node renames the old space `cody`
/// into the org `codywright`, so the Drive's space is `codywright` (the
/// registry it opens). Its door admits members of that org, refuses
/// anyone of only the old name or of no org, and its own account's
/// devices whatever their orgs.
#[tokio::test]
async fn a_space_moved_into_another_org_admits_that_orgs_members() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = node_rooms(dir.path()).await;
    let old = LoroDoc::new();
    space::set_endpoint(&old, "laptop", "ab", "").unwrap();
    old.commit();
    rooms
        .store
        .save(
            "drive:space:cody",
            old.export(loro::ExportMode::Snapshot).unwrap(),
        )
        .await
        .unwrap();
    drive_node::migrate::to_org_ids(
        &rooms.store,
        "codywright",
        &[("cody".into(), "codywright".into())],
    )
    .await
    .unwrap();
    let ids = rooms.store.ids().await.unwrap();
    assert!(
        ids.contains(&"codywright/drive:space".to_string()),
        "{ids:?}"
    );
    let name = drive_proto::org_of("codywright/drive:space").unwrap();

    let door = Door::new(dir.path(), LoroDoc::new(), name, None);
    let p = door.policy();
    assert_eq!(p.org.as_deref(), Some("codywright"));
    assert!(p.admits(&statement_of("u-other", &["codywright"])));
    assert!(p.admits(&statement_of("u-other", &["church", "codywright"])));
    assert!(!p.admits(&statement_of("u-other", &["cody"])));
    assert!(!p.admits(&statement_of("u-other", &["church"])));
    assert!(!p.admits(&statement_of("u-other", &[])));

    // The same account: in, with no orgs or only others.
    let mine = drive_node::auth::device::Policy::of_space(Some("u-1".into()), name);
    assert!(mine.admits(&statement_of("u-1", &[])));
    assert!(mine.admits(&statement_of("u-1", &["church"])));
    assert!(!mine.admits(&statement_of("u-2", &["cody"])));
}
