//! Who is asking, and which orgs they are in: the auth server (the issuer,
//! `--issuer https://auth.fasttrackstudio.app`) is the one place people,
//! orgs and memberships live; the node only asks it.
//!
//! A browser signs in with the issuer (OIDC, PKCE, client `drive`) and
//! hands the node its access token: in the sync handshake, and as a
//! `Bearer` on HTTP. The node asks the issuer which orgs that token's
//! person is in (`POST /auth/organization/list`, allowed to first-party
//! clients) and who they are (`/oauth2/userinfo` or `/auth/whoami`), and keeps the answer a
//! minute. A person may read and write the documents of their orgs, and of
//! projects other orgs shared with one of them.
//!
//! An access token the issuer signed with Ed25519 is checked here instead
//! ([`local`]): its signature against the issuer's published keys (kept on
//! disk, so it works offline), and its `orgs` claim gives the same answer
//! `organization/list` would. Only a token that can't be decided that way
//! (signed HS256, an unknown key, no `orgs`) is asked about; one it refuses
//! is refused without asking. `docs/auth.md` has the whole of it.
//!
//! Without an issuer the node is open (development). A connection from
//! this computer itself (loopback, not forwarded by a proxy) is trusted
//! either way: it is this machine's own agent, or someone at its keyboard.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use axum::http::HeaderMap;
use tokio::sync::Mutex;

pub mod device;
pub(crate) mod local;

/// How long an answer from the issuer is kept.
const KEEP: Duration = Duration::from_secs(60);

/// How long a token the issuer accepted is still taken while the issuer
/// cannot be reached (never past the token's own `exp`), so a blip at the
/// issuer doesn't sign everyone out.
const GRACE: Duration = Duration::from_secs(15 * 60);

/// How long the issuer is tried again after it could not be reached.
const RETRY: Duration = Duration::from_millis(250);

/// Who a request or a connection is.
#[derive(Clone, Debug, PartialEq)]
pub struct Principal {
    /// Their issuer-confirmed email, if available; `this computer` for a trusted local one.
    pub who: String,
    /// The orgs they are in (slugs).
    pub orgs: Vec<String>,
    /// Everything (no issuer, or this computer itself).
    pub all: bool,
}

impl Principal {
    pub fn everyone(who: &str) -> Principal {
        Principal {
            who: who.into(),
            orgs: Vec::new(),
            all: true,
        }
    }

    pub fn member_of(&self, org: &str) -> bool {
        self.all || self.orgs.iter().any(|o| o == org)
    }

    /// A guest of the sandbox session in `space` (sandbox.rs): in that
    /// space and nowhere else.
    pub fn sandbox_guest(space: &str) -> Principal {
        Principal {
            who: crate::sandbox::GUEST.into(),
            orgs: vec![space.to_string()],
            all: false,
        }
    }

    /// Whether this is a sandbox guest (no person is ever called that).
    pub fn is_sandbox_guest(&self) -> bool {
        !self.all && self.who == crate::sandbox::GUEST
    }
}

/// What the issuer says of a token asked about again (a live connection).
#[derive(Debug, PartialEq)]
pub enum Recheck {
    /// Still good: who it is now.
    Still(Principal),
    /// Refused: expired, revoked, or the person is gone.
    Refused,
    /// The issuer could not be asked; nothing is known.
    Unknown,
}

pub struct Auth {
    pub issuer: Option<String>,
    http: reqwest::Client,
    /// Tokens the issuer accepted, by their hash: when, and as whom.
    cache: Mutex<HashMap<[u8; 32], (Instant, Principal)>>,
    /// Tokens the issuer refused, by their hash, and when: not asked (or
    /// logged) about again for [`KEEP`].
    refused: Mutex<HashMap<[u8; 32], Instant>>,
    /// The issuer could not be reached the last time it was asked (said
    /// once, and again when it answers).
    down: AtomicBool,
    keep: Duration,
    grace: Duration,
    /// An org's members, by its slug, as the issuer last said.
    members: Mutex<HashMap<String, (Instant, Vec<drive_proto::OrgMember>)>>,
    /// The issuer's published keys, for the tokens checked here.
    keys: Option<Arc<local::Keys>>,
    /// The sandbox's guests, when the node runs one: the token its gate
    /// gives them, and whether the sandbox is on.
    guest: std::sync::OnceLock<(String, Principal, Arc<crate::sandbox::Sandbox>)>,
}

