# Files, devices and storage

How Drive becomes a Dropbox: your devices registered to you, storage you
add (a folder, a disk, a bucket), and every file visible in the computer's
own file browser, whether or not its bytes are on this machine, with its
sync state shown. Written 2026-11-21.

## The pieces

| Piece | What it is |
|---|---|
| **Space** | Whose files: a person's or an org's. One file tree per space. |
| **Device** | A computer, phone or server, with its own key. Registered to a space by pairing. |
| **Storage** | Somewhere blobs live, reached through OpenDAL: a folder on a device, a NAS, S3, R2, B2, WebDAV, SFTP, … Registered to a space; run by one device (the one holding its credentials). |
| **File tree** | One Loro document per space (`drive:files:<space>`): a movable tree of folders and files. A file entry holds its name, size, times, MIME type and its content's BLAKE3 hash, never its bytes. |
| **Blob** | A file's bytes, named by their BLAKE3 hash, kept in one or more storages (`blobs/ab/cd/<hash>`). Same bytes, one blob, wherever they come from. |
| **Agent** | `drive-agent`, the program on each computer: keeps the device's cache, moves blobs to and from storage, and shows the tree to the operating system. |

## Registering a device

1. The first device creates the space: it makes its key and becomes the
   space's first device.
2. Another device asks to join: the agent (or app) shows a short **pairing
   code**; on a device already in the space you enter it (or scan its QR
   code). The node matches the two and the new device's key is added to
   the space's **device registry** (`drive:devices:<space>`), signed by the
   device that approved it.
3. Each device records there: its name, kind (laptop, phone, server, NAS),
   OS, its roles (client, always-on, storage) and when it was last seen.
   Online status is live presence.

With accounts (later), signing in replaces the code: the account vouches
for the new device's key.

## Registering storage

- A storage is an **OpenDAL operator**: a scheme (`fs`, `s3`, `webdav`,
  `sftp`, `b2`, `gcs`, …) and its options.
- **Credentials never sync.** The registry (`drive:storage:<space>`) holds
  only what others may see: name, scheme, where (bucket, root, host),
  which device runs it, its capacity and usage. The keys stay in that
  device's own config.
- **Who can reach it:** a storage on a device's disk is reached through
  that device (its agent serves the blobs); a cloud bucket is reached by
  the device holding its keys, which hands others short-lived signed URLs
  where the service has them.
- **Placement rules** say what goes where: "every blob to the NAS and to
  R2", "this folder only to the NAS", "the last 30 days on the laptop".

## Bytes: hashing and moving

- **Hash:** BLAKE3. A sampled hash (size + first, middle and last 64 KiB)
  finds likely duplicates fast; the full hash, checked before anything is
  trusted, reused or deleted, is the blob's name (Spacedrive's method).
