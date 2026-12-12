//! Checking an access token here, with the issuer's published keys
//! (#215 phase 2a, `docs/auth.md`): the issuer signs access tokens with
//! Ed25519 (`EdDSA`) and lists the public keys in its JWKS, so a Drive
//! verifies them itself, offline too, and asks the issuer only about the
//! tokens it can't decide (signed HS256, a key it doesn't know, no `orgs`).
//!
//! The keys are kept on disk in the server's data folder, so a Drive
//! restarted with the issuer unreachable still checks tokens. They are
//! fetched again when the JWKS's `max-age` says (an hour at most), and when
//! a token names a key that isn't known (at most once a minute).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::Principal;

/// The audience of every access token the issuer mints.
pub(crate) const AUDIENCE: &str = "architect-auth";

/// Clock skew allowed on `exp`, `nbf` and `iat`, in seconds.
pub(crate) const SKEW: u64 = 60;

/// Keys are fetched again after the JWKS's `max-age`, and at least this
/// often whatever it says.
const MOST: u64 = 3600;

/// ... and at most this often (a `max-age` of 0 doesn't mean every request).
const LEAST: u64 = 60;

/// How long a fetch of discovery or the JWKS may take.
const FETCH: Duration = Duration::from_secs(5);

/// The `typ` of the issuer's device statements (drive#183): never an
/// access token.
pub(crate) const DEVICE_TYP: &str = "device-statement+jwt";

/// What the local check says of a token.
#[derive(Debug, PartialEq)]
pub(crate) enum Local {
    /// Signed by the issuer, current, and says who and which orgs.
    Accepted(Principal),
    /// Not to be taken, and not worth asking the issuer about.
    Refused(String),
    /// Can't be decided here: the issuer is asked, as before.
    Undecided(String),
}

/// One Ed25519 public key from the JWKS.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Key {
    kid: String,
    /// The 32-byte public key, base64url.
    x: String,
}

/// The keys as fetched, as kept on disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Saved {
    /// When they were fetched (Unix seconds).
    fetched_at: u64,
    /// How long they are good for (seconds), from the JWKS's `max-age`.
    ttl: u64,
    keys: Vec<Key>,
}

impl Saved {
    fn key(&self, kid: &str) -> Option<[u8; 32]> {
        let k = self.keys.iter().find(|k| k.kid == kid)?;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&k.x)
            .ok()?
            .try_into()
            .ok()
    }
}

#[derive(Default)]
struct State {
    /// The disk copy has been read (once).
    loaded: bool,
    saved: Option<Saved>,
    /// When a fetch last started (a refresh at most once a minute).
    tried: Option<Instant>,
    /// The last fetch failed (said once, and again when one works).
    failing: bool,
}

/// The issuer's keys, and the check made with them.
pub(crate) struct Keys {
    issuer: String,
    file: Option<PathBuf>,
    http: reqwest::Client,
    state: Mutex<State>,
    /// The least time between two fetches (tests: zero).
    pub(crate) refetch: Duration,
}

impl Keys {
    pub(crate) fn new(issuer: String, file: Option<PathBuf>) -> Keys {
        Keys {
            issuer,
            file,
            http: reqwest::Client::builder()
                .timeout(FETCH)
                .build()
                .expect("an HTTP client"),
            state: Mutex::new(State::default()),
            refetch: Duration::from_secs(LEAST),
        }
    }

