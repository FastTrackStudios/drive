# Studio on the web: what Drive serves

The server side of full Studio in a browser (Studio's plan:
`studio-web-plan.md`; the web app's half of this agreement is
`docs/web.md` on Studio's `rw/web-app` branch). Written 2026-12-09. This
page is the API Drive proposes; the two pages are kept in step.

**Status:** signed media URLs, the media store and share-link grants are
built (`crates/drive-node/src/media.rs`, `share.rs` `grant`,
`drive_files::projects::{Level, Grant}`). Drive on the VPS is a proposal
for infra (its `web/studio-web` branch: the `drive-peer` service at
`next.fasttrackstudio.app/studio/api`). Items marked **(next)** are not
built.

## Who keeps what

Three things on the VPS hold FastTrackStudio data. Each has one job:

| | What it is | What it holds | Who reads it |
|---|---|---|---|
| **The Architect node** (`architect.fasttrackstudio.app`, vault `fasttrackstudio`) | Architect's always-on node | The **song library and the setlist notes** the owner writes (`Assets/Setlists/<name>.md`, `Assets/Tracks/<song>/`): the source a setlist comes from. Its own share links (scope, audience, comments, expiry, audience slices). | Architect's app and its links |
| **Drive** (new on the VPS) | One more Drive peer that is always on | **Studio's own files**: what `studio import-setlist` writes from a vault (`Setlists/*.setlist`, `Songs/<title>/*.song`, `*.session`), charts, lyrics, **all venues, rigs and the Ignition library**, and the **media store** (tier B) | Studio on the web, phone and desktop |
| **R2** | Object storage | bucket `architect`: the Architect node's blobs (its own key, scoped to it). **A bucket of Drive's own** (proposed: `drive-media`) for the media store | Only the node that owns the bucket. Apps never talk to a bucket |

So the setlist is written once, in the vault. Studio imports it into Drive
(the import only reads the vault), and from then on every device works on
Drive's copy. Studio's share links are Drive's. An Architect link stays
the way to publish the vault's notes (a song's page, the setlist note).
The two are not merged: an Architect link has no Studio sessions to show,
and Drive does not read the vault.

**(next)** If the owner wants one link for both, Drive's link could carry
the Architect link's code, and the web app could show the vault's notes
beside the set. That waits on the decision below.

### What Drive's share links take from Architect's

Drive's design borrows Architect's share links (design.md, Borrowed). For
Studio, Drive takes the parts that fit:

| Architect (`features/spaces/src/share.rs`) | Drive |
|---|---|
| Access: read-only or comments | `level`: `view`, `comment` and also **`edit`** (band leaders) |
| Expiry, then `404` | `expires`, then the same `404` as an unknown link |
| Audience slices: one link per named slice of the scope | one link per **`person`**: the app shows that person's parts (the lineup name). Empty: everyone's |
| Audience `org`, `invited:<emails>` | **(next)**: today a Drive link is "anyone with the link" |
| Scope: a vault folder, a tag, notes | a project's parts (folders). **(next)**: Drive-tree folders (`drive:Studio/…`), which links skip today (`share.rs`, "not offered by share links yet") |

## Drive on the VPS, as a peer

The VPS runs `drive serve` with the server in the same process (nix.md,
"One process"). It is set up as a **device** of the org, signed in as the
account and joined with no pairing code, not as a bare `drive serve
--server`:

```sh
drive sign-in --node wss://drive.fasttrackstudio.app/sync --space codywright --name architect-vps
#   approve the device-code link it prints, from any browser (a phone)
drive join    --node wss://drive.fasttrackstudio.app/sync --space codywright --name architect-vps
```

The second command adds the VPS to the registry's devices (approved by the
account, auth.md "Devices"), so the other Drives dial it and it lets them
in. A device runs `crate::mesh`, so the VPS shares its rooms with
battleship's Drive and the other Drive servers over `drive/sync/1` (p2p.md,
"Drive servers peer to peer"). Without a device, the server only keeps
what is synced to it over the websocket.