impl Auth {
    /// Keys fetched from the issuer are kept in memory only: see
    /// [`Auth::keys_at`].
    pub fn new(issuer: Option<String>) -> Auth {
        Auth::with_keys(issuer, None)
    }

    /// As [`Auth::new`], keeping the issuer's signing keys at `file` (in
    /// the server's data folder) so a node restarted offline still checks
    /// tokens.
    pub fn keys_at(issuer: Option<String>, file: PathBuf) -> Auth {
        Auth::with_keys(issuer, Some(file))
    }

    fn with_keys(issuer: Option<String>, file: Option<PathBuf>) -> Auth {
        let issuer = issuer.map(|i| i.trim_end_matches('/').to_string());
        Auth {
            keys: issuer.clone().map(|i| Arc::new(local::Keys::new(i, file))),
            issuer,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .expect("an HTTP client"),
            cache: Mutex::new(HashMap::new()),
            refused: Mutex::new(HashMap::new()),
            down: AtomicBool::new(false),
            keep: KEEP,
            grace: GRACE,
            members: Mutex::new(HashMap::new()),
            guest: std::sync::OnceLock::new(),
        }
    }

    /// Take the token the sandbox's gate gives guests as theirs, for as
    /// long as the sandbox is on.
    pub fn allow_guest(&self, sandbox: Arc<crate::sandbox::Sandbox>) {
        let p = Principal::sandbox_guest(sandbox.space());
        let _ = self.guest.set((sandbox.token().to_string(), p, sandbox));
    }

    /// Take `token` as `p`'s for a minute without asking the issuer (tests).
    #[doc(hidden)]
    pub async fn remember(&self, token: &str, p: Principal) {
        let key: [u8; 32] = *blake3::hash(token.as_bytes()).as_bytes();
        self.cache.lock().await.insert(key, (Instant::now(), p));
    }

    /// Take `token` as refused by the issuer just now (tests).
    #[cfg(test)]
    pub(crate) async fn refuse(&self, token: &str) {
        let key: [u8; 32] = *blake3::hash(token.as_bytes()).as_bytes();
        self.refused.lock().await.insert(key, Instant::now());
    }

    /// Forget what the issuer said of `token` (tests: as if a minute passed).
    #[doc(hidden)]
    pub async fn forget(&self, token: &str) {
        let key: [u8; 32] = *blake3::hash(token.as_bytes()).as_bytes();
        self.cache.lock().await.remove(&key);
        self.refused.lock().await.remove(&key);
    }

    /// Who this is: `None` when the node needs a sign-in and has none (or
    /// a token the issuer refuses, or the issuer cannot be reached).
    pub async fn principal(&self, token: Option<&str>, local: bool) -> Option<Principal> {
        match self.recheck(token, local).await {
            Recheck::Still(p) => Some(p),
            Recheck::Refused | Recheck::Unknown => None,
        }
    }

