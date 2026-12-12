//! Joining a space (docs/auth.md "Devices"): with a pairing code, or, for
//! a device that is signed in, with its account's word alone.
//!
//! A signed-in device (`drive sign-in`) holds a session and, once its agent
//! has run (or on the spot, here), a **device statement**: the issuer
//! vouching that this device's iroh key is one of the account's. The
//! account is the space's own, or a member of the org the space is
//! (`org_of_space`): the very rule that lets a peer's connection in. Such a
//! device needs no pairing code: it adds itself to the registry, approved
//! by the account (`account:<sub>`, never a device id).
//!
//! Both ways read the registry first, and a fresh device has none until
//! the node sends it, so both wait for it ([`Agent::registry`]) and say so
//! when it does not come. What a join or an invite wrote is read back from
//! the node over a connection of its own ([`node_holds`]) before anything
//! is reported as done: a code the node never got is worth nothing.

use std::time::Duration;

use drive_files::space::{self, Device, EnrolError, Enrolled, JoinError};
use drive_node::auth::device::{Policy, Verifier, Vouched};
use drive_transfer::EndpointId;
use loro::LoroDoc;

use crate::agent::{Agent, Config, RegistryNotReceived, this_device};

/// How long a join, or reading back what it wrote, waits for the node.
pub const WAIT: Duration = Duration::from_secs(30);

/// How long reading back what was just written waits for the node.
pub const READBACK: Duration = Duration::from_secs(10);

/// Who approved a device that its account vouched for: distinguishable
/// from a device id, which is how the pairing code's approver is named.
pub fn approver(v: &Vouched) -> String {
    format!("account:{}", v.sub)
}

/// Why a device may not join on its account's word.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Refusal {
    #[error("the device statement is for another key than this device's")]
    ForAnotherKey,
    #[error("the device statement has run out; sign in again (`drive sign-in`)")]
    Expired,
    #[error(
        "the account {account} is not a member of the org that owns the space `{space}`, and is not its own account; use a pairing code (`drive invite`)"
    )]
    NotAMember { account: String, space: String },
    #[error(transparent)]
    Registry(#[from] EnrolError),
}

/// Decide whether the account behind `vouched` may add the device with
/// key `key` to the space `space_name` (whose registry is `registry`), and
/// add it. Only the statement's own facts count: it names this key, it
/// holds at `now` (Unix seconds), and its account is of the space's org.
///
/// The account's *own* sub is not part of the policy here: it is the very
/// account asking, so it would admit any account.
///
/// # Errors
/// A [`Refusal`] saying which of those does not hold, or that the key is
/// denied.
pub fn admit(
    registry: &LoroDoc,
    space_name: &str,
    vouched: &Vouched,
    key: &EndpointId,
    device: Device,
    now: u64,
) -> Result<Enrolled, Refusal> {
    if !vouched.is_for(key.as_bytes()) {
        return Err(Refusal::ForAnotherKey);
    }
    if !vouched.current(now) {
        return Err(Refusal::Expired);
    }
    if !Policy::of_space(None, space_name).admits(vouched) {
        return Err(Refusal::NotAMember {
            account: vouched.sub.clone(),
            space: space_name.to_string(),
        });
    }
    Ok(space::enrol(
        registry,
        device,
        &key.to_string(),
        &approver(vouched),
    )?)
}

/// The config of a device signed in to `node` (by `drive sign-in`), for
/// joining `space_name` as `name` (its own name when none is given).
///
/// # Errors
/// [`NotSignedIn`] when there is no config for that node, or it holds no
/// session.
pub fn signed_in_config(
    prior: Option<Config>,
    node: &str,
    space_name: &str,
    name: Option<&str>,
) -> Result<Config, NotSignedIn> {
    let not = || NotSignedIn {
        node: node.to_string(),
        space: space_name.to_string(),
        name: name.unwrap_or("NAME").to_string(),
    };
    let mut cfg = prior
        .filter(|c| c.node == node && c.token.as_deref().is_some_and(|t| !t.is_empty()))
        .ok_or_else(not)?;
    cfg.space = space_name.to_string();
    if let Some(name) = name {
        cfg.device_name = name.to_string();
    }
    Ok(cfg)
}

/// This device holds no session for the node.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "this device is not signed in to {node}: run `drive sign-in --node {node} --space {space} --name {name}` first (or join with `--code CODE` from `drive invite` on a device of the space)"
)]
pub struct NotSignedIn {
    pub node: String,
    pub space: String,
    pub name: String,
}