- **Documents (tier A):** every document of the org syncs to it (a link
  joins every room open on the server, the registry first). That covers
  Studio's files in the Drive tree and the lighting data. They are small:
  about 15 MB of lighting and under 50 MB per set.
- **Proxies (tier B):** in the media store (below), filled by the device
  that makes them (desktop Studio after a render, or `PUT /media`).
- **Originals (tier C):** they stay where they are, indexed in place. The
  VPS fetches them by range from the device that holds them, over iroh,
  when a member asks (`/fetch`). It never pins them: its role is
  `workstation` with no active folders, so placement never pulls them.
- **Trust:** the VPS signs in as the account (`drive sign-in`, the
  device-code link approved from a phone), so it holds a device statement
  and presents it; its peers let it in as a member of the org's devices
  (auth.md, "Devices"). Until it has joined it is not in the registry, and
  none of them would dial it or let its dial in.

## Sign-in

There is one issuer: **fts-auth at `auth.fasttrackstudio.app`** (OIDC with
passkeys, one account across every app; infra `services.auth`). Drive
checks its Ed25519 access tokens itself (auth.md). The web app signs in
with the `drive` client (PKCE). Its redirect for the new origin, and the
origin in `AUTH_CORS_ORIGINS`, are infra changes (below). Nothing new is
added to auth.

A request carries the token as `Authorization: Bearer`, the `drive_token`
cookie, or the sync handshake's token. A share link carries its own
permission (the token in its path). A signed URL carries its own too.

## The API

The base is `/studio/api` on the app's own origin. Caddy serves the app's
bundle and sends `/studio/api` to Drive unchanged. Drive serves its routes
there too (`--api-at /studio/api`; a node that serves an app also serves
them under `<prefix>/api`). One origin
means COOP/COEP needs no CORP header on Drive's answers.

### Orgs and documents

| | |
|---|---|
| `GET /orgs` | `{signed_in, who, orgs, default, auth:{issuer, client_id}, meets}` |
| `GET /orgs/{org}/members` | the org's people (from the issuer), for lineups |
| `GET /status?space=ORG` | how the node is: `{version, protocol, capabilities, store:{reachable, bytes}, blob_dir_reachable, blob_free_bytes, iroh_endpoint, relay:{url, connected}, agents:[{device, protocol, capabilities, build, last_heard_ms}], rules_tick_ms}`. `503`, with the same body, when it cannot open its store or its files or has no room. `relay` is null without one, `agents` empty without `space`. (`GET /health` only says `ok`.) |
| `GET /sync` (WebSocket) | Loro documents (`drive_proto::ToNode`/`ToClient`); `drive-client` (wasm) speaks it. Subscribe = open a document; edits and presence arrive live |
| `GET /tree?space=ORG&path=Studio/Setlists` | a folder of the Drive tree: **list setlists**, songs, venues |
| `GET /tree/file?space=ORG&path=…` | a tree file's bytes (a `.setlist`, `.song`, `.session`, `.kf`), `Range` honoured |