    /// As [`Auth::principal`], telling a refused token from an issuer that
    /// could not be asked (a live connection keeps going through the
    /// latter, and ends on the former).
    pub async fn recheck(&self, token: Option<&str>, local: bool) -> Recheck {
        let Some(issuer) = &self.issuer else {
            return Recheck::Still(Principal::everyone("anyone (no issuer)"));
        };
        if let Some((guest, p, sandbox)) = self.guest.get()
            && token.is_some_and(|t| t.trim() == guest)
        {
            return if sandbox.on() {
                Recheck::Still(p.clone())
            } else {
                Recheck::Refused
            };
        }
        if local && token.is_none() {
            return Recheck::Still(Principal::everyone("this computer"));
        }
        let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) else {
            return Recheck::Refused;
        };
        let key: [u8; 32] = *blake3::hash(token.as_bytes()).as_bytes();
        // Checked here when it can be: no issuer needed.
        if let Some(keys) = &self.keys {
            match keys.check(token).await {
                local::Local::Accepted(p) => return Recheck::Still(p),
                local::Local::Refused(why) => {
                    self.cache.lock().await.remove(&key);
                    let mut refused = self.refused.lock().await;
                    let keep = self.keep;
                    refused.retain(|_, at| at.elapsed() < keep);
                    // Said once a minute per token, not on every request.
                    if let std::collections::hash_map::Entry::Vacant(e) = refused.entry(key) {
                        e.insert(Instant::now());
                        tracing::warn!(auth.outcome = "refused", auth.why = %why, auth.checked = "here", "a token was refused");
                    }
                    return Recheck::Refused;
                }
                local::Local::Undecided(_) => {}
            }
        }
        // What the issuer said is never taken for a token past its `exp`:
        // it is asked (and says no).
        let expired = token_expiry(token).is_some_and(|exp| exp <= SystemTime::now());
        let kept = if expired {
            None
        } else {
            self.cache.lock().await.get(&key).cloned()
        };
        if let Some((at, p)) = &kept
            && at.elapsed() < self.keep
        {
            return Recheck::Still(p.clone());
        }
        if let Some(at) = self.refused.lock().await.get(&key)
            && at.elapsed() < self.keep
        {
            return Recheck::Refused;
        }
        let mut asked = self.ask(issuer, token).await;
        if matches!(asked, Err(Asked::Unreachable(_))) {
            tokio::time::sleep(RETRY).await;
            asked = self.ask(issuer, token).await;
        }
        let p = match asked {
            Ok(p) => p,
            Err(Asked::Refused(why)) => {
                self.answered();
                tracing::warn!(auth.outcome = "refused", auth.why = %why, "the issuer did not accept a token");
                self.cache.lock().await.remove(&key);
                let mut refused = self.refused.lock().await;
                let keep = self.keep;
                refused.retain(|_, at| at.elapsed() < keep);
                refused.insert(key, Instant::now());
                return Recheck::Refused;
            }
            Err(Asked::Unreachable(why)) => {
                if !self.down.swap(true, Ordering::AcqRel) {
                    tracing::warn!(auth.outcome = "unknown", auth.why = %why, auth.grace_s = self.grace.as_secs(), "the issuer could not be asked about a token; tokens it accepted are taken a while longer");
                }
                // Accepted before, not long ago, and not expired: taken.
                return match kept {
                    Some((at, p)) if at.elapsed() < self.grace => Recheck::Still(p),
                    _ => Recheck::Unknown,
                };
            }
        };
        self.answered();
        let mut cache = self.cache.lock().await;
        let grace = self.grace;
        cache.retain(|_, (at, _)| at.elapsed() < grace);
        cache.insert(key, (Instant::now(), p.clone()));
        Recheck::Still(p)
    }

    /// The issuer answered: say so if it couldn't be reached before.
    fn answered(&self) {
        if self.down.swap(false, Ordering::AcqRel) {
            tracing::info!("the issuer answers again");
        }
    }

    /// Who is in `org`, as the issuer says (asked with the token of one of
    /// its members, which the caller has checked), kept a minute. Without
    /// an issuer nobody is listed: the node knows no people.
    pub async fn members(
        &self,
        token: Option<&str>,
        org: &str,
    ) -> Result<Vec<drive_proto::OrgMember>, String> {
        let Some(issuer) = &self.issuer else {
            return Ok(Vec::new());
        };
        if let Some((at, m)) = self.members.lock().await.get(org)
            && at.elapsed() < KEEP
        {
            return Ok(m.clone());
        }
        let token = token
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or("asking the issuer needs a sign-in")?;
        let post = |path: &str, body: String| {
            self.http
                .post(format!("{issuer}/auth/organization/{path}"))
                .bearer_auth(token)
                .header("content-type", "application/json")
                .body(body)
                .send()
        };
        let list: serde_json::Value = answer(post("list", "{}".into()).await).await?;
        let id = list
            .as_array()
            .into_iter()
            .flatten()
            .find(|b| b["organization"]["slug"] == org)
            .and_then(|b| b["organization"]["id"].as_str())
            .ok_or_else(|| format!("the issuer has no org {org} for this person"))?
            .to_string();
        let body = serde_json::json!({ "organization_id": id }).to_string();
        let found: serde_json::Value = answer(post("members", body).await).await?;
        let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        let mut members: Vec<drive_proto::OrgMember> = found
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| drive_proto::OrgMember {
                account: text(&m["user"]["id"]),
                email: text(&m["user"]["email"]),
                name: text(&m["user"]["name"]),
                image: text(&m["user"]["image"]),
                role: text(&m["member"]["role"]),
            })
            .filter(|m| !m.account.is_empty())
            .collect();
        members.sort_by(|a, b| {
            let key = |m: &drive_proto::OrgMember| {
                if m.name.is_empty() {
                    m.email.to_lowercase()
                } else {
                    m.name.to_lowercase()
                }
            };
            key(a).cmp(&key(b))
        });
        let mut cache = self.members.lock().await;
        cache.retain(|_, (at, _)| at.elapsed() < KEEP);
        cache.insert(org.to_string(), (Instant::now(), members.clone()));
        Ok(members)
    }

    async fn ask(&self, issuer: &str, token: &str) -> Result<Principal, Asked> {
        let orgs = self
            .http
            .post(format!("{issuer}/auth/organization/list"))
            .bearer_auth(token)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .map_err(|e| Asked::Unreachable(format!("the issuer is unreachable: {e}")))?;
        let status = orgs.status();
        if status.is_client_error() {
            return Err(Asked::Refused(format!("the issuer answered {status}")));
        }
        if !status.is_success() {
            return Err(Asked::Unreachable(format!("the issuer answered {status}")));
        }
        let list: serde_json::Value = orgs
            .json()
            .await
            .map_err(|e| Asked::Unreachable(e.to_string()))?;
        let mut slugs: Vec<String> = list
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|b| b["organization"]["slug"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        slugs.sort();
        slugs.dedup();
        // Device sessions use the account endpoint. Never use that endpoint
        // to fill in an email intentionally absent from an OAuth response.
        let response = self
            .http
            .get(format!("{issuer}/oauth2/userinfo"))
            .bearer_auth(token)
            .send()
            .await;
        let response = match response {
            Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
                self.http
                    .post(format!("{issuer}/auth/whoami"))
                    .bearer_auth(token)
                    .json(&serde_json::json!({"token": ""}))
                    .send()
                    .await
            }
            other => other,
        };
        let who = match response {
            Ok(r) if r.status().is_success() => r
                .json::<serde_json::Value>()
                .await
                .ok()
                .map(|v| account_email(&v))
                .unwrap_or_default(),
            _ => String::new(),
        };
        Ok(Principal {
            who,
            orgs: slugs,
            all: false,
        })
    }
}

