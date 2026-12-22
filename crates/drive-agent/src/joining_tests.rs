//! Joining on the account's word: the rules (who may, what is written),
//! and the waits (the registry of a fresh device arrives late; a node that
//! does not take what was written is said so), against a node in this
//! process and a stand-in issuer.

use std::net::SocketAddr;
use std::time::Duration;

use drive_files::space::{self, Device};
use drive_node::auth::device::Vouched;
use drive_node::auth::device::stand_in::StandIn;
use drive_transfer::EndpointId;
use loro::LoroDoc;

use super::{
    CodeError, NotOnNode, NotSignedIn, Refusal, SignedInError, admit, approver, join_signed_in,
    join_with_code, node_holds, signed_in_config,
};
use crate::agent::{Agent, Config, RegistryNotReceived, this_device};

const SPACE: &str = "codywright";

fn key() -> EndpointId {
    iroh::SecretKey::generate().public()
}

fn now() -> u64 {
    drive_files::now_ms() as u64 / 1000
}

/// What the issuer vouched for: `sub`, of `orgs`, for `key`, for `life` s.
fn vouched(sub: &str, orgs: &[&str], key: &EndpointId, life: i64) -> Vouched {
    let now = now() as i64;
    Vouched {
        sub: sub.into(),
        orgs: orgs.iter().map(|o| o.to_string()).collect(),
        key: *key.as_bytes(),
        iat: (now - 7200) as u64,
        exp: (now + life) as u64,
    }
}

fn device(id: &str) -> Device {
    this_device(id, id)
}

// ── the rules ───────────────────────────────────────────────────────────

#[test]
fn a_member_of_the_spaces_org_joins() {
    let registry = LoroDoc::new();
    space::add_device(&registry, &device("workstation")).unwrap();
    let k = key();
    let v = vouched("u-1", &[SPACE, "other"], &k, 3600);
    let got = admit(&registry, SPACE, &v, &k, device("vps"), now()).unwrap();
    assert!(got.changed);
    assert_eq!(got.device.approved_by, approver(&v));
    assert_eq!(got.device.approved_by, "account:u-1");
    let listed = space::devices(&registry);
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().any(|d| d.id == "vps" && d.name == "vps"));
    assert_eq!(space::endpoints(&registry)["vps"].0, k.to_string());
    // Distinguishable from a device id.
    assert!(listed.iter().all(|d| d.id != got.device.approved_by));
}

#[test]
fn an_account_outside_the_org_is_refused_and_nothing_is_written() {
    let registry = LoroDoc::new();
    let before = registry.oplog_vv();
    let k = key();
    // Its statement is fine and for this key; its account is not the org's.
    // (The account's own sub is never the policy: it is the one asking.)
    let v = vouched("stranger", &["someone-elses"], &k, 3600);
    let refused = admit(&registry, SPACE, &v, &k, device("vps"), now()).unwrap_err();
    assert_eq!(
        refused,
        Refusal::NotAMember {
            account: "stranger".into(),
            space: SPACE.into()
        }
    );
    assert!(refused.to_string().contains("not a member"));
    assert_eq!(registry.oplog_vv(), before);
    // No orgs at all.
    let v = vouched("stranger", &[], &k, 3600);
    assert!(admit(&registry, SPACE, &v, &k, device("vps"), now()).is_err());
}

#[test]
fn a_denied_key_is_refused_whoever_vouches() {
    let registry = LoroDoc::new();
    let k = key();
    space::deny_endpoint(&registry, &k.to_string(), "vps", "workstation", 1).unwrap();
    let v = vouched("u-1", &[SPACE], &k, 3600);
    let refused = admit(&registry, SPACE, &v, &k, device("vps"), now()).unwrap_err();
    assert_eq!(refused, Refusal::Registry(space::EnrolError::Denied));
    assert!(space::devices(&registry).is_empty());
}

