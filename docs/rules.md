# File rules

Hazel-style rules (and Forel's, whose ideas, not code, this follows: it
is GPL): a rule says which devices and places it looks at, which files it
takes and what it does to them. Unlike Hazel, the rules are one synced
document per org, so every device runs the same rules over its own files,
and the node runs them over the Drive tree. Written 2026-11-21 (#20).

## Safety first

Much of what Drive holds exists once. So, in this version:

- **Nothing deletes or overwrites, ever.** No action unlinks a file of
  yours or writes over one.
- **Every new rule is off and a dry run.** A dry run works out what the
  rule would do, shows it in the app and changes nothing. A person turns
  it on and switches it to live (the app asks first; `drive rules
  run NAME --live` refuses a rule that is not on and live).
- **Moves and renames of a computer's files are off per device**
  (`"allow_rule_moves": true` in that device's agent `config.json`, set
  by hand, like `allow_evict`). Even on, a move is: copy, check the copy
  byte for byte (BLAKE3 against the original), and only then rename the
  original into `.drive-trash/` at the location's root, at its relative
  path. It is never unlinked; the agent's indexer skips `.drive-trash`
  (a hidden folder). A move to another computer is not built yet (copy
  instead).
- **What a person saves meanwhile wins.** A file (or anything in a bundle)
  saved while it is copied for a move stays where it is and the copy is
  dropped: the newer version never goes to `.drive-trash` in place of the
  older one. It is taken again once it has been left alone for a minute.
- **A copy is on the disk before its original moves**: its bytes, its name
  and the folders made for it are synced first, so a power cut leaves the
  file at one place or the other, never only in `.drive-trash`.
- **Nothing is written to a disk that is not there.** Before a copy or a
  move, the location it goes to must hold something of what its index says
  it holds (one with an empty index: its disk must be mounted). The mount
  point of an unplugged disk is an empty folder on another disk. Until it
  is back the whole file waits, with the reason in the preview; the rule
  runs again by itself when the disk is there. A copy sent by another
  device waits the same way.
- **Trash** is only offered for files of the Drive tree, where it is the
  Drive's Trash folder (not a deletion). For a computer's files it is not
  offered at all.
- **Copies never overwrite.** A copy is written to a hidden temporary name
  beside its destination, checked, then given its name by a hard link that
  fails if the name is taken; a taken name gets " (2)", " (3)", …. A copy
  that is there already, by what it holds, is not made again. A bundle's
  copy keeps its symbolic links, and every copy who may read, write and
  run it (where the disk can say so).
- **A file's age is only acted on when the clocks can be trusted**
  ([Dates and clocks](#dates-and-clocks)).
- **A lost memory is not an empty one.** When a runner's
  `rules-state.json` does not read (it is kept as
  `rules-state.json.unreadable`), every rule's next live run only learns
  which files are there and leaves them alone, and says so; files that
  come later are taken as ever. "Run now", or editing the rule, takes the
  others too.
- **Undo** is journalled for every reversible action. It refuses when the
  file changed since (its BLAKE3 differs), or when the rule is live and
  would do it again at once. Undoing a copy puts the copy in
  `.drive-trash` (or the Drive's Trash), it does not delete it.

The only files the rules code ever unlinks are its own: its temporary
names (the extra link once a copy has its name, a copy that failed its
check), and, from `.drive-trash`, the copy in the middle of two moves in a
row, once the original there is checked to hold the same bytes.

Tests that hold these lines: `crates/drive-rules/src/tests.rs` (a new rule
is off and a dry run; moves blocked unless allowed, including in the
preview; Trash never offered for a computer's files; templates cannot
climb out of their destination; the Drive tree's actions keep every entry;
copies take free names; undo of tags and fields), `crates/drive-agent/src/rules_fs.rs`
(a copy never overwrites and is verified; a bundle is checked whole; bytes
must match their hash; trash is a rename and restore never overwrites, and
every byte that was there is still somewhere; a file saved while it is
moved stays; a copy is synced, name and all, before its original moves; a
bundle keeps its links), `crates/drive-agent/src/rules.rs` (an unplugged
disk is waited for; a lost memory copies nothing twice; a wrong clock holds
nothing up and makes nothing old), `crates/drive-rules/src/guard.rs`
(loop protection), `crates/drive-rules/src/clock.rs` and
`crates/drive-node/src/rules.rs` (a dry run over the Drive tree edits
nothing; a live run moves, and undo puts it back; a file saved by a
computer with a slow clock is not old).

## The model

`drive_rules` (pure, native and wasm). Two documents per org:

| Document | Holds |
|---|---|
| `<org>/drive:rules` | `rules`: id → { name, enabled, mode, scope, trigger, when, actions, created, by }; `requests`: id → { at, live, by } ("Run now") |
| `<org>/drive:rules:journal` | `entries` (every action: device, rule, before, after, status, undo), `previews` (each rule's latest dry run per device), `runs` (each run's counts per device), `available` (files a rule wants highly available) |

Edits record who and when (`drive_spine::history`). A rule's name, on/off
and mode are separate keys, so switching a rule live on one device and
renaming it on another both land; its scope, conditions and actions are
edited as a whole (the last save wins).

A rule:

- **Scope.** Devices: all, by role (`workstation`, `storage-server`), or
  named. Places (none: everything): a location and a folder in it, a Drive
  folder, a project (its parts), things with a tag. Paths are never
  absolute: a location means the right folder on whichever device has it.
- **Trigger.** When files change (a device's watcher; the Drive tree's
  edits on the node), every N minutes, and always "Run now". A rule
  switched on, made live or edited runs once at once.
- **Conditions.** Groups, each all-of or any-of its conditions, the groups
  taken all-of or any-of; each condition can be negated. Name and path
  (is, contains, starts with, ends with, a regular expression), extension,
  Drive kind (and the kinds under it), size, created / modified / added
  (in the last N units, more than N ago, before or after a day), a tag (or
  one under it), a field (#19), project membership, how many copies Drive
  knows of, which device holds it. A date the file system does not record
  never matches, negated or not.
- **Actions**, in order: add or remove tags, set a field, add to a
  project, copy to a place (a folder of a location on this or another
  device, or of the Drive), move, rename, make sidecars (thumbnail,
  waveform), keep highly available (#13: recorded now, carried out by the
  agent's "available" pass; public storage when there is one), Drive
  Trash (Drive files only). Names and folders are templates: `{name}`
  (without the extension) `{ext}` `{year}` `{month}` `{day}` (of its
  creation, else its modification) `{kind}` `{project}` `{device}`. A
  template's output cannot leave its destination (`..` is dropped,
  separators in a name become `-`).

The evaluator (`Matcher`): a file's facts and a rule in, whether it
matches and a plan out, step by step, each step with what it says, and
whether it is held back (and why) or already so. A move that goes ahead
changes where the later steps act. The app's preview, the agents and the
node all decide with this.

## Who runs what

- **Each device's agent** (`drive serve`) runs the rules whose scope
  includes it over its own locations (on disk; locations in a storage are
  not yet): after a location is indexed again, on schedules, on requests;
  it fetches copies other devices' rules sent it (from the node, checked),
  retries uploads that did not reach the node, and undoes what it did when
  asked. One runner per device: the command line asks a running `serve`.
- **The node** runs the rules that look at the Drive tree, every 15 s, as
  document edits (tags, fields, moves and copies inside the tree, the
  Trash); a copy to a computer's location waits in the journal for that
  computer.
- **Waiting.** A file modified in the last minute is left until the next
  pass (it may still be being written). Temporary, lock and partial files
  (`.part`, `.crdownload`, `~$x`, `.~lock.x#`, `.DS_Store`, …) are never
  taken. Symbolic links are not followed.
- **Bundles** (`.app`, `.logicx`, `.band`, `.photoslibrary`, `.RPP-bak`
  folders, plug-ins, …) are one item: never looked inside, copied and
  checked whole. For now a bundle is only copied to another folder of the
  same computer, and is not tagged (it has no content hash) or kept
  available.
- **Loop protection.** A file a rule just touched is left alone by every
  rule for 10 minutes; a rule never takes what it made (by content for 30
  days, and at its path for as long as it is there unchanged, so a rename
  rule names a file once); and a rule remembers what it handled (content,
  size and time), leaving an unchanged file alone, so a copy rule copies
  once. A disk that comes and goes makes it forget nothing.
- **Handled again.** Editing a rule (or switching it on or live) and "Run
  now" make it take every file again, so an edited rule applies to what
  it handled before. A copy is still never made twice: each runner
  remembers, per rule, which file (content, size and time) it copied to
  which destination, and leaves that step out; undoing the copy forgets
  it. What a rule handled is forgotten once the file is gone or no longer
  matches, and everything of a rule is forgotten once the rule is removed.
- **Consecutive moves** of one file in one plan (a rename, then a move)
  keep one original in `.drive-trash`: the second moves the first one's
  verified copy on (a rename in the same location; to another location a
  verified copy, and the middle copy goes only once the original in
  `.drive-trash` is checked to be the same bytes). Undoing either entry
  puts the original back and the last copy into `.drive-trash`.
- **The journal is compacted** by the node once an hour: an entry is kept
  for 30 days (as long as a rule remembers what it made, so recent
  actions can always be undone; counted back from the newest entry, so a
  wrong clock makes nothing old), and beyond that the newest 100 per rule
  and device; one waiting for a device or asked to be undone always
  stays. The dry runs and counts of removed rules go. (The document's
  history still holds what was removed; only its current state shrinks.)
- **Offline.** A copy to a device that is off waits in the journal
  ("waiting for Voyager"), and the device fetches it when it comes on;
  an upload the node did not take is tried again every pass.

## Dates and clocks

A file's modified time is written by the computer that saved it, and any
clock can be wrong for a while: an empty battery, a computer that has not
reached a time server yet. "Not modified for 30 days: Trash" must not take
a file saved a minute ago by a computer whose clock is behind, nor
everything because the node's clock is a year ahead. So, for a rule with a
condition on a date:

- **The node counts from what it saw itself.** It remembers, by its own
  clock, when it first saw a file as it is now, and a file is no older than
  that. The files that were there at its first look (when the first such
  rule runs) are taken at their recorded time, unless that lies before
  2020.
- **It waits while the acting clock is not steady.** When the clock of the
  node or the computer jumps by more than a day between two looks (it was
  set, or the machine was off that long: that looks the same), its live
  rules by date do nothing until it has run on steadily, a day on the
  node, an hour on a computer, and then run by themselves. The rule's page
  says so meanwhile; dry runs and rules without dates go on.

And for every rule:

- **A file from the future is left alone** until that time has come (it
  counts as modified in the last minute).
- **A time written while the clock was ahead holds nothing up.** A last
  scheduled run, an answered "Run now" or a touched file with a time ahead
  of now does not make the rule wait for it.

## The app

Rules, in the sidebar's Space section:

- the list: each rule's name, its actions, how many files match where, an
  on/off switch and Dry run | Live (going live asks first);
- a rule's page: the rule in words, "What it would do" (the Drive tree's
  dry run worked out in the browser, each device's from its agent; held
  back steps say why), "What it did" (each device's last run, and every
  action with its status and Undo), Dry run now, Run now (live rules),
  Edit, Remove;
- the editor: name; where (devices, places); when; which files (groups of
  conditions); do (actions, reorderable). On a phone it is a sheet.

## The command line

```text
drive rules ls                      # every rule: on/off, dry run/live, last runs
drive rules show NAME               # the rule (JSON), each device's latest dry run
drive rules run NAME [--live]       # run it now: here, and asked of every device and the node
drive rules journal [NAME]          # what rules did, newest first
drive rules undo ID                 # take an action back (or ask the device that holds it)
drive rules add FILE.json           # a new rule (off, dry run); locations, devices, tags and projects by name
drive rules on|off NAME
drive rules live|dry-run NAME
drive rules rm NAME                 # the journal stays
```

A rule as JSON:

```json
{
  "name": "File mixes",
  "scope": { "devices": { "by": "all" },
             "places": [ { "kind": "location", "location": "Downloads", "path": "" } ] },
  "trigger": { "on_change": true, "every_minutes": 0 },
  "when": { "all": true, "groups": [ { "all": false, "conditions": [
      { "test": { "test": "name", "text": { "op": "contains", "value": "mix" } } },
      { "not": true, "test": { "test": "size", "cmp": "less", "bytes": 1000 } } ] } ] },
  "actions": [
    { "do": "add-tags", "tags": ["Mixes"] },
    { "do": "copy", "to": { "kind": "location", "location": "Archive", "path": "Mixes/{year}" }, "name": "" },
    { "do": "rename", "name": "{year}-{month}-{day} {name}.{ext}" }
  ],
  "enabled": false, "mode": "dry-run", "id": "", "created": 0, "by": ""
}
```

## Not yet

- Moves to another computer or between a computer and the Drive (copy
  works); moves into a storage's location; rules over locations in a
  storage (S3, WebDAV).
- Bundles to another computer, tagging bundles, keeping them available.
- Conditions on content text (sidecars #1, OCR #2), last opened, and where
  a file came from (download URL, source app); actions to make a share
  link, publish, and run a script (opted-in devices only).
- "Added" for a computer's files (when Drive first saw it) is not recorded
  yet: a condition on it never matches there.
- `.drive-trash` is never emptied by Drive (by design); how much it holds
  per location is not shown yet.
