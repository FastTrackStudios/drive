//! Access tokens checked here against a stand-in issuer's Ed25519 keys.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};

use super::super::tests::jwt;
use super::super::{Auth, Principal, Recheck};
use super::{AUDIENCE, max_age, now, vouched};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// An Ed25519 key, as the issuer holds it.
pub(crate) struct Signer {
    kid: String,
    pair: Ed25519KeyPair,
}

impl Signer {
    pub(crate) fn new(kid: &str) -> Signer {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        Signer {
            kid: kid.into(),
            pair: Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap(),
        }
    }

    fn public(&self) -> &[u8] {
        self.pair.public_key().as_ref()
    }

    /// Its public JWK, as the JWKS lists it.
    fn jwk(&self) -> Value {
        json!({ "kty": "OKP", "crv": "Ed25519", "x": b64(self.public()),
                "kid": self.kid, "alg": "EdDSA", "use": "sig" })
    }

    /// A token with this header and these claims, signed by this key.
    fn sign_with(&self, header: &Value, claims: &Value) -> String {
        let signed = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let sig = self.pair.sign(signed.as_bytes());
        format!("{signed}.{}", b64(sig.as_ref()))
    }

    pub(crate) fn sign(&self, claims: &Value) -> String {
        self.sign_with(
            &json!({ "alg": "EdDSA", "kid": self.kid, "typ": "JWT" }),
            claims,
        )
    }
}

/// A stand-in issuer: discovery, a JWKS of `keys` (`max-age=300`), and
/// `organization/list`, which accepts a JWT whose payload says `"ok": true`
/// (as `church`). While `up` is false every route answers 503.
pub(crate) struct Issuer {
    pub(crate) url: String,
    keys: Arc<StdMutex<Vec<Value>>>,
    up: Arc<AtomicBool>,
    jwks_fetched: Arc<AtomicUsize>,
    asked: Arc<AtomicUsize>,
}

pub(crate) async fn issuer() -> Issuer {
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let keys = Arc::new(StdMutex::new(Vec::new()));
    let up = Arc::new(AtomicBool::new(true));
    let jwks_fetched = Arc::new(AtomicUsize::new(0));
    let asked = Arc::new(AtomicUsize::new(0));
    let discovery = {
        let (up, url) = (up.clone(), url.clone());
        move || async move {
            if !up.load(Ordering::SeqCst) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Ok(axum::Json(json!({
                "issuer": url, "jwks_uri": format!("{url}/auth/jwt/jwks")
            })))
        }
    };
    let jwks = {
        let (up, keys, n) = (up.clone(), keys.clone(), jwks_fetched.clone());
        move || async move {
            if !up.load(Ordering::SeqCst) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            n.fetch_add(1, Ordering::SeqCst);
            let set = json!({ "keys": keys.lock().unwrap().clone() });
            Ok((
                [(axum::http::header::CACHE_CONTROL, "public, max-age=300")],
                axum::Json(set),
            ))
        }
    };
    let list = {
        let (up, asked) = (up.clone(), asked.clone());
        move |h: axum::http::HeaderMap| async move {
            asked.fetch_add(1, Ordering::SeqCst);
            if !up.load(Ordering::SeqCst) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            let t = super::super::bearer(&h).unwrap_or_default();
            let ok = t.split('.').nth(1).is_some_and(|p| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(p)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .is_some_and(|c| c["ok"] == true)
            });
            if !ok {
                return Err(StatusCode::UNAUTHORIZED);
            }
            Ok(axum::Json(
                json!([{ "organization": { "id": "1", "slug": "church" } }]),
            ))
        }
    };
    let app = axum::Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/auth/jwt/jwks", get(jwks))
        .route("/auth/organization/list", post(list))
        .route(
            "/oauth2/userinfo",
            get(|| async { axum::Json(json!({ "email": "a@example.com" })) }),
        );
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    Issuer {
        url,
        keys,
        up,
        jwks_fetched,
        asked,
    }
}

