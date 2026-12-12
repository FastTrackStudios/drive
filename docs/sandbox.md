# The sandbox session

A public space anyone can open **with no sign-in**, edit together live, and
which goes back to its original every few minutes. It is how an app shows
a real setlist to a visitor (a demo) without giving them the real org.

```text
drive-node … --sandbox sandbox.json      # drive serve: --server-sandbox sandbox.json
```

```json
{
  "space": "demo",
  "from": "fts",
  "setlist": "recital",
  "every_s": 300,
  "max_blob_bytes": 16777216,
  "max_total_bytes": 268435456,
  "include": ["Studio/Lighting"]
}
```

| field | |
|---|---|
| `space` | the sandbox's own org slug. No org may have it: a node **refuses to start** when a stored document is `demo/…`, or when `space` is `from` |
| `from` | the real org the setlist is read from. Never written |
| `setlist` | which setlist: its `id` or its `name` (the lines of its file under `Studio/Setlists`), or its file's name without `.setlist` |
| `every_s` | seconds between resets (300) |
| `max_blob_bytes`, `max_total_bytes` | the most one blob, and all the guests' blobs together, may hold until the next reset |
| `max_doc_bytes` | the most the sandbox's documents may take in as updates until the next reset (32 MiB) |
| `max_file_bytes` | the biggest file the fork takes in (64 MiB). A bigger one (a song's multitracks) is **left out of the fork**: it is not in the tree a guest sees, and no guest can have it signed or read it. Sessions, shows and reference proxies are far below |
| `include` | more paths of the real tree to fork in (a folder, or a file) |
| `http_burst`, `http_per_s` | a guest address's requests: a burst (300), then this many a second (100) |
| `msg_burst`, `msg_per_s` | a guest address's sync messages (400, 100/s) |
| `sockets_per_ip`, `sockets_total` | guests' sync sockets open at once (8, 200) |
| `hello_wait_ms` | how long a browser's socket may stay open before it says who it is (10 000) |
| `out_budget_bytes`, `write_timeout_s` | the most a guest's socket may have queued to send (16 MiB), and the longest one write may take (15 s): past either it is hung up on |
| `byte_burst`, `byte_per_s` | a guest address's sync bytes (16 MiB, then 2 MiB/s) |
| `cred_burst`, `cred_per_s` | requests from an address that presents a sign-in while the sandbox is on (600, 200/s) |
| `uploads_at_once` | guest uploads under way (4) |

## What it is

- **A fork, not a copy.** `demo/drive:files` holds the entries of the real
  setlist file, of each song folder it names (matched by the `id` line of
  the folder's `.song` file), and of `include`, **with the same content
  hashes**. The blobs are the real ones, read where they are; none is
  copied. It is built from the real tree each time, so it follows the real
  setlist as it is.
- **In memory only.** Every document of `demo/…` is held by the node's
  rooms and a map beside them (`sandbox.rs`): never read from or written to
  the database. A guest's blobs go to a memory store with the caps above.
  The real documents and the node's blob folder are never touched: the
  tests check them byte for byte before and after edits and resets.
- **Shared live.** Guests open `demo/drive:files` (and any other document
  of `demo/…`, up to 64) over `/sync`, as members of any org do. An edit
  from one reaches the others as an update; presence is the rooms' own.
- **Reset.** `POST /sandbox/reset` (this computer only) forks again,
  throws away the documents and blobs the guests made, adds one to the
  epoch, and ends every guest's connection with `sandbox reset`. If the
  real setlist cannot be forked just then, the last good fork is used.
  A node that has had no reset for `every_s` + 30 s does it itself, so a
  dead timer cannot leave the sandbox growing.
- **A fork that fails** (no readable setlist of that name, the blobs not on
  this node) leaves the sandbox off and is tried again after 10 s, 20 s, 40 s
  … at most 5 minutes apart, said in the log when it starts and then at 2, 4,
  8 … failures, and not tried at all while the switch is thrown. A setlist
  file this node cannot read is skipped, not fatal to the others.

## What a guest is

A request or a sync handshake with **no sign-in at all** (no `Authorization`,
no `drive_token` cookie, no token in the `Hello`), while the sandbox is on, is a
**guest**: a member of `demo` and of nothing else. A sign-in that is *presented*
and refused (expired, junk) is never taken for a guest: it is answered `401` as
on any node, behind a limit of its own per address. (A page on the demo must
therefore send no token and clear a stale `drive_token` cookie.) The first layer of the node's routes (`sandbox::gate`) sorts every
request:

| | |
|---|---|
| open to a guest | `GET /orgs` (says `signed_in: false`, `orgs: [demo]`, `sandbox: "demo"`); `GET /tree`, `GET /tree/file` and `POST /media/sign` for `?space=demo`; `GET /m/{token}`; `GET`, `HEAD`, `PUT /blobs/{hash}` (a guest's `PUT` goes to memory); `/sync` from a browser (it names an `Origin`); `GET /sandbox/status` |
| media signing | only a hash of the fork, or one a guest put; never a location and path |
| sync | a browser (it names an `Origin`) waits in a small, short place (10 s, 16 per address) until its `Hello`; a guest then takes one of the guests' places. It opens each document once, up to 8, before it changes it; ids, prefixes and presence are small (160 B, 4 KB); every document of `demo/…` **except** `demo/drive:space`, the registry where projects, share links and lends are made: a guest can never make a share, add a device, or send an agent's message |
| dropped | `POST /otlp/…` (a page's own traces): answered `204`, never an error in a console |
| `403` | everything else a node answers a member: other orgs' trees, search, `/list`, `/fetch`, `/index`, `/browse`, `/sidecars`, `/pdf`, `PUT /media`, `/orgs/…/members` |
| as before | what needs no sign-in anyway (`/health`, `/s/…` links, `/sites/…`, reading a blob or a sidecar by its content key) |

A person who is signed in is never a guest: their requests go through as
they always did.

## Bounds

- **Rate**: a token bucket per address (an IPv6 /64 is one address) on a
  guest's requests (`429` with `Retry-After`), another on its sync messages
  and another on its sync bytes (the socket ends), and a cap on sockets per
  address and in all (`429`). The tables are bounded and pruned on a timer.
- **Reading**: a guest's body is read at most 4 KB where a route takes words;
  an upload is counted against the total as it streams in and stops at the
  cap, and only a few run at once. A guest that does not read is hung up on
  once its queue passes `out_budget_bytes`.
  The address is the peer's, or, when the peer is the proxy on this
  computer, the last `X-Forwarded-For` entry (the one the proxy wrote) or
  `X-Real-IP`.
- **Size**: a blob, all blobs, the documents' growth, and the biggest sync
  message a guest may send (8 MiB). Past a cap the answer is
  `413`/`507`/`sandbox full`.
- **Time**: nothing outlives a reset.

## The apps

- `GET /sandbox/status` (no-store; under any `--api-at`/app prefix too:
  `/demo/api/sandbox/status`):

  ```json
  {"on": true, "space": "demo", "epoch": 7, "resets_at": 1797000300000,
   "now": 1797000123456, "every_s": 300, "here": 3}
  ```

  `resets_at` is the next wall-clock multiple of `every_s`, so a timer
  `OnCalendar=*:0/5` and the countdown agree. `on` is false while the
  switch is thrown (or before the first fork works). `404` when the node
  runs no sandbox.
- **On a reset** each guest's socket receives an error message,
  `sandbox reset`, and closes (`conn.end = sandbox_reset`). The app drops
  what it holds of `demo` and opens it again, **from nothing** (a page
  reload is enough): a guest that reconnects holding operations the node
  no longer has is refused with `sandbox reset` again, so an old edit can
  never come back. A switched-off sandbox says `sandbox closed`.
- `here` is the number of guests connected over `/sync`.

## Running it

- **The timer** (a systemd timer, `OnCalendar=*:0/5`): from inside the node's
  own container, `curl -X POST http://127.0.0.1:8096/sandbox/reset`. It
  answers `{"epoch": N}`; from anywhere but this computer (or with a proxy's
  forwarding headers) it answers `403`.
- **The switch**: `touch <server-data>/sandbox.off` and the sandbox is off
  within a second (guests refused, connected ones told `sandbox closed`);
  `rm` it and it is on again, with the same fork. No restart, no deploy.
  Removing `--sandbox` from the node's flags and restarting also ends it.
- **Logs**: the node logs each reset (`sandbox.epoch`, rooms dropped, guests
  here), each guest turned away (`auth.outcome = denied`, the address and
  route), and a reset the timer missed. Tokens are never logged.
