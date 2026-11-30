# Peer-to-peer sync for standalone apps

An app built on Drive (Season, Studio) can sync its documents between
the account's devices with **no Drive app, no agent and no node**
(drive#182). Each device runs its own rooms (`drive-sync`), keeps its
copies in a folder, and links to the other devices over iroh.

```text
 window ──in-process──▶ this device's rooms ──iroh (drive/sync/1)──▶ other devices' rooms
                               │
                               └──WebSocket (optional)──▶ a drive-node: one more peer
```

## Turning it on

In a Dioxus app (`drive-dioxus`, feature `p2p`, native builds):

```rust
use drive_dioxus::p2p::{PeerOptions, Settings};

fn main() {
    drive_dioxus::peer_to_peer(PeerOptions {
        // our relay (empty: n0's public ones)
        settings: Settings { relay: Some("https://relay.example".into()), local_only: false },
        mdns: true,               // find this account's devices nearby
        node: None,               // or Some("wss://drive.example/sync") to keep copies there too
        ..Default::default()
    }.trusting_the_network());   // until drive#183: see "Who is let in"
    dioxus::launch(App);
}
```

`DriveProvider`, `use_doc` and `Doc` are unchanged. With no node named, the
app opens at once on this device's copies and never asks a node for
anything. `drive_dioxus::peers()` gives the device's [`Peers`]: its
`ticket()` to pair with, `dial_ticket()` another device's, `connected()`.

Without Dioxus: `drive_client::Drive::peer_to_peer(opts, token)` (feature
`p2p`) returns the `Drive`, its events and its `Peers`.

`Drive::is_restored(id)` / `Doc::restored()` say when this device's own
copy of a document has loaded (found or not): offline, an empty document
is really empty only then.

## Who is let in

A standalone app lets in only the devices in `PeerOptions::peers` and
those it dialed, or every Drive device on the network with
`trusting_the_network()`. A device that is not let in is refused at the
handshake, both ways. A Drive's own endpoint checks account-vouched
device statements (drive#183, docs/auth.md "Devices"); `drive_sync::net`
takes such a check as `Options::door`.

## How it works

- **Rooms** (`drive-sync`): each open document, who has it open, their
  presence; a join is answered with what the joiner lacks by version
  vector. A room passes on only what was new to it, once per device, so a
  mesh of devices settles. drive-node runs on the same rooms.
- **Links**: a device is the client of each device it is connected to,
  joining there every document a window here has open; each connection
  carries this both ways (one QUIC stream per direction).
- **Discovery**: mDNS (service `drive`), addresses dialed (a ticket, the
  account's directory from drive#183), a relay for everything else.
- **Presence** rides the same connection (`ToNode::Presence` frames): who
  is here and what they are doing reach every directly connected device.
- **Other protocols** can share the endpoint (`PeerOptions::protocols`),
  each behind the same door as the documents: the graph's derived data
  (`drive/graph/1`, docs/graph.md). `Peers::endpoint` asks the connected
  devices over them.

## Drive servers peer to peer (drive#215 phase 3)

Every Drive that runs a server (`drive serve` / `drive mount`, on by
default when the device's node is this machine) shares that server's
document rooms with the account's other Drive servers over iroh:
`drive/sync/1` on the device's own endpoint (the one that serves its
files), direct or through a relay, each connection behind the device
door (account-vouched statements, docs/auth.md "Devices"). Code:
`crates/drive-agent/src/mesh.rs`, `drive_sync::net::Net::attach` and
`Slot`.

- **No hub.** Each server links to the others it knows; a link joins
  every document open on that server (the registry first), so an edit on
  A reaches C through B, and a partition merges when it heals (Loro). The
  VPS is one more peer that is always on.
- **The node path stays.** A device that points at another machine's
  server keeps syncing through it over the websocket; that server's rooms
  are the same ones it shares with its peers, so both paths converge on
  the same documents.
- **Who is dialed.** Every device whose registry entry says `peer-sync`
  (`drive_proto::cap::PEER_SYNC`, published once its server's rooms are
  shared), at its registered `iroh`/`iroh_addr`, less the denied keys
  (dropped at once when denied); and the config's `peers` (addresses or
  endpoint ids). The registry is read again every 30 s.
- **What a peer may open:** the space's documents (`<space>/…`).
- **A fresh device** needs one way in: a peer in `peers`, or its node
  (the first sync brings the registry, which names the rest). An account
  directory at the issuer ("where are this account's devices") would
  remove that step; it isn't built (#183).
- mDNS is not used on the device endpoint yet (standalone apps keep it).