impl Issuer {
    pub(crate) fn publish(&self, keys: &[&Signer]) {
        *self.keys.lock().unwrap() = keys.iter().map(|k| k.jwk()).collect();
    }

    /// An access token's claims, as the issuer mints them for a
    /// first-party client.
    pub(crate) fn claims(&self) -> Value {
        let now = now();
        json!({
            "iss": self.url, "aud": AUDIENCE, "sub": "u-1", "sid": "s-1",
            "iat": now, "exp": now + 900, "client_id": "drive",
            "scope": "openid email profile", "nonce": null, "grant": "g-1",
            "token_use": "access", "email": "ada@example.com", "email_verified": true,
            "orgs": [
                { "id": "o-2", "slug": "band", "role": "member" },
                { "id": "o-1", "slug": "church", "role": "owner" }
            ]
        })
    }
}

fn ada() -> Principal {
    Principal {
        who: "ada@example.com".into(),
        orgs: vec!["band".into(), "church".into()],
        all: false,
    }
}

fn church() -> Principal {
    Principal {
        who: "a@example.com".into(),
        orgs: vec!["church".into()],
        all: false,
    }
}

/// `claims` with `key` set to `value` (or removed, for `null`).
fn with(mut claims: Value, key: &str, value: Value) -> Value {
    if value.is_null() {
        claims.as_object_mut().unwrap().remove(key);
    } else {
        claims[key] = value;
    }
    claims
}

