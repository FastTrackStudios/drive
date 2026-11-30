//! Device statements (drive#183, `docs/auth.md`): the issuer vouches that
//! an iroh key is one of an account's devices, and peers check it here,
//! offline, with the same published keys as access tokens.
//!
//! A statement is a JWT the issuer signs `EdDSA` (`typ:
//! device-statement+jwt`, `aud: fts-device`, `token_use: device`, `sub`,
//! `orgs`, and `cnf.jwk` = the device's Ed25519 key), good for 24 hours.
//! It doesn't prove its holder has the key: the peer checks `cnf.jwk`
//! against the endpoint id iroh authenticated the connection as
//! ([`Vouched::is_for`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};

use super::local::{DEVICE_TYP, Jwt, Keys, SKEW, now};

/// The audience of every device statement.
pub const AUDIENCE: &str = "fts-device";

/// What a verified statement vouches for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vouched {
    /// The account (the issuer's user id).
    pub sub: String,
    /// The account's orgs when it was signed (slugs).
    pub orgs: Vec<String>,
    /// The device's Ed25519 public key (its iroh endpoint id's bytes).
    pub key: [u8; 32],
    /// When it was signed and when it runs out (Unix seconds).
    pub iat: u64,
    pub exp: u64,
}

impl Vouched {
    /// Whether it names this key (the connection's authenticated id).
    pub fn is_for(&self, key: &[u8; 32]) -> bool {
        &self.key == key
    }

    /// Whether it still holds at `now` (with the clock skew allowed).
    pub fn current(&self, now: u64) -> bool {
        now <= self.exp.saturating_add(SKEW)
    }
}

/// The org whose members may use `space`, decided exactly as the node
/// decides it for a signed-in person ([`crate::rooms::Rooms::may`] on the
/// space's registry): the org its registry document (`<space>/drive:space`)
/// is in. A space is its org; `--space-org` (`cody` → `codywright`) only
/// renames documents from before org-scoped ids once, so after it the
/// space *is* `codywright` and nothing maps names at check time. None: the
/// name is not an org slug, and the node lets nobody in by org either.
pub fn org_of_space(space: &str) -> Option<String> {
    drive_proto::org_of(&drive_files::space_doc(space)).map(str::to_string)
}

/// Whose devices a Drive lets in: its own account's, and the space's org's.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// This Drive's account (from its own statement).
    pub sub: Option<String>,
    /// The space's org (slug): its members' devices are let in too.
    pub org: Option<String>,
}

impl Policy {
    /// The policy of a Drive of `space`, of account `sub`: the org is
    /// [`org_of_space`], the one the node checks a token's holder against.
    pub fn of_space(sub: Option<String>, space: &str) -> Policy {
        Policy {
            sub,
            org: org_of_space(space),
        }
    }

    pub fn admits(&self, v: &Vouched) -> bool {
        self.sub.as_deref().is_some_and(|s| s == v.sub)
            || self
                .org
                .as_deref()
                .is_some_and(|o| v.orgs.iter().any(|x| x == o))
    }
}

/// Checks statements with the issuer's published keys (kept on disk, so a
/// Drive restarted offline still checks them).
#[derive(Clone)]
pub struct Verifier {
    issuer: String,
    keys: Arc<Keys>,
}

impl Verifier {
    /// For statements of `issuer`, its keys kept at `file`.
    pub fn new(issuer: &str, file: Option<PathBuf>) -> Verifier {
        let issuer = issuer.trim_end_matches('/').to_string();
        Verifier {
            keys: Arc::new(Keys::new(issuer.clone(), file)),
            issuer,
        }
    }

    /// The least time between two fetches of the keys (default a minute;
    /// tests: less).
    pub fn refetch_every(mut self, every: Duration) -> Verifier {
        if let Some(k) = Arc::get_mut(&mut self.keys) {
            k.refetch = every;
        }
        self
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Check `statement`: signed by the issuer, a device statement, current.
    /// Whose key it names and whether that account is let in are the
    /// caller's ([`Vouched::is_for`], [`Policy::admits`]).
    pub async fn verify(&self, statement: &str) -> Result<Vouched, String> {
        let jwt = Jwt::parse(statement).ok_or("not a JWT")?;
        let typ = jwt.header["typ"].as_str().unwrap_or_default();
        if !typ.eq_ignore_ascii_case(DEVICE_TYP) {
            return Err("not a device statement".into());
        }
        // The algorithm is the key's, never the header's choice.
        if jwt.header["alg"].as_str() != Some("EdDSA") {
            return Err("not signed EdDSA".into());
        }
        let kid = jwt.header["kid"].as_str().unwrap_or_default();
        let key = self
            .keys
            .key_for(kid)
            .await
            .ok_or("no published key with the statement's kid")?;
        let public = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key);
        public
            .verify(jwt.signed.as_bytes(), &jwt.signature)
            .map_err(|_| "the signature does not verify")?;
        let claims = jwt.claims.ok_or("the claims can't be read")?;
        vouched(&claims, &self.issuer, now())
    }
}