// Some issuer responses omit verification metadata. Respect any explicit
// verification flag and never substitute a display name or subject.
fn account_email(value: &serde_json::Value) -> String {
    if value.get("email_verified").is_some_and(|flag| flag != true) {
        return String::new();
    }
    value["email"]
        .as_str()
        .map(str::trim)
        .filter(|s| {
            s.split_once('@').is_some_and(|(user, domain)| {
                !user.is_empty()
                    && !domain.is_empty()
                    && !domain.contains('@')
                    && !s.contains(char::is_whitespace)
            })
        })
        .unwrap_or_default()
        .to_owned()
}

/// When `token` stops being good, if it says: the `exp` of a JWT's
/// payload. Read without checking the signature, which is safe only for
/// a token the issuer has accepted as it is (a changed `exp` would not
/// be). `None` for an opaque token, or a JWT without an `exp`.
pub fn token_expiry(token: &str) -> Option<SystemTime> {
    use base64::Engine;
    let mut parts = token.trim().split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let exp = claims["exp"].as_u64()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(exp))
}

/// Why the issuer gave no principal for a token.
enum Asked {
    /// It answered no (4xx).
    Refused(String),
    /// It could not be reached, or failed itself.
    Unreachable(String),
}

/// An issuer's JSON answer, or why not.
async fn answer(r: Result<reqwest::Response, reqwest::Error>) -> Result<serde_json::Value, String> {
    let r = r.map_err(|e| format!("the issuer is unreachable: {e}"))?;
    if !r.status().is_success() {
        return Err(format!("the issuer answered {}", r.status()));
    }
    r.json().await.map_err(|e| e.to_string())
}

/// The token of a request: its `Bearer`, or the `drive_token` cookie the
/// browser apps set (plain links, a download, carry no header).
pub fn bearer(headers: &HeaderMap) -> Option<String> {
    let from_header = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|t| t.trim().to_string());
    let from_cookie = || {
        headers
            .get_all(axum::http::header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(|c| {
                c.split(';').find_map(|kv| {
                    let (k, v) = kv.trim().split_once('=')?;
                    (k == "drive_token").then(|| percent(v))
                })
            })
    };
    from_header.or_else(from_cookie).filter(|t| !t.is_empty())
}

