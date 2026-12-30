# Putting Drive in an app

What an app has to write to keep its documents in the Drive, open and save
its files, and show the tags, the comments and where things are saved. One
small app does all of it and is there to copy from:
[`crates/drive-dioxus/examples/notes.rs`](../../crates/drive-dioxus/examples/notes.rs).

![The example app: a note, a mix opened from Drive, its state, tags and comments](notes.png)

Written 2026-12-29.

| An app wants | It writes |
|---|---|
| A document that is live, shared and works offline | `use_doc("notes:note:1")` |
| Its documents in Drive, under their own names, opening in the app | `DriveProvider { kinds: vec![…], App {} }` and `set_title` |
| A person to pick a file, or a place to save one | `OpenDialog`, `SaveDialog` |
| That file as a path on this disk, with how far it is | `use_file(target)` and `FileWait` |
| To play a long song before all of it is here | `drive.stream(…)` |
| To save a file | `local::save(to.file(path))` |
| To say where it is saved | `DocStatus`, `SaveStatus` |
| Tags and comments on what is open | `TagsPanel`, `CommentsPanel` |

An app that is not made with Dioxus, or an engine beside one, uses
[`drive-local`](../../crates/drive-local) alone: plain blocking Rust that
speaks one line of JSON at a time to the Drive on this computer
([app-files.md](../app-files.md)). `drive_client` does the same for
documents.

## Add it

```toml
drive-dioxus = { git = "https://github.com/FastTrackStudios/drive", features = ["files"] }
drive-spine  = { git = "https://github.com/FastTrackStudios/drive" }

[features]
web    = ["dioxus/web"]
native = ["dioxus/native", "drive-dioxus/local"]
```

| Feature | What it adds |
|---|---|
| (none) | documents, who is here, tags, comments |
| `files` | the dialogs, `SaveStatus`, `FetchProgress`, and files through the node: in a browser, on a phone, anywhere |
| `local` | files as paths on this disk, through the Drive that runs on this computer. Native only |
| `p2p` | documents between a person's own computers with no node ([p2p.md](../p2p.md)) |

Dioxus is pinned to the version Drive uses (`dioxus` in
[Cargo.toml](../../Cargo.toml)); the app's has to be the same.

## Documents

```rust
rsx! { DriveProvider { kinds: vec![note], Notes {} } }

let doc  = use_doc("notes:note:1");                          // opened, kept here, live
let text = doc.loro().get_text("text").to_string();          // reading draws again on any change
doc.edit(|d| set_text(&d.get_text("text"), "Milk, eggs"));   // changed, kept, sent
```

- **Ids** are `app:what:own-part` and belong to the org the app is in.
  `use_docs("notes:note:")` lists them.
- **Text two people may write at once** goes through
  `drive_dioxus::text::set_text`, which makes the smallest change, so both
  keep their words.
- **Who is here**: `doc.set_presence(&json!({"cursor": [x, y]}))`,
  `doc.others()`, and the ready pieces `Avatars { doc }` and
  `Cursors { doc }`.
- **When the shape changes**, `schema::upgrade(d, STEPS)` brings an old
  document up to date when it is opened. A document from a newer app is
  left as it is.

### In Drive under its own name

Two things make a document show in Drive as "Dinner on Friday" with its own
icon, and open in the app:

```rust
let note = Kind {
    id: "notes.note".into(),
    name: "Note".into(),                             // what people call one
    icon: "Document".into(),                         // an icon of the Drive app
    app: "notes".into(),
    doc_prefix: "notes:note:".into(),
    open: "/notes/?note={id}".into(),                // the page on the node
    open_native: "notes://open/{org}/{id}".into(),   // the app on this computer
    ..Kind::default()
};
doc.edit(|d| set_title(d, "Dinner on Friday"));      // drive_spine::schema
```

`DriveProvider` registers the kinds once the org's spine is here, and writes
nothing when they are there already. With no title, Drive makes a name from
the id. On a computer Drive tries `open_native` first (the app registers its
scheme with the system) and the page after it; in a browser the page.

## Files

The dialogs read the Drive's tree live, work offline, and answer with a
target, not with bytes. They fit a phone, a tablet and a window by
themselves. The app takes one off the page when it answers.

```rust
OpenDialog {
    kinds: vec!["audio".into()],            // Drive kinds or extensions; empty: every file
    many: true,
    on_pick: move |files: Vec<Picked>| { … },
    on_close: move |()| { … },
}
SaveDialog {
    suggested: "Mix 3.wav",                 // the extension is kept
    on_save: move |to: SaveTo| { … },
    on_close: move |()| { … },
}
```

### On a computer that runs Drive

```rust
let file = use_file(picked.target);
rsx! {
    if let Some(here) = file.ready() {
        Player { path: here.path }          // a real path, read at disk speed
    } else {
        FileWait { file, name }             // how far it is, "Cancel", or why not
    }
}
```

