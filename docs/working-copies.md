# Working copies

A working copy is a folder of the Drive tree that one device also keeps
as plain files in a folder on its disk, synced both ways. Written
2026-11-24.

```text
drive own Studio/Songs/Fire     # an adopted folder becomes the Drive's own
drive own --all                 # every folder adopted from this device
drive working                   # every working copy: drive:PATH ←→ DEVICE:FOLDER
drive working --allow-deletes PATH  # files held back in it may go to the trash
drive status                    # whether every change here reached the node
```

`drive own` says every ten seconds what is still to be sent. In the app,
"Keep in Drive…" on a folder of any computer that is on
([browse.md](browse.md)) does `drive adopt` and `drive own` there in one
step (`crates/drive-agent/src/keep.rs`). The computer checks the folder
before it answers, and refuses one inside or around a location, a working
copy or a storage's folder, a whole disk, the home folder, a system
folder, and a path the Drive has already.

## How it differs from adopting

An adoption ([adopt.md](adopt.md)) only points: the files stay outside
the tree, and other devices see them through the owning device's index.
A working copy puts them **in** the Drive tree:

- Every device sees them as ordinary files, Finder's Drive on a Mac
  included, with their bytes in the storages (and the node).
- They can be moved and renamed anywhere in the Drive. The binding is to
  the tree folder's id, so it follows.
- On the owning device the folder stays where it was, and programs keep
  editing it in place. The mount there shows that folder itself
  (`Agent::in_place`), read and written on disk.

## The binding

The space's registry (`drive:space:<space>`) holds the bindings under
`working`: the tree folder's id → the device, the location the folder is
in, and the folder inside it (`drive_files::working`).

## Reconciling

One pass (`Agent::reconcile`) compares three views of the folder: its
files on disk, the tree under its root, and both as they were at the last
sync. The last-sync view is the device's own,
`<agent dir>/working/<root>.json`, and is never synced. `working::plan`
decides; the agent then acts:

| On disk | In the tree | What happens |
|---|---|---|
| new or changed | unchanged | hashed, its bytes kept (storages, node), the tree file made or updated |
| unchanged | new or changed | its bytes fetched and written into place (whole file, then renamed) |
| changed | changed | if the bytes are the same, nothing; otherwise **both kept**: the disk's version keeps the name (a program may still have it open), the tree's is beside it as `name (conflict DEVICE DATE).ext` |
| gone | unchanged | the tree file goes to the Drive's Trash |
| changed | moved or renamed | moved on disk the same way, the edit with it, then sent up |
| new or changed | there, with no bytes yet (another computer is sending it) | left alone for a day, then the disk's version goes up |
| unchanged | gone | the file goes to the folder's `.drive-trash` (a rename, never a delete) |
| gone | changed (or changed / gone) | the change wins |
| unchanged | moved or renamed | moved or renamed on disk the same way |
| new, with the bytes of a file gone from it | | the tree file is moved or renamed (it keeps its id) |

Folders follow their files: a folder made on one side is made on the
other.