- **Upload (write-back):** a new or changed file is hashed and its blob
  committed to this device's cache (fsynced), queued for the node
  (`pending/<hash>` in the agent's folder), and its entry in the tree
  updated with the new hash: saving never waits on the network. A
  background sender then writes the blob to the placement's storages and
  the node (skipped where the hash already exists), with growing waits
  between tries, resumed after a restart and at once when the node comes
  back. A queued blob is never evicted; a refusal keeps it queued and its
  reason shows in `user.drive.upload`. Until it lands, the file is
  `uploading` here and `waiting` on other devices (held by a device, not
  yet by any storage).
- **Download:** on open (or pin), the agent fetches the blob from the
  nearest storage that has it, checks the hash, and keeps it in its cache.
- Large media later move in verified chunks (BLAKE3/Bao, `iroh-blobs`).

## Sync states (what the file browser shows)

| State | Meaning |
|---|---|
| **Cloud only** | In the tree; its bytes are not on this device. Opening it downloads it. |
| **Downloading** | Being fetched. |
| **Local** | Its bytes are in this device's cache (may be evicted when space is short). |
| **Pinned** | Always kept here ("Make available offline"). |
| **Uploading** | Changed here; its blob is going to storage. |
| **Synced** | Its blob is in at least one storage the placement asks for. |
| **Conflict** | Two devices changed it at once: both versions kept, one renamed. |

## Showing the tree to the operating system

| Platform | Integration | Status in the file browser |
|---|---|---|
| **Linux** | A FUSE file system (`fuser`) mounted at `~/Drive`: every file listed; bytes fetched on first read | Extended attributes (`user.drive.state`), `drive status`, and file-manager extensions (Nautilus, Dolphin) for emblems |
| **macOS** | A File Provider extension (`NSFileProviderReplicatedExtension`, as iCloud Drive and Dropbox use) in a small Swift app around the Rust agent | Finder's own cloud and download badges, "Download now", "Remove download" |
| **Windows** | The Cloud Files API (placeholders and hydration; the `cloud-filter` crate) | Explorer's own status column and overlay icons |
| **Anywhere** | A WebDAV server in the agent: mountable from Finder, Files on iOS, Windows, Linux | None (a plain network drive) |

## Prototype scope

The Linux path first (this is where it can be tried today), with every
piece above it shared by all platforms: a native client, the file tree
and blob store, device pairing, storage registration with OpenDAL (local
folders and S3-compatible), the agent mounting `~/Drive` with on-demand
download and pinning, states as extended attributes and a CLI, and the
Drive app's Files, Devices and Storage views showing the same states live.

## Built (prototype, 2026-11-21)

- `drive-native`: the client for native programs (tokio, websocket,
  copies on disk, reconnect), tested against an in-process node.
- `drive-files`: the tree (a Loro tree; concurrent same-name files both
  kept, listed as `name (2)`), blobs by BLAKE3 over OpenDAL (fs, S3,
  WebDAV, memory; tampered bytes refused), sampled and full hashing, the
  registry (devices, pairing codes, storages, holdings), storage configs
  whose credentials never leave the device. Builds for the browser
  without its OpenDAL half (`default-features = false`).
- `drive-node`: also a storage: `PUT/GET/HEAD /blobs/<hash>`, uploads
  refused unless they match their hash, `?name=` for downloads.
- `drive-agent`:
  - `init`, `invite`, `join --code`, `devices`, `storages`,
    `storage add fs|s3|webdav` (tested with a test blob before it is
    registered), `put`, `ls`, `status`, `pin`, `unpin`;
  - `mount PATH`: the FUSE file system. Every file listed; reading
    downloads (from this device's storages, then the node) and checks the
    hash; writing uploads on close; states in `user.drive.state`, holders
    in `user.drive.holders`; stale mounts cleared; clean unmount on stop.
- The Drive app: Files (browse, upload, download, where each file's bytes
  are, live), Devices (online, what each keeps, pairing codes), Storage.

Tried on THEBATTLESHIP: the space `cody` mounted at `~/Drive` (user
service `drive-agent`), a second device paired by code with its own
storage, a file added there showing as cloud-only here and downloading on
open, a browser upload appearing in `~/Drive`.

## Every computer's files (built, 2026-11-21)

Spacedrive's idea, on Drive: files stay where they are, and every
computer's **index** travels, so you can search and browse what is on
Voyager while it is off.

- **Locations** (`locations` in the registry): a folder a device indexes in
  place (`drive location add Samples ~/Samples`), or a folder in a
  storage it runs (`--storage "Garage Deep"`: an S3 bucket, a WebDAV share,
  walked through OpenDAL, sampled hashes read as byte ranges).
  `drive location rm NAME_OR_ID` (or `remove`) stops tracking one: out of
  the registry, its index off the node (`DELETE /index/{space}/{id}`) and
  this device's copy of it, its watch stopped; the folder and its files
  are never touched. Refused while a folder is adopted from it (`drive
  unadopt` first), and for another device's location without `--force`
  (the registry is shared).
- **A location's ignore list** (`locations.<id>.ignores` in the registry,
  so it is set from any device and shown everywhere): gitignore lines,
  relative to the location's root, for folders that are no use as an
  index (backups of checkouts, VM images, caches). `/backups/` is that
  folder only; `backups/` any folder of that name; `*.iso` files; `!`
  takes a match back. Set it with `drive location ignore NAME PATTERN…`,
  `drive location unignore NAME PATTERN…` and `drive location ignores
  NAME`; in the app, a location's root has its list ("Not indexed") with
  add and remove, and a folder of it has "Don't index this folder"; an
  agent can ask with the MCP's `ignore_folder` ([agents.md](agents.md)).
  The device that walks the location sees the list change and walks it
  again: what matches leaves the index, the node's copy of it (search,
  copies, duplicates), what is kept available, and everything that reads
  the index (sidecars, hashing ahead, rules); a live watch drops changes
  under it. A list that leaves out everything in the folder empties its
  index (a folder found empty or unreadable instead keeps the last one).
  A location rescanned every ten minutes for being too big to watch is
  watched live once a walk finds it small enough. Taken back, the files come back on that walk. Nothing on disk
  is ever touched: unlike a `.driveignore`, nothing is written into the
  folder. A storage's walk applies it too (it reads no ignore files).
  Older agents keep reading the location as before and walk it whole.