Nothing here waits in the window. The file is held on this disk while the
component shows it, and let go after. What came of a cancelled one is kept,
and `file.again()` goes on from there. `use_this_device()` gives the dialogs
their `this_device`, so they say what is here already.

`here` also says what the file *is* in the Drive: its `name`, its `id` in the
tree (the same through renames and moves), its `drive_path`, and the `key`
its tags are under.

**Saving**: the app writes its file where it likes and hands it over.

```rust
let saved = local::save(to.file(path)).await?;   // kept and in the tree, online or not
rsx! { if let Some(state) = use_saved(to.target)() { SaveStatus { state } } }
```

- Never write to a path Drive gave to be read; that is what `save` is for.
- In a folder that is a working copy on this disk, the real file changes,
  and the one before goes to `.drive-trash`.
- The next save says `base: Some(saved.hash)`. If somebody else saved in
  between, theirs stays and this one goes beside it (`saved.conflict` is its
  name).
- A folder of files, such as a new song, becomes part of the Drive where it
  is with `drive()?.keep(folder, "Songs/New song")`. Nothing moves.

### A song that plays while it arrives

Sixty tracks of 100 MB take minutes on a home line; the first bar takes a
second or two. An engine asks for all of them at once and says when each
part plays. These calls wait for an answer, so they belong on a thread of the
app's own, never on the window's or the audio thread; only `read_now` never
waits:

```rust
let song = drive()?.stream(Streaming { targets, ..Default::default() })?;
song.plan(parts, Duration::ZERO)?;                 // which bytes play when
song.until_ready(bars, timeout, |p| …)?;           // or start when p.wait_ms is 0
let track = song.file(0).unwrap();                 // a file at its full size, at once
track.read_now(&mut buf, at)?;                     // None: not here yet
song.play_from(Duration::from_secs(92))?;          // the play head was moved
```

`Streaming` and `Part` are `drive-local`'s: an app that streams names that
crate too, from the same repository. What the rows of `parts` are, how the
order is made and what was measured is in
[app-files.md](../app-files.md). A stream holds two open files for each
track; an app with hundreds of tracks raises its limit.

### In a browser or on a phone

No Drive runs there, so files go through the node, whole and in memory: for
documents and pictures.

```rust
let node  = use_node_files();
let bytes = node.read(&picked).await?;
let saved = node.save(&to, bytes).await?;
```

### When Drive is not running

`use_file` says `FileNow::NoDrive` and tries again by itself every two
seconds. `FileWait` then shows "Drive is not running on this computer. Files
on other computers can't be opened until it starts." and a button that
starts it. An app with a place of its own for that uses `DriveNotRunning {}`,
or `NOT_RUNNING` and `open_drive()`. Documents do not need the Drive on this
computer and go on working.

## Tags

```rust
TagsPanel { target: tags::of_doc(&doc) }                    // the open document

let key = here.key.as_deref().and_then(Target::parse);      // the open file:
if let Some(target) = key { TagsPanel { target } }          // drive_spine::tags::Target
```

The same tags as in Drive, live, with adding and removing. Tags are kept
under the document's id within its org; `of_doc` sees to that.

## Comments

```rust
CommentsPanel { target: comments::Target::Doc("notes:note:1".into()) }      // drive_spine::comments
CommentsPanel { target: comments::Target::File(id), version: hash, player: "the-audio" }
```

With `player`, the id of an `<audio>` or `<video>` on the page, a comment
can be pinned to a time, and its time plays from there. An app with a player
of its own gives `now_ms` and `on_seek` instead.

## Where it is saved

| Piece | Says |
|---|---|
| `DocStatus { doc }` | "Saved", "Saving…", "Kept here · sends when online", or why not |
| `SaveStatus { state }` | "Saved on this computer", "Sending to Drive…", "On Drive · 2 computers", "Waiting for Studio PC", or "Not sent yet" and why |
| `ConnectionStatus {}` | whether the node answers |

## Try it

```bash
export DRIVE_DEV_ROOT=/tmp/drive-notes DRIVE_DEV_PORT=18340   # nothing of the Drive you use
scripts/dev.sh up
eval "$(scripts/dev.sh env)"                                  # its node, its agent, its copies
cargo run -p drive-dioxus --example notes --features native,local
scripts/dev.sh down
```

In a browser: `dx build -p drive-dioxus --example notes --platform web
--features web,files`, and a node with `--app /=` and the folder it made
([dev.md](../dev.md)).

## Not yet

- Pictures of the pages of a file in the dialogs; they show icons.
- Files of adopted folders in the dialogs: they have no id in the tree, so
  only their path opens them.
- Files shared by a link to someone outside the org (drive#279).
- One connection for both documents and files (drive#215).