#[tokio::test]
async fn a_signed_token_is_taken_with_its_orgs_without_asking_the_issuer() {
    let i = issuer().await;
    let k = Signer::new("k1");
    i.publish(&[&k]);
    let auth = Auth::new(Some(i.url.clone()));
    let token = k.sign(&i.claims());
    for _ in 0..3 {
        assert_eq!(
            auth.recheck(Some(&token), false).await,
            Recheck::Still(ada())
        );
    }
    assert_eq!(i.asked.load(Ordering::SeqCst), 0);
    assert_eq!(i.jwks_fetched.load(Ordering::SeqCst), 1);
    // Exactly the decisions the issuer's answer gives: member of its orgs.
    let p = auth.principal(Some(&token), false).await.unwrap();
    assert!(p.member_of("church") && p.member_of("band") && !p.member_of("other"));
    // No email scope: who is the account.
    let t = k.sign(&with(i.claims(), "email", Value::Null));
    let p = auth.principal(Some(&t), false).await.unwrap();
    assert_eq!(p.who, "u-1");
    // In no org: signed in, but member of nothing (not the issuer's call).
    let t = k.sign(&with(i.claims(), "orgs", json!([])));
    let p = auth.principal(Some(&t), false).await.unwrap();
    assert!(p.orgs.is_empty() && !p.all);
    assert_eq!(i.asked.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_token_the_check_refuses_is_refused_without_asking_the_issuer() {
    let i = issuer().await;
    let k = Signer::new("k1");
    let other = Signer::new("k1");
    i.publish(&[&k]);
    let auth = Auth::new(Some(i.url.clone()));
    let c = i.claims();
    let now = now();
    let hmac = {
        // HS256 keyed with the published public key, under its kid.
        let header = json!({ "alg": "HS256", "kid": "k1", "typ": "JWT" });
        let signed = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(c.to_string().as_bytes())
        );
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, k.public());
        let tag = ring::hmac::sign(&key, signed.as_bytes());
        format!("{signed}.{}", b64(tag.as_ref()))
    };
    let unsigned = format!(
        "{}.{}.",
        b64(br#"{"alg":"none","kid":"k1"}"#),
        b64(c.to_string().as_bytes())
    );
    let tampered = {
        let t = k.sign(&c);
        let mut parts: Vec<&str> = t.split('.').collect();
        let more = with(
            c.clone(),
            "orgs",
            json!([{ "id": "o-9", "slug": "else", "role": "owner" }]),
        );
        let payload = b64(more.to_string().as_bytes());
        parts[1] = &payload;
        parts.join(".")
    };
    let device = json!({
        "iss": i.url, "aud": "fts-device", "sub": "u-1", "iat": now, "exp": now + 86400,
        "token_use": "device", "orgs": [{ "id": "o-1", "slug": "church", "role": "owner" }],
        "cnf": { "jwk": { "kty": "OKP", "crv": "Ed25519", "x": b64(&[7u8; 32]) } }
    });
    let cases = [
        ("expired", k.sign(&with(c.clone(), "exp", json!(now - 120)))),
        ("no exp", k.sign(&with(c.clone(), "exp", Value::Null))),
        (
            "issued in the future",
            k.sign(&with(c.clone(), "iat", json!(now + 600))),
        ),
        (
            "not valid yet",
            k.sign(&with(c.clone(), "nbf", json!(now + 600))),
        ),
        (
            "wrong iss",
            k.sign(&with(c.clone(), "iss", json!("https://evil.example"))),
        ),
        ("wrong aud", k.sign(&with(c.clone(), "aud", json!("drive")))),
        ("no aud", k.sign(&with(c.clone(), "aud", Value::Null))),
        (
            "id token",
            k.sign(&with(c.clone(), "token_use", json!("id"))),
        ),
        (
            "no token_use",
            k.sign(&with(c.clone(), "token_use", Value::Null)),
        ),
        ("wrong key", other.sign(&c)),
        ("tampered claims", tampered),
        ("alg none", unsigned),
        ("HS256 under an Ed25519 kid", hmac),
        (
            "device statement",
            k.sign_with(
                &json!({ "alg": "EdDSA", "kid": "k1", "typ": "device-statement+jwt" }),
                &device,
            ),
        ),
        // Even dressed as a JWT, its audience and use refuse it.
        ("device statement typ JWT", k.sign(&device)),
        (
            "device claims, access audience",
            k.sign(&with(device.clone(), "aud", json!(AUDIENCE))),
        ),
    ];
    for (what, token) in &cases {
        assert_eq!(
            auth.recheck(Some(token), false).await,
            Recheck::Refused,
            "{what}"
        );
    }
    assert_eq!(
        i.asked.load(Ordering::SeqCst),
        0,
        "the issuer is never asked"
    );
    // Within the clock skew: still good.
    let t = k.sign(&with(c.clone(), "exp", json!(now - 30)));
    assert_eq!(auth.recheck(Some(&t), false).await, Recheck::Still(ada()));
}

#[tokio::test]
async fn a_key_published_since_is_fetched_once_then_the_issuer_is_asked() {
    let i = issuer().await;
    let old = Signer::new("k1");
    let new = Signer::new("k2");
    i.publish(&[&old]);
    let mut auth = Auth::new(Some(i.url.clone()));
    // A minute, shortened.
    Arc::get_mut(auth.keys.as_mut().unwrap()).unwrap().refetch = Duration::from_millis(300);
    assert_eq!(
        auth.recheck(Some(&old.sign(&i.claims())), false).await,
        Recheck::Still(ada())
    );
    assert_eq!(i.jwks_fetched.load(Ordering::SeqCst), 1);
    // Rotation: the successor is published; a token it signed is taken
    // after one fetch.
    i.publish(&[&old, &new]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    let t = new.sign(&i.claims());
    assert_eq!(auth.recheck(Some(&t), false).await, Recheck::Still(ada()));
    assert_eq!(i.jwks_fetched.load(Ordering::SeqCst), 2);
    // Another unknown key within the minute: not fetched again, and the
    // issuer decides (it refuses this one).
    let stranger = Signer::new("k3");
    let t = stranger.sign(&i.claims());
    assert_eq!(auth.recheck(Some(&t), false).await, Recheck::Refused);
    assert_eq!(i.jwks_fetched.load(Ordering::SeqCst), 2);
    assert_eq!(i.asked.load(Ordering::SeqCst), 1);
    // ... and one it accepts.
    let t = stranger.sign(&with(i.claims(), "ok", json!(true)));
    assert_eq!(
        auth.recheck(Some(&t), false).await,
        Recheck::Still(church())
    );
    assert_eq!(i.jwks_fetched.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_restart_with_the_issuer_down_still_checks_tokens_from_the_kept_keys() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("issuer-keys.json");
    let i = issuer().await;
    let k = Signer::new("k1");
    i.publish(&[&k]);
    let token = k.sign(&i.claims());
    let first = Auth::keys_at(Some(i.url.clone()), file.clone());
    assert_eq!(
        first.recheck(Some(&token), false).await,
        Recheck::Still(ada())
    );
    let kept = std::fs::read_to_string(&file).unwrap();
    assert!(kept.contains(&b64(k.public())) && !kept.contains("\"d\""));
    drop(first);
    i.up.store(false, Ordering::SeqCst);
    let fetched = i.jwks_fetched.load(Ordering::SeqCst);
    let restarted = Auth::keys_at(Some(i.url.clone()), file);
    assert_eq!(
        restarted.recheck(Some(&token), false).await,
        Recheck::Still(ada())
    );
    let expired = k.sign(&with(i.claims(), "exp", json!(now() - 120)));
    assert_eq!(
        restarted.recheck(Some(&expired), false).await,
        Recheck::Refused
    );
    assert_eq!(i.asked.load(Ordering::SeqCst), 0);
    assert_eq!(i.jwks_fetched.load(Ordering::SeqCst), fetched);
}

#[tokio::test]
async fn hs256_tokens_and_tokens_without_orgs_go_to_the_issuer() {
    let i = issuer().await;
    let k = Signer::new("k1");
    i.publish(&[&k]);
    let auth = Auth::new(Some(i.url.clone()));
    // Signed HS256 with the issuer's secret (kid `primary`): only it knows.
    let legacy = jwt(&json!({ "ok": true, "exp": now() + 900 }));
    assert_eq!(
        auth.recheck(Some(&legacy), false).await,
        Recheck::Still(church())
    );
    assert_eq!(i.asked.load(Ordering::SeqCst), 1);
    // A good signature but no `orgs` (a first-party token minted before
    // the issuer added them): the issuer says which orgs.
    let bare = k.sign(&with(
        with(i.claims(), "orgs", Value::Null),
        "ok",
        json!(true),
    ));
    assert_eq!(
        auth.recheck(Some(&bare), false).await,
        Recheck::Still(church())
    );
    assert_eq!(i.asked.load(Ordering::SeqCst), 2);
    // An opaque token, as before.
    assert_eq!(auth.recheck(Some("opaque"), false).await, Recheck::Refused);
    assert_eq!(i.asked.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn no_keys_at_all_means_the_issuer_decides() {
    let i = issuer().await;
    let k = Signer::new("k1");
    i.publish(&[]);
    let auth = Auth::new(Some(i.url.clone()));
    let t = k.sign(&with(i.claims(), "ok", json!(true)));
    assert_eq!(
        auth.recheck(Some(&t), false).await,
        Recheck::Still(church())
    );
    assert_eq!(i.asked.load(Ordering::SeqCst), 1);
}

#[test]
fn the_jwks_max_age_is_read() {
    assert_eq!(max_age("public, max-age=300"), Some(300));
    assert_eq!(max_age("max-age=60, must-revalidate"), Some(60));
    assert_eq!(max_age("no-store"), None);
}

#[test]
fn claims_are_held_to_the_issuer_and_its_audience() {
    let c = json!({ "iss": "https://auth.example/", "aud": [AUDIENCE, "x"], "sub": "u",
                    "iat": 100, "exp": 1000, "token_use": "access",
                    "name": "Ada", "orgs": [{ "slug": "b" }, { "slug": "a" }, { "slug": "a" }] });
    let p = vouched(&c, "https://auth.example", 500).unwrap().unwrap();
    assert_eq!(
        (p.who.as_str(), p.orgs),
        ("Ada", vec!["a".to_string(), "b".to_string()])
    );
    assert!(vouched(&c, "https://auth.example", 1061).is_err());
    assert!(vouched(&c, "https://auth.example", 1060).is_ok());
    assert!(vouched(&c, "https://auth.example.evil", 500).is_err());
}