#[test]
fn a_statement_that_is_expired_or_for_another_key_is_refused() {
    let registry = LoroDoc::new();
    let k = key();
    let expired = vouched("u-1", &[SPACE], &k, -3600);
    assert_eq!(
        admit(&registry, SPACE, &expired, &k, device("vps"), now()),
        Err(Refusal::Expired)
    );
    let other = key();
    let v = vouched("u-1", &[SPACE], &other, 3600);
    assert_eq!(
        admit(&registry, SPACE, &v, &k, device("vps"), now()),
        Err(Refusal::ForAnotherKey)
    );
    assert!(space::devices(&registry).is_empty());
}

#[test]
fn joining_again_is_idempotent_and_a_listed_key_is_not_duplicated() {
    let registry = LoroDoc::new();
    let k = key();
    let v = vouched("u-1", &[SPACE], &k, 3600);
    admit(&registry, SPACE, &v, &k, device("vps"), now()).unwrap();
    let after_first = registry.oplog_vv();
    let again = admit(&registry, SPACE, &v, &k, device("vps"), now()).unwrap();
    assert!(!again.changed);
    assert_eq!(registry.oplog_vv(), after_first);
    // Another account's word, a new device id, the same key: still one.
    let v = vouched("u-2", &[SPACE], &k, 3600);
    let renamed = admit(&registry, SPACE, &v, &k, device("vps-2"), now()).unwrap();
    assert!(!renamed.changed);
    assert_eq!(renamed.device.id, "vps");
    assert_eq!(space::devices(&registry).len(), 1);
}

#[test]
fn only_a_device_with_a_session_for_that_node_may_try() {
    let node = "ws://node.example/sync";
    let cfg = |node: &str, token: Option<&str>| -> Config {
        serde_json::from_value(serde_json::json!({
            "node": node, "space": "old", "device_id": "d", "device_name": "was",
            "token": token,
        }))
        .unwrap()
    };
    let not_signed_in = NotSignedIn {
        node: node.into(),
        space: SPACE.into(),
        name: "vps".into(),
    };
    for prior in [
        None,
        Some(cfg(node, None)),
        Some(cfg(node, Some(""))),
        Some(cfg("ws://another/sync", Some("t"))),
    ] {
        assert_eq!(
            signed_in_config(prior, node, SPACE, Some("vps")).unwrap_err(),
            not_signed_in
        );
    }
    let said = not_signed_in.to_string();
    assert!(said.contains("drive sign-in --node ws://node.example/sync --space codywright"));
    let got = signed_in_config(Some(cfg(node, Some("t"))), node, SPACE, Some("vps")).unwrap();
    assert_eq!(
        (got.space.as_str(), got.device_name.as_str()),
        (SPACE, "vps")
    );
    assert_eq!(got.device_id, "d");
    // No name given: the one it has.
    let got = signed_in_config(Some(cfg(node, Some("t"))), node, SPACE, None).unwrap();
    assert_eq!(got.device_name, "was");
}

// ── the waits, against a node ───────────────────────────────────────────

/// A node in this process: its sync address.
async fn node() -> (String, SocketAddr, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        no_backfill: true,
        no_iroh: true,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            l,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    (format!("ws://{addr}/sync"), addr, data)
}

/// In front of `node`: it answers nothing for `delay`, then is the node.
async fn slow(node: SocketAddr, delay: Duration) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut from, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                if let Ok(mut to) = tokio::net::TcpStream::connect(node).await {
                    let _ = tokio::io::copy_bidirectional(&mut from, &mut to).await;
                }
            });
        }
    });
    format!("ws://{addr}/sync")
}

fn config(node: &str, token: Option<&str>, issuer: Option<&str>) -> Config {
    serde_json::from_value(serde_json::json!({
        "node": node, "space": SPACE, "device_id": "vps-id", "device_name": "architect-vps",
        "token": token, "issuer": issuer,
    }))
    .unwrap()
}

