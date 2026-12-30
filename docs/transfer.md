# Moving file bytes: iroh-blobs

How a file's bytes get from the computer that has it to the node, and from
the node to a browser, without being uploaded whole first (#26). Written
2026-11-21.

## In short

- **Every agent runs an iroh endpoint** that serves files of its locations
  and of its browsed volumes as BLAKE3-verified blobs (iroh-blobs),
  **read-only and in place**: nothing is copied. The full BLAKE3 hash and
  its outboard (the hash tree that lets any range be checked) are made the
  first time a file is asked for and kept in the agent's own folder,
  remembered by (path, size, mtime), so a changed file is hashed again. The
  sampled hash stays the quick identity (indexes, copies, sidecars).
- **The node fetches exactly the byte ranges** an HTTP client asks for,
  verified chunk by chunk, and streams them as they come: `/fetch`,
  `/browse/.../file`, Quick Look's audio and video seeking, downloads,
  share links, the zip. The browser keeps plain HTTP with `Range`.
- **Only the org's own node and devices may connect** (their endpoint ids
  in the space registry); anyone else is refused at the handshake.
- **Connections are direct when they can be** (same LAN or tailnet: iroh
  tries every address an endpoint has) and go through a relay otherwise:
  our own (`relay.fasttrackstudio.app`) first, n0's public relays as a
  fallback ([Relays](#relays)).
- **Agents from before** (no endpoint in the registry) keep the old paths.
- Document sync (Loro) stays on the existing websocket.
- The endpoint also answers kache build-cache lookups from the device's
  build group (ALPN `drive/kache/1`, behind the same door;
  [kache.md](kache.md)).

Code: `crates/drive-transfer` (the endpoint, the provider, the fetcher),
`crates/drive-agent/src/transfer.rs`, `crates/drive-node/src/transfer.rs`.

## What we checked before building (2026-11-21)

| | |
|---|---|
| Versions | `iroh` 1.5.0, `iroh-blobs` 0.105.0 (its `fs-store` feature), `bao-tree` 0.17. Architect pins `iroh = "1"` (1.1.0 in its lock): the same major, no clash in the fleet. |
| In-place serving | Yes: `ImportMode::TryReference` makes an *external* entry. The store opens the file read-only (`OpenOptions::new().read(true)`) to compute the outboard into its own folder, then serves ranges from the file where it is. The store's deletes only touch files under its own folder; it never renames or writes an external file (only `export`, which Drive never calls, moves files, and only owned ones). Files at or below 16 KiB are copied into the store's database instead: still nothing written to the file. |
| Ranges | `GetRequest::blob_ranges(hash, ChunkRanges)`: any set of 1 KiB chunks, sent in 16 KiB chunk groups with the hash-tree nodes needed to check them. |
| Resumption | Not a feature of a single request; a request for the remaining range is. `Fetcher` re-dials and asks for the rest from the last verified byte it delivered (5 tries without progress). |
| Writes from peers | Push requests are disabled by default (`EventMask::DEFAULT`); observe requests too. |
| Relays | `presets::N0` (n0's DNS/pkarr address lookup) with a custom relay map: ours, then n0's production relays ([Relays](#relays)). Ours is `iroh-relay` (same version) on the VPS. |
| wasm | iroh runs in browsers (relay-only, no direct UDP); the iroh-blobs fs store does not (native only). Browsers keep HTTP from the node. |
| Licence | MIT OR Apache-2.0 (iroh, iroh-blobs, iroh-relay, bao-tree): compatible with Drive's GPL-3.0-or-later. |
| Size | Release builds, stripped: `drive-agent` 39.0 → 54.4 MB (+15.4), `drive-node` 58.4 → 71.2 MB (+12.8): QUIC (noq), rustls with ring, redb, the relay client, portmapper, metrics, DNS and pkarr lookup. |

## The registry

Next to each device's entry in `drive:space:<space>` (`devices.<id>`):

| Key | What |
|---|---|
| `iroh` | the device's endpoint id |
| `iroh_addr` | its address as it last said it (JSON: id, relay URL, direct addresses), refreshed when it changes |

And `nodes`: endpoint id → when that node last said it keeps the space. A
node writes itself there when it starts (every space it keeps) and when an
agent connects. An agent lets in exactly the ids in `nodes` and in its
devices' `iroh` (`drive_files::space::allowed_endpoints`); everyone else is
refused with one `warn` (`transfer.outcome = "refused"`, the peer's short
id). Nothing about a device's own entry changed shape: readers from before
skip the two new keys.

## The protocol

Two requests added at the end of `drive_proto::Browse`, one answer added
at the end of `Browsed` (no version bump, as browsing did):

```text
Browse::Provide          { root, path }      -> Browsed::Provided { hash, size, mtime, endpoint }
Browse::ProvideLocation  { location, path }  -> Browsed::Provided
```

The agent confines both as browsing does (`browse::Rules`): the root is
one of its volumes, `/` or home (`Provide`), or the location's folder
(`ProvideLocation`); plain names only, resolved on disk and refused if they
leave it; `/proc`, `/sys`, `/dev` and the agent's own folder never. A
location in a storage (a bucket) answers "in a storage" and the node takes
the old path for it. `hash` is the file's full BLAKE3, which is also its
blob name on the node, so a file the node already keeps is served from
there without any transfer. `endpoint` is the agent's address now.

The node sends these only to devices whose registry entry has `iroh`. An
agent from before never sees them (it would skip a message it cannot
decode, and the node would wait).

Protocol 4 ([protocol.md](protocol.md)) adds `Browse::ProvideFresh` and
`Browse::ProvideLocationFresh`: the same, hashing the file again even if
its size and time did not change. The node sends them once per hash whose
fetch failed verification, and only to an agent that says `rehash`.

## On the node

| Route | Device with an endpoint | Device without |
|---|---|---|
| `/browse/{space}/{device}/file` | the range from the device over iroh; nothing kept | 4 MiB reads over the agent's websocket (as before) |
| `/fetch/{space}/{location}` | kept blob if the node has it, else the range over iroh; a whole-file answer is written to the blob store as it passes, a range starts a background fetch of the whole file | the agent uploads the whole file, then it is served (as before, now with `Range`) |
| `/s/{space}/{token}/file` | as `/fetch` | as before |
| `/s/{space}/{token}/zip` | each file streamed into the zip as it comes, and kept | as before |
| `/s/{space}/{token}/ready` | asks the device to hash the file; answers within 3 s whether it is done (the page says "Preparing…" and asks again) | the agent uploads the whole file |

An agent hashes ahead of the first ask (`Agent::hash_ahead`, every ten
minutes and at once when a share link is made or changed): every file a
working share link shows, whatever its kind and size, then audio and video
of 8 MiB or more.

How a file is answered (`/fetch`, `/blobs/{hash}?name=`,
`/browse/.../file`, `/s/.../file`): its `Content-Type` from its name,
`nosniff`, and a download (`Content-Disposition: attachment`, the name
as `filename` and, beyond ASCII, `filename*`). `?inline=1` shows it in
place instead when its type runs nothing: a PDF, an image other than
SVG, audio, video, plain text. HTML, SVG, scripts and unknown types are
downloads whatever is asked. Everything is served with
`Content-Security-Policy: sandbox` except a PDF shown in place (the
browser's own viewer refuses a sandboxed PDF; it runs nothing against the
node's origin), so an app can put a chart in an `<iframe>` or a new tab
straight from its URL, no blob URL needed. A blob asked for by hash
alone is sandboxed too.

A blob is written under a temporary key and renamed to its own only once
every byte came and the hash checks out (`BlobStore::writer`): a client
that leaves early never leaves half a blob, and the rest is fetched in the
background. A range of a kept blob is read from the node's disk as it is
(`BlobStore::read_range`), not by reading and checking the whole blob each
time: blobs are checked as they are kept. Each transfer logs one event
when it ends (`transfer.path` direct or relay, `transfer.bytes`,
`transfer.first_byte_ms`, `transfer.ms`).

## The tree's blobs between devices (part of #37)

A Drive tree file saved on one device is kept there and queued for the
node (write-back, `crates/drive-agent/src/pending.rs`); until it lands,
that device is the only one with its bytes. Every fetch of a tree blob
on this device (the mount, a pin, placement, the File Provider:
`Agent::fetch_once`, one download per blob however many ask at once)
tries, after this device's own storages:

| The blob's holders | Order |
|---|---|
| no one `stored` (only devices have it: saved, not sent yet) | devices that keep it (`local`, `pinned`) over iroh, then the node |
| otherwise | the node, then those devices |

A device is asked with the apps' peer protocol (`{"blob": hash}`,
`drive/apps/1`), which answers only from its own caches, and the bytes come
over iroh-blobs, checked against the full BLAKE3 before they are kept. The
mount's deadlines are unchanged: a read past its deadline gives up, the
download goes on, and the next read picks it up. An app's fetch of the same
blob waits on a download already under way rather than starting its own.

## Another device's files, straight from it (part of #37)

A file of another computer in the mount (`Devices/<device>/Disks/...` and
`Devices/<device>/Locations/...`) is read a 4 MiB piece at a time straight
from that computer over iroh-blobs, verified, when:

- this device serves over iroh, the other has an endpoint in the registry,
- and its agent is connected and its presence says protocol 4 with
  `provide` ([protocol.md](protocol.md)).

It is asked once per file version with the apps' peer protocol
(`provide_path` for a disk's file, `provide_location` for a location's,
confined there as the node's asks are); then each piece is a ranged
`GetRequest` from the same connection. Nothing is brought here whole
first: a location file is opened at once and only the pieces read are
fetched (the mount's last pieces are kept, as before).

Otherwise (an agent of version 3, one without `provide`, no endpoint) and
whenever a direct piece fails or takes longer than 10 s, the node's path is
taken: `/browse/.../file` by 4 MiB range for a disk's file, the whole file
through `/fetch` into the Devices folder's copy for a location's. A device
whose direct path failed is read through the node for a minute before it
is tried directly again.

**Mirrors.** A storage server mirrors other computers' locations a file at
a time by range into a partial outside the mirror
(`<agent>/mirror-part/<location>/<path>.<size>-<mtime>.part`, one per
version of the file): over iroh straight from that computer (checked
against the file's full BLAKE3) when it speaks protocol 4 with `provide`,
else from the node's `/fetch` with `Range` from where the partial stops.
A pass that stops resumes the file on the next one; the finished partial
is checked against the index's sampled hash (one put together from two
versions is dropped), gets the original's modified time and is renamed into
the mirror. A mirrored file is taken again when its size or its content is
no longer what the index says; the modified time tells without reading it.
A file that cannot be copied is counted (`drive place` says how many) and
tried again on the next pass, and the ones after it are copied; the pass
stops only when the computer is gone or nothing has come for five minutes.

## Relays

The VPS is just another peer; the relay only carries packets between two
ends that cannot reach each other directly (end-to-end encrypted: it sees
endpoint ids, never the bytes). Every Drive uses, in order:

1. **ours**, `https://relay.fasttrackstudio.app`: `iroh-relay` 1.5 on the
   VPS behind Caddy (FastTrackStudios/infra, `modules/services/relay.nix`),
   plain HTTP behind the proxy, so no QUIC address discovery there;
2. **n0's** public relays (`n0` in a list: iroh's default map), which also
   answer QUIC address discovery.

An endpoint picks its home relay by latency among them, and dials a peer
at whatever relay that peer's address names, in the map or not. So a
device whose relay list differs (or an old release that knows only n0's)
still reaches the others. Address lookup stays n0's DNS/pkarr, beside the
addresses the registry carries (`iroh_addr`).

A list (`--relay`, `relay`, `DRIVE_RELAY`, `services.drive.relays`)
replaces the default entirely: `https://relay.example.com` alone uses no
other; `n0` alone is n0's only (the default before #35). Relay URLs given
are used without QUIC address discovery.

## Settings

| Where | Setting | What |
|---|---|---|
| node | `--relay URL,URL,n0` (repeatable; `--server-relay` when it runs inside `drive serve`/`drive mount`, or `relay` in the config's `server` section: a string or a list) | its relays, in order; replaces the default (ours, then n0's). Unset inside Drive's process: the agent's relays |
| node | `--iroh-local` | no relay and no address lookup: direct addresses only |
| node | `--no-iroh` | no endpoint: every file the old way |
| agent | `relay` in `config.json` (a string or a list), or `DRIVE_RELAY` (over the config) | its relays, in order; replaces the default |
| nix | `services.drive.relays` | both of the above ([nix.md](nix.md)) |
| agent | `DRIVE_IROH_LOCAL=1` | direct addresses only |

The agent's endpoint key is `transfer/iroh.key` in its folder, the node's
`data/iroh.key`; the agent's blob store (outboards, the list of what was
hashed) is `transfer/` in its folder.

## Measured (a workstation, 2026-11-21)

A scratch node and agent on the same machine (a direct connection over
loopback), release builds, the files in the page cache. A 2-hour WAV
(48 kHz, 24-bit, stereo: 2.07 GB) and a sample library (4000 files, 40
folders, 1.29 GB). The node's blob store emptied before each run.

| | Old path | iroh, first ask (hashing) | iroh, hash known |
|---|---|---|---|
| 2-hour WAV, `/fetch` whole: first byte | 27.5 s | 0.65 s | 0.025 s |
| 2-hour WAV, `/fetch` whole: total | 27.8 s (75 MB/s) | 3.1 s (676 MB/s) | 2.6 s (813 MB/s) |
| 2-hour WAV, `/fetch` 1 MB at 1 GB (a seek) | 9.4 s | 2 ms | 2 ms |
| the same, seeking again at 1.5 GB | 8.5 s (uploaded whole again) | 2 ms | 4 ms |
| 2-hour WAV, `/browse` whole | 3.8 s (549 MB/s; first byte 23 ms) | 2.4 s (866 MB/s) | 2.6 s (792 MB/s) |
| 2-hour WAV, `/browse` 1 MB at 1 GB | 3 ms | 2 ms | 2 ms |
| Library, every file by `/fetch`, one at a time | 14.6 s (88 MB/s; first byte median 3.6 ms) | 7.4 s (175 MB/s; 1.3 ms) | 6.2–6.5 s (196–206 MB/s; 1.0–1.1 ms) |

Hashing the 2.07 GB file took 0.64 s from the page cache; from a cold disk
it is the disk's read time. Dialing through n0's relay only (the direct
addresses left out of the address dialled) reached the first byte of a
32 MB file in 224 ms, and iroh then moved the connection to a direct path
on its own (`through_n0s_relay`, an ignored test: it needs the internet).
Between machines the numbers will be the network's: direct over the LAN or
tailnet when possible, through the relay otherwise.

## Tests

| Test | Holds |
|---|---|
| `drive-transfer` `ranges_are_exactly_the_files_bytes` | ranges (one byte, across chunk groups, past the end, the whole file) are the file's bytes; the hash is the file's BLAKE3; a second ask does not hash again |
| `a_changed_file_is_hashed_again` | a new size or time: a new hash, the new bytes |
| `strangers_are_refused` | an endpoint not allowed gets nothing; an allowed one does |
| `a_dropped_connection_resumes_where_it_stopped` | a 48 MB range, the connection closed twice mid-way: every byte arrives once, in order |
| `serving_changes_nothing` | files made read-only (0444 in 0555 folders) served whole and in ranges; names, sizes, times and bytes the same after |
| `provider_never_writes` | the provider's source holds no writing call, no `ImportMode::Copy`, no `export`; pushes stay disabled |
| `through_a_local_relay` | a relay server on localhost (plain HTTP, as ours behind Caddy) as the only relay of both ends; dialed with the relay address alone, a 3 MB file arrives whole |
| `through_n0s_relay` (ignored) | dialing through n0's relay works |
| `drive-net` `ours_first_then_n0s_by_default`, `a_list_replaces_the_default` | the default list and its map (ours without QUIC discovery, n0's four); a list replaces it; a bad URL is an error |
| `drive-agent` `the_relay_is_a_string_or_a_list` | `relay` in `config.json`: absent, a string, a list; saved and read back |
| `drive-agent` `transfer::tests::location_files_stay_inside_their_folder` | `..`, absolute paths, symlinks out, another root and the agent's folder refused |
| `drive-files` `endpoints_beside_devices_and_nodes`, `blobs_written_as_they_arrive`, `ranges_and_sizes` | the registry keys; a blob kept only whole and matching; ranged reads |
| `drive-proto` `provide_leaves_browsing_alone` | the old `Browse` decoder reads every old request and fails only on the new ones |
| `drive-agent` `apps::tests::a_device_s_file_is_read_by_range_straight_from_it` | two agents: ranges of a disk's file and of a location's file straight from the other over iroh, the node out of reach; nothing brought whole |
| `apps::tests::a_device_that_cannot_be_reached_directly_is_read_through_the_node` | its endpoint gone: the read falls back to the node in time |
| `apps::tests::a_version_3_device_is_read_through_the_node` | a device that never said what it speaks is never asked over iroh |
| `apps::tests::a_mirror_resumes_a_partial_file_*` | a part-copied file resumed where it stopped: over iroh, and from the node for a version-3 device |
| `drive-native` `tests/transfer.rs` | a node and a device in one process: browsed ranges (and 416), a location's range streamed, the whole file kept on the node and then served from there; a root outside refused; a shared file being hashed says "not yet", then downloads |
| `drive-agent` `apps::tests::media_is_hashed_ahead_once_and_let_go_when_gone`, `what_a_share_link_shows_is_hashed_ahead_whatever_its_kind` | what is hashed before the first ask |
| `apps::tests::a_mirror_takes_a_changed_file_of_the_same_size` | the same size with other content is taken again; the same content with another time is not |
| `apps::tests::a_file_that_cannot_be_mirrored_does_not_stop_the_ones_after_it` | one file gone at its computer: the others are mirrored, one counted as failed |

## Next

- Our own relay deployed (FastTrackStudios/infra, `modules/services/relay.nix`),
  and a transfer forced through it measured against n0's (#35).
- Smaller binaries: iroh without metrics and portmapper, if iroh-blobs
  lets its iroh features be trimmed (#36).
- The tree's own blobs from storages over iroh-blobs too (#37; devices
  reading each other's files, mirrors by range and the tree's blobs from
  devices are done, above).
- Compacting the list of hashed files, hashing media ahead of the first
  ask, streaming whole kept blobs (#38). (Re-hashing a file served under
  a stale hash is done: [protocol.md](protocol.md).)
