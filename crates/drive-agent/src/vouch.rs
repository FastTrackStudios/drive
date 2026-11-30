//! Devices trusting each other through account-vouched keys (drive#183,
//! docs/auth.md "Devices").
//!
//! After sign-in this Drive asks the issuer to vouch for its iroh key (a
//! *device statement*, 24 h), keeps it beside its config
//! (`device-statement.json`), and asks again at half its life; while the
//! issuer can't be reached it keeps presenting the one it has, until it
//! runs out.
//!
//! Every iroh connection this Drive accepts goes through [`Door`]: the
//! peer's statement must verify against the issuer's published keys (kept
//! on disk: offline too), be a current device statement, name the very
//! key iroh authenticated the connection as, and be of this Drive's
//! account or of a member of the space's org. A key on the space's deny
//! list (`drive device revoke`) is refused whatever it presents.
//!
//! Statements travel over their own protocol, [`ALPN`], open to anyone:
//! one stream, each side sends `{"statement": …}` and the acceptor answers
//! with its own (only to a peer it lets in). An acceptor that has no
//! statement for a peer asks it back over that protocol, so every dialer
//! (files, documents, apps, kache, the graph) is checked without
//! changing its own protocol.
//!
//! **Transition:** a peer that presents nothing (an older Drive, the
//! node's fetcher) is let in by id as before (the registry's endpoints)
//! and logged, until its device publishes the `device-statement`
//! capability in the registry: from then on it needs a statement.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use drive_files::space;
use drive_node::auth::device::{Policy, Verifier, Vouched};
use drive_transfer::{BoxFuture, EndpointAddr, EndpointId};
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, DynProtocolHandler, ProtocolHandler};
use loro::LoroDoc;
use serde::{Deserialize, Serialize};

/// The statements' protocol.
pub const ALPN: &[u8] = b"drive/device/1";

/// Where this device's statement is kept, in its folder.
pub const FILE: &str = "device-statement.json";

/// The issuer's keys, kept for checking statements offline.
pub const KEYS_FILE: &str = "issuer-keys.json";

/// The most a statement exchange may carry.
const MAX: usize = 16 * 1024;

/// How long asking a peer for its statement may take.
const ASK: Duration = Duration::from_secs(5);

/// A peer that didn't answer for its statement isn't asked again for this
/// long (an older Drive; the node's fetcher, which accepts nothing).
const UNANSWERED: Duration = Duration::from_secs(10 * 60);

/// The same thing about the same peer is logged at most this often.
const SAY_EVERY: Duration = Duration::from_secs(60 * 60);

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// This device's statement, as kept.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Held {
    pub statement: String,
    /// The endpoint id it is for.
    pub key: String,
    pub sub: String,
    #[serde(default)]
    pub orgs: Vec<String>,
    pub iat: u64,
    pub exp: u64,
}

impl Held {
    fn from(statement: String, key: &EndpointId, v: &Vouched) -> Held {
        Held {
            statement,
            key: key.to_string(),
            sub: v.sub.clone(),
            orgs: v.orgs.clone(),
            iat: v.iat,
            exp: v.exp,
        }
    }

    /// When to ask for the next: at half its life.
    pub fn renew_at(&self) -> u64 {
        self.iat + self.exp.saturating_sub(self.iat) / 2
    }

    pub fn current(&self, now: u64) -> bool {
        now < self.exp
    }

    pub fn load(dir: &Path) -> Option<Held> {
        serde_json::from_slice(&std::fs::read(dir.join(FILE)).ok()?).ok()
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        drive_local::write_private(
            &dir.join(FILE),
            &serde_json::to_vec_pretty(self).expect("a statement serializes"),
        )
        .map_err(|e| format!("{FILE}: {e}"))
    }
}

/// How a peer got in, or why not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Its statement holds.
    Vouched,
    /// No statement, let in by id (the registry), as before drive#183.
    ById,
    Refused(&'static str),
}

/// What decides, given what is known of a peer.
pub struct Facts<'a> {
    pub key: [u8; 32],
    pub vouched: Option<&'a Vouched>,
    pub policy: &'a Policy,
    pub denied: bool,
    /// Its device said (in the registry) that it holds a statement.
    pub strict: bool,
    /// Listed in the registry (a device's or a node's endpoint).
    pub listed: bool,
    pub now: u64,
}

