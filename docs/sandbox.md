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
| `include` | more paths of the real tree to fork in (a folder, or a file) |
| `http_burst`, `http_per_s` | a guest address's requests: a burst (300), then this many a second (100) |
| `msg_burst`, `msg_per_s` | a guest address's sync messages (400, 100/s) |
| `sockets_per_ip`, `sockets_total` | sync sockets open at once (8, 200) |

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

## What a guest is

A request or a sync handshake with no sign-in, or one the issuer refuses,
while the sandbox is on, is a **guest**: a member of `demo` and of nothing
else. The first layer of the node's routes (`sandbox::gate`) sorts every
request:

| | |
|---|---|
| open to a guest | `GET /orgs` (says `signed_in: false`, `orgs: [demo]`, `sandbox: "demo"`); `GET /tree`, `GET /tree/file` and `POST /media/sign` for `?space=demo`; `GET /m/{token}`; `GET`, `HEAD`, `PUT /blobs/{hash}` (a guest's `PUT` goes to memory); `/sync` from a browser (it names an `Origin`); `GET /sandbox/status` |
| media signing | only a hash of the fork, or one a guest put; never a location and path |
| sync | every document of `demo/…` **except** `demo/drive:space`, the registry where projects, share links and lends are made: a guest can never make a share, add a device, or send an agent's message |
| dropped | `POST /otlp/…` (a page's own traces): answered `204`, never an error in a console |
| `403` | everything else a node answers a member: other orgs' trees, search, `/list`, `/fetch`, `/index`, `/browse`, `/sidecars`, `/pdf`, `PUT /media`, `/orgs/…/members` |
| as before | what needs no sign-in anyway (`/health`, `/s/…` links, `/sites/…`, reading a blob or a sidecar by its content key) |

A person who is signed in is never a guest: their requests go through as
they always did.

## Bounds

- **Rate**: a token bucket per address on a guest's requests (`429` with
  `Retry-After`), another on its sync messages (the socket ends with
  `slow down`), and a cap on sync sockets per address and in all (`429`).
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