    /// Check `token` here.
    pub(crate) async fn check(self: &Arc<Self>, token: &str) -> Local {
        let Some(jwt) = Jwt::parse(token) else {
            return Local::Undecided("not a JWT".into());
        };
        if jwt.header["typ"]
            .as_str()
            .is_some_and(|t| t.eq_ignore_ascii_case(DEVICE_TYP))
        {
            return Local::Refused("a device statement is not an access token".into());
        }
        let Some(alg) = jwt.header["alg"].as_str() else {
            return Local::Refused("the token names no algorithm".into());
        };
        if alg.eq_ignore_ascii_case("none") {
            return Local::Refused("an unsigned token (alg none)".into());
        }
        let kid = jwt.header["kid"].as_str().unwrap_or_default();
        let saved = self.keys(false).await;
        let known = saved.as_ref().and_then(|s| s.key(kid));
        if alg != "EdDSA" {
            // The algorithm comes from the key, never the header: a token
            // naming an Ed25519 key with another algorithm (HS256 keyed with
            // the public key, say) is forged.
            if known.is_some() {
                return Local::Refused(format!("{alg} under an Ed25519 key"));
            }
            return Local::Undecided(format!("signed {alg}: only the issuer can check it"));
        }
        if kid.is_empty() {
            return Local::Undecided("an EdDSA token names no key".into());
        }
        let key = match known {
            Some(k) => k,
            // A key published since: fetched again, at most once a minute.
            None => match self.keys(true).await.and_then(|s| s.key(kid)) {
                Some(k) => k,
                None => return Local::Undecided("no published key with the token's kid".into()),
            },
        };
        let public = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key);
        if public
            .verify(jwt.signed.as_bytes(), &jwt.signature)
            .is_err()
        {
            return Local::Refused("the signature does not verify".into());
        }
        let Some(claims) = jwt.claims else {
            return Local::Refused("the claims can't be read".into());
        };
        match vouched(&claims, &self.issuer, now()) {
            Ok(Some(p)) => Local::Accepted(p),
            Ok(None) => Local::Undecided("the token carries no orgs".into()),
            Err(why) => Local::Refused(why),
        }
    }

    /// The Ed25519 key `kid` names: the kept keys, fetched again (at most
    /// once within [`Keys::refetch`]) when it isn't among them.
    pub(crate) async fn key_for(self: &Arc<Self>, kid: &str) -> Option<[u8; 32]> {
        if kid.is_empty() {
            return None;
        }
        if let Some(k) = self.keys(false).await.and_then(|s| s.key(kid)) {
            return Some(k);
        }
        self.keys(true).await.and_then(|s| s.key(kid))
    }

    /// The keys: the disk copy on first use, fetched when there are none,
    /// when they are due (in the background), or on `unknown` (a token
    /// named a key they don't have). Never fetched twice within
    /// [`Keys::refetch`].
    async fn keys(self: &Arc<Self>, unknown: bool) -> Option<Saved> {
        let mut st = self.state.lock().await;
        if !st.loaded {
            st.loaded = true;
            st.saved = self.file.as_ref().and_then(|f| {
                let bytes = std::fs::read(f).ok()?;
                serde_json::from_slice(&bytes).ok()
            });
        }
        let may = st.tried.is_none_or(|t| t.elapsed() >= self.refetch);
        let due = st
            .saved
            .as_ref()
            .is_none_or(|s| now() >= s.fetched_at.saturating_add(s.ttl));
        if !may || !(due || unknown) {
            return st.saved.clone();
        }
        st.tried = Some(Instant::now());
        if st.saved.is_some() && !unknown {
            // Due: what is kept is still used while it's fetched.
            let me = self.clone();
            tokio::spawn(async move { me.refresh().await });
            return st.saved.clone();
        }
        drop(st);
        self.refresh().await;
        self.state.lock().await.saved.clone()
    }

    /// Fetch the keys, keep them (and on disk), or say why not.
    async fn refresh(&self) {
        let fetched = self.fetch().await;
        let mut st = self.state.lock().await;
        match fetched {
            Ok(saved) => {
                if st.failing || st.saved.as_ref().map(|s| &s.keys) != Some(&saved.keys) {
                    tracing::info!(
                        auth.keys = saved.keys.len(),
                        auth.keys_ttl_s = saved.ttl,
                        "fetched the issuer's signing keys"
                    );
                }
                st.failing = false;
                if let Some(f) = &self.file
                    && let Err(e) = write(f, &saved)
                {
                    tracing::warn!(error = %e, path = %f.display(), "the issuer's signing keys could not be kept on disk");
                }
                st.saved = Some(saved);
            }
            Err(why) => {
                if !st.failing {
                    tracing::warn!(auth.why = %why, auth.keys_kept = st.saved.as_ref().map_or(0, |s| s.keys.len()), "the issuer's signing keys could not be fetched; the kept ones are used");
                }
                st.failing = true;
            }
        }
    }

    async fn fetch(&self) -> Result<Saved, String> {
        let issuer = &self.issuer;
        // Discovery says where the JWKS is; the issuer's own path otherwise.
        let jwks_uri = match self
            .http
            .get(format!("{issuer}/.well-known/openid-configuration"))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => {
                let d: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
                if let Some(said) = d["issuer"].as_str()
                    && said.trim_end_matches('/') != issuer
                {
                    return Err(format!("discovery names another issuer ({said})"));
                }
                d["jwks_uri"].as_str().map(str::to_string)
            }
            _ => None,
        }
        .unwrap_or_else(|| format!("{issuer}/auth/jwt/jwks"));
        let r = self
            .http
            .get(&jwks_uri)
            .send()
            .await
            .map_err(|e| format!("the issuer is unreachable: {e}"))?;
        if !r.status().is_success() {
            return Err(format!("the JWKS answered {}", r.status()));
        }
        let ttl = r
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok())
            .and_then(max_age)
            .map_or(MOST, |s| s.clamp(LEAST, MOST));
        let set: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
        let keys = set["keys"]
            .as_array()
            .ok_or("the JWKS has no keys list")?
            .iter()
            .filter_map(ed25519)
            .collect();
        Ok(Saved {
            fetched_at: now(),
            ttl,
            keys,
        })
    }
}