/// A device that is already in the space, writing `f` to the registry on
/// the node, and the node having it.
async fn seed(node: &str, f: impl FnOnce(&LoroDoc)) {
    let dir = tempfile::tempdir().unwrap();
    let a = Agent::start_waiting(
        dir.path(),
        config(node, None, None),
        "seed",
        dir.path().join("state"),
        Duration::from_secs(5),
    )
    .await;
    f(&a.space);
    a.commit_space();
    node_holds(&a, Duration::from_secs(10)).await.unwrap();
}

/// A fresh device's agent on `node`: it goes on with its own empty copy
/// after a moment, as every start does.
async fn fresh(
    node: &str,
    token: Option<&str>,
    issuer: Option<&str>,
) -> (Agent, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let a = Agent::start_waiting(
        dir.path(),
        config(node, token, issuer),
        "vps",
        dir.path().join("state"),
        Duration::from_millis(50),
    )
    .await;
    (a, dir)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_device_waits_for_the_registry_to_arrive() {
    let (url, addr, _data) = node().await;
    seed(&url, |d| {
        space::add_device(d, &device("workstation")).unwrap()
    })
    .await;
    let (a, _dir) = fresh(&slow(addr, Duration::from_millis(1500)).await, None, None).await;
    // What a join that read at once would have seen.
    assert!(space::devices(&a.space).is_empty());
    a.registry(Duration::from_secs(20)).await.unwrap();
    assert_eq!(space::devices(&a.space).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registry_that_never_comes_ends_in_a_clear_error() {
    let (_url, addr, _data) = node().await;
    let stuck = slow(addr, Duration::from_secs(3600)).await;
    let (a, _dir) = fresh(&stuck, None, None).await;
    let within = Duration::from_millis(300);
    let began = std::time::Instant::now();
    let err = a.registry(within).await.unwrap_err();
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_eq!(
        err,
        RegistryNotReceived {
            node: stuck.clone(),
            within
        }
    );
    let said = err.to_string();
    assert!(said.contains(&stuck) && said.contains("did not send the space's registry"));
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_with_a_code_waits_for_the_registry_the_code_is_in() {
    let (url, addr, _data) = node().await;
    let mut code = String::new();
    seed(&url, |d| {
        space::add_device(d, &device("workstation")).unwrap();
        code = space::invite(d, "workstation").unwrap();
    })
    .await;
    let (a, _dir) = fresh(&slow(addr, Duration::from_millis(1500)).await, None, None).await;
    // Right after start, as `join` used to look: no such code.
    assert!(!space::has_invite(&a.space, &code));
    let joined = join_with_code(&a, &code, device("laptop"), Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(joined.approved_by, "workstation");

    // A code that is not there is said so, after the registry came.
    let err = join_with_code(&a, "NOPE22", device("other"), Duration::from_secs(20))
        .await
        .unwrap_err();
    assert!(matches!(err, CodeError::Code(_)), "{err}");
    assert!(
        err.to_string()
            .starts_with("that code did not work: no such code")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn joining_with_a_code_from_a_node_that_is_silent_says_why() {
    let (_url, addr, _data) = node().await;
    let (a, _dir) = fresh(&slow(addr, Duration::from_secs(3600)).await, None, None).await;
    let err = join_with_code(&a, "ABC234", device("laptop"), Duration::from_millis(300))
        .await
        .unwrap_err();
    assert!(matches!(err, CodeError::Registry(_)), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_does_not_take_the_change_is_said_not_to() {
    // A node that asks for a sign-in and knows no such session: the
    // connection is refused, so nothing written here reaches it.
    let data = tempfile::tempdir().unwrap();
    let issuer = StandIn::start().await;
    let opts = drive_node::Options {
        issuer: Some(issuer.url.clone()),
        no_backfill: true,
        no_iroh: true,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/sync", l.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            l,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let (a, _dir) = fresh(&url, Some("unknown-session"), None).await;
    space::add_device(&a.space, &device("vps")).unwrap();
    a.commit_space();
    let within = Duration::from_millis(500);
    let err = node_holds(&a, within).await.unwrap_err();
    assert_eq!(err, NotOnNode { node: url, within });
}

#[tokio::test(flavor = "multi_thread")]
async fn the_node_holding_the_change_is_confirmed_without_downloading_the_registry() {
    let (url, _addr, _data) = node().await;
    // A registry of a few megabytes already on the node, and on this device.
    let big = |d: &LoroDoc| {
        let m = d.get_map("junk");
        for i in 0..4000 {
            m.insert(&format!("k{i}"), "x".repeat(1024)).unwrap();
        }
    };
    seed(&url, |d| {
        space::add_device(d, &device("workstation")).unwrap();
        big(d);
    })
    .await;
    let (a, _dir) = fresh(&url, None, None).await;
    a.registry(Duration::from_secs(20)).await.unwrap();
    let code = space::invite(&a.space, "workstation").unwrap();
    a.commit_space();
    node_holds(&a, Duration::from_secs(10)).await.unwrap();
    // The node has the code: a second device finds it.
    let (b, _dir) = fresh(&url, None, None).await;
    b.registry(Duration::from_secs(20)).await.unwrap();
    assert!(space::has_invite(&b.space, &code));
}

// ── the whole join, signed in ───────────────────────────────────────────

/// An issuer that knows session `t` as account `u-1` of `orgs`.
async fn issuer(orgs: &[&str]) -> StandIn {
    let issuer = StandIn::start().await;
    issuer.account("t", "u-1", orgs);
    issuer
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signed_in_member_joins_without_a_code_and_the_node_has_it() {
    let (url, _addr, _data) = node().await;
    seed(&url, |d| {
        space::add_device(d, &device("workstation")).unwrap()
    })
    .await;
    let issuer = issuer(&[SPACE]).await;
    let (a, dir) = fresh(&url, Some("t"), Some(&issuer.url)).await;

    let got = join_signed_in(&a, Duration::from_secs(20)).await.unwrap();
    assert!(got.changed);
    assert_eq!(got.device.id, "vps-id");
    assert_eq!(got.device.name, "architect-vps");
    assert_eq!(got.device.approved_by, "account:u-1");
    assert_eq!(issuer.signed.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Its key, the one its agent will serve with.
    let me = crate::transfer::endpoint_id(dir.path()).unwrap();
    assert_eq!(space::endpoints(&a.space)["vps-id"].0, me.to_string());

    // The node's registry lists it beside the workstation.
    let (other, _dir) = fresh(&url, None, None).await;
    other.registry(Duration::from_secs(20)).await.unwrap();
    assert_eq!(space::devices(&other.space).len(), 2);
    assert_eq!(space::endpoints(&other.space)["vps-id"].0, me.to_string());

    // Again: nothing new, nothing asked of the issuer, still two.
    let again = join_signed_in(&a, Duration::from_secs(20)).await.unwrap();
    assert!(!again.changed);
    assert_eq!(issuer.signed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(space::devices(&a.space).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signed_in_account_that_is_not_a_member_does_not_join() {
    let (url, _addr, _data) = node().await;
    seed(&url, |d| {
        space::add_device(d, &device("workstation")).unwrap()
    })
    .await;
    let issuer = issuer(&["another-org"]).await;
    let (a, _dir) = fresh(&url, Some("t"), Some(&issuer.url)).await;
    let err = join_signed_in(&a, Duration::from_secs(20))
        .await
        .unwrap_err();
    assert!(
        matches!(err, SignedInError::Refused(Refusal::NotAMember { .. })),
        "{err}"
    );
    assert_eq!(space::devices(&a.space).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_the_issuer_will_not_vouch_for_does_not_join() {
    let (url, _addr, _data) = node().await;
    seed(&url, |d| {
        space::add_device(d, &device("workstation")).unwrap()
    })
    .await;
    // The issuer knows no session `t`: no statement, so no join.
    let issuer = StandIn::start().await;
    let (a, _dir) = fresh(&url, Some("t"), Some(&issuer.url)).await;
    let err = join_signed_in(&a, Duration::from_secs(20))
        .await
        .unwrap_err();
    assert!(matches!(err, SignedInError::Statement(_)), "{err}");
    assert_eq!(space::devices(&a.space).len(), 1);
}