pub fn decide(f: &Facts) -> Verdict {
    if f.denied {
        return Verdict::Refused("its key is denied");
    }
    match f.vouched {
        Some(v) if !v.is_for(&f.key) => Verdict::Refused("its statement is for another key"),
        Some(v) if !v.current(f.now) => Verdict::Refused("its statement has expired"),
        Some(v) if !f.policy.admits(v) => {
            Verdict::Refused("another account, outside the space's org")
        }
        Some(_) => Verdict::Vouched,
        None if f.strict => Verdict::Refused("it presented no valid statement"),
        None if f.listed => Verdict::ById,
        None => Verdict::Refused("not one of this space's devices"),
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Exchange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    statement: Option<String>,
    /// Why the other side's statement wasn't taken (an answer only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refused: Option<String>,
}

/// Past this many peers remembered, what no longer matters is let go
/// (anyone can connect, so these maps must not grow without end).
const REMEMBER: usize = 4096;

#[derive(Default)]
struct State {
    /// Each peer's verified statement.
    presented: HashMap<EndpointId, Vouched>,
    /// Peers asked for their statement that didn't answer, and when.
    unanswered: HashMap<EndpointId, Instant>,
    /// What was last logged about whom, and when.
    said: HashMap<(EndpointId, &'static str), Instant>,
}

/// The door of this device's endpoint.
pub struct Door {
    dir: PathBuf,
    space: LoroDoc,
    /// The space's name ([`drive_node::auth::device::org_of_space`] is its
    /// org).
    name: String,
    verifier: Option<Verifier>,
    held: Mutex<Option<Held>>,
    state: Mutex<State>,
}

impl Door {
    /// The door of the device in `dir`, letting in the devices of the
    /// space named `name` (`space`, its registry; its org's members), checking statements with `verifier`
    /// (none: no issuer, every peer by id as before).
    pub fn new(dir: &Path, space: LoroDoc, name: &str, verifier: Option<Verifier>) -> Arc<Door> {
        Arc::new(Door {
            dir: dir.to_path_buf(),
            space,
            name: name.to_string(),
            verifier,
            held: Mutex::new(Held::load(dir)),
            state: Mutex::new(State::default()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.presented.len() > REMEMBER {
            let now = now();
            st.presented.retain(|_, v| v.current(now));
        }
        if st.unanswered.len() > REMEMBER {
            st.unanswered.retain(|_, t| t.elapsed() < UNANSWERED);
        }
        if st.said.len() > REMEMBER {
            st.said.retain(|_, t| t.elapsed() < SAY_EVERY);
        }
        st
    }

    /// This device's statement (for `key`, still current), if it holds one.
    pub fn held(&self, key: &EndpointId) -> Option<Held> {
        let h = self
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        (h.key == key.to_string() && h.current(now())).then_some(h)
    }

    /// Hold `h` as it is, unchecked (tests: a statement for another key,
    /// an expired one).
    #[cfg(test)]
    pub fn force(&self, h: Held) {
        *self.held.lock().unwrap() = Some(h);
    }

    /// Whose devices are let in now.
    pub fn policy(&self) -> Policy {
        let held = self.held.lock().unwrap_or_else(|e| e.into_inner()).clone();
        Policy::of_space(held.map(|h| h.sub), &self.name)
    }

    /// Take `statement` as this device's, once it verifies as one for `key`.
    pub async fn hold(&self, key: &EndpointId, statement: String) -> Result<Held, String> {
        let verifier = self.verifier.as_ref().ok_or("no issuer to check it with")?;
        let v = verifier.verify(&statement).await?;
        if !v.is_for(key.as_bytes()) {
            return Err("the issuer vouched for another key".into());
        }
        let h = Held::from(statement, key, &v);
        h.save(&self.dir)?;
        *self.held.lock().unwrap_or_else(|e| e.into_inner()) = Some(h.clone());
        Ok(h)
    }

    /// Ask the issuer for a new statement for `key`, as the account whose
    /// session `bearer` is, and hold it.
    pub async fn renew(
        &self,
        http: &reqwest::Client,
        bearer: &str,
        key: &EndpointId,
    ) -> Result<Held, String> {
        let issuer = self
            .verifier
            .as_ref()
            .ok_or("no issuer to ask")?
            .issuer()
            .to_string();
        let got = drive_node::auth::device::request(http, &issuer, bearer, key.as_bytes()).await?;
        self.hold(key, got.statement).await
    }

    /// Check a statement `id` presented, and keep it if it is for `id`.
    async fn take(&self, id: EndpointId, statement: &str) -> Result<Vouched, String> {
        let v = self
            .verifier
            .as_ref()
            .ok_or("this Drive has no issuer to check statements with")?
            .verify(statement)
            .await?;
        if !v.is_for(id.as_bytes()) {
            return Err("the statement is for another key".into());
        }
        self.state().presented.insert(id, v.clone());
        Ok(v)
    }

    /// Ask the peer `id` for its statement (presenting ours), over
    /// [`ALPN`]; kept when it verifies.
    async fn ask(&self, endpoint: &iroh::Endpoint, addr: EndpointAddr) -> Option<Vouched> {
        let id = addr.id;
        let mine = self.held(&endpoint.id()).map(|h| h.statement);
        let asked = async {
            let conn = endpoint
                .connect(addr, ALPN)
                .await
                .map_err(|e| e.to_string())?;
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
            let out = serde_json::to_vec(&Exchange {
                statement: mine,
                refused: None,
            })
            .expect("an exchange serializes");
            send.write_all(&out).await.map_err(|e| e.to_string())?;
            send.finish().map_err(|e| e.to_string())?;
            let bytes = recv.read_to_end(MAX).await.map_err(|e| e.to_string())?;
            conn.close(0u32.into(), b"done");
            serde_json::from_slice::<Exchange>(&bytes).map_err(|e| e.to_string())
        };
        match tokio::time::timeout(ASK, asked).await {
            Ok(Ok(answer)) => {
                if let Some(why) = &answer.refused {
                    self.say(id, "ours-refused", || {
                        tracing::warn!(device.peer = %id.fmt_short(), device.why = %why, "a peer refused this device's statement");
                    });
                }
                match answer.statement {
                    Some(s) => match self.take(id, &s).await {
                        Ok(v) => Some(v),
                        Err(why) => {
                            self.say(id, "theirs-bad", || {
                                tracing::warn!(device.peer = %id.fmt_short(), device.why = %why, "a peer's device statement does not hold");
                            });
                            None
                        }
                    },
                    None => None,
                }
            }
            _ => {
                self.state().unanswered.insert(id, Instant::now());
                None
            }
        }
    }

    /// Log `f` about `id` at most once per [`SAY_EVERY`] for each `what`.
    fn say(&self, id: EndpointId, what: &'static str, f: impl FnOnce()) {
        let mut st = self.state();
        let due = st
            .said
            .get(&(id, what))
            .is_none_or(|t| t.elapsed() >= SAY_EVERY);
        if due {
            st.said.insert((id, what), Instant::now());
            drop(st);
            f();
        }
    }

    /// Who the peer at the other end of `conn` is, and whether it may go on.
    pub async fn verdict(&self, endpoint: &iroh::Endpoint, conn: &Connection) -> Verdict {
        let id = conn.remote_id();
        let ids = id.to_string();
        let denied = space::denied(&self.space).contains_key(&ids);
        let strict = space::endpoint_capabilities(&self.space)
            .get(&ids)
            .is_some_and(|c| c.iter().any(|c| c == drive_proto::cap::DEVICE_STATEMENT));
        let node = space::node_endpoints(&self.space).contains(&ids);
        let listed = space::allowed_endpoints(&self.space).contains(&ids);
        let now = now();
        let mut vouched = {
            let st = self.state();
            st.presented.get(&id).filter(|v| v.current(now)).cloned()
        };
        let quiet = self
            .state()
            .unanswered
            .get(&id)
            .is_some_and(|t| t.elapsed() < UNANSWERED);
        if vouched.is_none() && !denied && !node && !quiet && self.verifier.is_some() {
            // Back where the connection came from (its paths), else by id.
            let paths: Vec<iroh::TransportAddr> = conn
                .paths()
                .iter()
                .map(|p| p.remote_addr().clone())
                .collect();
            vouched = self
                .ask(endpoint, EndpointAddr::from_parts(id, paths))
                .await;
        }
        let verdict = decide(&Facts {
            key: *id.as_bytes(),
            vouched: vouched.as_ref(),
            policy: &self.policy(),
            denied,
            strict,
            listed,
            now,
        });
        match &verdict {
            Verdict::Vouched => {}
            Verdict::ById => self.say(id, "by-id", || {
                tracing::info!(
                    device.peer = %id.fmt_short(),
                    device.outcome = "by-id",
                    device.node = node,
                    "a peer without a device statement was let in by its registered id (an older Drive or a node)"
                );
            }),
            Verdict::Refused(why) => self.say(id, why, || {
                tracing::warn!(device.peer = %id.fmt_short(), device.outcome = "refused", device.why = %why, "a peer was refused");
            }),
        }
        verdict
    }

    /// The protocol statements are exchanged over, for the endpoint.
    pub fn protocol(self: &Arc<Self>) -> drive_transfer::Extra {
        (
            ALPN.to_vec(),
            Box::new(Exchanger {
                door: Arc::downgrade(self),
            }) as Box<dyn DynProtocolHandler>,
        )
    }
}

/// The door as an endpoint's [`drive_transfer::Door`].
pub struct Gate {
    pub door: Arc<Door>,
}

impl drive_transfer::Door for Gate {
    fn admits<'a>(
        &'a self,
        endpoint: &'a iroh::Endpoint,
        conn: &'a Connection,
    ) -> BoxFuture<'a, bool> {
        Box::pin(
            async move { !matches!(self.door.verdict(endpoint, conn).await, Verdict::Refused(_)) },
        )
    }

    fn protocols(&self) -> Vec<drive_transfer::Extra> {
        vec![self.door.protocol()]
    }
}

struct Exchanger {
    door: std::sync::Weak<Door>,
}

impl std::fmt::Debug for Exchanger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("vouch::Exchanger")
    }
}

impl ProtocolHandler for Exchanger {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let Some(door) = self.door.upgrade() else {
            return Ok(());
        };
        let id = conn.remote_id();
        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            return Ok(());
        };
        let Ok(bytes) = recv.read_to_end(MAX).await else {
            return Ok(());
        };
        let theirs: Exchange = serde_json::from_slice(&bytes).unwrap_or_default();
        let mut refused = None;
        let mut admitted = false;
        let ids = id.to_string();
        let denied = space::denied(&door.space).contains_key(&ids);
        match theirs.statement {
            Some(s) => match door.take(id, &s).await {
                Ok(v) => {
                    let verdict = decide(&Facts {
                        key: *id.as_bytes(),
                        vouched: Some(&v),
                        policy: &door.policy(),
                        denied,
                        strict: true,
                        listed: false,
                        now: now(),
                    });
                    match verdict {
                        Verdict::Refused(why) => refused = Some(why.to_string()),
                        _ => admitted = true,
                    }
                }
                Err(why) => refused = Some(why),
            },
            None => {
                admitted = !denied && space::allowed_endpoints(&door.space).contains(&ids);
            }
        }
        // Ours goes only to a peer this device lets in: a statement says
        // which account and orgs this device is of.
        let statement = if admitted {
            door.held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .filter(|h| h.current(now()))
                .map(|h| h.statement)
        } else {
            None
        };
        let out =
            serde_json::to_vec(&Exchange { statement, refused }).expect("an exchange serializes");
        let _ = send.write_all(&out).await;
        let _ = send.finish();
        // Let the answer reach the peer before the connection goes.
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        Ok(())
    }
}