Setlists are files in the Drive tree for M1 (Studio's plan, Q1). The web
app lists `Studio/Setlists`, reads each file through `/tree/file`, and
**subscribes to changes** by opening the folder's document over `/sync`.
When typed documents (`studio.Set`, …) replace the files (M4), the same
socket carries them.

### Media

| | |
|---|---|
| `POST /media/sign?space=ORG` | a member. Body `{"hash"}` or `{"location","path"}`, optional `"ttl"` (s, default 3600, at most 86400). Answer: `{"url":"/m/TOKEN","expires":SECS}`, the URL relative to the API base (`/studio/api/m/TOKEN` on the web) |
| `GET /m/{token}` | the bytes, `Range` → `206`. A hash comes from the node's blobs, else the media store. A file comes from wherever it is (as `/fetch`). `?name=`, `?inline=1` only change how it is sent. A bad or expired token: `403` |
| `PUT /media/{hash}?space=ORG` | a member puts a proxy in the media store. The bytes must hash (BLAKE3) to `hash`: `201`, or `422` |
| `GET /fetch/{space}/{location}?path=` | a member's ranged read of any indexed file (as before) |
| `GET /sidecar/{key}/waveform` | waveform peaks (sidecars.md) |

A signed URL lets a browser hand a file to `<audio>`, a Service Worker or
a decoder Worker without a token in hand. It is HMAC-SHA256 under a key
that stays on the node (`data/media-key`, mode 600), good on that node
only, and lives at most a day.

The **media store** is a storage (`--media FILE`, JSON in the shape of
`--backup-to`: `{"scheme":"s3","bucket","endpoint","region":"auto","access_key_id","secret_access_key","root"}`).
The node serves it **by proxy, never by redirect**: an R2 redirect would
need CORS and CORP on the bucket for a COEP page.

### Share links

| | |
|---|---|
| `GET /s/{space}/{token}/grant` | `{space, project:{id,name}, level, person, kinds, download, comments, expires, files:[{part,label,path,name,size,mtime}]}`, `no-store`. Unknown or expired: `404` |
| `GET /s/{space}/{token}/file?part=&path=` | one of the link's files, `Range` honoured (`inline=1` streams media even with downloads off) |
| `GET /s/{space}/{token}/ready?part=&path=` | whether that file's download would start now: `200`; `202`: its computer is still hashing it, ask again; `503`: every computer that has it is off |
| `GET/POST /s/{space}/{token}/comments` | when the level is `comment` or `edit` |
| `GET /s/{space}/{token}` | the plain page (a browser with no app) |

A link's files travel from the computers that have them when they are
asked for, so they download only while those are on. Its maker sees whose
(`GET /only-on?space=&project=&kinds=`, members only: per computer, the
files it alone has), and can tick "Keep on the server"
(`projects::set_share_keep`; off unless ticked): the agents then keep the
link's files on the node until it runs out or is taken back, never in a
public storage. The blobs stay on the node after that, as any blob does;
the link's files are no longer listed as kept.

A link is made in the org's registry with `projects::add_share_grant`
(level, person, expiry, downloads). Studio's "Share" dialog writes it
through `drive-client`, as the Drive app does.

**Meeting the others.** A link's holder may also join `/sync`, with the
token `link:{org}:{token}` in its `Hello` (`drive_proto::link_token`). It
gets in only to the meeting documents (`{org}/studio:room:<path>`) of files
that are in the tree and that the link shares, eight at a time, and only to
`Join` one and send `Presence`; it writes, lists and subscribes to nothing.

- What it says is handed on as a `GuestSays` (`{"link":"view","said":"…"}`).
  Only the node writes `link`, so the members' apps know whose changes to
  take; one that knows nothing of guests can't read it, and takes nothing.
- It hears what everyone in the room says, as they say it: the names they
  go by and the song as it is edited, also through a link whose downloads
  are off.
- A link that is taken back, runs out or changes level ends its connections
  within two seconds.
- One link has at most 32 connections, which together say about 1 MiB a
  second; past that they are made to wait.

A node that does this says `"meets": true` in `/orgs` and in a link's
`grant`; an app offers to share a song by link only where it is said.

**(next)** An `edit` link's writes to files, with no member there to keep
them. Until then a guest alone only reads.

### The sandbox session

A node can run one public, no-sign-in space that is a volatile, shared
fork of a real setlist and resets itself every few minutes: a demo of the
web apps on real content that never touches the real org
([sandbox.md](sandbox.md)). `GET /sandbox/status` is its clock.

## Not built yet

1. Share links' audiences (`org`, `invited`).
2. An `edit` link's writes to files (it changes a song only through a
   member who has it open).
3. Eviction and quotas in the media store, which today keeps everything
   put into it.
4. Tier-C range reads from the VPS were tested only on the node path
   (`/fetch`). The web app should play proxies (Studio's plan, Q3).
