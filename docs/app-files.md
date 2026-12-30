# Files for apps: any Drive file as a local path

How an app (first: Studio's audio engine) gets any Drive file as a real
local path at disk speed, wherever the file lives (#48). Written
2026-11-22.

## In short

- **The running agent** (`drive serve` or `drive mount`) serves a local app
  API, **loopback only**: a Unix socket in its folder (`app.sock`, mode
  600; a program of another user is refused), or a `127.0.0.1` port where
  there are no Unix sockets, where asked for (`apps.port`), or when the
  agent's folder is too deep for a socket path. The port's number and a
  token are in `app.port` (mode 600), and a connection must give the
  token first. A non-loopback address is never bound, and a non-loopback
  peer is refused.
- **Apps link `drive-local`**, a small blocking client (std, serde and
  serde_json only; no async runtime). It finds the agent by its folder
  (`DRIVE_AGENT_DIR`, else the agent's default). When no agent answers, it
  fails at once with `Error::NotRunning` ("start it with `drive serve`").
- **`open_progress(target)`** gives the same as `open`, and says how it goes
  while it does: how much is here, how quick, from which computer. It can
  be given up at any moment. An app's screen uses this one.
- **`open(target)`** gives `LocalFile { path, size, hash, how, name, id,
  key, drive_path }`:

  | Where the file is | The path | `how` |
  |---|---|---|
  | one of this device's locations, or a path on its disks | the file itself, never copied. Read it, never write it: it is the owner's file. A new version goes through `save`. | `local` |
  | the Drive tree, in a working copy or an adopted folder of this device | the file itself: saving it there is saving it to Drive | `local` |
  | the Drive tree, its bytes in the agent's cache | `<agent>/cache/<blake3>`, the copy the mount and `drive status PATH` see | `cached` |
  | the Drive tree, not here | fetched into that cache: from a device that keeps it (iroh), else the node (HTTP, by range), else one of this device's storages | `fetched` |
  | another computer | that computer makes it fetchable, and it comes over iroh-blobs into the app cache (`<agent>/app-cache/objects/…`) | `fetched`, then `cached` |
  | another computer that is off | the copy fetched before, if any | `cached` |

  The mount is never the answer. It is FUSE without passthrough, so
  reading through it is not disk speed. A cached file is the same bytes at
  a plain path.
- **What Drive knows it as** comes with the file: its `name` (a cached
  path is named by its hash), its `id` in the Drive tree, which stays
  through renames and moves, where it is there now (`drive_path`), and the
  `key` its tags, fields and comments are kept under: `file:<id>` for a
  file of the tree, `content:<sampled hash>` for a file of a computer's own
  folder. It is what `drive tag` and the Drive app use, so an app that
  shows or sets a file's tags needs nothing else.
- **Targets** are the names the MCP tools take: `drive:PATH`,
  `LOCATION:PATH`, `content:HASH` (a full BLAKE3, or the sampled hash an
  index has), `file:<tree id>`, an absolute path here, and `DEVICE:/path`
  (a browsed file of another computer).
- **Fetches** are verified (each 16 KiB group against the BLAKE3 tree as
  it comes, then the whole hash) and **resume**. A fetch writes
  `partial/<hash>.part` and becomes a cache entry only once every byte has
  come and the hash checks out, so a partial file is never handed out. A
  fetch that stopped (the app cancelled, the agent was killed, the network
  went) continues from the partial's length the next time anyone asks.
- **Nothing waits for ever.** A fetch no byte of which comes for 30 s has
  failed, and says so; what came is kept. A computer that is off is an
  error within ten seconds, never a wait.
- **A song on another computer plays while it arrives**: `stream(files)`
  puts every file on this disk at its full size at once and brings the
  bytes in the order the song needs them
  ([below](#a-song-on-another-computer)).
- **Leases.** Whatever an app opens or warms is pinned while its
  connection lives (or until it releases it). The app cache's eviction
  and the placement pass never let go of a pinned file. `drive status`
  and `drive pins` show what is pinned, by which app, and why.
- **`save`** puts a file the app has written into the Drive, with or
  without a network, and **`state`** says where a file is saved ([Saving](#saving),
  [Where the file is](#where-the-file-is)).

Code: `crates/drive-local` (the client and the wire types) and
`crates/drive-agent/src/apps/` (the server: `resolve.rs`, `cache.rs`,
`leases.rs`, `peer.rs`, `warm.rs`, `watch.rs`, `saving.rs`, `state.rs`,
`live/`).

## The API

```rust
let drive = drive_local::Client::connect("studio")?;        // or connect_in(dir, app)

drive.agent();                                               // its version, this computer's id and name
drive.can(can::ANSWERS_ALL);                                 // what this agent knows beyond the first requests

drive.open("Samples:Kits/Acoustic/kick.wav")?;               // LocalFile, once every byte is here
let o = drive.open_progress(target)?;                        // or step by step:
match o.next(Duration::from_millis(16)) {                    // None: nothing new
    Some(Step::Fetching { done, size, rate, eta, from }) => {}
    Some(Step::Ready(file)) => {}
    Some(Step::Failed(why)) => {}
    None => {}
}
o.wait(|step| keep_going(step))?;                            // or to the end, on a thread of its own
drive.open_with(target, OpenOptions { lease: true, hash: true })?;
drive.resolve_many(&media_list)?;                            // Vec<Resolved>, in order

let job = drive.warm(Warm {
    project: Some("Amazing Grace".into()),                   // or targets, folder
    kinds: vec!["audio".into()],                             // Drive's kinds: audio, video, image, …
    priority: Priority::High,                                // 1, 3 or 8 files at a time
    ..Default::default()
})?;
job.started;                                                 // files, bytes, how many already here
while let Some(ev) = job.recv() { /* Event::Progress(p) … Event::Done(p) */ }
job.cancel()?;

let w = drive.watch("drive:Songs/Amazing Grace/Take 3.wav")?;
w.recv();                                                    // Event::Changed { size, hash } | Event::Gone
                                                             // | Event::Unreachable { device } | Event::Reachable

let saved = drive.save(SaveAs {                              // Saved { id, hash, path, state, conflict, … }
    target: "drive:Songs/Amazing Grace/mix.wav".into(),
    from: "/tmp/export.wav".into(),
    base: Some(opened_hash),                                 // the version the app opened
    take: false,                                             // true: remove `from` once it is saved
})?;
let s = drive.watch_state("drive:Songs/Amazing Grace/mix.wav")?; // or state(target), once
s.next(Duration::from_secs(1))?;                             // Some(SaveStatus) when it changed
drive.keep(Path::new("/home/me/New song"), "Songs/New song")?;  // a whole folder, where it is

drive.release(target)?; drive.release_all()?;
drive.pins()?; drive.status()?;
```

`Progress` has `files`, `files_done`, `files_failed`, `bytes`, `bytes_done`,
`rate` (bytes/s), `eta_ms`, and, when the event is about one file, `file`:
its target, its state (`queued`, `fetching`, `ready`, `failed`,
`cancelled`), its bytes, and the `LocalFile` once it is ready. Bytes move
in an event at most every 250 ms. A file's state changes send one event
each.

`hash` is always set for cached and fetched files. For a file opened in
place it is set only when `hash: true` is asked for. That costs one read
of the file, the first time per size and time. Without it, opening a file
of this device's own reads no byte of it.

### The wire

One JSON object per line, both ways (`drive_local::proto`). Requests carry
an `id` chosen by the app. Each gets one answer, `{"id":N,"ok":…}` or
`{"id":N,"err":"…"}`. A warm job's and a watch's events carry the
request's id (`job`, `watch`), and a job's answer always comes before its
first event. The first request must be `hello` (the app's name, and the
token on a port). Anything else first closes the connection.

The answer to `hello` says who the agent is and what it can do beyond the
first version (`can`). An app newer than the agent asks `Client::can`
first; a request the agent does not know is answered with an error, so
nothing waits for an answer that never comes.

```text
{"id":1,"op":"hello","app":"studio"}
{"id":2,"op":"open","target":"Samples:Kits/kick.wav"}
{"id":3,"op":"warm","project":"Amazing Grace","kinds":["audio"],"priority":"high"}
{"event":"progress","job":3,"files":3,"files_done":1,"bytes":3090000,"bytes_done":1200000,"rate":…,"eta_ms":…,"file":{…}}
{"event":"done","job":3,…}
{"id":4,"op":"save","target":"drive:Songs/mix.wav","from":"/tmp/export.wav","base":"<blake3>"}
{"id":5,"op":"state","target":"drive:Songs/mix.wav","watch":true}
{"event":"state","watch":5,"now":{"target":"…","state":{"is":"on_drive","computers":1},"computers":["Studio PC"]}}
```

The `drive` command line uses the same socket for the location indexes
(`"op":"index"`, `drive_local::proto::IndexOp`): beside a running agent a
command asks it, and only the agent opens `indexes.db`. A command opens
the database itself only when no agent answers (drive#157).

## For an audio engine

```rust
use drive_local::{Client, Event, LocalFile, Priority, Step, Warm};

/// Load a session: every clip's media as a path the engine can mmap.
fn load_session(clips: &[String]) -> Result<Vec<std::path::PathBuf>, drive_local::Error> {
    // One connection for the session's life: its leases keep the media
    // from being evicted while the session is open.
    let drive = Client::connect("studio-engine")?;

    // Everything already here answers at once (in place or cached). The
    // rest are fetched before the answer, 16 files at a time.
    let files = drive.resolve_many(clips)?;
    let mut paths = Vec::new();
    for r in files {
        match r.file {
            Some(f) => {
                // How::Local: the owner's own file. Read it, never write it.
                paths.push(f.path);
            }
            None => return Err(drive_local::Error::Failed(format!(
                "{}: {}", r.target, r.error.unwrap_or_default()
            ))),
        }
    }
    Ok(paths)
}

/// Open one file with a bar and a Cancel button: called on a thread of its
/// own, `show` draws and answers whether to go on.
fn open(drive: &Client, target: &str, show: impl Fn(&Step) -> bool) -> Result<LocalFile, drive_local::Error> {
    drive.open_progress(target)?.wait(|step| show(step))
}

/// Before a gig: bring a whole setlist's audio here, with a progress bar.
fn prepare(drive: &Client, project: &str) -> Result<(), drive_local::Error> {
    let job = drive.warm(Warm {
        project: Some(project.into()),
        kinds: vec!["audio".into()],
        priority: Priority::High,
        ..Default::default()
    })?;
    while let Some(ev) = job.recv() {
        match ev {
            Event::Progress(p) => draw_bar(p.bytes_done, p.bytes, p.eta_ms),
            Event::Done(p) if p.files_failed > 0 => warn_missing(p.files_failed),
            Event::Done(_) => break,
            _ => {}
        }
    }
    Ok(())
}

/// Reload a clip when another computer records a new version of it.
fn follow(drive: &Client, target: &str, reload: impl Fn(&std::path::Path)) -> Result<(), drive_local::Error> {
    let w = drive.watch(target)?;
    while let Some(Event::Changed { .. }) = w.recv() {
        // A new version is a new path (cached content is named by its
        // hash) or the same file in place: open again either way.
        let f = drive.open(target)?;
        reload(&f.path);
    }
    Ok(())
}
```

`crates/drive-local/examples/engine.rs` is a runnable version that also
times each step (`cargo run -p drive-local --example engine -- --dir
AGENT_DIR TARGET…`).

## A song on another computer

A song of 60 tracks of 100 MB each is 6 GB. Over a line of 200 Mbit/s that
is four minutes; its first bar is a second's worth. So an engine does not
open such files, it reads them while they arrive:

```rust
use std::io::Read;
use std::time::Duration;
use drive_local::{Client, Part, Streaming};

let drive = Client::connect("studio-engine")?;
let song = drive.stream(Streaming { targets: tracks.clone(), ..Default::default() })?;

// Every file is there, at its full size: `song.file(i)` has its path, and
// the ones that are on this computer anyway are simply those files.
let mut parts = Vec::new();
for (i, clip) in clips.iter().enumerate() {
    // The headers come first. A decoder reads one like any file, and waits
    // for just the bytes it touches.
    let file = song.file(clip.track).ok_or("no such track")?;
    let format = read_header(file.reader(Duration::from_secs(10)))?;
    parts.push(Part {
        file: clip.track as u32,
        start: format.byte_of(clip.from), end: format.byte_of(clip.to),
        at_ms: clip.at_ms, len_ms: clip.len_ms,
    });
}
// When each part plays: the bytes come in that order from here on.
song.plan(parts, playhead)?;

// Hold Play until half a bar is here…
song.until_ready(Duration::from_secs(1), Duration::from_secs(20), |p| show(p))?;
// …and then, in the thread that feeds playback, never wait:
match song.file(i).unwrap().read_now(&mut buf, at)? {
    Some(n) => play(&buf[..n]),
    None => silence(),              // not here yet: `read_now` returns at once
}
song.play_from(new_playhead)?;      // located, looped, or every second or so
```

- **The files.** Each is a real file of its final size, time and
  extension, with holes where nothing came yet. Beside it is a map with one
  byte per 64 KiB (`CHUNK`): 0, not here. `is_here` and `read_now` look at
  that map; they ask nobody and never wait, so they may be called from the
  thread that fills the playback buffers. Reading a hole through the path
  gives zeros: whoever uses the path has to ask first.
- **The order.** The front of every file (its header); then what plays,
  by when it plays, from the playhead on; then what plays before the
  playhead; then what no part names, unless `parts_only`. Near the playhead
  a second of each track is asked for at a time, further away more. What an
  app waits for with `read_at` goes before everything.
- **Jumps.** `play_from` more than two seconds away lets go of what was
  under way and starts from the new place.
- **When to start.** `StreamProgress` says how much can be played from the
  playhead (`ready_ms`), and how long to wait so that it never runs dry at
  the line's speed (`wait_ms`; 0: start). A line quicker than the song needs
  no wait beyond the first second or two.
- **How much at once.** Per computer, as much as its line carries in 0.4 s
  (0.75 to 24 MB), in up to 48 answers side by side, the sooner needed ones
  first. So a jump never waits behind a long queue.
- **When a line drops** the stream goes on by itself once it is back, or
  from another computer or the node that has the same content; `error` says
  so meanwhile. A file that is gone or was changed is in `failed`, and the
  song plays without it.
- **Afterwards.** A file that is whole is checked against its hash and is
  then a file of the cache like any other, not a second copy. Of a song
  closed half way, what came stays for a week and the next stream goes on
  from it.
- **The other computer** reads out just those bytes, without hashing the
  file first: a cold song on a slow disk would otherwise stand still until
  all 6 GB were read. That is why bytes that are still arriving are checked
  only when the file is whole. An older agent there gives the same bytes
  as a blob, after hashing each file once.

## The app cache

- In the agent's folder: `<agent>/app-cache/objects/<h[..2]>/<h>`, named by
  the full BLAKE3. Its journal is `index.jsonl`, compacted when it opens.
  Fetches in progress are in `partial/`, files read while they arrive in
  `live/`.
- **Budget:** 100 GiB unless set (`drive apps budget GIB`, or
  `apps.budget_gib` in `config.json`; read when the agent starts). Before
  a fetch, room is made for it. After it, the least recently used entries
  that no app holds are let go until the cache is at 90 % of its budget.
  When everything left is held, the cache stays over its budget and says
  so in one `warn`, rather than evict a held file.
- **Names.** It also remembers what each `LOCATION:PATH` and
  `DEVICE:/path` was when it was fetched (hash, size, time). That is how a
  file of a computer that is off still opens from the cache.
- **Derived data only.** This is the one place, with the kache store, where
  the agent deletes files on its own. Only plain files under `objects/`,
  `partial/` and `live/` of that folder are deleted, and every removal goes through
  one function that checks this (a symlink is never followed). Partials
  untouched for a week go when the cache opens. A location's files and the
  user's files are never touched.
- **Drive tree files** stay in the agent's existing cache
  (`<agent>/cache/<hash>`), which the mount, pins and the placement pass
  already manage. Leases make placement skip them.

## Between computers

Each agent's iroh endpoint speaks one more protocol, `drive/apps/1`, behind
the same door as its files: only the space's devices and nodes get in at
the handshake. One JSON request per stream:

```text
{"provide_location":{"location":"<id>","path":"Kits/kick.wav"}}
{"provide_path":{"path":"/Volumes/Samples/kick.wav"}}
{"blob":"<blake3>"}
  -> {"hash":"<blake3>","size":N,"mtime":MS} | {"err":"…"}
{"stat":{"provide_location":{…}}}
  -> {"size":N,"mtime":MS}, and "hash" when it is known already
{"read":{"of":{"provide_location":{…}},"start":A,"end":B,"size":N,"mtime":MS,"rank":R}}
  -> {"size":N,"mtime":MS} and a line break, then the bytes | {"err":"…"}
```

`stat` and `read` never hash a file. `read` gives nothing of a file that is
not of that size and time any more, and the higher its rank, the sooner its
bytes go among all that is being read.

An answer means the file is fetchable from that device now, as an
iroh-blobs blob named by its full BLAKE3, served read-only in place
([transfer.md](transfer.md)). Each request is confined as the node's are:

- a location's file stays inside its folder;
- a browsed file stays inside the root it is under (the device's disks
  and home; never `/proc`, `/sys`, `/dev` or the agent's own folder);
- a blob comes only from the agent's own caches.

The first ask for a file hashes it there, once per size and time.

## Watching

- A file of this device's own: its size and time, checked every second.
- A Drive tree file: its hash in the tree, every second.
- Another computer's file: that computer is asked every 5 s. It hashes
  the file again only when its size or time changed.

Each new version sends `Event::Changed { size, hash }`. A file that is gone
sends `Event::Gone`. A computer that does not answer sends
`Event::Unreachable` once, and `Event::Reachable` when it is back; what
changed meanwhile then comes as `Event::Changed`.

## Saving

`save` takes a file the app has written (`from`, an absolute path on this
computer) and a place in the Drive (`target`: `drive:Folder/name.ext`, or
`file:<id>` for one that is there). The bytes are kept on this computer's
disk, and the file is changed, before it answers. It never waits for a
network: with the node down the bytes stay queued and go when it is back.
The app's own file is copied and left alone, unless `take` says the app has
no more use for it.

| Where `target` is | What a save does |
|---|---|
| the Drive tree (new, or there already) | the bytes go into the agent's cache and the queue for the node, as a save in the mount does; then the tree entry (made with its folders when it is new) points at them |
| a working copy on this disk | the real file is replaced, and the folder's next sync, asked for at once, brings the Drive along |
| an adopted folder on this disk | the real file is replaced |
| a folder of another computer | refused, naming the computer |
| `LOCATION:PATH`, `DEVICE:/path`, an absolute path | refused: what is only in a computer's own folders is not changed for an app |
| a folder, a page, something in the Trash | refused |

A real file is replaced safely: the new bytes are written beside it and
fsynced, the earlier file moves to the folder's `.drive-trash`, and the new
one takes its name (never over anything that appeared there meanwhile).

**Nothing the app has not seen is replaced.** `base` is the hash of the
version the app opened. When the file is another version by now, it is left
as it is and the app's version is put beside it, as `name (conflict DEVICE
DATE).ext`. The answer's `conflict` is that name, and the rest of the answer
(`id`, `hash`, `path`, `drive_path`) is about that file, which is the one
the app goes on with. Without a `base` the save replaces the version that is
there when it starts (not one the Drive has and this disk has not got yet:
that one is kept, too). The bytes the file has already are no new version,
and no conflict.

The answer's `hash` is the next save's `base`. Saves sent on one connection
go one after another in the order they were sent, so the last one is what is
there in the end. (Each version of a tree file still goes to the node, also
one that was replaced before it was sent.)

`id` is missing for a new file in a working copy, which gets one when the
folder is synced (seconds), and for a file of an adopted folder, which is
not in the tree.

`keep(folder, at)` makes a whole folder of this disk (a song an app has just
made) part of the Drive at `at`, where it is: `drive adopt` and `drive own`
in one ([adopt.md](adopt.md), [working-copies.md](working-copies.md)).
Nothing in it moves. It answers once the folder has been read, and the files
go up after that. A folder that is in the Drive already answers where it is.

An agent older than this has neither: `drive_local::proto::can::SAVE` and
`can::STATE` are missing from its hello, and the calls fail at once, asking
for Drive to be updated.

## Where the file is

`state(target)` says how far the newest version of a file is on its way, and
`watch_state(target)` also says each change, about a second after it
happens. It takes every target `open` does, and asks no other computer.

| `SaveState` | Means |
|---|---|
| `Here` | only on this computer's disk, and nothing is going to send it: a location's file, one of an adopted folder, a path |
| `Sending` | on its way to the Drive: in the queue, or changed in a working copy that has not synced it yet |
| `NotSent { why }` | kept here and tried again by itself; it has not gone because "Drive can't be reached", "no space left on Drive", "sign in again" and the like, said to be shown as it is |
| `OnDrive { computers }` | the node or a storage has it, and so do this many computers |
| `Waiting { device }` | the newest version is on that computer, which is off or has not sent it |
| `Unknown` | something a newer agent says |

`computers` names the computers that have the newest version, this one
first. A connection's files are all looked at once a second, together, from
what the agent has: the tree, who holds what, the queue, and the size and
time of the file on this disk. Following a hundred files is one task. A file
that is gone (or in the Trash) is said once, and followed on in case it
comes back.

## A full disk

A file that will not fit is refused before anything of it is fetched, with
the numbers to show: "no room on this computer's disk: 4.1 GB needed, 1.2 GB
free". A gigabyte of the disk (a twentieth of one under 20 GB) stays free for
everything else. Files of the app cache that no app holds go first, the ones
not used for longest; when that would still not be enough, none of them goes.

- `stream` counts all its files that are not here yet, or just what its parts
  name with `parts_only`.
- `save` makes room the same way, but is never refused beforehand: it may
  take the last of the disk. When the disk is full the save fails, and the
  file that was there is as it was.
- A disk that fills up while a file is on its way ends the fetch with "this
  computer's disk is full" and gives back what it took. A stream says so in
  `error`, keeps what it has and goes on by itself when there is room.

## The command line

```bash
drive open TARGET [--hash]       # prints the path; how, size, hash and time on stderr
drive warm TARGET… [--project NAME|ORG/NAME] [--kind audio]… [--priority low|normal|high]
drive pins                       # what apps hold, by app, and why
drive status                     # the node and the agent, the working copies, the app cache (files, bytes, budget, partials, apps, pins)
drive apps budget GIB
```

A project's parts expand like targets: a location folder as
`LOCATION:FOLDER`, a folder of the Drive tree (an app's uploads linked to
the project) as `drive:FOLDER`. `ORG/NAME` names another org's project;
its parts in this device's org are warmed (lent to it, docs/files.md),
the rest are other computers' to warm.

The command line's own opens and warms hold nothing once it exits: what
came stays in the cache, unpinned.

## Tests

| Test | Holds |
|---|---|
| `apps::tests::open_resolves_each_kind_of_source` | a node and two agents in one process, over iroh. An own location file opens in place (no copy; hash on request). An absolute path and `DEVICE:/path` here are local. Another computer's location file is fetched into the app cache, then cached. `content:` works by full and by sampled hash. A browsed file of another computer opens when it is under one of its roots and is refused otherwise. A tree file comes from the node, and a tree file only another device keeps comes from that device. With that device off, the cached copy still opens, and an uncached file says it cannot be reached. |
| `a_dropped_fetch_resumes_and_partials_are_never_handed_out` | a 48 MB fetch aborted part way leaves a partial and no cache entry. A right partial resumes from its exact length. A wrong partial is caught by the hash and let go, and the next ask succeeds. |
| `pinned_files_are_not_evicted_and_leases_end_with_the_app` | through the socket: an app's open is pinned (shown in `pins` and `status`). The budget is shrunk to nothing: the held file stays and an unheld one goes. The app disconnects, its lease ends, and the file can go. `release` works without disconnecting. |
| `only_this_user_on_loopback_gets_in` | non-loopback binds are refused. Another uid is refused. The socket is 0600 and a second agent does not take it over. On the port, the right token gets in and a wrong one is refused. |
| `location_files_are_never_written` | location files made 0444 in 0555 folders. Open with hash, `resolve_many`, warm, watch, and another computer fetching them all leave every name, byte, time and mode as it was, and nothing is copied into the cache. |
| `warming_a_project_streams_progress_and_watches_see_new_versions` | a project's audio (3 `.wav`, not the note) warmed from the other computer at high priority: fetching and ready events per file, totals, done. Warmed again, all are here and held. A local file's new version and a tree file's new hash reach their watchers. |
| `warming_a_project_takes_its_drive_tree_parts` | a project with a Drive-tree part and a location part warms the tree folder's files (not its neighbours) and the location folder's. |
| `warming_another_orgs_project_takes_its_parts_on_this_orgs_computers` | `church/Amazing Grace`, whose part is lent from this org's location, warms that folder; its part on another org's computer is left out; an unknown project is an error. |
| `opening::an_opened_file_carries_the_key_its_tags_are_under` | a tree file by path and by id, another computer's file by name and by content, a file on this disk outside every location: each with its name and the key its tags are under. |
| `opening::a_drive_file_in_a_working_copy_here_is_the_real_file` | `drive:` paths inside an adopted folder and a working copy open the file on disk, not a copy of it, and the file by its path on disk has the same id. |
| `opening::an_open_says_how_far_it_is_and_is_given_up` | 64 MB from the other computer: steps with its name, given up part way, opened again from there. |
| `opening::a_request_the_agent_does_not_know_is_answered`, `opening::a_watch_says_once_that_its_computer_is_off` | a newer app's request gets an error at once; a computer that goes off is said once, and that it is back once. |
| `live::a_song_plays_from_its_first_seconds` | 8 tracks over a line of 12 MB/s: all there at full size at once, headers first, two seconds of every track readable with less than half of the song here, "start now" said, the whole song right at the end, kept in the cache once and the files' times never moved. |
| `live::located_the_song_comes_from_there` | a jump to 40 s brings a second of every track from there within 4 s, not the 30 MB before it; bytes at a file's end, in no plan, come at once when asked for. |
| `live::it_goes_on_after_the_line_drops_and_from_what_came_before` | closed at a quarter, it goes on from there; the connection is cut, and it goes on by itself. |
| `live::what_has_been_played_by_comes_last` | playing on, what was passed over comes after everything still to be played. |
| `live::a_track_that_changes_meanwhile_fails_alone`, `live::an_older_agent_gives_its_files_as_blobs`, `live::a_file_of_the_tree_comes_from_the_node_and_stays` | as they say. |
| `live::plan::tests::*`, `live::file::tests::*` | the order, what can play and when to start, as arithmetic; chunks in any order, only synced ones believed after a crash. |
| `apps::tests::saving::*` | a new file and one over it reach the tree, the queue and then the other computer; the same bytes make no version; `take`. Five saves sent at once end with the last. Another version than the `base` is kept beside, in the tree and on disk. Locations, folders, pages, the Trash and the agent's own files are refused, with nothing changed. In a working copy the real file changes, the earlier one is in `.drive-trash` and the sync brings the Drive along; over a version not on this disk yet it goes to the tree first. An adopted folder's file is saved only on its own computer. With no node at all a save is kept and says so. A kept folder stays as it was, and comes into the tree. |
| `apps::tests::state::*` | with the node down a save is `Sending`, then `NotSent`, then `OnDrive`, each said once and nothing in between; in the Trash it is gone. A version only the other computer has is `Waiting`. A location's file is `Here`. A change on the disk of a working copy is `Sending` before any sync. A watch ends with its app. |
| `apps::saving::tests::*`, `apps::state::tests::*` | what a save on disk does for each mix of versions; why a blob did not go, in words. |
| `trouble::*`, `apps::room::tests::*` | on a nearly full disk an old copy nobody has open makes room, one an app has open does not, and a file or a song that does not fit is refused with the numbers before anything is fetched; a save goes on to the last byte. A computer that goes off while its file comes is said, the next open says so within seconds, and this computer's own files open as ever. |
| `apps::cache::tests::*`, `apps::leases::tests::*` | LRU skips pinned entries; over budget rather than evict held ones; removals outside the cache refused; a planted symlink not followed; names and partials survive a restart; leases end by release or disconnect. |
| `drive-local` `no_agent_is_a_clear_error`, `proto::tests::lines_round_trip` | no agent (or a stale socket) is `NotRunning`; the wire's shapes. |
| `drive-local` `saving::tests::*`, `proto::saving::tests::*` | an older agent is named at once instead of waited for; the wire's shapes, and a state from a newer agent is `Unknown`. |

## Measured (a workstation, 2026-11-22)

Release builds. A scratch node on its own port, and two agents with their
own folders over scratch data, joined by pairing code. They talked over
iroh with direct addresses (`DRIVE_IROH_LOCAL=1`, loopback). Their folders
were deep enough that apps reached them on the loopback port, not the
socket.

| | |
|---|---|
| connect (hello answered) | 0.24–0.97 ms |
| `open`, this device's own file (mean of 1000 on one connection) | 29 µs |
| `open`, another computer's file already cached (mean of 1000) | 174 µs: one iroh round trip, asking that computer for the file's current version |
| `resolve_many`, 4 files all here | 0.25 ms (own) / 0.41 ms (cached) |
| `drive open` of a cached or own file, the whole command | 4–6 ms (mostly starting the process) |
| fetch of a 1 GiB file from the second agent (first ask: hashed there, then moved, verified) | 2.37 s (≈450 MB/s) |
| the same after `kill -9` of the fetching agent at 312 MB, restarted, opened again | 1.51 s, resumed at 311 984 128 bytes, identical bytes |
| warm 40 × 2 MB files from the second agent | 0.27 s |
| a watched file of the other computer changed | event within one 5 s poll |

### A song that plays while it arrives (Airlock, 2026-12-30)

A song of 60 tracks of 100 MB each (5 min 47 s of stereo, 24-bit, 48 kHz;
6 GB) on one agent, streamed by another with nothing of it here. Both and
their node in one process over iroh, the line held at the given rate with
30 ms there and back inside the test
(`live::how_long_until_a_song_plays`, a dev build). The song itself plays at
138 Mbit/s.

| Line | All 60 files there, full size | Headers read | First bar plays | Safe to play to the end |
|---|---|---|---|---|
| 200 Mbit/s | 0.12 s | 0.33 s | 2.0 s | at once (2.0 s, 44 MB of 6 GB here) |
| 100 Mbit/s | 0.06 s | 0.47 s | 3.9 s | after about 3 min |
| 50 Mbit/s | 0.06 s | 0.88 s | 7.1 s | after about 12 min |

The last column's minutes are what Drive says (`wait_ms`) after 30 s, not
waited for.

The first bar is two seconds (4/4 at 120) of all 60 tracks, 35 MB. On a
line slower than the song the first bar comes just as it should and then the
song would run dry, so `wait_ms` says how long to wait.

What this cannot show, and two real computers have to:

- a line that loses packets or changes its speed, as Wi-Fi does, and one
  that goes through a relay because no direct way was found;
- a home line's way up, which is often a tenth of its way down: it is the
  sending computer's that counts;
- a cold disk on the sending side: 60 files read side by side from a
  spinning one;
- the sound: that an app's playback stays whole while the files fill in.

## Next

- On a line slower than the song (60 stereo tracks need 138 Mbit/s), a
  lighter version of each track to play from while the real ones arrive.
- `open` and `warm` of a file that is arriving for a stream fetch it on
  their own; they could go on from what the stream has.
- A cached file of another computer is checked with that computer on
  every open (174 µs). When its index is fresh and its size and time
  match, the cached copy could answer without asking.
- A location in a storage (a bucket), and agents older than this protocol:
  fetch through the node's `/fetch` (by range) instead of refusing.
- A copy of the same content on this device (another location, by
  sampled hash, confirmed by full hash) used in place of a fetch.
- Warm priorities across jobs (a high job first), not only within one.
- The mount with FUSE passthrough (Linux 6.9+) for cached files, so the
  mount's own paths are disk speed too.
- Apps on iOS and in a browser (no socket there): the in-process agent's
  API directly.