/// Keep this device's statement current: asked for at half its life, the
/// last one kept while the issuer can't be reached. Runs until the agent
/// stops; does nothing while the device isn't signed in.
pub async fn keep(a: Arc<crate::agent::Agent>) {
    let Some(door) = a.door.get().cloned() else {
        return;
    };
    let Some(key) = a.provider.get().map(|p| p.id()) else {
        return;
    };
    if door.verifier.is_none() {
        tracing::info!(
            "no issuer: devices are let in by their registered ids only (no device statements)"
        );
        return;
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .expect("an HTTP client");
    let mut wait = Duration::from_secs(60);
    let mut failing = false;
    loop {
        if door.held(&key).is_some() {
            a.holds_statement
                .store(true, std::sync::atomic::Ordering::Relaxed);
            a.publish_capabilities();
        }
        let due = door.held(&key).is_none_or(|h| now() >= h.renew_at());
        if !due {
            let at = door.held(&key).map_or(0, |h| h.renew_at());
            let secs = at.saturating_sub(now()).clamp(60, 12 * 3600);
            tokio::time::sleep(Duration::from_secs(secs)).await;
            continue;
        }
        let bearer = a
            .cfg
            .lock()
            .expect("cfg")
            .token
            .clone()
            .filter(|t| !t.is_empty());
        let Some(bearer) = bearer else {
            if !failing {
                tracing::info!(
                    "not signed in: no device statement; peers let this device in by its registered id while they allow it"
                );
                failing = true;
            }
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
            continue;
        };
        match door.renew(&http, &bearer, &key).await {
            Ok(h) => {
                tracing::info!(device.statement_exp = h.exp, device.sub = %h.sub, "the issuer vouched for this device's key");
                a.holds_statement
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                a.publish_capabilities();
                failing = false;
                wait = Duration::from_secs(60);
            }
            Err(why) => {
                if !failing {
                    tracing::warn!(device.why = %why, device.kept = door.held(&key).is_some(), "the device statement could not be renewed; the last one is presented until it runs out");
                    failing = true;
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(30 * 60));
            }
        }
    }
}

#[cfg(test)]
#[path = "vouch_tests.rs"]
mod tests;