/// What verified claims vouch for, or why they must not be taken.
pub(crate) fn vouched(c: &serde_json::Value, issuer: &str, now: u64) -> Result<Vouched, String> {
    if c["iss"].as_str().map(|i| i.trim_end_matches('/')) != Some(issuer) {
        return Err("another issuer".into());
    }
    let aud_ok = match &c["aud"] {
        serde_json::Value::String(a) => a == AUDIENCE,
        serde_json::Value::Array(a) => a.iter().any(|a| a == AUDIENCE),
        _ => false,
    };
    if !aud_ok {
        return Err("another audience".into());
    }
    if c["token_use"] != "device" {
        return Err("not a device statement".into());
    }
    let exp = c["exp"].as_u64().ok_or("no exp")?;
    if now > exp.saturating_add(SKEW) {
        return Err("expired".into());
    }
    let iat = c["iat"].as_u64().ok_or("no iat")?;
    if iat > now.saturating_add(SKEW) {
        return Err("issued in the future".into());
    }
    if let Some(nbf) = c.get("nbf").filter(|v| !v.is_null()) {
        let nbf = nbf.as_u64().ok_or("an unreadable nbf")?;
        if nbf > now.saturating_add(SKEW) {
            return Err("not valid yet".into());
        }
    }
    let sub = c["sub"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("no sub")?
        .to_string();
    let jwk = &c["cnf"]["jwk"];
    if jwk["kty"] != "OKP" || jwk["crv"] != "Ed25519" {
        return Err("the device key is not Ed25519".into());
    }
    let key: [u8; 32] = jwk["x"]
        .as_str()
        .and_then(|x| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(x)
                .ok()
        })
        .and_then(|b| b.try_into().ok())
        .ok_or("an unreadable device key")?;
    let mut orgs: Vec<String> = c["orgs"]
        .as_array()
        .map(|l| {
            l.iter()
                .filter_map(|o| o["slug"].as_str().filter(|s| !s.is_empty()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    orgs.sort();
    orgs.dedup();
    Ok(Vouched {
        sub,
        orgs,
        key,
        iat,
        exp,
    })
}

/// What the issuer answers `POST /auth/devices/statement`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Issued {
    pub statement: String,
    #[serde(default)]
    pub kid: String,
    #[serde(default)]
    pub expires_at: serde_json::Value,
}

/// Ask `issuer` to vouch for `key` (32 bytes) as a device of the account
/// whose session or access token `bearer` is. The bearer goes only in the
/// `Authorization` header; neither it nor the statement is logged.
pub async fn request(
    http: &reqwest::Client,
    issuer: &str,
    bearer: &str,
    key: &[u8; 32],
) -> Result<Issued, String> {
    let issuer = issuer.trim_end_matches('/');
    let public_key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key);
    let r = http
        .post(format!("{issuer}/auth/devices/statement"))
        .bearer_auth(bearer)
        .json(&serde_json::json!({ "public_key": public_key }))
        .send()
        .await
        .map_err(|e| format!("the issuer is unreachable: {}", e.without_url()))?;
    let status = r.status();
    if !status.is_success() {
        return Err(format!("the issuer answered {status}"));
    }
    r.json::<Issued>()
        .await
        .map_err(|e| format!("the issuer's answer: {}", e.without_url()))
}

/// A stand-in issuer for tests (here and in the crates that use this
/// one): fresh Ed25519 keys, discovery, the JWKS, and the statement route.
/// Never the real issuer, never real credentials.
#[doc(hidden)]
pub mod stand_in {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use base64::Engine;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::{Value, json};

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Who the statement route vouches for, for which bearer.
    #[derive(Clone, Debug)]
    pub struct Account {
        pub bearer: String,
        pub sub: String,
        pub orgs: Vec<String>,
    }

    #[derive(Clone)]
    pub struct StandIn {
        pub url: String,
        pair: Arc<Ed25519KeyPair>,
        kid: String,
        /// While false, every route answers 503.
        pub up: Arc<AtomicBool>,
        /// How many statements it signed through its route.
        pub signed: Arc<AtomicUsize>,
        /// How long its statements last (seconds).
        pub lifetime: Arc<Mutex<i64>>,
        accounts: Arc<Mutex<Vec<Account>>>,
    }

    impl StandIn {
        pub async fn start() -> StandIn {
            use axum::http::{HeaderMap, StatusCode};
            use axum::routing::{get, post};
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", l.local_addr().unwrap());
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
            let pair = Arc::new(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap());
            let me = StandIn {
                url: url.clone(),
                kid: format!("k-{}", &b64(pair.public_key().as_ref())[..8]),
                pair,
                up: Arc::new(AtomicBool::new(true)),
                signed: Arc::new(AtomicUsize::new(0)),
                lifetime: Arc::new(Mutex::new(24 * 3600)),
                accounts: Arc::new(Mutex::new(Vec::new())),
            };
            let discovery = {
                let (up, url) = (me.up.clone(), url.clone());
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
                let (up, jwk) = (me.up.clone(), me.jwk());
                move || async move {
                    if !up.load(Ordering::SeqCst) {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    Ok((
                        [(axum::http::header::CACHE_CONTROL, "public, max-age=300")],
                        axum::Json(json!({ "keys": [jwk] })),
                    ))
                }
            };
            let route = {
                let signer = me.clone();
                move |h: HeaderMap, body: axum::Json<Value>| {
                    let signer = signer.clone();
                    async move {
                        if !signer.up.load(Ordering::SeqCst) {
                            return Err(StatusCode::SERVICE_UNAVAILABLE);
                        }
                        let bearer = h
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|v| v.strip_prefix("Bearer "))
                            .unwrap_or_default()
                            .to_string();
                        let Some(a) = signer
                            .accounts
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|a| a.bearer == bearer)
                            .cloned()
                        else {
                            return Err(StatusCode::UNAUTHORIZED);
                        };
                        let key: [u8; 32] = body["public_key"]
                            .as_str()
                            .and_then(|k| {
                                base64::engine::general_purpose::URL_SAFE_NO_PAD
                                    .decode(k)
                                    .ok()
                            })
                            .and_then(|b| b.try_into().ok())
                            .ok_or(StatusCode::BAD_REQUEST)?;
                        let life = *signer.lifetime.lock().unwrap();
                        let statement = signer.statement(&key, &a.sub, &a.orgs, life);
                        signer.signed.fetch_add(1, Ordering::SeqCst);
                        Ok(axum::Json(json!({
                            "statement": statement, "kid": signer.kid,
                            "expires_at": super::now() as i64 + life
                        })))
                    }
                }
            };
            let app = axum::Router::new()
                .route("/.well-known/openid-configuration", get(discovery))
                .route("/auth/jwt/jwks", get(jwks))
                .route("/auth/devices/statement", post(route));
            tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
            me
        }

        /// Its public key, as its JWKS lists it.
        pub fn jwk(&self) -> Value {
            json!({ "kty": "OKP", "crv": "Ed25519", "x": b64(self.pair.public_key().as_ref()),
                    "kid": self.kid, "alg": "EdDSA", "use": "sig" })
        }

        /// The statement route vouches for `account`'s devices.
        pub fn account(&self, bearer: &str, sub: &str, orgs: &[&str]) {
            self.accounts.lock().unwrap().push(Account {
                bearer: bearer.into(),
                sub: sub.into(),
                orgs: orgs.iter().map(|o| o.to_string()).collect(),
            });
        }

        /// The claims of a statement for `key`, lasting `life` seconds from now.
        pub fn claims(&self, key: &[u8; 32], sub: &str, orgs: &[String], life: i64) -> Value {
            let now = super::now() as i64;
            let orgs: Vec<Value> = orgs
                .iter()
                .enumerate()
                .map(|(i, o)| json!({ "id": format!("o-{i}"), "slug": o, "role": "member" }))
                .collect();
            json!({
                "iss": self.url, "aud": super::AUDIENCE, "sub": sub,
                "iat": now.min(now + life - 1), "exp": now + life, "token_use": "device",
                "orgs": orgs,
                "cnf": { "jwk": { "kty": "OKP", "crv": "Ed25519", "x": b64(key) } }
            })
        }

        /// A token with this header and these claims, signed by its key.
        pub fn sign_with(&self, header: &Value, claims: &Value) -> String {
            let signed = format!(
                "{}.{}",
                b64(header.to_string().as_bytes()),
                b64(claims.to_string().as_bytes())
            );
            let sig = self.pair.sign(signed.as_bytes());
            format!("{signed}.{}", b64(sig.as_ref()))
        }

        pub fn sign(&self, claims: &Value) -> String {
            self.sign_with(
                &json!({ "alg": "EdDSA", "kid": self.kid, "typ": "device-statement+jwt" }),
                claims,
            )
        }

        /// A statement for `key`, as the route signs them.
        pub fn statement(&self, key: &[u8; 32], sub: &str, orgs: &[String], life: i64) -> String {
            self.sign(&self.claims(key, sub, orgs, life))
        }
    }
}

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;