fn percent(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 3 <= b.len()
            && let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_local_host(host: &str) -> bool {
    let bare = |name: &str| {
        host == name
            || host
                .strip_prefix(name)
                .and_then(|rest| rest.strip_prefix(':'))
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    };
    bare("127.0.0.1") || bare("localhost") || bare("[::1]")
}

/// Whether a request comes from this computer itself: from loopback, not
/// through a proxy (tailscale serve and the like forward from loopback
/// too, but say so in their headers), addressed to a local name.
pub fn is_local(addr: Option<SocketAddr>, headers: &HeaderMap) -> bool {
    let from_loopback = addr.is_some_and(|a| a.ip().is_loopback());
    let forwarded = [
        "x-forwarded-for",
        "forwarded",
        "x-real-ip",
        "tailscale-user-login",
        "x-forwarded-host",
    ]
    .iter()
    .any(|h| headers.contains_key(*h));
    // A `Connection:` that names anything but keep-alive, close or upgrade
    // names headers for a proxy to strip, as one a client wants gone.
    let hop = headers
        .get_all(axum::http::header::CONNECTION)
        .iter()
        .any(|v| {
            v.to_str().map_or(true, |v| {
                v.split(',')
                    .map(|t| t.trim().to_ascii_lowercase())
                    .any(|t| !matches!(t.as_str(), "" | "close" | "keep-alive" | "upgrade"))
            })
        });
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    from_loopback && !forwarded && !hop && is_local_host(host)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_connection_header_naming_headers_is_no_local_request() {
        let local = |extra: &[(&str, &str)]| {
            let mut h = HeaderMap::new();
            h.insert("host", "127.0.0.1:8096".parse().unwrap());
            for (k, v) in extra {
                h.append(
                    axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    v.parse().unwrap(),
                );
            }
            is_local(Some("127.0.0.1:5000".parse().unwrap()), &h)
        };
        assert!(local(&[]));
        assert!(local(&[("connection", "keep-alive")]));
        assert!(local(&[("connection", "Upgrade")]));
        assert!(!local(&[("connection", "X-Forwarded-For")]));
        assert!(!local(&[("connection", "close, x-real-ip")]));
        assert!(!local(&[("x-forwarded-for", "9.9.9.9")]));
    }

    #[test]
    fn local_host_rejects_evil_suffixes() {
        let lo = Some("127.0.0.1:43210".parse().unwrap());
        for good in [
            "localhost",
            "localhost:8096",
            "127.0.0.1",
            "127.0.0.1:8096",
            "[::1]",
            "[::1]:8096",
        ] {
            let mut h = HeaderMap::new();
            h.insert(axum::http::header::HOST, good.parse().unwrap());
            assert!(is_local(lo, &h), "{good} should be local");
        }
        for bad in [
            "",
            "localhost.evil.example",
            "localhost.evil.example:8096",
            "127.0.0.1.evil.example",
            "[::1].evil.example",
            "localhost:notaport",
            "localhost:",
        ] {
            let mut h = HeaderMap::new();
            h.insert(axum::http::header::HOST, bad.parse().unwrap());
            assert!(!is_local(lo, &h), "{bad} must not be local");
        }
    }

    /// A JWT with these claims, as the issuer signed them before Ed25519
    /// (HS256 with its own secret: only it can check one, so only its
    /// payload is read here; the signature is a stand-in).
    pub(crate) fn jwt(claims: &serde_json::Value) -> String {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.sig",
            b64.encode(br#"{"alg":"HS256","kid":"primary","typ":"JWT"}"#),
            b64.encode(claims.to_string())
        )
    }

    #[test]
    fn a_jwt_says_when_it_expires_and_an_opaque_token_does_not() {
        let exp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_900_000_000);
        let t = jwt(&serde_json::json!({ "sub": "alice", "exp": 1_900_000_000u64 }));
        assert_eq!(token_expiry(&t), Some(exp));
        assert_eq!(
            token_expiry(&jwt(&serde_json::json!({ "sub": "alice" }))),
            None
        );
        for opaque in ["", "t", "abc.def", "a.b.c.d", "a.!!!.c"] {
            assert_eq!(token_expiry(opaque), None, "{opaque}");
        }
    }

    #[test]
    fn a_token_from_the_header_or_the_cookie() {
        let mut h = HeaderMap::new();
        h.insert(
            "cookie",
            "theme=dark; drive_token=abc%2Edef".parse().unwrap(),
        );
        assert_eq!(bearer(&h).as_deref(), Some("abc.def"));
        h.insert("authorization", "Bearer xyz".parse().unwrap());
        assert_eq!(bearer(&h).as_deref(), Some("xyz"));
        assert_eq!(bearer(&HeaderMap::new()), None);
    }

    #[test]
    fn local_means_this_computer_not_a_proxy() {
        let mut h = HeaderMap::new();
        h.insert("host", "127.0.0.1:8096".parse().unwrap());
        let lo: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert!(is_local(Some(lo), &h));
        let mut proxied = h.clone();
        proxied.insert("x-forwarded-for", "100.64.0.7".parse().unwrap());
        assert!(!is_local(Some(lo), &proxied));
        let mut tailnet = HeaderMap::new();
        tailnet.insert("host", "workstation.example.ts.net:9444".parse().unwrap());
        assert!(!is_local(Some(lo), &tailnet));
        assert!(!is_local(Some("192.168.1.9:5000".parse().unwrap()), &h));
        assert!(!is_local(None, &h));
    }

    /// A stand-in issuer: `good` (and any JWT whose payload says
    /// `"ok": true`) is in `church`; anything else is refused. While `up`
    /// is false it answers 503, as an issuer that is restarting.
    struct Issuer {
        url: String,
        up: std::sync::Arc<AtomicBool>,
        asked: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn issuer() -> Issuer {
        use axum::routing::{get, post};
        let up = std::sync::Arc::new(AtomicBool::new(true));
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let list = {
            let (up, asked) = (up.clone(), asked.clone());
            move |h: HeaderMap| async move {
                asked.fetch_add(1, Ordering::SeqCst);
                if !up.load(Ordering::SeqCst) {
                    return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                }
                let t = bearer(&h).unwrap_or_default();
                let ok = t == "good"
                    || t.split('.').nth(1).is_some_and(|p| {
                        use base64::Engine;
                        base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(p)
                            .ok()
                            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                            .is_some_and(|c| c["ok"] == true)
                    });
                if !ok {
                    return Err(axum::http::StatusCode::UNAUTHORIZED);
                }
                Ok(axum::Json(serde_json::json!([
                    { "organization": { "id": "1", "slug": "church" } }
                ])))
            }
        };
        let app = axum::Router::new()
            .route("/auth/organization/list", post(list))
            .route(
                "/oauth2/userinfo",
                get(|| async { axum::Json(serde_json::json!({ "email": "a@example.com" })) }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        Issuer { url, up, asked }
    }

    fn church() -> Principal {
        Principal {
            who: "a@example.com".into(),
            orgs: vec!["church".into()],
            all: false,
        }
    }

    #[tokio::test]
    async fn a_blip_at_the_issuer_keeps_a_token_it_accepted() {
        let i = issuer().await;
        let mut auth = Auth::new(Some(i.url.clone()));
        auth.keep = Duration::ZERO;
        assert_eq!(
            auth.recheck(Some("good"), false).await,
            Recheck::Still(church())
        );
        i.up.store(false, Ordering::SeqCst);
        // Asked (twice: once more after a moment), then taken as before.
        let before = i.asked.load(Ordering::SeqCst);
        assert_eq!(
            auth.recheck(Some("good"), false).await,
            Recheck::Still(church())
        );
        assert_eq!(i.asked.load(Ordering::SeqCst) - before, 2);
        // A token it never accepted is not known.
        assert_eq!(auth.recheck(Some("other"), false).await, Recheck::Unknown);
        // Past the grace window: nothing is known any more.
        auth.grace = Duration::ZERO;
        assert_eq!(auth.recheck(Some("good"), false).await, Recheck::Unknown);
        assert!(auth.down.load(Ordering::SeqCst));
        // Back: asked, and the outage is over.
        i.up.store(true, Ordering::SeqCst);
        assert_eq!(
            auth.recheck(Some("good"), false).await,
            Recheck::Still(church())
        );
        assert!(!auth.down.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_expired_token_is_never_taken_from_what_the_issuer_said() {
        let i = issuer().await;
        let auth = Auth::new(Some(i.url.clone()));
        let past = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 10;
        let token = jwt(&serde_json::json!({ "ok": true, "exp": past }));
        // As if the issuer had accepted it a moment ago.
        auth.remember(&token, church()).await;
        i.up.store(false, Ordering::SeqCst);
        assert_eq!(auth.recheck(Some(&token), false).await, Recheck::Unknown);
        // Up, the issuer is asked rather than the kept answer taken.
        i.up.store(true, Ordering::SeqCst);
        let before = i.asked.load(Ordering::SeqCst);
        auth.recheck(Some(&token), false).await;
        assert_eq!(i.asked.load(Ordering::SeqCst) - before, 1);
    }

    #[tokio::test]
    async fn a_refused_token_is_asked_about_once_a_minute() {
        let i = issuer().await;
        let mut auth = Auth::new(Some(i.url.clone()));
        for _ in 0..3 {
            assert_eq!(auth.recheck(Some("bad"), false).await, Recheck::Refused);
        }
        assert_eq!(i.asked.load(Ordering::SeqCst), 1);
        // A refusal is never taken through an outage as an acceptance.
        i.up.store(false, Ordering::SeqCst);
        auth.keep = Duration::ZERO;
        assert_eq!(auth.recheck(Some("bad"), false).await, Recheck::Unknown);
    }

    #[tokio::test]
    async fn an_issuer_that_is_not_there_is_tried_again_then_unknown() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        drop(l);
        let auth = Auth::new(Some(url));
        assert_eq!(auth.recheck(Some("good"), false).await, Recheck::Unknown);
        assert!(auth.down.load(Ordering::SeqCst));
    }
}

#[cfg(test)]
mod account_tests {
    use super::*;
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    use serde_json::{Value, json};

    #[tokio::test]
    async fn account_email_follows_the_accepted_session() {
        let app = Router::new()
            .route(
                "/auth/organization/list",
                post(|h: HeaderMap| async move {
                    match bearer(&h).as_deref() {
                        Some("second") => Ok(Json(json!([{"organization":{"slug":"another"}}]))),
                        Some("oauth" | "device" | "anonymous" | "no-scope" | "unverified") => {
                            Ok(Json(json!([{"organization":{"slug":"studio"}}])))
                        }
                        _ => Err(StatusCode::UNAUTHORIZED),
                    }
                }),
            )
            .route(
                "/oauth2/userinfo",
                get(|h: HeaderMap| async move {
                    match bearer(&h).as_deref() {
                        Some("oauth") => Ok(Json(json!({"email":"OAuth@example.org"}))),
                        Some("no-scope") => Ok(Json(json!({"name":"Artist","sub":"abc"}))),
                        _ => Err(StatusCode::UNAUTHORIZED),
                    }
                }),
            )
            .route(
                "/auth/whoami",
                post(|h: HeaderMap, Json(body): Json<Value>| async move {
                    if body != json!({"token":""}) {
                        return Err(StatusCode::BAD_REQUEST);
                    }
                    match bearer(&h).as_deref() {
                        Some("anonymous") => Err(StatusCode::UNAUTHORIZED),
                        Some("unverified") => Ok(Json(
                            json!({"email":"other@example.org","email_verified":false}),
                        )),
                        Some("second") => Ok(Json(json!({"email":"Second@example.org"}))),
                        Some("device") => Ok(Json(json!({"email":"Device@example.org"}))),
                        _ => Ok(Json(json!({"email":"unexpected@example.org"}))),
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = Auth::new(Some(format!("http://{}", listener.local_addr().unwrap())));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (token, email) in [
            ("oauth", "OAuth@example.org"),
            ("device", "Device@example.org"),
            ("anonymous", ""),
            ("no-scope", ""),
            ("unverified", ""),
        ] {
            let p = auth.principal(Some(token), false).await.unwrap();
            assert_eq!(p.orgs, ["studio"]);
            assert_eq!(p.who, email);
        }
        let second = auth.principal(Some("second"), false).await.unwrap();
        assert_eq!(second.orgs, ["another"]);
        assert_eq!(second.who, "Second@example.org");
        for token in ["expired", "foreign"] {
            assert!(auth.principal(Some(token), false).await.is_none());
        }
    }
}