- **Volumes**: each device's disks (sysinfo), with size and free space;
  an unplugged drive keeps its last report and its locations' indexes.
- **The index**: every file and folder, its size, time and sampled BLAKE3
  hash. Ignore rules: `.gitignore`, `.ignore`, `.driveignore`, hidden
  files, caches and build output, and the location's own ignore list
  (below). Re-walks read only new or changed files.
  Published as one blob (postcard + zstd) and as rows in the node's Turso
  database. A watcher re-indexes a location a few seconds after it
  changes; a full pass runs every ten minutes. Only locations of at most
  20,000 folders on local disks are watched; the size is read again after
  each walk. The size counts only the folders the walk keeps, and on Linux
  only those are watched, one inotify watch each (a recursive watch would
  take one per folder, ignored ones included): a folder made in a watched
  one is watched as it appears unless the walk would leave it out, one
  removed is let go, and after each walk the watches follow the index.
  All locations' watches together stay within half of
  `fs.inotify.max_user_watches` (the limit is shared with every program of
  the user); a location that would pass it is rescanned instead, and
  decided again after its next walk. On macOS and Windows the root is
  watched as one tree and changes under ignored folders are dropped.
- **Search** (`GET /search`, `drive search`, the app's Computers
  tab, the MCP `search`): every device's files at once, each with its
  device, location, whether that device is online, how many copies exist,
  and how fresh that location's index is (`index_built`, ms: when the copy
  a Drive searched was built; on a server, when the registry recorded the
  index it holds). Each Drive answers it from its
  own catalog (drive#215): every location's index is downloaded into its
  `indexes.db`, so `drive search`, a tag search and the MCP search work
  with no server reachable (`"source": "local"`). The server's own
  `/search` answers from its rows (`"source": "server"`); a server run in
  Drive's process on a machine that is not its space's hub answers from
  that Drive's catalog instead. Both run the same statements
  (`drive_files::search`), so the same ask finds the same files. A small
  device can keep no catalog (`search.catalog = "peer"` in its config,
  `--search-catalog peer`, [nix.md](nix.md#a-small-device-search-from-a-peer)):
  it downloads no other device's index and asks the server it is set up
  with; finding other peers comes with the registry going peer to peer
  (drive#215, phase 3). A Drive whose catalog is still empty (nothing
  downloaded yet) asks that server too, and answers its own empty catalog
  when nobody answers.
- **Fetch** (`GET /fetch/<space>/<location>?path=`): the node asks the
  owning device's agent, over its existing connection, to put the file on
  the node, then serves it. Device off: `503`, "the device that has this
  file is offline". A device with an iroh endpoint instead serves the file
  in place and the node streams the ranges asked for
  ([transfer.md](transfer.md)).
- **The Devices folder** (`~/Drive/Devices/<device>/Locations/<location>/…`,
  and `…/Disks/<disk>/…` for every disk, live; [mount.md](mount.md)):
  read-only, built from the indexes this device keeps a copy of (it lists
  everything offline). Reading this device's files reads them in place;
  another computer's are fetched through the node and cached.
  `user.drive.state` is `here`, `cached`, `remote` or `offline`;
  `user.drive.copies` lists every location holding the same content.

- **Browsing** (docs/browse.md): any folder of any disk of a computer
  that is on, live and read-only, without indexing it; "Index this
  folder" makes it a location.

## Copies and protection (built, 2026-11-21)

- **Copies** are found by content (sampled hash + size) across every
  index: `drive copies LOCATION PATH`, `GET /copies`, the copies
  panel in the app.
- **Sites** (`drive site HOLDER SITE`): where a device or storage
  physically is (`studio`, `home`, `offsite-vault`).
- **Policies** (`drive policy add 3-2-1 --scope Samples`): every file
  in scope should be on at least N **copies** (locations), M **media**
  (distinct disks or storages: two folders on one disk are one medium),
  and K **offsite** (media at another site than the file's own). The
  3-2-1 rule is 3, 2, 1.
- **The report** (`drive protection`, `GET /protection`, the app's
  Protection tab): per policy and location, how many files meet it, the
  bytes at risk, and the largest files that fall short with what they lack.
- **Backups** (`drive backup LOCATION STORAGE`): copy a location
  into a storage (skipping what is there), registered and indexed as a
  location of its own, so its files count as copies. Tried with a real
  Garage bucket (S3) as the offsite store.

Caveat: copies by sampled hash are likely copies. Two takes of the same
length that differ only between the samples would look alike; the next
step confirms a copy with the full hash before the report counts it (and
before any copy is used in place of another).

## What each device keeps: roles (built, 2026-11-21)

- **Storage servers** (`drive role storage-server`: the NAS, an
  always-on box with big disks) keep as much as they can: every file's
  bytes in the tree (smallest first, keeping a tenth of the disk free),
  never letting any go, and a **mirror** of every other computer's
  locations, copied while that computer is on and registered as a
  location of its own (`Projects (mirror)`), so its files count as copies.
- **Workstations** (`role workstation`, the default: Battleship, Voyager,
  airlock) keep what they are working on: the files under their **active
  folders** (`drive active add Songs/Song A`) and their pins.
  Anything else they opened goes three days after its last use, and only
  once a storage or storage server holds it: a workstation never drops the
  last copy.
- The agent runs a placement pass every minute (`drive place` runs
  one now); the Drive app's Devices view shows each device's role and
  active folders.

## Apps on Drive's catalog

Drive stays the data platform; apps build on its catalog:

- **A sample library catalogue** (an Atlas-style app): reads every
  device's indexes (`/search`, `/list`, extension filters), keeps its own
  data in its own Drive documents (`samples:<space>`: tags, BPM, key,
  favourites, which instrument a sample belongs to, analysis results),
  and manages big libraries (orchestral, keys) as units: where each
  library is installed, how many copies, which devices should have it.
  Drive gives it the files, copies, protection and fetch; the app owns the
  musical meaning.
- **iPhone and iPad** are devices too. An iOS agent (the app, with a File
  Provider extension for the Files app) indexes the app's own containers
  and the folders the user grants it (security-scoped bookmarks: iOS lets
  an app see nothing else), reports its free space, and can receive a
  library: "put this Keys library on the iPad" is a placement the agent
  carries out by downloading the library's files into its container. Same
  registry, same index, same protection report.

## Projects: one shared document each (built, 2026-12-11)

A project is **Task's shared project document** (the `project` contract and
`project-document` in FastTrackStudios/task, pinned by revision in the
workspace `Cargo.toml`): one Loro document per project, `<org>/project:<id>`,
with three sections. `core` (id, name, kind, created, people, app documents)
either app writes; `work` (state, dates) is Task's; `files` (the parts, and
the orgs it is shared with) is Drive's. Drive writes only `core` and `files`
and works with Task absent: a project Drive made is one Task, installed later,
finds with a `work` of `active` and adds to. Everything Drive does to a
project is one `ProjectAction` (`drive_files::projects::act`), applied by the
contract's own rule, so Drive refuses what Task would (an empty name, a part
that is not there, a section that is not Drive's).

Where it is read and written, per runtime: the agent keeps every project
document open (`Drive::follow`, so one made on any device arrives when the
node says so) and writes with `Agent::act_project`; the app follows them with
`use_projects`; the node reads them one at a time (`Rooms::projects_of`) to
decide who may read what. `drive_files::projects::projects` is the one reading
of an org's projects, in Drive's own view (`Project`, `Part`) so the rules, the
graph and the MCP tools did not change.

### From the registry's old map

Before, projects were a map in the space's registry (`projects`). It is
**still read and never written by an app**:

- A project is listed from its document when it has one, else from the map.
  A deleted project is a mark in its document and hides the map's entry.
- It moves into its document **the first time anything writes it**, or all at
  once with `drive projects migrate` (once; running it again, or on every
  device at once, changes nothing). Two devices moving the same project
  write the same values into the same fields and converge to one document.
- Nothing deletes the map. A device still on the previous version keeps seeing
  the projects it had, as they were when they moved; a project made or
  changed afterwards is only in documents, so that device does not see it.
  Update every device before relying on a project's changes.

### Across orgs

A project belongs to one org and can be shared with others
(`ShareWith`): their members see it. Its parts are folders wherever
they are, also in another org's locations: a church's song whose stems
are on a member's own computer, registered in their personal org.

- A part names that org (`space`; empty: the project's own), written with
  `projects::new_part(project, label, space, location, path)`.
- The other org lends the folder to the project in its own registry
  (`projects::lend`: the project's org, the project, the part, the
  location and path; lends stay in the registry, they are the lending
  org's alone). Only that org's members can write its registry, so
  a part can only reach a folder someone in both orgs chose to lend. Both
  sides must agree (same location and path); taking either back
  (`RemovePart`, `unlend`) ends it.
- The node lets whoever may see the project (its org's members, and the
  members of the orgs it is shared with) read exactly the files of its
  parts: `/list` of a folder inside a part, `/fetch` of a file in one, the
  file's sidecars, `/browse/{space}/{device}/file` of a file under a
  location inside a part (never a listing), and share links. Nothing else
  of that org: its search, stats, other locations and folders above the
  part stay its members'.
- An org's registry, and the documents of the projects shared with an org,
  are readable by it, but only the owning org's members change them.
- `drive warm --project ORG/NAME` warms another org's project's parts that
  are in this device's org (a project of the device's own org by `NAME`).

## Next

- **File-manager status:** a Nautilus extension (nautilus-python) and a
  Dolphin overlay plugin reading `user.drive.state` for emblems and a
  column; "Make available offline" in the context menu (pin/unpin).
- **macOS:** the File Provider extension (Swift, around the agent), so
  Finder shows cloud and download badges natively.
- **Windows:** the Cloud Files API (`cloud-filter`).
- Large files of the tree in chunks (BLAKE3/Bao, `iroh-blobs`: devices'
  own files already move that way, [transfer.md](transfer.md)) and
  streaming reads instead of whole-blob downloads; eviction when the cache is full;
  placement rules; conflicts (both versions kept); signed device keys.
- The agent as a fleet service (it runs as a transient user unit now).
- Confirm copies with the full hash; read an offline file from a
  confirmed copy on an online device.
- Placement: "this library on these devices" as a rule the agents carry
  out, and the protection report suggesting backups that would fix it.
- The iOS/iPadOS agent and File Provider extension.
