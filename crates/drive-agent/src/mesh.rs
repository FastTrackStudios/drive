//! The space's documents peer to peer (drive#215 phase 3): every Drive
//! that runs a server shares that server's rooms with the account's other
//! Drive servers over iroh (`drive/sync/1` on the device's own endpoint,
//! direct or through a relay), each connection behind the device door
//! (crate::vouch, drive#183). No machine is a hub: the VPS is one more
//! peer that is always on.
//!
//! The rooms are the server's own, the ones this device's agent (and any
//! device still pointing at this server as its node) syncs with over the
//! websocket, so the node path and the peer path converge on the same
//! Loro documents. A link joins every document open on the server (the
//! registry first), so an edit on A reaches C through B.
//!
//! Who to dial: every device in the registry that says `peer-sync`
//! (its endpoint and address are there), less the denied ones, plus the
//! config's `peers` (a fresh device that has no registry yet: one known
//! peer is enough, the rest come in the registry it syncs).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use drive_files::space;
use drive_sync::net::{EndpointAddr, Net, Slot};
use drive_sync::{Access, Hello};
use loro::LoroDoc;

use crate::agent::Agent;

/// How often the registry is read again for peers to dial.
const LOOK_EVERY: Duration = Duration::from_secs(30);

/// The Drives to keep a connection to, from the registry: those whose
/// device says `peer-sync`, not denied, not this one (`me`, its endpoint
/// id).
pub fn from_registry(doc: &LoroDoc, me: &str) -> Vec<EndpointAddr> {
    let caps = space::endpoint_capabilities(doc);
    let denied = space::denied(doc);
    let mut out: Vec<EndpointAddr> = space::endpoints(doc)
        .into_values()
        .filter(|(id, _)| id != me && !denied.contains_key(id))
        .filter(|(id, _)| {
            caps.get(id)
                .is_some_and(|c| c.iter().any(|c| c == drive_proto::cap::PEER_SYNC))
        })
        .filter_map(|(id, addr)| {
            drive_transfer::addr_from_str(&addr)
                .ok()
                .filter(|a| a.id.to_string() == id)
                .or_else(|| drive_transfer::addr_from_str(&id).ok())
        })
        .collect();
    out.sort_by_key(|a| a.id.to_string());
    out
}

/// What a connected Drive may open and change: the documents of the
/// space's org ([`drive_node::auth::device::org_of_space`], the org the
/// door and the node check people against; the door let in only the
/// account's and that org's devices). A space whose name is no org: none.
pub fn access(space: &str) -> Access {
    let org = drive_node::auth::device::org_of_space(space);
    Arc::new(move |doc, _| org.is_some() && drive_proto::org_of(doc) == org.as_deref())
}

/// Share `rooms` on the device's endpoint (which routes `drive/sync/1` to
/// `slot`), behind `door`.
pub fn share(
    endpoint: iroh::Endpoint,
    slot: &Slot,
    rooms: Arc<drive_sync::Rooms>,
    door: Arc<crate::vouch::Door>,
    space: &str,
    name: &str,
) -> Net {
    let gate: Arc<dyn drive_sync::net::Door> = Arc::new(crate::vouch::Gate { door });
    Net::attach(
        endpoint,
        slot,
        rooms,
        Arc::new(|_| false),
        Some(gate),
        access(space),
        Hello {
            name: name.to_string(),
            token: None,
        },
        false,
    )
}

/// Keep the connections current: dial who the registry (and the config)
/// names, drop who was denied since.
pub fn look(net: &Net, doc: &LoroDoc, extra: &[EndpointAddr]) {
    let me = net.id().to_string();
    let want: Vec<EndpointAddr> = from_registry(doc, &me)
        .into_iter()
        .chain(extra.iter().cloned())
        .collect();
    let denied = space::denied(doc);
    for id in net.wanted() {
        if denied.contains_key(&id.to_string()) {
            net.drop_peer(&id);
        }
    }
    let mut seen = HashSet::new();
    for a in want {
        if seen.insert(a.id) && !denied.contains_key(&a.id.to_string()) {
            net.dial(a);
        }
    }
}

/// Run until the agent stops: once this process's server has opened its
/// rooms and the device's endpoint is up, share them and keep dialing.
/// Does nothing on a Drive that runs no server (it syncs through its node).
pub async fn run(a: Arc<Agent>, slot: Slot) {
    let Some(cell) = a.server_rooms.get().cloned() else {
        tracing::info!(
            "no server in this process: the space's documents sync through the node only"
        );
        return;
    };
    let rooms = loop {
        if let Some(r) = cell.get() {
            break r.clone();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    let (Some(p), Some(door)) = (a.provider.get(), a.door.get().cloned()) else {
        return;
    };
    let (space_name, name, peers) = {
        let c = a.cfg.lock().expect("cfg");
        (c.space.clone(), c.device_name.clone(), c.peers.clone())
    };
    let extra: Vec<EndpointAddr> = peers
        .iter()
        .filter_map(|s| match drive_transfer::addr_from_str(s) {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!(peer = %s, error = %e, "a configured peer is not an address");
                None
            }
        })
        .collect();
    let net = share(p.endpoint().clone(), &slot, rooms, door, &space_name, &name);
    a.peer_sync
        .store(true, std::sync::atomic::Ordering::Relaxed);
    a.publish_capabilities();
    tracing::info!(sync.endpoint = %net.id().fmt_short(), sync.configured_peers = extra.len(), "the space's documents sync with the account's other Drives over iroh");
    loop {
        look(&net, &a.space, &extra);
        tokio::time::sleep(LOOK_EVERY).await;
    }
}

#[cfg(test)]
#[path = "mesh_tests.rs"]
mod tests;