/// Why a join on the account's word did not happen.
#[derive(Debug, thiserror::Error)]
pub enum SignedInError {
    #[error(transparent)]
    Registry(#[from] RegistryNotReceived),
    #[error("this device's key: {0}")]
    Key(String),
    #[error("no device statement for this device: {0}")]
    Statement(String),
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error(transparent)]
    NotOnNode(#[from] NotOnNode),
}

/// Join the space as the signed-in device whose agent state `a` is: wait
/// for the registry, hold a current statement for this device's key (asked
/// of the issuer now when this device has none), add the device if its
/// account may, and see the node hold it.
///
/// # Errors
/// [`SignedInError`]: the registry or the statement did not come, the
/// account may not, or the node did not take the entry.
pub async fn join_signed_in(a: &Agent, within: Duration) -> Result<Enrolled, SignedInError> {
    a.registry(within).await?;
    let key = crate::transfer::endpoint_id(&a.dir).map_err(SignedInError::Key)?;
    let vouched = statement(a, &key).await.map_err(SignedInError::Statement)?;
    let (cfg, device) = {
        let cfg = a.cfg.lock().expect("cfg").clone();
        let device = this_device(&cfg.device_id, &cfg.device_name);
        (cfg, device)
    };
    let now = drive_files::now_ms() as u64 / 1000;
    let enrolled = admit(&a.space, &cfg.space, &vouched, &key, device, now)?;
    if enrolled.changed {
        a.commit_space();
    }
    let id = enrolled.device.id.clone();
    node_holds(&cfg, &a.space_id, |d| lists_key(d, &id, &key), READBACK).await?;
    Ok(enrolled)
}

/// Whether the registry lists `device` with iroh key `key`.
fn lists_key(registry: &LoroDoc, device: &str, key: &EndpointId) -> bool {
    space::devices(registry)
        .iter()
        .any(|d| d.id == device && !d.name.is_empty())
        && space::endpoints(registry)
            .get(device)
            .is_some_and(|(iroh, _)| *iroh == key.to_string())
}

/// This device's statement for `key`, checked against the issuer's keys:
/// the one it holds, or one asked of the issuer with its session.
async fn statement(a: &Agent, key: &EndpointId) -> Result<Vouched, String> {
    let issuer = a
        .issuer()
        .await
        .ok_or("the node names no issuer to ask (it asks for no sign-in)")?;
    let (space_name, bearer) = {
        let cfg = a.cfg.lock().expect("cfg");
        (
            cfg.space.clone(),
            cfg.token.clone().filter(|t| !t.is_empty()),
        )
    };
    let verifier = Verifier::new(&issuer, Some(a.dir.join(crate::vouch::KEYS_FILE)));
    let door =
        crate::vouch::Door::new(&a.dir, a.space.clone(), &space_name, Some(verifier.clone()));
    let held = match door.held(key) {
        Some(held) => held,
        None => {
            let bearer = bearer.ok_or("this device holds no session")?;
            let http = reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("an HTTP client");
            door.renew(&http, &bearer, key).await.map_err(|why| {
                format!("{why} (sign in again with `drive sign-in` if the session ran out)")
            })?
        }
    };
    verifier.verify(&held.statement).await
}

/// Why a code could not be used.
#[derive(Debug, thiserror::Error)]
pub enum CodeError {
    #[error(transparent)]
    Registry(#[from] RegistryNotReceived),
    #[error(
        "that code did not work: {0} (a code lasts ten minutes and is made by `drive invite` on a device that reached the node)"
    )]
    Code(String),
}

/// Join with a pairing code, once the registry (where the code is) has
/// arrived: a fresh device has none of it until the node sends it.
///
/// # Errors
/// The registry did not come in `within`, or the code is not there or ran
/// out.
pub async fn join_with_code(
    a: &Agent,
    code: &str,
    device: Device,
    within: Duration,
) -> Result<Device, CodeError> {
    a.registry(within).await?;
    space::join(&a.space, code, device).map_err(|e| {
        CodeError::Code(
            match e {
                JoinError::NoSuchCode => "no such code",
                JoinError::Expired => "it ran out",
            }
            .to_string(),
        )
    })
}

/// The node does not (yet) hold what this device wrote.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "the node at {node} did not take the change within {within:?}: it was unreachable, or refused it (is this device signed in as a member of the space's org?)"
)]
pub struct NotOnNode {
    pub node: String,
    pub within: Duration,
}

/// Read document `id` back from the node over a connection of its own and
/// wait until `holds` is true of it: proof that what this device wrote
/// reached the node, which a printed pairing code needs and an exit
/// beside a running agent does not guarantee.
///
/// # Errors
/// [`NotOnNode`] when `within` runs out first.
pub async fn node_holds(
    cfg: &Config,
    id: &str,
    holds: impl Fn(&LoroDoc) -> bool,
    within: Duration,
) -> Result<(), NotOnNode> {
    let scratch = std::env::temp_dir().join(format!("drive-readback-{}", space::new_id()));
    let drive =
        drive_native::Drive::connect_with(&cfg.node, "drive readback", &scratch, cfg.token.clone())
            .await;
    let doc = drive.open(id).await;
    let arrived = tokio::time::timeout(within, async {
        // The node's answer to the join, and what it passes on after.
        while !holds(&doc) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    drop(drive);
    let _ = std::fs::remove_dir_all(&scratch);
    arrived.map_err(|_| NotOnNode {
        node: cfg.node.clone(),
        within,
    })
}

#[cfg(test)]
#[path = "joining_tests.rs"]
mod tests;