It runs a few seconds after the folder (its location's watcher) or the
tree changes, and every ten minutes.

### Safety

- **One reconcile of a working copy at a time**, across processes too: a
  lock on `<root>.lock`, taken before anything is read.
- **No reconcile from a copy behind the last sync.** If the last-sync view
  names a tree file this process's copy of the tree does not have yet, it
  does nothing; otherwise it would read those files as gone.
- **On the disk, in this order**: the file's bytes (fsync), the tree, the
  folders' own lists of names, the last-sync view. A crash or a power cut
  leaves the view behind the tree (redone next time), never ahead of it. A
  view that cannot be written (a full disk) is kept in memory for the next
  pass, which would otherwise take its own work for somebody else's.
- **Every file is checked again right before it is acted on.** A file
  being written is left for the next pass, and is recorded from its size
  and time before the read. A file that changed on disk or in the Drive
  since the walk is left alone.
- **Nothing on disk is overwritten without a copy.** A file replaced by
  the Drive's version is moved into `.drive-trash` first, and nothing is
  ever renamed over something that turned up meanwhile.
- **Two saves made apart are both kept**, wherever they were made: see
  *Two saves of one file* below.
- **Another disk is not a deletion.** The folder's own identity on the file
  system is noted: when more than half of the files are gone and the folder
  is another one (a mount point with nothing mounted), nothing is trashed.
- **No pass sends more than max(20, 5 %) of the files to a trash.** A
  folder that went missing, or a copy of the tree that is wrong, is caught.
  The pass says so and leaves them until a person answers (*Files held
  back* below).
- `drive own` needs the node reachable, so its tree edits reach the agent
  running beside it.

A working copy's files are not copied into the agent's cache. The file on
disk is this device's copy of their bytes.

## Owning an adopted folder

`drive own PATH` runs on the device whose disk has the folder. It removes
the adoption, makes a tree folder in its place, records the binding, and
reconciles once. That first reconcile puts every file in the tree. No file
on disk is moved or changed.

## Whether this computer can be turned off

A device says how each of its working copies stands, in the registry beside
the binding: `working.<root>.status`, one short JSON text
(`drive_files::standing`): what still waits to be sent, what was held back,
the last pass's error. It is written when it is news, never by a pass that
changed nothing (every edit of the registry goes to every device). What
waits outside the working copies is in `devices.<id>.status`. When the
folders were last looked through is in the device's presence; when a device
went away, the node writes (`devices.<id>.seen`).

The Drive app shows it as one line on the folder, on a project part and on
the Devices page, `drive status` on the device itself:

- *Up to date · safe to shut down*: every change is on the server (the
  node). With the node on that same computer it says *the server runs on it*
  instead: turned off, it takes the node with it.
- *Sending 3 files (1.2 GB) · don't shut down yet*
- *Went offline with 2 files only on its disk · last seen 14:02*
- *No room for 300 GB it is to keep*, of a computer that is full

A device with an older Drive says nothing, and nothing is claimed for it.

## Two versions of a file

A conflict copy counts as one while the file it is a version of is beside
it (`drive_files::versions`, from the names alone). The app shows the two on
the folder: keep one, and the other goes to the Trash; or keep both, and the
copy gets an ordinary name. Whichever version is kept, the file stays the
same file: links and tags hold.

## Files held back

The status says how many files are gone on which side, with the first few
names. The answer goes into the registry as `working.<root>.request`: *Remove
them* (the app, `drive working --allow-deletes PATH`), or *Put them back*:
deleted on the disk, they come down again; gone from the Drive, they go up
again. One pass uses it, once. If by then more files are gone than the person
saw, it does nothing and they are held back again.
The binding names the location the folder is in, so `drive location rm`
refuses to remove that location. With `--force` it ends the working copy
too: every file stays in the Drive and in the folder, and neither follows
the other any more.

## Two saves of one file

The tree has one content per file, and of two concurrent writes a document
keeps one. So a device that replaces a version also notes, in the file's
metadata, what it saved and which saves of the others it had seen
(`drive_files::conflicts`). Where a device notices that the version there is
not the one it had, it keeps that one beside the file at once. What only
shows when the changes meet, the node puts right
(`drive-node/src/keeper.rs`), a couple of seconds after they arrive:

- a save that no other save had seen, and that the tree dropped, comes back
  as `name (conflict DEVICE DATE).ext`;
- a file made, saved or moved into a folder that somebody else put in the
  Trash meanwhile comes back where it was, alone; the rest stays in the
  Trash (`drive_files::rescue`).

## Finding files with Drive down

`drive where` ([where.md](where.md)) knows working copies. For a path
inside one it gives the device and the real path on its disk, and who
holds the bytes.

## Not yet

- A folder emptied on one side stays, empty, on the other.
- `.drive-trash` is never pruned. Every version replaced from the Drive is
  kept.
- Two processes reconciling the same working copy, both with current copies
  of the tree, are kept apart by the lock, but each plans from its own copy.
  This happens only while `drive own` runs beside the agent.
- On file systems with 1–2 s timestamps (exFAT, some network shares), a
  same-size save right after a sync can be missed until the file changes
  again.

## Pages

A page (a note kept as live Loro text, [graph.md](graph.md)) under a
working copy's root is a plain `.md` file in its folder: its text comes
down when the page changes, and a save on disk goes up as a diff of the
page's text (not a blob), so edits others make to the page meanwhile stay.
A page changed on both sides since the last sync is merged by the page
itself (its version at the last sync is kept in the sync state), not set
aside as a conflict. A new `.md` saved in an Obsidian vault (`.obsidian/`
at or above it) becomes a page.

