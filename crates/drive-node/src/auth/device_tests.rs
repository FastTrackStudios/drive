//! Device statements checked against a stand-in issuer's keys.

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;

use super::stand_in::StandIn;
use super::{Policy, Verifier, vouched};

fn key(n: u8) -> [u8; 32] {
    [n; 32]
}

fn orgs(o: &[&str]) -> Vec<String> {
    o.iter().map(|s| s.to_string()).collect()
}

fn verifier(i: &StandIn, dir: &std::path::Path) -> Verifier {
    Verifier::new(&i.url, Some(dir.join("issuer-keys.json"))).refetch_every(Duration::ZERO)
}

#[tokio::test]
async fn a_statement_is_verified_and_names_its_key_and_account() {
    let i = StandIn::start().await;
    let t = tempfile::tempdir().unwrap();
    let v = verifier(&i, t.path());
    let s = i.statement(&key(7), "u-1", &orgs(&["church"]), 3600);
    let got = v.verify(&s).await.unwrap();
    assert!(got.is_for(&key(7)));
    assert!(!got.is_for(&key(8)), "a statement names one key only");
    assert_eq!(got.sub, "u-1");
    assert_eq!(got.orgs, vec!["church".to_string()]);
    let mine = Policy {
        sub: Some("u-1".into()),
        org: None,
    };
    let org = Policy {
        sub: Some("u-2".into()),
        org: Some("church".into()),
    };
    let other = Policy {
        sub: Some("u-2".into()),
        org: Some("band".into()),
    };
    assert!(mine.admits(&got));
    assert!(org.admits(&got), "a member of the space's org is let in");
    assert!(
        !other.admits(&got),
        "another account outside the org is not"
    );
    assert!(!Policy::default().admits(&got));
}

#[tokio::test]
async fn expired_forged_and_access_tokens_are_refused() {
    let i = StandIn::start().await;
    let t = tempfile::tempdir().unwrap();
    let v = verifier(&i, t.path());
    let expired = i.statement(&key(1), "u-1", &[], -3600);
    assert_eq!(v.verify(&expired).await.unwrap_err(), "expired");

    // Signed by another issuer's key under this one's kid.
    let other = StandIn::start().await;
    let mut claims = i.claims(&key(1), "u-1", &[], 3600);
    let forged = other.sign_with(
        &json!({ "alg": "EdDSA", "kid": i.jwk()["kid"], "typ": "device-statement+jwt" }),
        &claims,
    );
    assert_eq!(
        v.verify(&forged).await.unwrap_err(),
        "the signature does not verify"
    );
    // Another issuer's own statement: its kid isn't published here.
    let theirs = other.statement(&key(1), "u-1", &[], 3600);
    assert!(v.verify(&theirs).await.is_err());

    // An access token's shape is not a statement, even signed.
    let header = json!({ "alg": "EdDSA", "kid": i.jwk()["kid"], "typ": "JWT" });
    assert_eq!(
        v.verify(&i.sign_with(&header, &claims)).await.unwrap_err(),
        "not a device statement"
    );
    claims["token_use"] = json!("access");
    assert!(v.verify(&i.sign(&claims)).await.is_err());
    let none = json!({ "alg": "none", "kid": i.jwk()["kid"], "typ": "device-statement+jwt" });
    assert_eq!(
        v.verify(&i.sign_with(&none, &claims)).await.unwrap_err(),
        "not signed EdDSA"
    );
}

#[test]
fn claims_are_held_to_the_issuer_audience_and_key_type() {
    let now = 1_000_000;
    let good = json!({
        "iss": "https://i", "aud": "fts-device", "sub": "u", "iat": now, "exp": now + 10,
        "token_use": "device", "orgs": [{ "slug": "b" }, { "slug": "a" }, { "slug": "a" }],
        "cnf": { "jwk": { "kty": "OKP", "crv": "Ed25519", "x": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE" } }
    });
    let v = vouched(&good, "https://i", now).unwrap();
    assert_eq!(v.orgs, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(v.key, [1; 32]);
    let bad = |k: &str, val: serde_json::Value| {
        let mut c = good.clone();
        c[k] = val;
        vouched(&c, "https://i", now).unwrap_err()
    };
    assert_eq!(bad("iss", json!("https://other")), "another issuer");
    assert_eq!(bad("aud", json!("architect-auth")), "another audience");
    assert_eq!(bad("token_use", json!("access")), "not a device statement");
    assert_eq!(bad("sub", json!("")), "no sub");
    assert_eq!(
        bad(
            "cnf",
            json!({ "jwk": { "kty": "EC", "crv": "P-256", "x": "AA" } })
        ),
        "the device key is not Ed25519"
    );
    assert_eq!(
        bad(
            "cnf",
            json!({ "jwk": { "kty": "OKP", "crv": "Ed25519", "x": "AQ" } })
        ),
        "an unreadable device key"
    );
}

#[tokio::test]
async fn kept_keys_check_statements_with_the_issuer_down() {
    let i = StandIn::start().await;
    let t = tempfile::tempdir().unwrap();
    let s = i.statement(&key(3), "u-1", &[], 3600);
    verifier(&i, t.path()).verify(&s).await.unwrap();
    i.up.store(false, Ordering::SeqCst);
    // A new Drive process: the keys come from the disk.
    let v = verifier(&i, t.path());
    assert!(v.verify(&s).await.unwrap().is_for(&key(3)));
    let expired = i.statement(&key(3), "u-1", &[], -120);
    assert!(v.verify(&expired).await.is_err());
}

#[tokio::test]
async fn the_issuer_route_signs_a_statement_for_a_bearer_it_knows() {
    let i = StandIn::start().await;
    i.account("session-a", "u-1", &["church"]);
    let http = reqwest::Client::new();
    let got = super::request(&http, &i.url, "session-a", &key(9))
        .await
        .unwrap();
    let t = tempfile::tempdir().unwrap();
    let v = verifier(&i, t.path()).verify(&got.statement).await.unwrap();
    assert!(v.is_for(&key(9)));
    assert_eq!(v.orgs, vec!["church".to_string()]);
    assert!(
        super::request(&http, &i.url, "nobody", &key(9))
            .await
            .unwrap_err()
            .contains("401")
    );
}