/// An Ed25519 signing key from a JWK, or `None` for any other kind.
fn ed25519(k: &serde_json::Value) -> Option<Key> {
    let is = |field: &str, want: &str| k[field].as_str() == Some(want);
    let absent_or = |field: &str, want: &str| k[field].is_null() || is(field, want);
    if !(is("kty", "OKP") && is("crv", "Ed25519") && absent_or("alg", "EdDSA")) {
        return None;
    }
    if !absent_or("use", "sig") {
        return None;
    }
    let kid = k["kid"].as_str().filter(|s| !s.is_empty())?;
    let x = k["x"].as_str()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(x)
        .ok()?;
    (bytes.len() == 32).then(|| Key {
        kid: kid.to_string(),
        x: x.to_string(),
    })
}

/// The `max-age` of a `Cache-Control` value.
fn max_age(cc: &str) -> Option<u64> {
    cc.split(',')
        .find_map(|d| d.trim().strip_prefix("max-age=")?.trim().parse().ok())
}

/// Keep `saved` at `file`, whole or not at all.
fn write(file: &std::path::Path, saved: &Saved) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(saved)?)?;
    std::fs::rename(&tmp, file)
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A JWT's parts.
pub(crate) struct Jwt {
    pub(crate) header: serde_json::Value,
    /// `None` when the payload isn't JSON (refused once the signature holds).
    pub(crate) claims: Option<serde_json::Value>,
    /// What the signature covers: `header.payload` as sent.
    pub(crate) signed: String,
    pub(crate) signature: Vec<u8>,
}

impl Jwt {
    pub(crate) fn parse(token: &str) -> Option<Jwt> {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let mut parts = token.split('.');
        let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let header: serde_json::Value = serde_json::from_slice(&b64.decode(h).ok()?).ok()?;
        if !header.is_object() {
            return None;
        }
        let claims = b64
            .decode(p)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        Some(Jwt {
            header,
            claims,
            signed: format!("{h}.{p}"),
            signature: b64.decode(s).unwrap_or_default(),
        })
    }
}

/// Who a verified token's claims vouch for: `Ok(None)` when they carry no
/// `orgs` (a third-party token, or one from before the issuer added them),
/// for the issuer to decide; `Err` when they must not be taken.
fn vouched(c: &serde_json::Value, issuer: &str, now: u64) -> Result<Option<Principal>, String> {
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
    if c["token_use"] != "access" {
        return Err("not an access token".into());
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
        .ok_or("no sub")?;
    let Some(list) = c["orgs"].as_array() else {
        return Ok(None);
    };
    let mut orgs: Vec<String> = list
        .iter()
        .filter_map(|o| o["slug"].as_str().filter(|s| !s.is_empty()))
        .map(str::to_string)
        .collect();
    orgs.sort();
    orgs.dedup();
    // Who, as userinfo said it before: the email, else the name, else sub.
    let who = c["email"]
        .as_str()
        .or(c["name"].as_str())
        .unwrap_or(sub)
        .to_string();
    Ok(Some(Principal {
        who,
        orgs,
        all: false,
    }))
}

#[cfg(test)]
#[path = "local_tests.rs"]
pub(crate) mod tests;
